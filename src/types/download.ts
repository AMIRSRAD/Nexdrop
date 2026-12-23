export type DownloadStatus = 
  | 'queued' 
  | 'downloading' 
  | 'paused' 
  | 'completed' 
  | 'failed' 
  | 'scheduled' 
  | 'canceled';

export type FileCategory = 
  | 'all' 
  | 'compressed' 
  | 'documents' 
  | 'music' 
  | 'videos' 
  | 'programs' 
  | 'other';

export interface DownloadSegment {
  segment_index: number;
  start_byte: number;
  end_byte: number;
  downloaded_bytes: number;
  total_bytes: number;
  status: string;
}

export interface DownloadTask {
  id: string;
  url: string;
  final_url?: string;
  filename: string;
  destination_path: string;
  temp_path: string;
  total_bytes: number;
  downloaded_bytes: number;
  status: DownloadStatus;
  resumable: boolean;
  etag?: string;
  last_modified?: string;
  mime_type?: string;
  category: FileCategory;
  connections: number;
  speed_limit: number;
  priority: number;
  speed_bps: number;
  eta_seconds?: number;
  segments: DownloadSegment[];
  created_at: number;
  updated_at: number;
  completed_at?: number;
  error_message?: string;
  scheduled_time?: number;
  checksum_sha256?: string;
  checksum_md5?: string;
  user_agent?: string;
  referer?: string;
  mirrors?: string[];
  min_chunk_size?: number;
  proxy_mode?: 'system' | 'direct' | 'custom';
  custom_proxy_url?: string;
  antivirus_status?: 'clean' | 'threat_detected' | 'scanning' | 'skipped';
  /** Hash the user expects; checked automatically when the download finishes. */
  expected_checksum?: string;
  /** 'http' for a normal download, 'torrent' for BitTorrent. */
  kind?: 'http' | 'torrent' | 'stream';
  /** The queue this download belongs to. */
  queue_id?: string;
  /** Place in its queue's waiting line (smaller starts first). */
  queue_order?: number;
  /** Live only: what a download at 100% is doing before it is kept. */
  phase?: 'verifying' | 'repairing';
  info_hash?: string;
  uploaded_bytes?: number;
  peers?: number;
  /** A finished torrent that is still being shared. */
  seeding?: boolean;
  torrent_files?: TorrentFile[];
  /** Live upload speed (bytes/s); torrents only, never stored. */
  upload_bps?: number;
}

export interface TorrentFile {
  index: number;
  path: string;
  length: number;
  selected: boolean;
}

export interface TorrentProbeInfo {
  info_hash: string;
  name: string;
  total_bytes: number;
  files: TorrentFile[];
}

export interface AddTorrentRequest {
  source?: string;
  info_hash?: string;
  destination_path?: string;
  /** Indices of the files to download; omit for all. */
  selected_files?: number[];
  queue_id?: string;
}

export interface TorrentLive {
  id: string;
  uploaded_bytes: number;
  upload_bps: number;
  peers: number;
  seeding: boolean;
  ratio: number;
}

export interface SiteCredential {
  id: string;
  domain: string;
  username?: string;
  password?: string;
  token_or_cookie?: string;
  notes?: string;
}

export interface AppSettings {
  default_destination: string;
  max_active_downloads: number;
  default_connections: number;
  max_connections_per_server: number;
  min_chunk_size: number;
  global_speed_limit: number;
  auto_resume_on_launch: boolean;
  notify_on_complete: boolean;
  theme: string;
  clipboard_watch: boolean;
  auto_categorize: boolean;
  proxy_mode: 'system' | 'direct' | 'custom';
  custom_proxy_url?: string;
  proxy_username: string;
  proxy_password: string;
  /** Look for new versions automatically (installing always asks first). */
  auto_update: boolean;
  on_complete_action: 'none' | 'notify' | 'sleep' | 'shutdown';
  sound_enabled: boolean;
  scheduler_enabled: boolean;
  scheduler_start_time?: string;
  scheduler_stop_time?: string;
  scheduler_days: string[];
  scheduler_speed_limit: number;
  scheduler_action: 'none' | 'sleep' | 'shutdown' | 'exit';
  scan_with_antivirus: boolean;
  antivirus_path?: string;
  torrent_seed_after_download: boolean;
  /** Stop sharing at this upload/download ratio (0 = never stop on ratio). */
  torrent_ratio_limit: number;
  /** Bytes per second, 0 = unlimited. */
  torrent_upload_limit: number;
  torrent_dht: boolean;
  torrent_upnp: boolean;
  /** Links sent by the browser open the download window first. */
  browser_prompt: boolean;
  /** The first-run "connect your browsers" window has been shown. */
  browser_setup_done: boolean;
  /** 'auto' lets Windows pick the connection; 'selected' uses `network_adapters`. */
  network_mode: 'auto' | 'selected';
  /** Ids of the network adapters downloads use when `network_mode` is 'selected'. */
  network_adapters: string[];
  settings_version?: number;
}

