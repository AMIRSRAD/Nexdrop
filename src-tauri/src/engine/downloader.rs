//! The download engine.
//!
//! Resumable downloads run on a *range engine*:
//!
//! * One target file (`name.nexpart`), preallocated once and written at the
//!   correct offsets, so there is nothing to merge afterwards.
//! * A dedicated writer thread receives large batched writes; network tasks
//!   never block on the disk.
//! * A *done map* of byte ranges known to be on disk is saved next to the file
//!   (`name.nexpart.map`), which is exactly what resume needs.
//! * **Dynamic segmentation**: when a connection runs out of work it takes the
//!   upper half of the largest range still being downloaded, so no connection
//!   idles while another is still slogging through its share.
//! * Each range retries transient failures with exponential backoff; a
//!   throttling server (429/503) makes the engine use fewer connections.
//! * Connections ramp up gradually instead of all opening at once.
//! * A connection that stops delivering data is replaced after a short stall.
//! * Network outages (Wi-Fi drop, VPN reconnect, sleep) are waited out for up
//!   to ten minutes instead of failing the download.
//! * Redirected links are followed once; the resolved address is reused for
//!   every range, and refreshed when a signed link expires.
//!
//! Servers that cannot do ranges fall back to a plain single-stream download,
//! which also retries (from the start, since it can't resume).

use std::collections::VecDeque;
use std::net::IpAddr;
use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use parking_lot::Mutex;
use reqwest::header::{HeaderName, HeaderValue, CONTENT_RANGE, RANGE, RETRY_AFTER, USER_AGENT};
use reqwest::StatusCode;
use tokio::fs::OpenOptions;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::db::models::{DownloadProgressEvent, DownloadSegment, DownloadStatus, DownloadTask};
use crate::engine::client::ClientPool;
use crate::engine::auth::build_header_list;
use crate::engine::fileio::{free_space, open_preallocated, read_exact_at, write_all_at};
use crate::engine::probe::reserve_unique_path;
use crate::engine::ranges::{find_slice_copies, load_map, save_map, split_gaps, steal_point, DoneMap, Range, SLICE_ALIGN};
use crate::engine::speed::{RateLimiter, SpeedCalculator};

const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Nexdrop/1.0";
const PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Received data is handed to the disk writer in pieces at least this big.
const WRITE_BATCH_BYTES: usize = 512 * 1024;
/// ...or after this long, so progress is never held back by a slow connection.
const WRITE_BATCH_MAX_AGE: Duration = Duration::from_millis(250);
const MAP_SAVE_INTERVAL: Duration = Duration::from_secs(2);
/// A range gives up after this many failures in a row that made no progress.
const MAX_CONSECUTIVE_FAILURES: u32 = 6;
/// Connections opened immediately; the rest ramp up while the server cooperates.
const INITIAL_CONNECTIONS: usize = 16;
const RAMP_INTERVAL: Duration = Duration::from_millis(250);
const RAMP_STEP: usize = 4;
/// After a 429/503, don't open more connections for this long.
const THROTTLE_COOLDOWN: Duration = Duration::from_secs(15);
/// Never split off a range smaller than this.
const MIN_STEAL_BYTES: u64 = 256 * 1024;
/// A connection that delivers nothing for this long is dropped and retried.
const STALL_TIMEOUT: Duration = Duration::from_secs(15);
/// ...or for this long if other connections kept receiving data after it went
/// quiet (then it's this connection, not the network, that's stuck).
const SHORT_STALL: Duration = Duration::from_secs(6);
/// How long a range keeps retrying while the network is unreachable.
const NETWORK_GIVE_UP: Duration = Duration::from_secs(10 * 60);
/// Longest pause between retries while the network is down (short, so the
/// download picks up again soon after the connection comes back).
const NETWORK_RETRY_CAP: Duration = Duration::from_secs(8);
/// Restarts allowed for a download that can't be resumed (no range support).
const SINGLE_STREAM_ATTEMPTS: u32 = 5;
/// Finished files at least this big are spot-checked against the server before they are kept.
const VERIFY_MIN_BYTES: u64 = 16 * 1024 * 1024;
const VERIFY_MAX_SAMPLES: u64 = 700;
const VERIFY_SAMPLE_BYTES: usize = 16 * 1024;
const VERIFY_PARALLEL: usize = 8;
/// How many times damaged parts are fetched again before giving up.
const MAX_REPAIRS: u32 = 3;

/// Hosts caught answering mid-slice ranges with the wrong bytes. Requests to them always
/// start on a slice boundary (the few bytes before the wanted position are thrown away).
static SLICE_STRICT_HOSTS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

fn host_key(url: &str) -> Option<String> {
    let u = url::Url::parse(url).ok()?;
    Some(format!("{}:{}", u.host_str()?.to_ascii_lowercase(), u.port_or_known_default()?))
}

fn slice_strict(url: &str) -> bool {
    host_key(url).map(|h| SLICE_STRICT_HOSTS.lock().contains(&h)).unwrap_or(false)
}

/// From now on, ask this host for ranges that start on slice boundaries only.
pub fn mark_slice_strict(url: &str) {
    if let Some(h) = host_key(url) {
        SLICE_STRICT_HOSTS.lock().insert(h);
    }
}

#[derive(Clone)]
pub struct DownloadEngine {
    pub(crate) pool: Arc<ClientPool>,
    pub(crate) global_limit: Arc<RateLimiter>,
    /// Bandwidth shared by one group of downloads (a queue); set per run.
    pub(crate) group_limit: Option<Arc<RateLimiter>>,
    /// Adapter addresses to download through. Several means each download's
    /// connections are shared among them; empty means Windows chooses.
    pub(crate) local_addrs: Vec<IpAddr>,
    /// Replace a file of the same name when finished, instead of keeping both.
    pub(crate) overwrite: bool,
    /// Most connections to one server across all downloads (0 = no limit).
    pub(crate) per_host: usize,
    pub(crate) retry_base: Duration,
}

impl Default for DownloadEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadEngine {
    pub fn new() -> Self {
        Self {
            pool: Arc::new(ClientPool::new()),
            global_limit: Arc::new(RateLimiter::new(0)),
            group_limit: None,
            local_addrs: Vec::new(),
            overwrite: false,
            per_host: 0,
            retry_base: Duration::from_secs(1),
        }
    }

    /// The shared client pool (the manager uses it for probing too).
    pub fn clients(&self) -> Arc<ClientPool> {
        self.pool.clone()
    }

    /// Bandwidth cap shared by every running download, in bytes/s (0 = none).
    pub fn set_global_speed_limit(&self, bytes_per_sec: u64) {
        self.global_limit.set_rate(bytes_per_sec);
    }

    /// A copy of this engine whose runs also share `limit` (for example a queue's speed cap).
    pub fn with_group_limit(&self, limit: Arc<RateLimiter>) -> Self {
        let mut engine = self.clone();
        engine.group_limit = Some(limit);
        engine
    }

    /// A copy of this engine that opens at most `n` connections to one server, counting
    /// every download from it (0 = no limit). Each download still keeps one connection.
    pub fn with_per_host_limit(&self, n: usize) -> Self {
        let mut engine = self.clone();
        engine.per_host = n;
        engine
    }

    /// A copy of this engine that replaces an existing file of the same name when done.
    pub fn with_overwrite(&self, overwrite: bool) -> Self {
        let mut engine = self.clone();
        engine.overwrite = overwrite;
        engine
    }

    /// Moves a finished file to its own name (replacing what is there when asked to),
    /// otherwise to the first free "name (n).ext". Replacing is one step: if it fails
    /// (the old file is open in another program), both files are still there.
    pub(crate) async fn place_finished(&self, part: &Path, dir: &Path, name: &str) -> Result<PathBuf, String> {
        if self.overwrite {
            let target = dir.join(name);
            return match tokio::fs::rename(part, &target).await {
                Ok(()) => Ok(target),
                Err(e) => Err(format!("Couldn't replace the existing file: {e}")),
            };
        }
        let target = reserve_unique_path(dir, name).map_err(|e| format!("Cannot create the final file: {e}"))?;
        if let Err(e) = tokio::fs::rename(part, &target).await {
            let _ = tokio::fs::remove_file(&target).await;
            return Err(format!("Failed to move the finished file into place: {e}"));
        }
        Ok(target)
    }

    /// A copy of this engine whose runs go out through the given network adapters.
    pub fn with_local_addresses(&self, addrs: Vec<IpAddr>) -> Self {
        let mut engine = self.clone();
        engine.local_addrs = addrs;
        engine
    }

    /// One client per adapter in use (a single default client when none is chosen).
    pub(crate) fn download_clients(&self, proxy_mode: Option<&str>, custom_proxy: Option<&str>) -> Vec<reqwest::Client> {
        if self.local_addrs.is_empty() {
            vec![self.pool.download(proxy_mode, custom_proxy)]
        } else {
            self.local_addrs.iter().map(|ip| self.pool.download_from(proxy_mode, custom_proxy, Some(*ip))).collect()
        }
    }

    /// Base delay for retry backoff (tests use a tiny one).
    pub fn with_retry_base(mut self, base: Duration) -> Self {
        self.retry_base = base;
        self
    }

