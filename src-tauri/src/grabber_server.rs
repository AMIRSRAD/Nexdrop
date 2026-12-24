//! Local bridge used by the browser extension (127.0.0.1:18888).
//!
//! Any web page can send requests to localhost, so the bridge only trusts
//! callers that a browser identifies as an *extension*: web pages cannot forge
//! the `Origin` header, and a page's own origin is never an extension origin.
//! Combined with a `Host` check (DNS-rebinding defence) and a JSON-only body
//! requirement, a malicious website cannot queue downloads, choose where files
//! are saved, or use Nexdrop to fetch pages from your network.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::db::models::AddDownloadRequest;
use crate::engine::DownloadManager;

const BRIDGE_ADDR: &str = "127.0.0.1:18888";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 1024 * 1024;
const MAX_PAGE_BYTES: usize = 5 * 1024 * 1024;
const IO_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize, Serialize)]
pub struct GrabRequest {
    pub url: String,
    pub filename: Option<String>,
    pub referer: Option<String>,
    pub user_agent: Option<String>,
    // Accepted for compatibility but deliberately ignored: a caller must not
    // be able to pick the folder files are written to.
    #[serde(default)]
    pub destination_path: Option<String>,
    pub connections: Option<usize>,
    /// Optional hash the page published for the file (MD5 or SHA-256).
    #[serde(default)]
    pub expected_checksum: Option<String>,
    /// The browser's cookies for this address (a `Cookie` header value), so files
    /// behind a login download the same way they would in the browser.
    #[serde(default)]
    pub cookies: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct PageParseRequest {
    pub url: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct GrabbedLink {
    pub url: String,
    pub filename: String,
    pub category: String,
    pub extension: String,
}

struct Request {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

struct Reply {
    status: &'static str,
    body: String,
}

impl Reply {
    fn json(status: &'static str, value: serde_json::Value) -> Self {
        Self { status, body: value.to_string() }
    }
    fn error(status: &'static str, message: &str) -> Self {
        Self::json(status, serde_json::json!({ "error": message }))
    }
}

pub struct GrabberServer;

impl GrabberServer {
    pub fn start(app_handle: AppHandle, manager: Arc<DownloadManager>) {
        tauri::async_runtime::spawn(async move {
            // Another program (or a Nexdrop that is still closing) may hold the port: keep trying,
            // or the browser extension would stay disconnected until the next start.
            let mut told = false;
            let listener = loop {
                match TcpListener::bind(BRIDGE_ADDR).await {
                    Ok(l) => break l,
                    Err(e) => {
                        if !told {
                            log::warn!("Browser bridge: {BRIDGE_ADDR} is not free ({e}); trying again every 10 seconds");
                            told = true;
                        }
                        tokio::time::sleep(Duration::from_secs(10)).await;
                    }
                }
            };
            log::info!("Browser bridge listening on {BRIDGE_ADDR}");

            loop {
                let Ok((socket, _)) = listener.accept().await else { continue };
                let app = app_handle.clone();
                let mgr = manager.clone();
                tauri::async_runtime::spawn(async move {
                    // A client that stalls must not hold a task forever.
                    let _ = tokio::time::timeout(Duration::from_secs(60), handle_connection(socket, app, mgr)).await;
                });
            }
        });
    }
}

async fn handle_connection(mut socket: TcpStream, app: AppHandle, mgr: Arc<DownloadManager>) {
    let request = match tokio::time::timeout(IO_TIMEOUT, read_request(&mut socket)).await {
        Ok(Ok(req)) => req,
        Ok(Err(reply)) => {
            let _ = write_reply(&mut socket, reply, None).await;
            return;
        }
        Err(_) => return,
    };

    // DNS-rebinding defence: only our own loopback name is acceptable.
    let host_ok = request
        .headers
        .get("host")
        .map(|h| matches!(h.to_ascii_lowercase().as_str(), "127.0.0.1:18888" | "localhost:18888"))
        .unwrap_or(false);
    if !host_ok {
        let _ = write_reply(&mut socket, Reply::error("403 Forbidden", "Unexpected Host"), None).await;
        return;
    }

    let origin = request.headers.get("origin").cloned();
    let from_extension = origin.as_deref().map(is_extension_origin).unwrap_or(false);
    if origin.is_some() && !from_extension {
        // A web page (or anything else that isn't an extension) is talking to us.
        let _ = write_reply(&mut socket, Reply::error("403 Forbidden", "Origin not allowed"), None).await;
        return;
    }
    let allow_origin = if from_extension { origin.clone() } else { None };

    if request.method == "OPTIONS" {
        let reply = Reply { status: "204 No Content", body: String::new() };
        let _ = write_reply(&mut socket, reply, allow_origin.as_deref()).await;
        return;
    }

    let reply = route(&request, from_extension, &app, &mgr).await;
    let _ = write_reply(&mut socket, reply, allow_origin.as_deref()).await;
}

async fn route(req: &Request, from_extension: bool, app: &AppHandle, mgr: &Arc<DownloadManager>) -> Reply {
    match (req.method.as_str(), req.path.as_str()) {
        // Harmless read-only status, also used by the popup to show "connected".
        ("GET", "/health") | ("GET", "/status") => Reply::json(
            "200 OK",
            serde_json::json!({
                "name": "Nexdrop",
                "version": env!("CARGO_PKG_VERSION"),
                "status": "online",
                "grabber_active": true
            }),
        ),

        // The extension announcing itself (which browser, which version), so the app can tell
        // the user whether their browser is connected.
        ("POST", "/hello") => {
            if !from_extension {
                return Reply::error("403 Forbidden", "Only the Nexdrop browser extension may call this endpoint");
            }
            #[derive(Deserialize)]
            struct Hello {
                browser: String,
                #[serde(default)]
                version: String,
            }
            match serde_json::from_slice::<Hello>(&req.body) {
                Ok(h) => {
                    crate::browsers::note_hello(&h.browser, &h.version);
                    Reply::json("200 OK", serde_json::json!({ "success": true }))
                }
                Err(e) => Reply::error("400 Bad Request", &format!("Invalid JSON: {e}")),
            }
        }

        // Several links at once (the links in a selection, or everything on a page): the app
        // lists them in its multi-download window so the user can choose.
        ("POST", "/download-many") => {
            if !from_extension {
                return Reply::error("403 Forbidden", "Only the Nexdrop browser extension may call this endpoint");
            }
            handle_download_many(&req.body, app)
        }

        ("POST", "/download") | ("POST", "/parse-page") => {
            if !from_extension {
                return Reply::error("403 Forbidden", "Only the Nexdrop browser extension may call this endpoint");
            }
            let is_json = req
                .headers
                .get("content-type")
                .map(|c| c.to_ascii_lowercase().starts_with("application/json"))
                .unwrap_or(false);
            if !is_json {
                return Reply::error("415 Unsupported Media Type", "Expected application/json");
            }
            let body = String::from_utf8_lossy(&req.body);
            if req.path == "/download" {
                handle_download(&body, app, mgr).await
            } else {
                handle_parse_page(&body, mgr).await
            }
        }

        _ => Reply::error("404 Not Found", "Not Found"),
    }
}

async fn handle_download(body: &str, app: &AppHandle, mgr: &Arc<DownloadManager>) -> Reply {
    let grab = match serde_json::from_str::<GrabRequest>(body) {
        Ok(g) => g,
        Err(e) => return Reply::error("400 Bad Request", &format!("Invalid JSON: {e}")),
    };

    // Magnet links and .torrent files don't download straight away: the app asks
    // which files to take (and where to put them) before anything starts.
    let lower = grab.url.trim().to_lowercase();
    let torrent_file = url::Url::parse(grab.url.trim())
        .map(|u| matches!(u.scheme(), "http" | "https") && u.path().to_lowercase().ends_with(".torrent"))
        .unwrap_or(false);
    if lower.starts_with("magnet:?") || torrent_file {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            let _ = window.emit("torrent-requested", serde_json::json!({ "source": grab.url.trim() }));
        }
        return Reply::json("200 OK", serde_json::json!({ "success": true, "torrent": true }));
    }

    // Streaming video (HLS / DASH) has qualities to choose from, so it also goes through the app.
    if is_http_url(&grab.url) && crate::engine::stream::is_stream_url(&grab.url) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
            let _ = window.emit(
                "stream-requested",
                serde_json::json!({ "url": grab.url.trim(), "referer": grab.referer, "user_agent": grab.user_agent }),
            );
        }
        return Reply::json("200 OK", serde_json::json!({ "success": true, "stream": true }));
    }