export interface NetworkAdapter {
  id: string;
  name: string;
  description: string;
  kind: 'ethernet' | 'wifi' | 'vpn' | 'other';
  ipv4: string;
  has_gateway: boolean;
  speed_mbps: number | null;
}

export interface UrlProbeResult {
  url: string;
  filename: string;
  total_bytes: number;
  resumable: boolean;
  mime_type?: string;
  category: FileCategory;
  default_destination: string;
}

export interface AddDownloadRequest {
  url: string;
  filename?: string;
  destination_path?: string;
  connections?: number;
  speed_limit?: number;
  priority?: number;
  scheduled_time?: number;
  user_agent?: string;
  referer?: string;
  expected_checksum?: string;
  mirrors?: string[];
  min_chunk_size?: number;
  proxy_mode?: 'system' | 'direct' | 'custom';
  custom_proxy_url?: string;
  /** Extra request headers (e.g. Cookie / Authorization imported from cURL). */
  custom_headers?: Record<string, string>;
  /** The page or link the headers came from: they are only sent to links on the same site. */
  headers_from?: string;
  queue_id?: string;
  /** Add to the queue without starting it now. */
  hold?: boolean;
  /** Replace a file of the same name when finished (instead of keeping both). */
  overwrite?: boolean;
  /** HLS / DASH: the quality to download (an id from `probeStream`). */
  stream_variant?: string;
}

export interface DownloadProgressEvent {
  id: string;
  downloaded_bytes: number;
  total_bytes: number;
  speed_bps: number;
  eta_seconds?: number;
  status: DownloadStatus;
  segments: DownloadSegment[];
  /** Set while a finished download is checked against the server ('verifying') or fixed ('repairing'). */
  phase?: 'verifying' | 'repairing';
  notes?: string[];
}

/** One line of a download's activity log. */
export interface LogEntry {
  at: number;
  message: string;
}

export interface ChecksumResult {
  algorithm: string;
  calculated_hash: string;
  expected_hash?: string;
  matches: boolean;
}

export interface GrabbedLink {
  url: string;
  filename: string;
  category: string;
  extension: string;
}

export type QueueAction = 'none' | 'notify' | 'exit' | 'sleep' | 'hibernate' | 'shutdown' | 'lock' | 'program';

/** A named list of downloads with its own schedule, limits and "when finished" action. */
export interface DownloadQueue {
  id: string;
  name: string;
  schedule_enabled: boolean;
  days: string[];
  start_time: string;
  /** Without a stop time the queue starts at the start time and runs until it is empty. */
  stop_time?: string | null;
  /** Simultaneous downloads (0 = the global limit). */
  max_active: number;
  /** Bytes per second shared by the whole queue (0 = unlimited). */
  speed_limit: number;
  after_done: QueueAction;
  after_done_program?: string | null;
  retry_count: number;
  retry_delay_secs: number;
  position: number;
}

export interface QueueInfo extends DownloadQueue {
  /** Allowed to start downloads right now. */
  open: boolean;
  active: number;
  queued: number;
  /** Unix seconds when the schedule next opens (while closed). */
  next_start?: number | null;
}

export interface StreamVariant {
  id: string;
  label: string;
  bandwidth: number;
  width: number;
  height: number;
  /** Video and audio are separate tracks that get joined into one file. */
  separate_audio: boolean;
  codecs?: string | null;
}

/** What a streaming-video link (HLS / DASH) turned out to be. */
export interface StreamProbe {
  url: string;
  kind: 'hls' | 'dash';
  title: string;
  filename: string;
  duration_secs: number;
  variants: StreamVariant[];
  /** Why it can't be downloaded (live stream, DRM...). */
  unsupported?: string | null;
}

/** What a browser sent along with a link, so the download behaves as it would in the browser. */
export interface BrowserRequest {
  filename?: string;
  referer?: string;
  userAgent?: string;
  /** Private request headers (the browser's cookies for the link). */
  headers?: Record<string, string>;
  /** The page or link the headers belong to (they never go to another site). */
  headersFrom?: string;
  checksum?: string;
}

export interface BrowserInfo {
  id: string;
  name: string;
  family: 'chromium' | 'firefox';
  /** Found on this computer. */
  installed: boolean;
  /** The extension has checked in recently. */
  connected: boolean;
  /** The extension has checked in at some point. */
  ever_connected: boolean;
  last_seen_secs_ago?: number | null;
  version?: string | null;
}

export interface BrowserIntegration {
  browsers: BrowserInfo[];
  /** A Mozilla-signed Firefox add-on is bundled (one-click install). */
  signed_firefox: boolean;
  extension_dir?: string | null;
}

export interface BrowserSetupOutcome {
  /** unpacked: Chrome/Edge/Brave; xpi: signed Firefox add-on; temporary: unsigned Firefox add-on. */
  mode: 'unpacked' | 'xpi' | 'temporary';
  folder?: string | null;
  file?: string | null;
}