    /// Runs a download to completion, pause, or failure.
    ///
    /// * `Ok(task)` with `status == Completed` — the final file is in place.
    /// * `Ok(task)` with `status == Paused` — stopped on request; everything
    ///   received so far is on disk and a later call resumes from it.
    /// * `Err(_)` — the transfer failed; partial data is kept for a retry.
    pub async fn run_download<F>(
        &self,
        task: DownloadTask,
        pause_rx: watch::Receiver<bool>,
        on_progress: F,
    ) -> Result<DownloadTask, String>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        self.run_download_with(task, pause_rx, Vec::new(), on_progress).await
    }

    /// Like [`run_download`](Self::run_download), with extra request headers
    /// (for example from a saved site login). They are sent to the original
    /// host only, never to mirrors, and are merged under the task's own headers.
    pub async fn run_download_with<F>(
        &self,
        task: DownloadTask,
        pause_rx: watch::Receiver<bool>,
        extra_headers: Vec<(String, String)>,
        on_progress: F,
    ) -> Result<DownloadTask, String>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        let headers = build_header_list(&task.custom_headers, &extra_headers);
        let dest_dir = Path::new(&task.destination_path);
        if !dest_dir.exists() {
            tokio::fs::create_dir_all(dest_dir)
                .await
                .map_err(|e| format!("Cannot create destination folder: {e}"))?;
        }

        let final_dest = dest_dir.join(&task.filename);
        let clients = self.download_clients(task.proxy_mode.as_deref(), task.custom_proxy_url.as_deref());

        if task.resumable && task.total_bytes > 0 {
            self.run_ranged(task, final_dest, clients, headers, pause_rx, on_progress).await
        } else {
            let part_file = part_path(&task);
            self.run_single_stream(task, final_dest, part_file, clients[0].clone(), headers, pause_rx, on_progress)
                .await
        }
    }

    // ───────────────────────── single stream (no ranges) ─────────────────────────

    async fn run_single_stream<F>(
        &self,
        mut task: DownloadTask,
        final_dest: PathBuf,
        part_file: PathBuf,
        client: reqwest::Client,
        headers: Vec<(HeaderName, HeaderValue)>,
        mut pause_rx: watch::Receiver<bool>,
        on_progress: F,
    ) -> Result<DownloadTask, String>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        if task.total_bytes > 0 {
            check_disk_space(final_dest.parent().unwrap_or(Path::new(".")), task.total_bytes as u64)?;
        }

        // Without range support a partial file can't be continued, so every
        // attempt starts over; a dropped connection still isn't the end.
        let mut attempt_no = 0u32;
        loop {
            attempt_no += 1;
            match self
                .single_stream_attempt(&mut task, &part_file, &client, &headers, &mut pause_rx, &on_progress)
                .await
            {
                Ok(SingleEnd::Done) => break,
                Ok(SingleEnd::Paused) => {
                    // Nothing can be resumed without range support, so a pause
                    // simply discards the partial file.
                    let _ = tokio::fs::remove_file(&part_file).await;
                    task.downloaded_bytes = 0;
                    return Ok(paused(task));
                }
                Err((msg, transient)) => {
                    if !transient || attempt_no >= SINGLE_STREAM_ATTEMPTS {
                        return Err(msg);
                    }
                    let delay = backoff_delay(self.retry_base, attempt_no, None);
                    tokio::select! {
                        biased;
                        _ = wait_paused(&mut pause_rx) => {
                            let _ = tokio::fs::remove_file(&part_file).await;
                            task.downloaded_bytes = 0;
                            return Ok(paused(task));
                        }
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }

        let final_path = self.place_finished(&part_file, final_dest.parent().unwrap_or(Path::new(".")), &file_name_of(&final_dest)).await?;

        finish_task(&mut task, &final_path);
        task.downloaded_bytes = task.downloaded_bytes.max(task.total_bytes);

        on_progress(DownloadProgressEvent {
            phase: None,
            notes: Vec::new(),
            id: task.id.clone(),
            downloaded_bytes: task.downloaded_bytes,
            total_bytes: task.total_bytes,
            speed_bps: 0,
            eta_seconds: None,
            status: DownloadStatus::Completed,
            segments: vec![],
        });

        Ok(task)
    }

    /// One full pass of a single-stream download. `Err((message, transient))`.
    async fn single_stream_attempt<F>(
        &self,
        task: &mut DownloadTask,
        part_file: &Path,
        client: &reqwest::Client,
        headers: &[(HeaderName, HeaderValue)],
        pause_rx: &mut watch::Receiver<bool>,
        on_progress: &F,
    ) -> Result<SingleEnd, (String, bool)>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_file)
            .await
            .map_err(|e| (format!("Failed to create download file: {e}"), false))?;
        // Big buffered writes: one disk call per MiB instead of one per network packet.
        let mut file = tokio::io::BufWriter::with_capacity(1024 * 1024, file);
        task.downloaded_bytes = 0;

        let ua = task.user_agent.as_deref().unwrap_or(DEFAULT_USER_AGENT);
        let url = task.final_url.as_deref().filter(|u| !u.is_empty()).unwrap_or(&task.url).to_string();
        let send_headers: Vec<_> = if same_host(&url, &task.url) { headers.to_vec() } else { Vec::new() };
        let req = build_request(client, &url, ua, task.referer.as_deref(), None, &send_headers);

        let res = tokio::select! {
            biased;
            _ = wait_paused(pause_rx) => return Ok(SingleEnd::Paused),
            r = req.send() => r.map_err(|e| (format!("HTTP request failed: {e}"), !e.is_redirect()))?,
        };
        let status = res.status();
        if !status.is_success() {
            let transient = status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::REQUEST_TIMEOUT;
            return Err((format!("Server returned HTTP status: {status}"), transient));
        }

        let mut stream = res.bytes_stream();
        let mut speed_calc = SpeedCalculator::new(2);
        let task_limit = RateLimiter::new(task.speed_limit);
        let mut last_progress_emit = Instant::now();

        loop {
            let next = tokio::select! {
                biased;
                _ = wait_paused(pause_rx) => return Ok(SingleEnd::Paused),
                next = tokio::time::timeout(STALL_TIMEOUT, stream.next()) => next,
            };
            let Ok(next) = next else {
                return Err(("Connection stalled".to_string(), true));
            };

            let Some(chunk_res) = next else { break };
            let chunk = chunk_res.map_err(|e| (format!("Network read error: {e}"), true))?;
            let chunk_len = chunk.len();

            file.write_all(&chunk)
                .await
                .map_err(|e| (format!("Disk write error: {e}"), false))?;

            task.downloaded_bytes += chunk_len as i64;
            speed_calc.record_bytes(chunk_len as u64);

            let limited = async {
                task_limit.acquire(chunk_len as u64).await;
                if let Some(group) = &self.group_limit {
                    group.acquire(chunk_len as u64).await;
                }
                self.global_limit.acquire(chunk_len as u64).await;
            };
            tokio::select! {
                biased;
                _ = wait_paused(pause_rx) => return Ok(SingleEnd::Paused),
                _ = limited => {}
            }

            if last_progress_emit.elapsed() >= PROGRESS_INTERVAL {
                let speed_bps = speed_calc.current_speed_bps();
                let remaining = (task.total_bytes - task.downloaded_bytes).max(0) as u64;
                let eta = SpeedCalculator::calculate_eta(remaining, speed_bps);
                task.speed_bps = speed_bps;
                task.eta_seconds = eta;

                on_progress(DownloadProgressEvent {
                    phase: None,
                    notes: Vec::new(),
                    id: task.id.clone(),
                    downloaded_bytes: task.downloaded_bytes,
                    total_bytes: task.total_bytes,
                    speed_bps,
                    eta_seconds: eta,
                    status: DownloadStatus::Downloading,
                    segments: vec![DownloadSegment {
                        segment_index: 0,
                        start_byte: 0,
                        end_byte: if task.total_bytes > 0 { (task.total_bytes - 1) as u64 } else { 0 },
                        downloaded_bytes: task.downloaded_bytes.max(0) as u64,
                        total_bytes: task.total_bytes.max(0) as u64,
                        status: "downloading".to_string(),
                    }],
                });
                last_progress_emit = Instant::now();
            }
        }

        file.flush().await.map_err(|e| (format!("Failed to flush file: {e}"), false))?;
        drop(file);

        // A connection that closes early must not be mistaken for a finished file.
        if task.total_bytes > 0 && task.downloaded_bytes < task.total_bytes {
            return Err((
                format!(
                    "Connection closed early ({} of {} bytes received)",
                    task.downloaded_bytes, task.total_bytes
                ),
                true,
            ));
        }
        Ok(SingleEnd::Done)
    }

    // ───────────────────────────── range engine ─────────────────────────────

    async fn run_ranged<F>(
        &self,
        mut task: DownloadTask,
        final_dest: PathBuf,
        clients: Vec<reqwest::Client>,
        headers: Vec<(HeaderName, HeaderValue)>,
        mut pause_rx: watch::Receiver<bool>,
        on_progress: F,
    ) -> Result<DownloadTask, String>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        // If the server reveals that the file changed since we started, the
        // partial data is worthless: restart once from scratch.
        let mut fresh = false;
        let mut repairs = 0u32;
        let mut changed_once = false;
        for _ in 0..(MAX_REPAIRS + 3) {
            match self
                .ranged_round(&mut task, &final_dest, &clients, &headers, &mut pause_rx, &on_progress, fresh)
                .await
            {
                Ok(()) => return Ok(task),
                Err(RoundFailure::Repair) => {
                    // This server mangles mid-slice ranges: only ask it for whole slices from now on.
                    mark_slice_strict(&task.url);
                    if let Some(u) = task.final_url.as_deref() {
                        mark_slice_strict(u);
                    }
                    repairs += 1;
                    if repairs > MAX_REPAIRS {
                        return Err("The server keeps sending data that does not match itself, so a reliable copy could not be made. Try again later, or with 1 connection.".to_string());
                    }
                }
                Err(RoundFailure::FileChanged) if !changed_once => {
                    changed_once = true;
                    fresh = true;
                }
                Err(RoundFailure::FileChanged) => {
                    return Err("The file on the server changed while it was being downloaded".to_string())
                }
                Err(RoundFailure::NoRanges) => {
                    // It said it could serve parts but it can't: download it in one piece.
                    let part = part_path(&task);
                    let _ = tokio::fs::remove_file(map_path_of(&part)).await;
                    task.resumable = false;
                    task.connections = 1;
                    return self
                        .run_single_stream(task, final_dest, part, clients[0].clone(), headers, pause_rx, on_progress)
                        .await;
                }
                Err(RoundFailure::Failed(msg)) => return Err(msg),
            }
        }
        Err("Download failed".to_string())
    }

    async fn ranged_round<F>(
        &self,
        task: &mut DownloadTask,
        final_dest: &Path,
        clients: &[reqwest::Client],
        headers: &[(HeaderName, HeaderValue)],
        pause_rx: &mut watch::Receiver<bool>,
        on_progress: &F,
        force_fresh: bool,
    ) -> Result<(), RoundFailure>
    where
        F: Fn(DownloadProgressEvent) + Send + Sync + 'static,
    {
        let dest_dir = final_dest.parent().unwrap_or(Path::new(".")).to_path_buf();
        let total = task.total_bytes as u64;
        let part_path = part_path(task);
        let map_path = map_path_of(&part_path);

        if force_fresh {
            let _ = tokio::fs::remove_file(&part_path).await;
            let _ = tokio::fs::remove_file(&map_path).await;
        }

        // Open / preallocate the target (blocking calls, so off the async threads).
        let open_path = part_path.clone();
        let (file, fresh) = tokio::task::spawn_blocking(move || open_preallocated(&open_path, total))
            .await
            .map_err(|e| RoundFailure::Failed(format!("Internal error: {e}")))?
            .map_err(|e| RoundFailure::Failed(format!("Cannot prepare download file: {e}")))?;
        let file = Arc::new(file);

        let done = if fresh {
            let _ = tokio::fs::remove_file(&map_path).await;
            DoneMap::default()
        } else {
            load_map(&map_path, total).unwrap_or_default()
        };
        let already = done.covered();
        let resumed = already > 0;

        // Fail early and clearly instead of hitting "disk full" halfway through.
        check_disk_space(&dest_dir, total.saturating_sub(already)).map_err(RoundFailure::Failed)?;

        let connections = task.connections.clamp(1, 32);
        let min_piece = task.min_chunk_size.max(MIN_STEAL_BYTES);
        let todo: VecDeque<Range> = split_gaps(&done.gaps(total), connections, min_piece).into();
        let initial_workers = connections.min(INITIAL_CONNECTIONS).min(todo.len().max(1));

        let mut urls = vec![task.url.clone()];
        urls.extend(task.mirrors.iter().filter(|m| !m.trim().is_empty()).cloned());

        let earlier_risky = done.risky().to_vec();
        let done = Arc::new(Mutex::new(done));
        let (writer_tx, writer_rx) = mpsc::channel::<WriterMsg>(32);
        let (cancel_tx, _) = watch::channel(false);
        let writer = spawn_writer(file.clone(), done.clone(), writer_rx);

        let shared = Arc::new(Shared {
            responses: Mutex::new(earlier_risky),
            notes: Mutex::new(Vec::new()),
            host: task.final_url.as_deref().filter(|u| !u.is_empty()).and_then(host_key).or_else(|| host_key(&task.url)),
            per_host: self.per_host,
            slice_strict: slice_strict(&task.url) || task.final_url.as_deref().map(slice_strict).unwrap_or(false),
            clients: clients.to_vec(),
            resolved: Mutex::new(task.final_url.clone().filter(|u| !u.is_empty() && *u != task.url)),
            urls,
            user_agent: task.user_agent.clone().unwrap_or_else(|| DEFAULT_USER_AGENT.to_string()),
            referer: task.referer.clone(),
            headers: headers.to_vec(),
            validator: resume_validator(task.etag.as_deref(), task.last_modified.as_deref()),
            resumed,
            total,
            min_steal: min_piece,
            done: done.clone(),
            plan: Mutex::new(Plan { todo, slots: Vec::new() }),
            received: AtomicU64::new(already),
            writer_tx,
            task_limit: RateLimiter::new(task.speed_limit),
            global_limit: self.global_limit.clone(),
            group_limit: self.group_limit.clone(),
            cancel: cancel_tx,
            fatal: Mutex::new(None),
            range_ok: AtomicBool::new(false),
            active: AtomicUsize::new(0),
            cap: AtomicUsize::new(connections),
            next_slot_id: AtomicUsize::new(0),
            clock: Instant::now(),
            last_throttle_ms: AtomicU64::new(u64::MAX),
            last_rx_ms: AtomicU64::new(0),
            retry_base: self.retry_base,
        });

        let _on_host = HostDownload::new(shared.host.clone());
        let mut waiting_noted = false;
        let mut workers: JoinSet<()> = JoinSet::new();
        for _ in 0..initial_workers {
            if !spawn_worker(&mut workers, &shared, false) {
                break;
            }
        }

        // ── coordinator ────────────────────────────────────────────────────
        let mut ticker = tokio::time::interval(PROGRESS_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut last_tick = Instant::now();
        let mut last_received = already;
        let mut smoothed_bps = 0.0f64;
        let mut last_ramp = Instant::now();
        let mut last_save = Instant::now();
        let mut save_inflight: Option<tokio::task::JoinHandle<()>> = None;

        enum End {
            Done,
            Paused,
            Failed(RoundFailure),
        }

        let end = loop {
            tokio::select! {
                biased;
                _ = wait_paused(pause_rx) => break End::Paused,
                _ = workers.join_next(), if !workers.is_empty() => {}
                _ = ticker.tick() => {
                    let now = Instant::now();
                    let received = shared.received.load(Ordering::Relaxed);
                    let dt = now.duration_since(last_tick).as_secs_f64().max(0.001);
                    let instant_bps = received.saturating_sub(last_received) as f64 / dt;
                    smoothed_bps = if smoothed_bps == 0.0 { instant_bps } else { 0.35 * instant_bps + 0.65 * smoothed_bps };
                    last_tick = now;
                    last_received = received;

                    let speed_bps = smoothed_bps as u64;
                    let eta = SpeedCalculator::calculate_eta(total.saturating_sub(received), speed_bps);
                    task.downloaded_bytes = received.min(total) as i64;
                    task.speed_bps = speed_bps;
                    task.eta_seconds = eta;

                    on_progress(DownloadProgressEvent {
                        phase: None,
                        notes: std::mem::take(&mut *shared.notes.lock()),
                        id: task.id.clone(),
                        downloaded_bytes: task.downloaded_bytes,
                        total_bytes: task.total_bytes,
                        speed_bps,
                        eta_seconds: eta,
                        status: DownloadStatus::Downloading,
                        segments: shared.snapshot_segments(),
                    });

                    // Persist what's safely on disk (the sidecar is what resume reads).
                    if now.duration_since(last_save) >= MAP_SAVE_INTERVAL
                        && save_inflight.as_ref().map(|h| h.is_finished()).unwrap_or(true)
                    {
                        last_save = now;
                        let snapshot = done.lock().clone();
                        let (f, p) = (file.clone(), map_path.clone());
                        save_inflight = Some(tokio::task::spawn_blocking(move || {
                            let _ = f.sync_data();
                            let _ = save_map(&p, total, &snapshot);
                        }));
                    }

                    // Ramp up: add connections while there is work to share and
                    // the server hasn't pushed back recently.
                    if now.duration_since(last_ramp) >= RAMP_INTERVAL
                        && shared.range_ok.load(Ordering::Relaxed)
                        && !shared.recently_throttled()
                    {
                        last_ramp = now;
                        let room = shared.cap.load(Ordering::Relaxed).saturating_sub(workers.len());
                        for _ in 0..room.min(RAMP_STEP) {
                            if !shared.can_feed_another_worker() || !spawn_worker(&mut workers, &shared, false) {
                                break;
                            }
                        }
                    }
                }
            }

            if let Some(failure) = shared.fatal.lock().clone() {
                break End::Failed(failure);
            }
            if workers.is_empty() {
                if shared.has_unfinished_work() {
                    // No worker (gave ranges back, or the server's connections are all taken by
                    // other downloads): start one as soon as the server's limit allows.
                    if !spawn_worker(&mut workers, &shared, false) && !waiting_noted {
                        waiting_noted = true;
                        shared.notes.lock().push(format!(
                            "Waiting: other downloads use all {} connections allowed to this server",
                            shared.per_host
                        ));
                    }
                } else {
                    break End::Done;
                }
            }
        };

        // ── wind down ──────────────────────────────────────────────────────
        if !matches!(end, End::Done) {
            let _ = shared.cancel.send_replace(true);
        }
        let drained = tokio::time::timeout(Duration::from_secs(10), async {
            while workers.join_next().await.is_some() {}
        })
        .await;
        if drained.is_err() {
            workers.abort_all();
        }
        if let Some(handle) = save_inflight.take() {
            let _ = handle.await;
        }

        let _ = shared.writer_tx.send(WriterMsg::Stop).await;
        let writer_result = tokio::task::spawn_blocking(move || writer.join())
            .await
            .map_err(|e| RoundFailure::Failed(format!("Internal error: {e}")))?;
        let writer_error = match writer_result {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(format!("Disk write error: {e}")),
            Err(_) => Some("Disk writer stopped unexpectedly".to_string()),
        };

        // Final durable snapshot of progress.
        let snapshot = done.lock().clone();
        {
            let (f, p, snap) = (file.clone(), map_path.clone(), snapshot.clone());
            let _ = tokio::task::spawn_blocking(move || {
                let _ = f.sync_data();
                let _ = save_map(&p, total, &snap);
            })
            .await;
        }
        let covered = snapshot.covered();
        task.segments = segments_from_done(&snapshot);
        task.downloaded_bytes = covered.min(total) as i64;
        task.speed_bps = 0;
        task.eta_seconds = None;

        if let Some(msg) = writer_error {
            return Err(RoundFailure::Failed(msg));
        }

        match end {
            End::Failed(failure) => Err(failure),
            End::Paused => {
                task.status = DownloadStatus::Paused;
                Ok(())
            }
            End::Done => {
                if !snapshot.is_complete(total) {
                    return Err(RoundFailure::Failed(format!(
                        "Download incomplete: {} bytes are missing",
                        total.saturating_sub(covered)
                    )));
                }
                // Spot-check the finished file against the server; anything that does not
                // match is forgotten and fetched again.
                // Also when everything was already on disk: the app may have closed before this check.
                if total >= VERIFY_MIN_BYTES && (shared.range_ok.load(Ordering::Relaxed) || resumed) {
                    on_progress(DownloadProgressEvent {
                        phase: Some("verifying".to_string()),
                        notes: std::mem::take(&mut *shared.notes.lock()),
                        id: task.id.clone(),
                        downloaded_bytes: task.total_bytes,
                        total_bytes: task.total_bytes,
                        speed_bps: 0,
                        eta_seconds: None,
                        status: DownloadStatus::Downloading,
                        segments: vec![],
                    });
                    let (damaged, unchecked) = find_damage(&shared, &file, total).await;
                    let note = if damaged.is_empty() && unchecked > 0 {
                        format!("Checked against the server, except {unchecked} part(s) it did not answer for")
                    } else if damaged.is_empty() {
                        "Verified: the file matches the server".to_string()
                    } else {
                        let bytes: u64 = damaged.iter().map(|(s, e)| e - s).sum();
                        format!(
                            "The server sent wrong data for {} part(s) ({}); downloading them again",
                            damaged.len(),
                            fmt_offset(bytes)
                        )
                    };
                    on_progress(DownloadProgressEvent {
                        phase: if damaged.is_empty() { None } else { Some("repairing".to_string()) },
                        notes: vec![note],
                        id: task.id.clone(),
                        downloaded_bytes: task.total_bytes,
                        total_bytes: task.total_bytes,
                        speed_bps: 0,
                        eta_seconds: None,
                        status: DownloadStatus::Downloading,
                        segments: vec![],
                    });
                    if !damaged.is_empty() {
                        let mut map = snapshot.clone();
                        for (s, e) in damaged {
                            map.remove(s, e);
                        }
                        let (f, p) = (file.clone(), map_path.clone());
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = f.sync_data();
                            let _ = save_map(&p, total, &map);
                        })
                        .await;
                        return Err(RoundFailure::Repair);
                    }
                }
                drop(shared);
                drop(file);

                let final_path = self.place_finished(&part_path, &dest_dir, &file_name_of(final_dest)).await.map_err(RoundFailure::Failed)?;
                let _ = tokio::fs::remove_file(&map_path).await;

                finish_task(task, &final_path);
                task.downloaded_bytes = task.total_bytes;
                task.segments = vec![DownloadSegment {
                    segment_index: 0,
                    start_byte: 0,
                    end_byte: total.saturating_sub(1),
                    downloaded_bytes: total,
                    total_bytes: total,
                    status: "completed".to_string(),
                }];

                on_progress(DownloadProgressEvent {
                    phase: None,
                    notes: Vec::new(),
                    id: task.id.clone(),
                    downloaded_bytes: task.total_bytes,
                    total_bytes: task.total_bytes,
                    speed_bps: 0,
                    eta_seconds: None,
                    status: DownloadStatus::Completed,
                    segments: task.segments.clone(),
                });
                Ok(())
            }
        }
    }
}