    if !is_http_url(&grab.url) {
        return Reply::error("400 Bad Request", "Only http and https links can be downloaded");
    }

    // Cookies belong to the page's login, never anywhere else: they travel with the
    // download as a private header that is only sent to the link's own host.
    let custom_headers: Option<HashMap<String, String>> = grab
        .cookies
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= 16 * 1024 && !c.contains(['\r', '\n']))
        .map(|c| HashMap::from([("Cookie".to_string(), c.to_string())]));

    // Like IDM: show the download window so the folder, name and queue can be chosen.
    let prompt = serde_json::json!({
        "url": grab.url.trim(),
        "filename": grab.filename,
        "referer": grab.referer,
        "user_agent": grab.user_agent,
        "headers": custom_headers,
        "expected_checksum": grab.expected_checksum,
    });
    if mgr.get_settings().browser_prompt && show_prompt(app, &prompt) {
        return Reply::json("200 OK", serde_json::json!({ "success": true, "prompt": true }));
    }

    let req = AddDownloadRequest {
        url: grab.url,
        filename: grab.filename,
        destination_path: None, // always the user's configured folder
        connections: grab.connections.map(|c| c.clamp(1, 32)),
        speed_limit: None,
        priority: Some(1),
        scheduled_time: None,
        user_agent: grab.user_agent,
        referer: grab.referer,
        custom_headers,
        headers_from: None, // the browser gave these cookies for this very link
        expected_checksum: grab.expected_checksum,
        mirrors: None,
        min_chunk_size: None,
        proxy_mode: None,
        custom_proxy_url: None,
        queue_id: None,
        hold: None,
        overwrite: None,
        stream_variant: None,
    };

    // The extension waits 6 seconds, then lets the browser download the file itself. A slow
    // site must not end in both downloading it: answer in time and finish adding afterwards.
    let manager = Arc::clone(mgr);
    let mut adding = tauri::async_runtime::spawn(async move { manager.add_download(req).await });
    match tokio::time::timeout(ANSWER_WITHIN, &mut adding).await {
        Ok(Ok(Ok(task))) => {
            show_added(app, &task);
            Reply::json(
                "200 OK",
                serde_json::json!({ "success": true, "task_id": task.id, "filename": task.filename }),
            )
        }
        Ok(Ok(Err(e))) => Reply::error("400 Bad Request", &e),
        Ok(Err(e)) => Reply::error("500 Internal Server Error", &e.to_string()),
        Err(_) => {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                match adding.await {
                    Ok(Ok(task)) => show_added(&app, &task),
                    // The browser has let go of it: show the window, which says what is wrong.
                    _ => {
                        show_prompt(&app, &prompt);
                    }
                }
            });
            Reply::json("200 OK", serde_json::json!({ "success": true, "pending": true }))
        }
    }
}