// ───────────────────────── spot-check against the server ─────────────────────────

/// `1.5 MiB`-style sizes and offsets for log lines.
fn fmt_offset(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB)
    } else {
        format!("{} KiB", bytes / 1024)
    }
}

/// Asks the server for a few bytes at `offset`. `None` if it could not be answered reliably.
async fn fetch_sample(shared: &Shared, offset: u64, len: usize) -> Option<Vec<u8>> {
    let resolved = shared.resolved.lock().clone();
    let mut targets: Vec<Option<String>> = Vec::new();
    if resolved.is_some() {
        targets.push(resolved);
    }
    targets.push(None);
    for resolved in targets {
        let target = resolved.as_deref().unwrap_or(&shared.urls[0]);
        let client = &shared.clients[offset as usize % shared.clients.len()];
        let mut req = client
            .get(target)
            .header(USER_AGENT, &shared.user_agent)
            .header(RANGE, format!("bytes={}-{}", offset, offset + len as u64 - 1));
        if let Some(referer) = &shared.referer {
            req = req.header("Referer", referer);
        }
        if resolved.is_none() || same_host(target, &shared.urls[0]) {
            for (name, value) in &shared.headers {
                req = req.header(name.clone(), value.clone());
            }
        }
        let Ok(Ok(resp)) = tokio::time::timeout(Duration::from_secs(20), req.send()).await else { continue };
        if resp.status() != StatusCode::PARTIAL_CONTENT {
            continue;
        }
        let first = resp.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).and_then(parse_content_range).map(|r| r.0);
        if first != Some(offset) {
            continue;
        }
        // Up to 4 MiB when it has to start on a slice boundary: give slow lines time.
        let limit = Duration::from_secs(20 + (len / (64 * 1024)) as u64);
        let Ok(Ok(bytes)) = tokio::time::timeout(limit, resp.bytes()).await else { continue };
        if bytes.len() == len {
            return Some(bytes.to_vec());
        }
    }
    None
}