/// How long the browser extension may wait for an answer (it gives up after 6 seconds).
const ANSWER_WITHIN: Duration = Duration::from_secs(4);

fn bring_forward(app: &AppHandle) -> Option<tauri::WebviewWindow> {
    let window = app.get_webview_window("main")?;
    let _ = window.show();
    let _ = window.unminimize();
    let _ = window.set_focus();
    Some(window)
}

fn show_added(app: &AppHandle, task: &crate::db::models::DownloadTask) {
    if let Some(window) = bring_forward(app) {
        let _ = window.emit("download-intercepted", task);
    }
}

fn show_prompt(app: &AppHandle, prompt: &serde_json::Value) -> bool {
    match bring_forward(app) {
        Some(window) => window.emit("download-requested", prompt).is_ok(),
        None => false,
    }
}

const MAX_MANY: usize = 2000;

#[derive(Debug, Deserialize)]
struct ManyRequest {
    urls: Vec<String>,
    referer: Option<String>,
    user_agent: Option<String>,
    cookies: Option<String>,
    /// "selection": the user picked these, so all are preselected. "page": preselect only files.
    #[serde(default)]
    mode: Option<String>,
    /// The same links with the text they had on the page (newer extensions send this).
    #[serde(default)]
    items: Vec<ManyItem>,
}

#[derive(Debug, Deserialize)]
struct ManyItem {
    url: String,
    #[serde(default)]
    text: Option<String>,
}

/// A file name from a link's text, when the address itself doesn't name a file
/// ("download.php?id=3" whose link says "Setup-2.1.exe"). Only text that looks like a
/// file name is used ("Download" or "Click here" is not one).
fn name_from_text(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.len() > 140 || t.contains(['/', '\\']) {
        return None;
    }
    let ext = std::path::Path::new(t).extension()?.to_str()?.to_ascii_lowercase();
    if ext.len() > 5 || !ext.chars().all(|c| c.is_ascii_alphanumeric()) || categorize_extension(&ext) == "other" {
        return None;
    }
    Some(crate::engine::probe::sanitize_filename(t))
}