/// The same bytes, asked for from the slice boundary before them: a server that answers
/// mid-slice ranges wrongly gets this one right.
async fn fetch_sample_aligned(shared: &Shared, offset: u64, len: usize) -> Option<Vec<u8>> {
    let from = offset - offset % SLICE_ALIGN;
    let mut bytes = fetch_sample(shared, from, (offset - from) as usize + len).await?;
    Some(bytes.split_off((offset - from) as usize))
}

/// After this many samples without an answer the server has stopped cooperating.
const VERIFY_MAX_UNANSWERED: usize = 8;

/// Does our copy match the server at this sample? `None` if the server would not say.
async fn sample_matches(shared: &Shared, unanswered: &AtomicUsize, offset: u64, mine: &[u8]) -> Option<bool> {
    let given_up = || unanswered.load(Ordering::Relaxed) >= VERIFY_MAX_UNANSWERED;
    let mid_slice = offset % SLICE_ALIGN != 0;
    for attempt in 1..=4u32 {
        match fetch_sample(shared, offset, mine.len()).await {
            Some(theirs) if theirs == mine => return Some(true),
            // The check itself may have been answered wrongly: ask again the safe way below.
            Some(_) if mid_slice => break,
            Some(_) => return Some(false),
            None if given_up() => return None,
            None => tokio::time::sleep(backoff_delay(shared.retry_base, attempt, None).min(Duration::from_secs(4))).await,
        }
    }
    if mid_slice {
        for attempt in 1..=4u32 {
            if let Some(theirs) = fetch_sample_aligned(shared, offset, mine.len()).await {
                return Some(theirs == mine);
            }
            if given_up() {
                return None;
            }
            tokio::time::sleep(backoff_delay(shared.retry_base, attempt, None).min(Duration::from_secs(4))).await;
        }
    }
    unanswered.fetch_add(1, Ordering::Relaxed);
    None
}

/// Where to compare the finished file with the server (`start..end`, sorted): at slice
/// boundaries at least every 4 MiB, at the very end, and wherever a response began inside a
/// slice or a copied slice was found (a wrong answer is wrong from its first byte). No sample
/// crosses a slice boundary: that is the very request such a server answers wrongly.
fn sample_plan(total: u64, responses: &[Range], suspects: &[Range]) -> Vec<Range> {
    let len = VERIFY_SAMPLE_BYTES as u64;
    let next_boundary = |o: u64| o - o % SLICE_ALIGN + SLICE_ALIGN;
    let sample = |o: u64| (o, (o + len).min(next_boundary(o)).min(total));
    let per = (total / VERIFY_MAX_SAMPLES).max(SLICE_ALIGN);
    let step = per.div_ceil(SLICE_ALIGN) * SLICE_ALIGN;
    let mut plan: Vec<Range> = (0u64..).map(|k| k * step).take_while(|&o| o < total).map(sample).collect();
    for &(s, e) in responses.iter().filter(|r| r.0 % SLICE_ALIGN != 0).chain(suspects) {
        if s >= total {
            continue;
        }
        plan.push(sample(s));
        if e > next_boundary(s) && next_boundary(s) < total {
            plan.push(sample(next_boundary(s)));
        }
    }
    let tail = total.saturating_sub(len);
    plan.push(sample(tail));
    if next_boundary(tail) < total {
        plan.push(sample(next_boundary(tail)));
    }
    plan.sort_unstable();
    plan.dedup();
    plan
}