/// A link as the multi-download window lists it (name, type), or `None` if it isn't http(s).
fn grabbed_link(raw: &str) -> Option<GrabbedLink> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let name = parsed
        .path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|n| !n.is_empty())
        .map(|n| url::form_urlencoded::parse(n.as_bytes()).map(|(k, v)| if v.is_empty() { k.to_string() } else { format!("{k}={v}") }).collect::<String>())
        .unwrap_or_else(|| parsed.host_str().unwrap_or("link").to_string());
    let extension = std::path::Path::new(parsed.path())
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let category = categorize_extension(&extension);
    Some(GrabbedLink { url: parsed.to_string(), filename: name, category, extension })
}

fn handle_download_many(body: &[u8], app: &AppHandle) -> Reply {
    let req = match serde_json::from_slice::<ManyRequest>(body) {
        Ok(r) => r,
        Err(e) => return Reply::error("400 Bad Request", &format!("Invalid JSON: {e}")),
    };
    let texts: HashMap<&str, &str> = req.items.iter().filter_map(|i| Some((i.url.as_str(), i.text.as_deref()?))).collect();
    let mut seen = std::collections::HashSet::new();
    let mut links: Vec<GrabbedLink> = req
        .urls
        .iter()
        .take(MAX_MANY * 2)
        .filter_map(|u| {
            let mut link = grabbed_link(u)?;
            if link.category == "other" {
                if let Some(name) = texts.get(u.as_str()).and_then(|t| name_from_text(t)) {
                    link.extension = std::path::Path::new(&name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                    link.category = categorize_extension(&link.extension);
                    link.filename = name;
                }
            }
            Some(link)
        })
        .filter(|l| seen.insert(l.url.clone()))
        .take(MAX_MANY)
        .collect();
    // Files first (in page order), then everything else.
    links.sort_by_key(|l| l.category == "other");
    if links.is_empty() {
        return Reply::error("400 Bad Request", "No downloadable links were found");
    }
    let headers: Option<HashMap<String, String>> = req
        .cookies
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty() && c.len() <= 16 * 1024 && !c.contains(['\r', '\n']))
        .map(|c| HashMap::from([("Cookie".to_string(), c.to_string())]));
    let count = links.len();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.emit(
            "links-requested",
            serde_json::json!({
                "links": links,
                "referer": req.referer,
                "user_agent": req.user_agent,
                "headers": headers,
                "preselect": if req.mode.as_deref() == Some("selection") { "all" } else { "files" },
            }),
        );
    }
    Reply::json("200 OK", serde_json::json!({ "success": true, "count": count }))
}

async fn handle_parse_page(body: &str, mgr: &Arc<DownloadManager>) -> Reply {
    let req = match serde_json::from_str::<PageParseRequest>(body) {
        Ok(r) => r,
        Err(e) => return Reply::error("400 Bad Request", &format!("Invalid JSON: {e}")),
    };
    if !is_http_url(&req.url) {
        return Reply::error("400 Bad Request", "Only http and https pages can be scanned");
    }
    match extract_links_from_page(&mgr.page_client(), &req.url).await {
        Ok(links) => Reply::json("200 OK", serde_json::json!({ "success": true, "links": links })),
        Err(e) => Reply::error("500 Internal Server Error", &e),
    }
}

fn is_extension_origin(origin: &str) -> bool {
    origin.starts_with("chrome-extension://") || origin.starts_with("moz-extension://")
}

fn is_http_url(s: &str) -> bool {
    url::Url::parse(s).map(|u| matches!(u.scheme(), "http" | "https")).unwrap_or(false)
}