/// Compares samples of the finished file with what the server serves now (see
/// [`sample_plan`]). Returns the stretches to fetch again: exactly the responses that covered
/// a bad sample, or the neighbourhood of the sample when no response is known (resumed data);
/// and how many samples the server gave no answer for.
async fn find_damage(shared: &Arc<Shared>, file: &Arc<std::fs::File>, total: u64) -> (Vec<Range>, usize) {
    if total < VERIFY_SAMPLE_BYTES as u64 * 2 {
        return (Vec::new(), 0);
    }
    let responses = shared.responses.lock().clone();

    // Suspects found offline: copies of the next slice's data (the CDN bug's fingerprint).
    // Files with repeated content produce look-alikes, so each one is only a suspect
    // until the server confirms the bytes there are different.
    let scan_file = file.clone();
    let mut suspects: Vec<Range> = tokio::task::spawn_blocking(move || {
        find_slice_copies(total, SLICE_ALIGN, |o, n| {
            let n = (n as u64).min(total.saturating_sub(o)) as usize;
            let mut b = vec![0u8; n];
            if read_exact_at(&scan_file, &mut b, o).is_err() {
                b.clear();
            }
            b
        })
    })
    .await
    .unwrap_or_default();
    suspects.truncate(VERIFY_MAX_SAMPLES as usize);

    let plan = sample_plan(total, &responses, &suspects);
    let unanswered = Arc::new(AtomicUsize::new(0));
    let results: Vec<(usize, Option<bool>)> = futures_util::stream::iter(plan.iter().copied().enumerate())
        .map(|(i, (from, to))| {
            let (shared, file, unanswered) = (shared.clone(), file.clone(), unanswered.clone());
            async move {
                let read = tokio::task::spawn_blocking(move || {
                    let mut mine = vec![0u8; (to - from) as usize];
                    read_exact_at(&file, &mut mine, from).map(|_| mine)
                })
                .await;
                let Ok(Ok(mine)) = read else { return (i, None) };
                let host_slot = HostSlot::acquire_wait(&shared).await;
                let verdict = sample_matches(&shared, &unanswered, from, &mine).await;
                drop(host_slot);
                (i, verdict)
            }
        })
        .buffer_unordered(VERIFY_PARALLEL)
        .collect()
        .await;

    let unchecked = results.iter().filter(|(_, v)| v.is_none()).count();
    let mut bad: Vec<Range> = Vec::new();
    for (i, verdict) in results {
        if verdict != Some(false) {
            continue;
        }
        let (from, to) = plan[i];
        let culprits: Vec<Range> = responses.iter().copied().filter(|&(s, e)| s < to && e > from).collect();
        if !culprits.is_empty() {
            bad.extend(culprits);
            continue;
        }
        // No response known (data from an earlier session): a confirmed suspect is exact,
        // otherwise everything up to the neighbouring samples is suspect.
        if let Some(&(s, e)) = suspects.iter().find(|&&(s, e)| s <= from && from < e.max(s + 1)) {
            bad.push((s - s % (64 * 1024), (e + 64 * 1024).min(total)));
        } else {
            let before = if i == 0 { 0 } else { plan[i - 1].1.min(from) };
            let after = plan.get(i + 1).map(|n| n.1).unwrap_or(total);
            bad.push((before, after.max(to)));
        }
    }
    (bad, unchecked)
}

// ───────────────────────────── shared state ─────────────────────────────

#[derive(Clone)]
enum RoundFailure {
    /// The server's file no longer matches what we started downloading.
    FileChanged,
    /// The server ignores Range requests: only a single stream can work.
    NoRanges,
    /// The spot-check found parts that differ from the server's: they were forgotten and must be fetched again.
    Repair,
    Failed(String),
}

enum SingleEnd {
    Done,
    Paused,
}

enum WriterMsg {
    Write { offset: u64, data: Vec<u8> },
    Stop,
}

#[derive(Clone, Copy)]
struct SlotState {
    pos: u64,
    end: u64,
}

/// One in-flight range. `end` can shrink when another connection steals the
/// tail, so `pos`/`end` are only ever touched together under the lock.
struct Slot {
    id: usize,
    start: u64,
    url_idx: AtomicUsize,
    /// Which adapter's client this range uses; moves on when that adapter stops answering.
    client_idx: AtomicUsize,
    state: Mutex<SlotState>,
}

struct Plan {
    todo: VecDeque<Range>,
    slots: Vec<Arc<Slot>>,
}

struct Shared {
    /// Every stretch written from one server response (`start..end`), so a response that
    /// turns out to be wrong can be fetched again exactly.
    responses: Mutex<Vec<Range>>,
    /// `host:port` the connections go to, and the most allowed there across downloads.
    host: Option<String>,
    per_host: usize,
    /// Lines for the activity log, collected by the workers and sent with the next progress tick.
    notes: Mutex<Vec<String>>,
    /// Start every request on a slice boundary (see `SLICE_STRICT_HOSTS`).
    slice_strict: bool,
    /// One client per network adapter in use; each range sticks to one (see `Slot::client_idx`).
    clients: Vec<reqwest::Client>,
    urls: Vec<String>,
    /// Where the original link redirects to. Ranges go straight there (saving a
    /// redirect per request); cleared when a signed link expires.
    resolved: Mutex<Option<String>>,
    user_agent: String,
    referer: Option<String>,
    /// Extra headers (cookies, auth). Only ever sent to the original URL.
    headers: Vec<(HeaderName, HeaderValue)>,
    /// ETag / Last-Modified sent as `If-Range` when resuming.
    validator: Option<String>,
    resumed: bool,
    total: u64,
    min_steal: u64,
    plan: Mutex<Plan>,
    /// Ranges confirmed on disk (shared with the writer thread).
    done: Arc<Mutex<DoneMap>>,
    /// Bytes accepted from the network (including data not yet flushed).
    received: AtomicU64,
    writer_tx: mpsc::Sender<WriterMsg>,
    task_limit: RateLimiter,
    global_limit: Arc<RateLimiter>,
    group_limit: Option<Arc<RateLimiter>>,
    cancel: watch::Sender<bool>,
    fatal: Mutex<Option<RoundFailure>>,
    /// Set once the server has answered a range request with 206.
    range_ok: AtomicBool,
    active: AtomicUsize,
    /// Maximum simultaneous connections (lowered when the server pushes back).
    cap: AtomicUsize,
    next_slot_id: AtomicUsize,
    clock: Instant,
    last_throttle_ms: AtomicU64,
    /// When any connection last received data (ms on `clock`).
    last_rx_ms: AtomicU64,
    retry_base: Duration,
}

impl Shared {
    fn fail(&self, failure: RoundFailure) {
        let mut fatal = self.fatal.lock();
        if fatal.is_none() {
            *fatal = Some(failure);
        }
        let _ = self.cancel.send_replace(true);
    }

    fn note_throttle(&self) {
        self.last_throttle_ms
            .store(self.clock.elapsed().as_millis() as u64, Ordering::Relaxed);
        let _ = self
            .cap
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |c| Some(c.saturating_sub(1).max(1)));
    }

    /// Did any connection receive data well after `quiet_since`? Then the
    /// network is fine and it's the quiet connection that's stuck.
    fn received_since(&self, quiet_since: Instant) -> bool {
        let since_ms = quiet_since.saturating_duration_since(self.clock).as_millis() as u64;
        self.last_rx_ms.load(Ordering::Relaxed) > since_ms + 1000
    }

    fn recently_throttled(&self) -> bool {
        let at = self.last_throttle_ms.load(Ordering::Relaxed);
        at != u64::MAX && (self.clock.elapsed().as_millis() as u64).saturating_sub(at) < THROTTLE_COOLDOWN.as_millis() as u64
    }

    /// Hands the next piece of work to a worker: queued ranges first, otherwise
    /// the upper half of the biggest range that's still being downloaded.
    fn take_range(&self) -> Option<Arc<Slot>> {
        let mut plan = self.plan.lock();
        let id = self.next_slot_id.fetch_add(1, Ordering::Relaxed);

        let range = if let Some(range) = plan.todo.pop_front() {
            Some(range)
        } else if self.range_ok.load(Ordering::Relaxed) {
            // Try the victims with the most data left first.
            let mut order: Vec<(u64, usize)> = plan
                .slots
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let st = s.state.lock();
                    (st.end.saturating_sub(st.pos), i)
                })
                .collect();
            order.sort_unstable_by(|a, b| b.cmp(a));

            let mut stolen = None;
            for (_, i) in order {
                let mut st = plan.slots[i].state.lock();
                if let Some(mid) = steal_point(st.pos, st.end, self.min_steal) {
                    let old_end = st.end;
                    st.end = mid;
                    stolen = Some((mid, old_end));
                    break;
                }
            }
            stolen
        } else {
            None
        };

        let (start, end) = range?;
        let slot = Arc::new(Slot {
            id,
            start,
            url_idx: AtomicUsize::new(id % self.urls.len()),
            client_idx: AtomicUsize::new(id),
            state: Mutex::new(SlotState { pos: start, end }),
        });
        plan.slots.push(slot.clone());
        Some(slot)
    }

    fn finish_slot(&self, slot: &Slot) {
        self.plan.lock().slots.retain(|s| s.id != slot.id);
    }

    /// Puts whatever is left of `slot` back in the queue for another worker.
    fn give_back(&self, slot: &Slot) {
        let mut plan = self.plan.lock();
        plan.slots.retain(|s| s.id != slot.id);
        let st = *slot.state.lock();
        if st.pos < st.end {
            plan.todo.push_front((st.pos, st.end));
        }
    }

    fn has_unfinished_work(&self) -> bool {
        let plan = self.plan.lock();
        !plan.todo.is_empty() || !plan.slots.is_empty()
    }

    /// Is there anything a brand-new worker could start on right now?
    fn can_feed_another_worker(&self) -> bool {
        let plan = self.plan.lock();
        if !plan.todo.is_empty() {
            return true;
        }
        plan.slots.iter().any(|s| {
            let st = s.state.lock();
            steal_point(st.pos, st.end, self.min_steal).is_some()
        })
    }

    /// Finished ranges plus the ranges currently in flight, for the UI's byte map.
    fn snapshot_segments(&self) -> Vec<DownloadSegment> {
        let mut segments = segments_from_done(&self.done.lock());
        let base = segments.len();
        let plan = self.plan.lock();
        for (i, s) in plan.slots.iter().enumerate() {
            let st = *s.state.lock();
            segments.push(DownloadSegment {
                segment_index: base + i,
                start_byte: s.start,
                end_byte: st.end.saturating_sub(1),
                downloaded_bytes: st.pos.saturating_sub(s.start),
                total_bytes: st.end.saturating_sub(s.start),
                status: "downloading".to_string(),
            });
        }
        segments
    }
}