/// Reads one HTTP request with hard limits on header and body size.
async fn read_request(socket: &mut TcpStream) -> Result<Request, Reply> {
    let mut data: Vec<u8> = Vec::with_capacity(2048);
    let mut buf = [0u8; 2048];

    let header_end = loop {
        if let Some(pos) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if data.len() > MAX_HEADER_BYTES {
            return Err(Reply::error("431 Request Header Fields Too Large", "Headers too large"));
        }
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => return Err(Reply::error("400 Bad Request", "Incomplete request")),
            Ok(n) => data.extend_from_slice(&buf[..n]),
        }
    };

    let head = String::from_utf8_lossy(&data[..header_end]).to_string();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or("").to_ascii_uppercase();
    let path = parts.next().unwrap_or("/").split('?').next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }

    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    if content_length > MAX_BODY_BYTES {
        return Err(Reply::error("413 Payload Too Large", "Body too large"));
    }

    let mut body = data[header_end..].to_vec();
    while body.len() < content_length {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => return Err(Reply::error("400 Bad Request", "Incomplete body")),
            Ok(n) => body.extend_from_slice(&buf[..n]),
        }
    }
    body.truncate(content_length);

    Ok(Request { method, path, headers, body })
}

async fn write_reply(socket: &mut TcpStream, reply: Reply, allow_origin: Option<&str>) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {}\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n", reply.status);
    if let Some(origin) = allow_origin {
        head.push_str(&format!(
            "Access-Control-Allow-Origin: {origin}\r\n\
             Vary: Origin\r\n\
             Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
             Access-Control-Allow-Headers: Content-Type\r\n\
             Access-Control-Max-Age: 600\r\n"
        ));
    }
    head.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", reply.body.len()));
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(reply.body.as_bytes()).await?;
    socket.flush().await
}

// ─────────────────────────── page link extraction ───────────────────────────

/// `text` from a page's source as the browser reads it (`a?x=1&amp;y=2` is `a?x=1&y=2`).
fn decode_entities(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let entity = rest.char_indices().take(10).find(|(_, c)| *c == ';').map(|(end, _)| &rest[1..end]);
        let decoded = entity.and_then(|e| match e {
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            "lt" => Some('<'),
            "gt" => Some('>'),
            _ => {
                let number = e.strip_prefix('#')?;
                let code = match number.strip_prefix(['x', 'X']) {
                    Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                    None => number.parse().ok()?,
                };
                char::from_u32(code)
            }
        });
        match (decoded, entity) {
            (Some(c), Some(e)) => {
                out.push(c);
                rest = &rest[e.len() + 2..];
            }
            _ => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub async fn extract_links_from_page(client: &reqwest::Client, target_url: &str) -> Result<Vec<GrabbedLink>, String> {
    let mut res = client
        .get(target_url)
        .header(reqwest::header::USER_AGENT, "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/133.0.0.0 Safari/537.36")
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch web page: {e}"))?;

    if !res.status().is_success() {
        return Err(format!("The page returned HTTP {}", res.status()));
    }
    // A direct link to a big file isn't a page to scan; don't pull it into memory.
    if let Some(ct) = res.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()) {
        let ct = ct.to_ascii_lowercase();
        if !(ct.starts_with("text/") || ct.contains("html") || ct.contains("xml") || ct.contains("json")) {
            return Err("That link points to a file, not a web page".to_string());
        }
    }

    // Relative links belong to where the page really is, after any redirect.
    let base_url = res.url().clone();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = res.chunk().await.map_err(|e| format!("Failed to read page: {e}"))? {
        bytes.extend_from_slice(&chunk);
        if bytes.len() > MAX_PAGE_BYTES {
            return Err("The page is too large to scan".to_string());
        }
    }
    Ok(links_in_html(&base_url, &String::from_utf8_lossy(&bytes)))
}

fn links_in_html(base_url: &url::Url, html: &str) -> Vec<GrabbedLink> {
    let mut links = Vec::new();
    let mut seen_urls = std::collections::HashSet::new();

    // Scan for href="..." and src="..."
    for token in html.split(&['"', '\''][..]) {
        let decoded = decode_entities(token.trim());
        let trimmed = decoded.trim();
        if trimmed.starts_with("http://")
            || trimmed.starts_with("https://")
            || (trimmed.starts_with('/') && trimmed.len() > 1 && !trimmed.starts_with("//"))
            || (trimmed.contains('.') && !trimmed.contains(' ') && trimmed.len() > 3)
        {
            if let Ok(resolved) = base_url.join(trimmed) {
                let full_url = resolved.to_string();
                if full_url.starts_with("http") && seen_urls.insert(full_url.clone()) {
                    let path = resolved.path();
                    let extension = std::path::Path::new(path)
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .unwrap_or("")
                        .to_lowercase();

                    if is_downloadable_extension(&extension) {
                        let filename = resolved
                            .path_segments()
                            .and_then(|mut segs| segs.next_back())
                            .unwrap_or("download.bin")
                            .to_string();

                        let category = categorize_extension(&extension);

                        links.push(GrabbedLink {
                            url: full_url,
                            filename: if filename.is_empty() { "file.bin".to_string() } else { filename },
                            category,
                            extension,
                        });
                    }
                }
            }
        }
    }

    links
}

fn is_downloadable_extension(ext: &str) -> bool {
    matches!(
        ext,
        "zip" | "rar" | "7z" | "tar" | "gz" | "bz2" | "xz" | "iso" | "dmg" |
        "exe" | "msi" | "apk" | "deb" | "rpm" | "bin" |
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "ts" | "m3u8" |
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "m4a" |
        "pdf" | "epub" | "docx" | "xlsx" | "pptx" | "csv" |
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "ico"
    )
}

fn categorize_extension(ext: &str) -> String {
    match ext {
        "zip" | "rar" | "7z" | "tar" | "gz" | "tgz" | "bz2" | "xz" | "zst" | "cab" | "iso" | "img" | "dmg" => "compressed".to_string(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "flv" | "wmv" | "m4v" | "mpg" | "mpeg" | "ts" | "m3u8" => "videos".to_string(),
        "mp3" | "flac" | "wav" | "aac" | "ogg" | "opus" | "m4a" | "wma" => "music".to_string(),
        "exe" | "msi" | "msix" | "apk" | "deb" | "rpm" | "pkg" | "appimage" => "programs".to_string(),
        "pdf" | "epub" | "mobi" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt" | "ods" | "rtf" | "csv" => "documents".to_string(),
        _ => "other".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_links_are_read_the_way_a_browser_reads_them() {
        let base = url::Url::parse("https://files.example.com/list/").unwrap();
        let html = r#"<a href="get.zip?id=1&amp;key=a&#38;x=2">x</a> <a href='/b.pdf?a=1&b=2'>y</a> <a href="https://o.test/c.mp4?t=&#x26;">z</a>"#;
        let urls: Vec<String> = links_in_html(&base, html).into_iter().map(|l| l.url).collect();
        assert_eq!(urls, ["https://files.example.com/list/get.zip?id=1&key=a&x=2", "https://files.example.com/b.pdf?a=1&b=2", "https://o.test/c.mp4?t=&"]);
        assert_eq!(decode_entities("a & b &unknown; &amp;lt; é&"), "a & b &unknown; &lt; é&");
    }

    #[test]
    fn link_text_names_a_file_only_when_it_looks_like_one() {
        assert_eq!(name_from_text("Setup-2.1.exe").as_deref(), Some("Setup-2.1.exe"));
        assert_eq!(name_from_text("  Movie (2024).mkv ").as_deref(), Some("Movie (2024).mkv"));
        assert_eq!(name_from_text("Download"), None);
        assert_eq!(name_from_text("Click here."), None);
        assert_eq!(name_from_text("version 2.1"), None, "a number is not an extension");
        assert_eq!(name_from_text("../../etc/passwd.zip"), None);
    }

    #[test]
    fn links_get_names_and_categories_the_interface_understands() {
        let l = grabbed_link("https://cdn.example.com/a/My%20Movie.mp4?token=1").unwrap();
        assert_eq!((l.filename.as_str(), l.extension.as_str(), l.category.as_str()), ("My Movie.mp4", "mp4", "videos"));
        assert_eq!(grabbed_link("https://example.com/files/report.pdf").unwrap().category, "documents");
        assert_eq!(grabbed_link("https://example.com/").unwrap().filename, "example.com");
        assert!(grabbed_link("javascript:alert(1)").is_none());
        assert!(grabbed_link("mailto:a@b.c").is_none());
        assert!(grabbed_link("not a url").is_none());
    }

    #[test]
    fn only_extension_origins_are_trusted() {
        assert!(is_extension_origin("chrome-extension://abcdefghijklmnop"));
        assert!(is_extension_origin("moz-extension://1234-5678"));
        assert!(!is_extension_origin("https://evil.example"));
        assert!(!is_extension_origin("http://127.0.0.1:18888"));
        assert!(!is_extension_origin("null"));
    }

    #[test]
    fn rejects_non_http_links() {
        assert!(is_http_url("https://example.com/file.zip"));
        assert!(!is_http_url("file:///C:/Windows/system.ini"));
        assert!(!is_http_url("javascript:alert(1)"));
        assert!(!is_http_url("not a url"));
    }
}