fn segments_from_done(done: &DoneMap) -> Vec<DownloadSegment> {
    done.ranges()
        .iter()
        .enumerate()
        .map(|(i, &(s, e))| DownloadSegment {
            segment_index: i,
            start_byte: s,
            end_byte: e - 1,
            downloaded_bytes: e - s,
            total_bytes: e - s,
            status: "completed".to_string(),
        })
        .collect()
}

fn spawn_writer(
    file: Arc<std::fs::File>,
    done: Arc<Mutex<DoneMap>>,
    mut rx: mpsc::Receiver<WriterMsg>,
) -> std::thread::JoinHandle<std::io::Result<()>> {
    std::thread::Builder::new()
        .name("nexdrop-writer".to_string())
        .spawn(move || {
            while let Some(msg) = rx.blocking_recv() {
                match msg {
                    WriterMsg::Stop => break,
                    WriterMsg::Write { offset, data } => {
                        write_all_at(&file, &data, offset)?;
                        done.lock().insert(offset, offset + data.len() as u64);
                    }
                }
            }
            file.sync_data()
        })
        .expect("failed to start disk writer thread")
}

// ──────────────────────────────── workers ────────────────────────────────

struct WriteBuffer {
    offset: u64,
    data: Vec<u8>,
    since: Instant,
}

impl WriteBuffer {
    fn new() -> Self {
        Self { offset: 0, data: Vec::with_capacity(WRITE_BATCH_BYTES + 64 * 1024), since: Instant::now() }
    }
    fn push(&mut self, offset: u64, bytes: &[u8]) {
        if self.data.is_empty() {
            self.offset = offset;
            self.since = Instant::now();
        }
        debug_assert_eq!(self.offset + self.data.len() as u64, offset, "write buffer must stay contiguous");
        self.data.extend_from_slice(bytes);
    }
    fn due(&self) -> bool {
        self.data.len() >= WRITE_BATCH_BYTES || (!self.data.is_empty() && self.since.elapsed() >= WRITE_BATCH_MAX_AGE)
    }
    fn take(&mut self) -> Option<WriterMsg> {
        if self.data.is_empty() {
            return None;
        }
        let data = std::mem::replace(&mut self.data, Vec::with_capacity(WRITE_BATCH_BYTES + 64 * 1024));
        Some(WriterMsg::Write { offset: self.offset, data })
    }
}

async fn flush(shared: &Shared, buf: &mut WriteBuffer) -> bool {
    match buf.take() {
        None => true,
        Some(msg) => shared.writer_tx.send(msg).await.is_ok(),
    }
}

enum SlotEnd {
    Done,
    Cancelled,
    /// Throttled: this connection leaves and its range goes back to the queue.
    GiveBack,
    Fatal(RoundFailure),
}

enum AttemptEnd {
    Complete,
    Cancelled,
    Fatal(RoundFailure),
    /// The resolved (redirected) link stopped working: go back to the original
    /// link for a fresh one, right away.
    Refresh,
    Retry {
        reason: String,
        made_progress: bool,
        retry_after: Option<Duration>,
        throttled: bool,
        /// No HTTP answer at all (the network or host is unreachable), as opposed
        /// to a server that answered and then misbehaved.
        network: bool,
    },
}

fn retry(reason: String, made_progress: bool) -> AttemptEnd {
    AttemptEnd::Retry { reason, made_progress, retry_after: None, throttled: false, network: false }
}

fn net_retry(reason: String, made_progress: bool) -> AttemptEnd {
    AttemptEnd::Retry { reason, made_progress, retry_after: None, throttled: false, network: true }
}

/// Records the stretch one response wrote (when it is dropped, whatever ended it).
struct ResponseLog {
    shared: Arc<Shared>,
    start: u64,
    end: u64,
}
impl Drop for ResponseLog {
    fn drop(&mut self) {
        if self.end > self.start {
            self.shared.responses.lock().push((self.start, self.end));
            if self.start % SLICE_ALIGN != 0 && !self.shared.slice_strict {
                self.shared.done.lock().note_risky(self.start, self.end);
            }
        }
    }
}

struct ActiveGuard(Arc<Shared>);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Connections open to each server, across every download.
static HOST_CONNECTIONS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, usize>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// One connection's place in its server's count; given back when the worker ends.
struct HostSlot(Option<String>);

impl HostSlot {
    /// A place for one more connection to this download's server, if the limit allows
    /// (`force`: always, for a download's first connection).
    fn acquire(shared: &Shared, force: bool) -> Option<HostSlot> {
        let Some(host) = shared.host.clone() else { return Some(HostSlot(None)) };
        let mut counts = HOST_CONNECTIONS.lock();
        let n = counts.entry(host.clone()).or_insert(0);
        if !force && shared.per_host > 0 && *n >= shared.per_host {
            return None;
        }
        *n += 1;
        Some(HostSlot(Some(host)))
    }

    /// Waits for a place (a short check request, not a long transfer): after a couple
    /// of seconds it goes ahead anyway rather than stall a finished download.
    async fn acquire_wait(shared: &Shared) -> HostSlot {
        let started = Instant::now();
        loop {
            if let Some(slot) = Self::acquire(shared, started.elapsed() >= Duration::from_secs(3)) {
                return slot;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }
}

impl Drop for HostSlot {
    fn drop(&mut self) {
        if let Some(host) = &self.0 {
            let mut counts = HOST_CONNECTIONS.lock();
            if let Some(n) = counts.get_mut(host) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    counts.remove(host);
                }
            }
        }
    }
}

/// Downloads currently running against each server (for sharing its connections fairly).
static HOST_DOWNLOADS: std::sync::LazyLock<Mutex<std::collections::HashMap<String, usize>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashMap::new()));

/// Registers one running download with its server for as long as it is held.
struct HostDownload(Option<String>);

impl HostDownload {
    fn new(host: Option<String>) -> Self {
        if let Some(h) = &host {
            *HOST_DOWNLOADS.lock().entry(h.clone()).or_insert(0) += 1;
        }
        HostDownload(host)
    }
}

impl Drop for HostDownload {
    fn drop(&mut self) {
        if let Some(h) = &self.0 {
            let mut m = HOST_DOWNLOADS.lock();
            if let Some(n) = m.get_mut(h) {
                *n = n.saturating_sub(1);
                if *n == 0 {
                    m.remove(h);
                }
            }
        }
    }
}

impl Shared {
    /// The server is at its limit and this download holds more than its fair share.
    fn should_yield(&self) -> bool {
        let Some(host) = &self.host else { return false };
        if self.per_host == 0 {
            return false;
        }
        let open = HOST_CONNECTIONS.lock().get(host).copied().unwrap_or(0);
        let downloads = HOST_DOWNLOADS.lock().get(host).copied().unwrap_or(1).max(1);
        let fair = (self.per_host / downloads).max(1);
        open >= self.per_host && self.active.load(Ordering::Relaxed) > fair
    }
}

/// Starts a worker if the server's connection limit allows it.
fn spawn_worker(workers: &mut JoinSet<()>, shared: &Arc<Shared>, force: bool) -> bool {
    match HostSlot::acquire(shared, force) {
        Some(slot) => {
            workers.spawn(worker(shared.clone(), slot));
            true
        }
        None => false,
    }
}

/// Connections open to `url`'s server right now (for tests and diagnostics).
pub fn connections_to(url: &str) -> usize {
    host_key(url).and_then(|h| HOST_CONNECTIONS.lock().get(&h).copied()).unwrap_or(0)
}

async fn worker(shared: Arc<Shared>, _host_slot: HostSlot) {
    shared.active.fetch_add(1, Ordering::Relaxed);
    let _active = ActiveGuard(shared.clone());
    let mut cancel = shared.cancel.subscribe();
    let mut buf = WriteBuffer::new();

    while let Some(slot) = shared.take_range() {
        let outcome = run_slot(&shared, &slot, &mut buf, &mut cancel).await;
        // Whatever was received is handed to the writer in every case, so a
        // pause or a failure never throws away data that has already arrived.
        if !flush(&shared, &mut buf).await && !matches!(outcome, SlotEnd::Cancelled) {
            shared.fail(RoundFailure::Failed("Disk write failed".to_string()));
            return;
        }
        match outcome {
            SlotEnd::Done => {
                shared.finish_slot(&slot);
                // Another download is waiting for a connection to this server: step aside.
                if shared.should_yield() {
                    return;
                }
            }
            SlotEnd::Cancelled => return,
            SlotEnd::GiveBack => {
                shared.give_back(&slot);
                return;
            }
            SlotEnd::Fatal(failure) => {
                shared.fail(failure);
                return;
            }
        }
    }
}

async fn run_slot(
    shared: &Arc<Shared>,
    slot: &Arc<Slot>,
    buf: &mut WriteBuffer,
    cancel: &mut watch::Receiver<bool>,
) -> SlotEnd {
    let mut failures = 0u32;
    let mut offline_since: Option<Instant> = None;
    let mut offline_retries = 0u32;
    let mut refreshes = 0u32;

    loop {
        match attempt(shared, slot, buf, cancel).await {
            AttemptEnd::Complete => return SlotEnd::Done,
            AttemptEnd::Cancelled => return SlotEnd::Cancelled,
            AttemptEnd::Refresh => {
                refreshes += 1;
                if refreshes > MAX_CONSECUTIVE_FAILURES {
                    return SlotEnd::Fatal(RoundFailure::Failed(
                        "The download link keeps expiring; open the page again to get a fresh link".to_string(),
                    ));
                }
            }
            AttemptEnd::Fatal(failure) => {
                // A bad mirror shouldn't sink the download: fall back to the original URL.
                if matches!(failure, RoundFailure::Failed(_)) && slot.url_idx.load(Ordering::Relaxed) != 0 {
                    slot.url_idx.store(0, Ordering::Relaxed);
                    failures += 1;
                    if failures > MAX_CONSECUTIVE_FAILURES {
                        return SlotEnd::Fatal(failure);
                    }
                    continue;
                }
                return SlotEnd::Fatal(failure);
            }
            AttemptEnd::Retry { reason, made_progress, retry_after, throttled, network } => {
                shared.notes.lock().push(format!("{reason}; retrying from {}", fmt_offset(slot.state.lock().pos)));
                if made_progress {
                    failures = 0;
                    refreshes = 0;
                    offline_since = None;
                    offline_retries = 0;
                }

                // No answer at all: the network is down (Wi-Fi drop, VPN, sleep).
                // Don't burn through the retries; keep knocking every few seconds.
                if network && !made_progress {
                    // With several adapters, try the next one: this one may have lost its connection.
                    if shared.clients.len() > 1 {
                        slot.client_idx.fetch_add(1, Ordering::Relaxed);
                    }
                    let since = *offline_since.get_or_insert_with(Instant::now);
                    if since.elapsed() >= NETWORK_GIVE_UP {
                        return SlotEnd::Fatal(RoundFailure::Failed(format!(
                            "{reason} (no connection for {} minutes)",
                            NETWORK_GIVE_UP.as_secs() / 60
                        )));
                    }
                    offline_retries += 1;
                    if !flush(shared, buf).await {
                        return SlotEnd::Fatal(RoundFailure::Failed("Disk write failed".to_string()));
                    }
                    let delay = backoff_delay(shared.retry_base, offline_retries, None).min(NETWORK_RETRY_CAP);
                    tokio::select! {
                        biased;
                        _ = wait_paused(cancel) => return SlotEnd::Cancelled,
                        _ = tokio::time::sleep(delay) => {}
                    }
                    continue;
                }
                failures += 1;

                if throttled {
                    shared.note_throttle();
                    // Fewer connections: this one steps aside if others are running.
                    if shared.active.load(Ordering::Relaxed) > 1 {
                        return SlotEnd::GiveBack;
                    }
                }
                if failures > MAX_CONSECUTIVE_FAILURES {
                    return SlotEnd::Fatal(RoundFailure::Failed(format!(
                        "{reason} (gave up after {MAX_CONSECUTIVE_FAILURES} retries)"
                    )));
                }

                // Flush before sleeping so a long wait doesn't hold data back.
                if !flush(shared, buf).await {
                    return SlotEnd::Fatal(RoundFailure::Failed("Disk write failed".to_string()));
                }
                let delay = backoff_delay(shared.retry_base, failures, retry_after);
                tokio::select! {
                    biased;
                    _ = wait_paused(cancel) => return SlotEnd::Cancelled,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        }
    }
}

/// One request/response cycle for a slot, resuming from wherever it got to.
async fn attempt(
    shared: &Arc<Shared>,
    slot: &Arc<Slot>,
    buf: &mut WriteBuffer,
    cancel: &mut watch::Receiver<bool>,
) -> AttemptEnd {
    let st = *slot.state.lock();
    if st.pos >= st.end {
        return AttemptEnd::Complete;
    }

    let url_idx = slot.url_idx.load(Ordering::Relaxed) % shared.urls.len();
    let resolved = if url_idx == 0 { shared.resolved.lock().clone() } else { None };
    let target = resolved.as_deref().unwrap_or(&shared.urls[url_idx]);
    let client = &shared.clients[slot.client_idx.load(Ordering::Relaxed) % shared.clients.len()];
    // On a strict host, ask from the slice boundary and skip what comes before `pos`.
    let req_start = if shared.slice_strict { st.pos - st.pos % SLICE_ALIGN } else { st.pos };
    let mut skip = st.pos - req_start;
    let mut req = client
        .get(target)
        .header(USER_AGENT, &shared.user_agent)
        .header(RANGE, format!("bytes={}-{}", req_start, st.end - 1));
    if let Some(referer) = &shared.referer {
        req = req.header("Referer", referer);
    }
    // Credentials and cookies belong to the original host; a mirror (or the CDN a
    // link redirects to) must never see them.
    if url_idx == 0 && (resolved.is_none() || same_host(target, &shared.urls[0])) {
        for (name, value) in &shared.headers {
            req = req.header(name.clone(), value.clone());
        }
    }
    // When resuming, ask the server to answer with the *same* file or not at all.
    let sent_if_range = shared.resumed && url_idx == 0 && shared.validator.is_some();
    if sent_if_range {
        if let Some(v) = &shared.validator {
            req = req.header("If-Range", v);
        }
    }

    let resp = tokio::select! {
        biased;
        _ = wait_paused(cancel) => return AttemptEnd::Cancelled,
        r = req.send() => r,
    };
    let resp = match resp {
        Ok(r) => r,
        // Refusing an HTTPS -> HTTP redirect (or too many hops) won't get better by retrying.
        Err(e) if e.is_redirect() => return AttemptEnd::Fatal(RoundFailure::Failed(format!("Request failed: {e}"))),
        Err(e) => {
            // The resolved host may be the problem; the original link knows where to go now.
            forget_resolved(shared, resolved.as_deref());
            return net_retry(format!("Request failed: {e}"), false);
        }
    };

    let status = resp.status();
    // Remember where the original link led, so later ranges skip the redirect.
    if url_idx == 0 && resolved.is_none() && status.is_success() && resp.url().as_str() != shared.urls[0] {
        *shared.resolved.lock() = Some(resp.url().to_string());
    }
    // A signed/temporary link expired: get a fresh one through the original link.
    if resolved.is_some() && matches!(status.as_u16(), 401 | 403 | 404 | 410) {
        forget_resolved(shared, resolved.as_deref());
        return AttemptEnd::Refresh;
    }
    if status == StatusCode::RANGE_NOT_SATISFIABLE && url_idx == 0 {
        // The file got shorter than the part we asked for.
        return AttemptEnd::Fatal(RoundFailure::FileChanged);
    }
    if status == StatusCode::PARTIAL_CONTENT {
        shared.range_ok.store(true, Ordering::Relaxed);
        if let Some((first, total)) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(parse_content_range)
        {
            if first != req_start {
                return AttemptEnd::Fatal(RoundFailure::Failed(format!(
                    "Server returned bytes starting at {first} but {req_start} was requested"
                )));
            }
            if let Some(total) = total {
                if total != shared.total {
                    return if url_idx == 0 {
                        AttemptEnd::Fatal(RoundFailure::FileChanged)
                    } else {
                        // This mirror serves a different file; use the original instead.
                        slot.url_idx.store(0, Ordering::Relaxed);
                        retry("Mirror serves a different file".to_string(), false)
                    };
                }
            }
        }
    } else if status == StatusCode::OK {
        if st.pos == 0 && st.end >= shared.total {
            // The whole file was requested and the whole file is coming: fine.
        } else if sent_if_range {
            // A full answer to a conditional range request means the file changed.
            return AttemptEnd::Fatal(RoundFailure::FileChanged);
        } else if shared.range_ok.load(Ordering::Relaxed) {
            // Ranges worked before (e.g. one server behind a load balancer doesn't do them): try again.
            return retry("Server ignored the Range request once".to_string(), false);
        } else {
            // It can't serve parts at all: switch to a single stream.
            return AttemptEnd::Fatal(RoundFailure::NoRanges);
        }
    } else if status == StatusCode::TOO_MANY_REQUESTS || status == StatusCode::SERVICE_UNAVAILABLE {
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return AttemptEnd::Retry {
            reason: format!("Server is busy (HTTP {status})"),
            made_progress: false,
            retry_after,
            throttled: true,
            network: false,
        };
    } else if status == StatusCode::REQUEST_TIMEOUT || status.is_server_error() {
        return retry(format!("Server error (HTTP {status})"), false);
    } else {
        return AttemptEnd::Fatal(RoundFailure::Failed(format!("HTTP error: {status}")));
    }

    let mut stream = resp.bytes_stream();
    let mut log = ResponseLog { shared: shared.clone(), start: st.pos, end: st.pos };
    let mut made_progress = false;
    let mut last_data = Instant::now();
    let mut flush_tick = tokio::time::interval(WRITE_BATCH_MAX_AGE);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let next = tokio::select! {
            biased;
            _ = wait_paused(cancel) => return AttemptEnd::Cancelled,
            _ = flush_tick.tick() => {
                if buf.due() && !flush(shared, buf).await {
                    return AttemptEnd::Fatal(RoundFailure::Failed("Disk write failed".to_string()));
                }
                // A connection that went quiet holds its range hostage: drop it and reconnect.
                let quiet = last_data.elapsed();
                if quiet >= STALL_TIMEOUT || (quiet >= SHORT_STALL && shared.received_since(last_data)) {
                    return retry("Connection stalled".to_string(), made_progress);
                }
                continue;
            }
            next = stream.next() => next,
        };

        let mut chunk = match next {
            None => break,
            Some(Err(e)) => return retry(format!("Connection error: {e}"), made_progress),
            Some(Ok(chunk)) => chunk,
        };
        shared.last_rx_ms.store(shared.clock.elapsed().as_millis() as u64, Ordering::Relaxed);
        if skip > 0 {
            // Bytes before `pos`, requested only to start on a slice boundary.
            let n = skip.min(chunk.len() as u64);
            skip -= n;
            last_data = Instant::now();
            chunk = chunk.slice(n as usize..);
            if chunk.is_empty() {
                continue;
            }
        }

        // Reserve the bytes under the slot lock: this is what makes work
        // stealing exact, because `end` may have been lowered meanwhile.
        let (take, offset, finished) = {
            let mut s = slot.state.lock();
            let take = (chunk.len() as u64).min(s.end.saturating_sub(s.pos));
            let offset = s.pos;
            s.pos += take;
            (take, offset, s.pos >= s.end)
        };
        if take == 0 {
            return AttemptEnd::Complete;
        }

        if log.end == log.start && log.start % SLICE_ALIGN != 0 && !shared.slice_strict {
            // Before any of it can be saved as done: if the app is killed now, this is still checked later.
            shared.done.lock().note_risky(log.start, st.end);
        }
        buf.push(offset, &chunk[..take as usize]);
        log.end = offset + take;
        shared.received.fetch_add(take, Ordering::Relaxed);
        made_progress = true;

        // Bandwidth limits (the wait is interruptible so Pause stays instant).
        let limited = async {
            shared.task_limit.acquire(take).await;
            if let Some(group) = &shared.group_limit {
                group.acquire(take).await;
            }
            shared.global_limit.acquire(take).await;
        };
        tokio::select! {
            biased;
            _ = wait_paused(cancel) => return AttemptEnd::Cancelled,
            _ = limited => {}
        }
        // Time spent waiting on the speed limit isn't a stall.
        last_data = Instant::now();

        if (buf.due() || finished) && !flush(shared, buf).await {
            return AttemptEnd::Fatal(RoundFailure::Failed("Disk write failed".to_string()));
        }
        if finished {
            return AttemptEnd::Complete;
        }
    }

    let st = *slot.state.lock();
    if st.pos >= st.end {
        AttemptEnd::Complete
    } else {
        retry(
            format!("Connection closed early ({} bytes short)", st.end - st.pos),
            made_progress,
        )
    }
}

// ─────────────────────────────── helpers ───────────────────────────────

/// 1s, 2s, 4s ... capped at 30s, ±25% jitter; never shorter than a server's `Retry-After`.
pub(crate) fn backoff_delay(base: Duration, failures: u32, retry_after: Option<Duration>) -> Duration {
    let exp = failures.saturating_sub(1).min(5);
    let raw = base.saturating_mul(1u32 << exp).min(base.saturating_mul(30));
    let unit = (std::collections::hash_map::RandomState::new().build_hasher().finish() % 1000) as f64 / 1000.0;
    let jittered = raw.mul_f64(0.75 + 0.5 * unit);
    match retry_after {
        Some(ra) => jittered.max(ra.min(Duration::from_secs(60))),
        None => jittered,
    }
}

/// Drops the resolved link, unless another connection already replaced it.
fn forget_resolved(shared: &Shared, stale: Option<&str>) {
    let mut resolved = shared.resolved.lock();
    if stale.is_some() && resolved.as_deref() == stale {
        *resolved = None;
    }
}

/// Same scheme, host and port: safe to send that site's cookies and logins.
pub(crate) fn same_host(a: &str, b: &str) -> bool {
    match (url::Url::parse(a), url::Url::parse(b)) {
        (Ok(a), Ok(b)) => {
            a.scheme() == b.scheme() && a.host_str() == b.host_str() && a.port_or_known_default() == b.port_or_known_default()
        }
        _ => false,
    }
}

/// `bytes 100-199/1000` → (100, Some(1000)); `bytes 0-9/*` → (0, None)
fn parse_content_range(value: &str) -> Option<(u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim_start();
    let (range, total) = rest.split_once('/')?;
    let first = range.split('-').next()?.trim().parse().ok()?;
    Some((first, total.trim().parse().ok()))
}

/// A strong validator for `If-Range` (weak ETags aren't allowed there).
fn resume_validator(etag: Option<&str>, last_modified: Option<&str>) -> Option<String> {
    match etag {
        Some(etag) if !etag.starts_with("W/") && !etag.is_empty() => Some(etag.to_string()),
        _ => last_modified.filter(|m| !m.is_empty()).map(str::to_string),
    }
}

fn build_request(
    client: &reqwest::Client,
    url: &str,
    user_agent: &str,
    referer: Option<&str>,
    range: Option<String>,
    headers: &[(HeaderName, HeaderValue)],
) -> reqwest::RequestBuilder {
    let mut req = client.get(url).header(USER_AGENT, user_agent);
    if let Some(r) = referer {
        req = req.header("Referer", r);
    }
    for (name, value) in headers {
        req = req.header(name.clone(), value.clone());
    }
    if let Some(range) = range {
        req = req.header(RANGE, range);
    }
    req
}

/// Resolves when the watched flag becomes `true`. If the sender goes away the
/// flag can never change again, so this then waits forever (never "pauses").
pub(crate) async fn wait_paused(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|paused| *paused).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Room to spare beyond the file itself (temp files, other programs writing).
const DISK_SPACE_MARGIN: u64 = 32 * 1024 * 1024;

pub(crate) fn check_disk_space(dir: &Path, needed: u64) -> Result<(), String> {
    match free_space(dir) {
        Some(free) if free < needed.saturating_add(DISK_SPACE_MARGIN) => Err(format!(
            "Not enough free disk space: {} needed, {} available",
            human_size(needed),
            human_size(free)
        )),
        _ => Ok(()),
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

pub(crate) fn paused(mut task: DownloadTask) -> DownloadTask {
    task.status = DownloadStatus::Paused;
    task.speed_bps = 0;
    task.eta_seconds = None;
    task
}

/// Where a new download keeps its partial data. The id is part of the name, so two downloads
/// of files with the same name in the same folder never write to each other's data.
pub fn new_part_path(dir: &Path, filename: &str, id: &str) -> PathBuf {
    let short: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).take(12).collect();
    dir.join(format!("{filename}.{short}.nexpart"))
}

/// The partial file of `task`: the one it was given when it was added. Downloads added by
/// versions before 1.8.1 use `name.nexpart`.
pub fn part_path(task: &DownloadTask) -> PathBuf {
    if task.temp_path.is_empty() {
        Path::new(&task.destination_path).join(format!("{}.nexpart", task.filename))
    } else {
        PathBuf::from(&task.temp_path)
    }
}

/// `x.nexpart` -> `x.nexpart.map`, the record of which parts are on disk.
pub fn map_path_of(part: &Path) -> PathBuf {
    let mut name = part.as_os_str().to_owned();
    name.push(".map");
    PathBuf::from(name)
}

pub(crate) fn finish_task(task: &mut DownloadTask, final_path: &Path) {
    task.destination_path = final_path
        .parent()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_default();
    task.filename = file_name_of(final_path);
    task.status = DownloadStatus::Completed;
    task.completed_at = Some(chrono::Utc::now().timestamp());
    task.speed_bps = 0;
    task.eta_seconds = None;
}

pub(crate) fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "download.bin".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_sample_crosses_a_slice_boundary() {
        let total = 40 * SLICE_ALIGN + 5_000;
        let b = 7 * SLICE_ALIGN;
        // A response that began 300 bytes before a boundary, and one well inside a slice.
        let plan = sample_plan(total, &[(b - 300, b + 90_000), (b + 1_000_000, b + 1_000_400)], &[(b - 20, b)]);
        assert!(plan.iter().all(|&(s, e)| s < e && e <= total && s / SLICE_ALIGN == (e - 1) / SLICE_ALIGN), "{plan:?}");
        for start in [0, b - 300, b - 20, b, b + 1_000_000, 40 * SLICE_ALIGN] {
            assert!(plan.iter().any(|r| r.0 == start), "nothing checked at {start}");
        }
        assert_eq!(plan.iter().map(|r| r.1).max(), Some(total));
    }

    #[test]
    fn parses_content_range() {
        assert_eq!(parse_content_range("bytes 100-199/1000"), Some((100, Some(1000))));
        assert_eq!(parse_content_range("bytes 0-0/10"), Some((0, Some(10))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, None)));
        assert_eq!(parse_content_range("bytes */1000"), None);
        assert_eq!(parse_content_range("garbage"), None);
    }

    #[test]
    fn backoff_grows_and_is_capped() {
        let base = Duration::from_secs(1);
        let d1 = backoff_delay(base, 1, None);
        let d4 = backoff_delay(base, 4, None);
        let d20 = backoff_delay(base, 20, None);
        assert!(d1 >= Duration::from_millis(750) && d1 <= Duration::from_millis(1250), "{d1:?}");
        assert!(d4 >= Duration::from_secs(6) && d4 <= Duration::from_secs(10), "{d4:?}");
        assert!(d20 <= Duration::from_millis(37_500), "{d20:?}");
        // Retry-After wins when it's longer.
        assert!(backoff_delay(base, 1, Some(Duration::from_secs(20))) >= Duration::from_secs(20));
    }

    #[test]
    fn formats_sizes_for_error_messages() {
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024 * 1024), "5.0 GB");
    }

    #[test]
    fn disk_space_check_rejects_impossible_sizes_but_not_small_ones() {
        let dir = std::env::temp_dir();
        assert!(check_disk_space(&dir, 1024).is_ok());
        if crate::engine::fileio::free_space(&dir).is_some() {
            assert!(check_disk_space(&dir, u64::MAX / 2).unwrap_err().contains("Not enough free disk space"));
        }
    }

    #[test]
    fn weak_etags_are_not_used_for_if_range() {
        let lm = Some("Wed, 21 Oct 2015 07:28:00 GMT");
        assert_eq!(resume_validator(Some("W/\"abc\""), lm).as_deref(), lm);
        assert_eq!(resume_validator(Some("\"strong\""), lm).as_deref(), Some("\"strong\""));
        assert_eq!(resume_validator(None, None), None);
    }
}
