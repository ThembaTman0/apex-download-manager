use crate::db::Db;
use crate::models::{
    file_type_from_name, now_millis, Download, DownloadStatus, Segment,
    Settings,
};
use reqwest::header;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_notification::NotificationExt;
use tokio::io::{AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufWriter};
use tokio_util::sync::CancellationToken;

/// Sound for the "Download complete" toast. Apex ships no audio file: it asks
/// the system for its own notification sound, so it follows the user's
/// sound scheme, volume and Do Not Disturb. Windows: the default toast chime.
/// Linux: the freedesktop sound-theme name for a finished task (played by
/// desktops whose notification server supports sounds, e.g. KDE).
#[cfg(windows)]
const COMPLETE_SOUND: &str = "Default";
#[cfg(not(windows))]
const COMPLETE_SOUND: &str = "complete";

const MIN_SEGMENT_BYTES: u64 = 256 * 1024;
const WRITE_BUFFER_BYTES: usize = 256 * 1024;
// Split safety (#69): `try_split` places a split at least MIN_SEGMENT_BYTES
// past the donor's published progress, and buffered bytes lag that progress
// by less than WRITE_BUFFER_BYTES. A bigger buffer could let a split land
// behind bytes the donor already wrote, so refuse to build if they drift.
const _: () = assert!(WRITE_BUFFER_BYTES as u64 <= MIN_SEGMENT_BYTES);
/// Buffered bytes are only counted as progress once they reach the file, and
/// the UI ticks every 500 ms. Flushing on that same beat keeps progress moving
/// on slow connections where a full buffer could take minutes to fill.
const FLUSH_INTERVAL: Duration = Duration::from_millis(500);
const TEMP_SUFFIX: &str = ".adm";
/// Windows caps a path component at 255 chars; stay well under so the
/// save dir + name + ".adm" suffix still fit (tokenized CDN URLs can put
/// 1000+ chars in the last path segment).
const MAX_NAME_CHARS: usize = 150;
pub(crate) const EVENT_CHANGED: &str = "download:changed";
const EVENT_REMOVED: &str = "download:removed";

struct ActiveHandle {
    cancel: CancellationToken,
    removing: Arc<AtomicBool>,
    pausing: Arc<AtomicBool>,
    join: Option<tauri::async_runtime::JoinHandle<()>>,
}

/// A browser capture held for the user to approve before it downloads.
#[derive(Clone)]
struct PendingCapture {
    id: String,
    url: String,
    file_name: Option<String>,
    request_headers: Vec<(String, String)>,
    /// Display values shown in the approval window.
    name: String,
    folder: String,
    /// Unix millis when staged; stale entries are pruned (tokenized URLs
    /// expire long before a day passes anyway).
    staged_at: i64,
    /// From the post-stage probe; 0 until (unless) the server tells us.
    size_bytes: u64,
    /// Probe found the link refused (4xx) - shown as a hint in the prompt.
    warning: String,
}

/// The page that linked the file, from the browser-captured Referer -
/// shown in the approval window so the user can tell which site asked.
fn referrer_of(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .find(|(k, _)| k == "referer")
        .map(|(_, v)| v.clone())
        .unwrap_or_default()
}

/// More prompts than this means something is auto-retrying, not a user
/// clicking links; further captures are rejected so the extension hands the
/// download back to the browser instead.
const MAX_PENDING_CAPTURES: usize = 25;
/// Progress window width and its gap from the screen edges (logical px).
const PROGRESS_W: f64 = 380.0;
const PROGRESS_MARGIN: f64 = 16.0;

const MAX_PENDING_AGE_MS: i64 = 24 * 60 * 60 * 1000;

/// Identity of a capture for dedup: pages that auto-retry a canceled
/// download mint a fresh URL each attempt (rotating token/correlationId
/// query params), so compare the URL without its query plus the file name.
fn capture_key(url: &str, name: &str) -> String {
    let base = url.split(['?', '#']).next().unwrap_or(url);
    format!("{}|{}", base, name.to_ascii_lowercase())
}

/// What a fresh capture matches among the downloads we already have.
pub enum DupStatus {
    New,
    /// Same file is queued/downloading/paused right now (name of the match).
    Active(String),
    /// Same file finished earlier and is still on disk.
    Done,
}

/// The subset of a pending capture the approval window renders.
#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CaptureView {
    id: String,
    url: String,
    name: String,
    folder: String,
    /// Page that linked the file ("" when unknown).
    referrer: String,
    /// 0 while unknown.
    size_bytes: u64,
    /// "" when there is nothing to warn about.
    warning: String,
}

pub struct DownloadManager {
    app: AppHandle,
    db: Arc<Mutex<Db>>,
    active: Arc<Mutex<HashMap<String, ActiveHandle>>>,
    settings: Arc<Mutex<Settings>>,
    limiter: Arc<RateLimiter>,
    /// Per-download limiters for running tasks, so a limit change applies to
    /// an in-flight download immediately.
    task_limiters: Arc<Mutex<HashMap<String, Arc<RateLimiter>>>>,
    /// Replaced when the proxy setting changes; running tasks keep the clients
    /// they started with, new ones pick up the new set.
    clients: Arc<Mutex<Arc<Clients>>>,
    /// Ordered so the approval window shows captures in arrival order.
    pending_captures: Arc<Mutex<Vec<PendingCapture>>>,
    /// Downloads shown in the progress window, in the order they started.
    progress_tracked: Arc<Mutex<Vec<String>>>,
    /// The progress window was opened by minimizing the main window, so
    /// restoring it should close the progress window again.
    progress_from_minimize: Arc<AtomicBool>,
    /// Where Apex last pinned the progress window (logical px), and whether
    /// the user has since dragged it elsewhere; once moved it stays where
    /// they put it for the rest of the session.
    progress_placed: Arc<Mutex<Option<(f64, f64)>>>,
    progress_user_moved: Arc<AtomicBool>,
}

/// Default User-Agent when the browser didn't supply its own (manual adds).
/// A browser UA, not an honest product string: WAFs commonly 403 download-tool
/// UAs (verified against Cloudflare - "ApexDownloadManager/1.0" was refused
/// where this exact string passed). Captures override it with the real
/// browser's UA via request_headers.
const DEFAULT_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0.0.0 Safari/537.36";

/// Build an HTTP client, optionally routed through a proxy
/// (http://, https:// or socks5://, with optional user:pass@).
///
/// rustls rather than the platform TLS: Cloudflare's bot scoring 403s the
/// schannel ClientHello outright (same request, same headers passes with
/// rustls). Native roots keep corporate/AV MITM proxies working; the bundled
/// Mozilla roots (webpki-roots) cover public roots Windows has not fetched
/// yet - its store fills lazily, only when schannel first needs a root, so a
/// site on a newer root (aimp.ru, GlobalSign R46) failed until the browser
/// happened to pull it in.
pub(crate) fn build_client(proxy_url: &str) -> Result<reqwest::Client, String> {
    let mut builder = reqwest::Client::builder()
        .user_agent(DEFAULT_UA)
        .use_rustls_tls()
        .connect_timeout(Duration::from_secs(30));
    let proxy_url = proxy_url.trim();
    if !proxy_url.is_empty() {
        let proxy = reqwest::Proxy::all(proxy_url)
            // Never quote the URL back: it can hold a password.
            .map_err(|_| "That proxy address isn't valid. Use http://host:port or socks5://host:port")?;
        builder = builder.proxy(proxy);
    }
    builder.build().map_err(|e| e.to_string())
}

/// Gives every connection an HTTP client of its own.
///
/// Requests that share a client also share one TCP connection wherever the
/// server speaks HTTP/2, as most big hosts do, so "8 connections" to them were
/// really one. Offering only HTTP/1.1 would keep them apart too, but some
/// sites refuse that (CurseForge and Nexus Mods answer 403).
///
/// A client whose connection ended well is kept for the next one to the same
/// host, which then starts without the TCP and TLS handshakes.
pub(crate) struct Clients {
    proxy_url: String,
    /// Oldest first, each with the host it last talked to.
    idle: Mutex<Vec<(String, reqwest::Client)>>,
}

/// Idle clients to keep: enough for one download at the highest setting.
const MAX_IDLE_CLIENTS: usize = 32;

impl Clients {
    /// Fails on a proxy address that isn't valid.
    fn new(proxy_url: &str) -> Result<Self, String> {
        build_client(proxy_url)?;
        Ok(Clients {
            proxy_url: proxy_url.to_string(),
            idle: Mutex::new(Vec::new()),
        })
    }

    /// A client that has no connection yet. Takes about 3 ms to make.
    fn fresh(&self) -> Result<reqwest::Client, String> {
        build_client(&self.proxy_url)
    }

    /// The client that last talked to this host, or a fresh one.
    fn take(&self, host: &str) -> Result<reqwest::Client, String> {
        let kept = {
            let mut idle = self.idle.lock().unwrap();
            let at = idle.iter().rposition(|(h, _)| h == host);
            at.map(|i| idle.remove(i).1)
        };
        kept.map_or_else(|| self.fresh(), Ok)
    }

    /// Keep a client for the next connection to this host. Not one whose
    /// connection failed or went silent: the next user would inherit that.
    fn give_back(&self, host: &str, client: reqwest::Client) {
        let mut idle = self.idle.lock().unwrap();
        if idle.len() >= MAX_IDLE_CLIENTS {
            idle.remove(0);
        }
        idle.push((host.to_string(), client));
    }

    /// Ask the server about a file, on a connection the download then reuses.
    async fn probe(
        &self,
        url: &str,
        request_headers: &[(String, String)],
    ) -> Result<ProbeResult, String> {
        let host = host_of(url).unwrap_or_default();
        let client = self.take(&host)?;
        let probe = probe_url(&client, url, request_headers).await?;
        self.give_back(&host, client);
        Ok(probe)
    }
}

impl DownloadManager {
    pub fn new(app: AppHandle) -> Result<Self, String> {
        let data_dir = crate::data_dir(&app)?;
        crate::diag::init(&data_dir);
        let db = Db::open(&data_dir.join("apex.db"))?;
        let mut settings = db.load_settings();
        if settings.capture_token.is_empty() {
            settings.capture_token = uuid::Uuid::new_v4().simple().to_string();
            db.save_settings(&settings)?;
        }
        let limiter = Arc::new(RateLimiter::new(settings.speed_limit_kbps * 1024));
        // A saved-but-now-invalid proxy must not brick startup; fall back to
        // a direct connection (Settings still shows the configured value).
        let clients = Clients::new(&settings.proxy_url).or_else(|_| Clients::new(""))?;
        Ok(DownloadManager {
            app,
            db: Arc::new(Mutex::new(db)),
            active: Arc::new(Mutex::new(HashMap::new())),
            settings: Arc::new(Mutex::new(settings)),
            limiter,
            task_limiters: Arc::new(Mutex::new(HashMap::new())),
            clients: Arc::new(Mutex::new(Arc::new(clients))),
            pending_captures: Arc::new(Mutex::new(Vec::new())),
            progress_tracked: Arc::new(Mutex::new(Vec::new())),
            progress_from_minimize: Arc::new(AtomicBool::new(false)),
            progress_placed: Arc::new(Mutex::new(None)),
            progress_user_moved: Arc::new(AtomicBool::new(false)),
        })
    }

    pub(crate) fn clone_ref(&self) -> DownloadManager {
        DownloadManager {
            app: self.app.clone(),
            db: self.db.clone(),
            active: self.active.clone(),
            settings: self.settings.clone(),
            limiter: self.limiter.clone(),
            task_limiters: self.task_limiters.clone(),
            clients: self.clients.clone(),
            pending_captures: self.pending_captures.clone(),
            progress_tracked: self.progress_tracked.clone(),
            progress_from_minimize: self.progress_from_minimize.clone(),
            progress_placed: self.progress_placed.clone(),
            progress_user_moved: self.progress_user_moved.clone(),
        }
    }

    pub fn list(&self) -> Result<Vec<Download>, String> {
        self.db.lock().unwrap().list_downloads()
    }

    pub fn get(&self, id: &str) -> Result<Option<Download>, String> {
        self.db.lock().unwrap().get_download(id)
    }

    /// Whether the PC should be kept from sleeping: something is downloading,
    /// waiting to retry or merging, and the user hasn't turned this off.
    pub fn wants_awake(&self) -> bool {
        // Two statements, so the two locks are never held together.
        let allowed = self.settings.lock().unwrap().keep_awake;
        allowed && !self.active.lock().unwrap().is_empty()
    }

    pub fn get_settings(&self) -> Settings {
        self.settings.lock().unwrap().clone()
    }

    pub fn update_settings(&self, s: Settings) -> Result<Settings, String> {
        let s = Settings {
            max_concurrent: s.max_concurrent.clamp(1, 10),
            segments_per_download: s.segments_per_download.clamp(1, 32),
            proxy_url: s.proxy_url.trim().to_string(),
            offpeak_start_min: s.offpeak_start_min.min(24 * 60 - 1),
            offpeak_end_min: s.offpeak_end_min.min(24 * 60 - 1),
            ..s
        };
        // Validate + replace the clients before persisting, so a bad proxy URL
        // is rejected at save time instead of failing every download.
        if s.proxy_url != self.settings.lock().unwrap().proxy_url {
            *self.clients.lock().unwrap() = Arc::new(Clients::new(&s.proxy_url)?);
        }
        self.db.lock().unwrap().save_settings(&s)?;
        *self.settings.lock().unwrap() = s.clone();
        self.apply_scheduler_limit();
        // A raised concurrency limit may allow queued items to start.
        self.promote_queued();
        Ok(s)
    }

    pub fn get_ui_value(&self, key: &str) -> Option<String> {
        self.db.lock().unwrap().get_ui_value(key)
    }

    pub fn set_ui_value(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        self.db.lock().unwrap().set_ui_value(key, value)
    }

    /// Point the global limiter at whatever cap should be in force right now
    /// (scheduler-aware). Called on settings changes and by the periodic tick
    /// so window boundaries take effect without any user action.
    pub fn apply_scheduler_limit(&self) {
        use chrono::Timelike;
        let now = chrono::Local::now();
        let now_min = now.hour() * 60 + now.minute();
        let kbps = self
            .settings
            .lock()
            .unwrap()
            .effective_speed_limit_kbps(now_min);
        self.limiter.set_limit(kbps * 1024);
    }

    pub fn add(
        &self,
        url: String,
        save_dir: Option<String>,
        file_name: Option<String>,
        request_headers: Vec<(String, String)>,
    ) -> Result<Download, String> {
        let url = url.trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("Only http(s) URLs are supported".into());
        }
        let mut request_headers = request_headers;
        ensure_referer(&url, &mut request_headers);
        let settings = self.get_settings();
        let explicit_dir = save_dir.filter(|d| !d.trim().is_empty());
        let name = file_name
            .filter(|n| !n.trim().is_empty())
            .map(|n| sanitize_filename(&n))
            .unwrap_or_else(|| filename_from_url(&url));
        let dir = match explicit_dir {
            Some(d) => d,
            None => settings.folder_for_file(&name),
        };
        let now = now_millis();
        let d = Download {
            id: uuid::Uuid::new_v4().to_string(),
            file_type: file_type_from_name(&name),
            name,
            url,
            size_bytes: 0,
            downloaded_bytes: 0,
            progress: 0.0,
            speed_bytes_per_sec: 0,
            eta_seconds: 0,
            status: DownloadStatus::Queued,
            segments: 1,
            modified_at: now,
            save_path: dir,
            supports_ranges: false,
            error: None,
            created_at: now,
            start_at: None,
            kind: crate::models::default_kind(),
            speed_limit_kbps: 0,
            video_format: None,
            subtitle_lang: None,
            etag: None,
            last_modified: None,
            segment_states: Vec::new(),
            request_headers,
            host_limit: None,
            // Unordered until the user moves it: new arrivals fall in behind
            // whatever is already waiting, by creation time.
            queue_order: None,
        };
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);
        self.try_start(&d.id)?;
        self.db
            .lock()
            .unwrap()
            .get_download(&d.id)?
            .ok_or_else(|| "download vanished".to_string())
    }

    /// Queue a video for yt-dlp. `title`/`ext` name the file; `selector` is the
    /// -f format string picked in the quality dialog.
    pub fn add_video(
        &self,
        url: String,
        title: String,
        ext: String,
        selector: String,
        save_dir: Option<String>,
        subtitle_lang: Option<String>,
        request_headers: Vec<(String, String)>,
    ) -> Result<Download, String> {
        let url = url.trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("Only http(s) URLs are supported".into());
        }
        let settings = self.get_settings();
        let ext = ext.trim().trim_matches('.').to_string();
        let title = if title.trim().is_empty() { "video".to_string() } else { title };
        let name = sanitize_filename(&format!("{}.{}", title.trim(), ext));
        let dir = match save_dir.filter(|d| !d.trim().is_empty()) {
            Some(d) => d,
            None => settings.folder_for_file(&name),
        };
        let now = now_millis();
        let d = Download {
            id: uuid::Uuid::new_v4().to_string(),
            file_type: file_type_from_name(&name),
            name,
            url,
            size_bytes: 0,
            downloaded_bytes: 0,
            progress: 0.0,
            speed_bytes_per_sec: 0,
            eta_seconds: 0,
            status: DownloadStatus::Queued,
            segments: 1,
            modified_at: now,
            save_path: dir,
            supports_ranges: false,
            error: None,
            created_at: now,
            start_at: None,
            kind: "video".into(),
            speed_limit_kbps: 0,
            video_format: Some(selector),
            subtitle_lang: subtitle_lang.filter(|l| !l.trim().is_empty()),
            etag: None,
            last_modified: None,
            segment_states: Vec::new(),
            request_headers,
            host_limit: None,
            queue_order: None,
        };
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);
        self.try_start(&d.id)?;
        self.db
            .lock()
            .unwrap()
            .get_download(&d.id)?
            .ok_or_else(|| "download vanished".to_string())
    }

    /// Compare a capture against existing downloads, using the same
    /// url-minus-query + name identity as pending dedup so repeat clicks
    /// carrying fresh tokenized URLs still line up with the original.
    pub fn duplicate_status(&self, url: &str, file_name: Option<&str>) -> DupStatus {
        let name = file_name
            .filter(|n| !n.trim().is_empty())
            .map(sanitize_filename)
            .unwrap_or_else(|| filename_from_url(url));
        let key = capture_key(url, &name);
        let Ok(downloads) = self.db.lock().unwrap().list_downloads() else {
            return DupStatus::New;
        };
        for d in downloads {
            if d.url != url && capture_key(&d.url, &d.name) != key {
                continue;
            }
            match d.status {
                DownloadStatus::Downloading
                | DownloadStatus::Pausing
                | DownloadStatus::Queued
                | DownloadStatus::Merging
                | DownloadStatus::Paused => return DupStatus::Active(d.name),
                DownloadStatus::Completed => {
                    // Deleted from disk since then → nothing to warn about.
                    if Path::new(&d.save_path).join(&d.name).exists() {
                        return DupStatus::Done;
                    }
                }
                DownloadStatus::Failed => {}
            }
        }
        DupStatus::New
    }

    /// Hold a browser capture for user approval instead of downloading it
    /// immediately. Emits `capture:pending` and brings the window forward so
    /// the prompt is seen even when Apex sits in the tray. Nothing is written
    /// to the downloads list until the user approves.
    pub fn stage_capture(
        &self,
        url: String,
        file_name: Option<String>,
        request_headers: Vec<(String, String)>,
    ) -> Result<String, String> {
        let url = url.trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("Only http(s) URLs are supported".into());
        }
        let mut request_headers = request_headers;
        ensure_referer(&url, &mut request_headers);
        let settings = self.get_settings();
        let preview_name = file_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .map(|n| sanitize_filename(&n))
            .unwrap_or_else(|| filename_from_url(&url));
        let folder = settings.folder_for_file(&preview_name);
        // A repeat of something already downloaded gets flagged in the prompt,
        // so approving is a conscious "yes, again" (the new copy is renamed
        // alongside the old one, never overwriting it).
        let warning = match self.duplicate_status(&url, Some(&preview_name)) {
            DupStatus::Done => {
                "you've already downloaded this file; Download saves a new copy".to_string()
            }
            _ => String::new(),
        };
        let id = uuid::Uuid::new_v4().to_string();
        {
            let mut list = self.pending_captures.lock().unwrap();
            let now = now_millis();
            list.retain(|p| now - p.staged_at < MAX_PENDING_AGE_MS);

            // Retry of something already awaiting approval? Refresh the held
            // entry (the newest URL carries the freshest access token) and
            // re-raise the window instead of stacking another prompt.
            let key = capture_key(&url, &preview_name);
            if let Some(existing) = list
                .iter_mut()
                .find(|p| capture_key(&p.url, &p.name) == key)
            {
                existing.url = url;
                if file_name.is_some() {
                    existing.file_name = file_name;
                }
                existing.request_headers = request_headers;
                existing.staged_at = now;
                let id = existing.id.clone();
                drop(list);
                self.ensure_capture_window();
                return Ok(id);
            }

            if list.len() >= MAX_PENDING_CAPTURES {
                return Err(
                    "too many downloads awaiting approval; approve or block them in Apex first"
                        .into(),
                );
            }
            list.push(PendingCapture {
                id: id.clone(),
                url: url.clone(),
                file_name,
                request_headers: request_headers.clone(),
                name: preview_name.clone(),
                folder: folder.clone(),
                staged_at: now,
                size_bytes: 0,
                warning: warning.clone(),
            });
        }
        // Pop up a small always-on-top approval window (IDM-style), separate
        // from the main app. Created hidden; it shows itself once its React
        // side has loaded the pending list. Subsequent captures reuse it.
        self.ensure_capture_window();
        let _ = self.app.emit(
            "capture:pending",
            CaptureView {
                id: id.clone(),
                url,
                name: preview_name,
                folder,
                referrer: referrer_of(&request_headers),
                size_bytes: 0,
                warning,
            },
        );
        // Probe in the background for the server's real file name and size -
        // onCreated fires before the browser resolves the filename, and
        // tokenized URLs name the file uselessly. The prompt should show
        // what the user is actually approving.
        let mgr = self.clone_ref();
        let probe_id = id.clone();
        tauri::async_runtime::spawn(async move {
            mgr.refine_capture(&probe_id).await;
        });
        Ok(id)
    }

    /// Fill in a staged capture's size and (when the URL name is garbage)
    /// its Content-Disposition file name via a 1-byte probe, then tell the
    /// approval window. Best-effort: any failure just leaves the preview.
    async fn refine_capture(&self, id: &str) {
        let (url, headers) = {
            let list = self.pending_captures.lock().unwrap();
            match list.iter().find(|p| p.id == id) {
                Some(p) => (p.url.clone(), p.request_headers.clone()),
                None => return,
            }
        };
        let clients = self.clients.lock().unwrap().clone();
        let probe = match tokio::time::timeout(
            Duration::from_secs(15),
            clients.probe(&url, &headers),
        )
        .await
        {
            Ok(Ok(p)) => p,
            // A 4xx means the link itself is bad (tokenized URLs expire fast)
            // - worth telling the user before they approve into a failure.
            // Network errors and timeouts stay silent; the engine retries
            // those on its own after approval.
            Ok(Err(e)) if e.contains("server returned 4") => {
                let view = {
                    let mut list = self.pending_captures.lock().unwrap();
                    let Some(p) = list.iter_mut().find(|p| p.id == id) else {
                        return;
                    };
                    p.warning = format!(
                        "{e} (the link may have expired; try downloading again from the page)"
                    );
                    CaptureView {
                        id: p.id.clone(),
                        url: p.url.clone(),
                        name: p.name.clone(),
                        folder: p.folder.clone(),
                        referrer: referrer_of(&p.request_headers),
                        size_bytes: p.size_bytes,
                        warning: p.warning.clone(),
                    }
                };
                let _ = self.app.emit("capture:updated", view);
                return;
            }
            _ => return,
        };
        let settings = self.get_settings();
        let view = {
            let mut list = self.pending_captures.lock().unwrap();
            let Some(p) = list.iter_mut().find(|p| p.id == id) else {
                return; // resolved while we probed
            };
            p.size_bytes = probe.size;
            // Adopt the server's name by the same rule the engine applies on
            // download start, so the prompt previews the final outcome.
            if let Some(server_name) = probe.file_name {
                if p.file_name.is_none()
                    && (p.name == "download" || Path::new(&p.name).extension().is_none())
                {
                    p.name = sanitize_filename(&server_name);
                    p.file_name = Some(p.name.clone());
                    if settings.auto_organize {
                        p.folder = settings.folder_for_file(&p.name);
                    }
                }
            }
            if probe.web_page && expects_file(&p.name) {
                p.warning = WEB_PAGE_ERROR.to_string();
            }
            CaptureView {
                id: p.id.clone(),
                url: p.url.clone(),
                name: p.name.clone(),
                folder: p.folder.clone(),
                referrer: referrer_of(&p.request_headers),
                size_bytes: p.size_bytes,
                // Keep any duplicate-download note the staging attached.
                warning: p.warning.clone(),
            }
        };
        let _ = self.app.emit("capture:updated", view);
    }

    fn ensure_capture_window(&self) {
        // Existing (hidden after a previous round): just raise it. Showing from
        // Rust is reliable here; a JS show() during the webview's initial load
        // does not stick, so visibility is driven from this side.
        if let Some(win) = self.app.get_webview_window("capture") {
            let _ = win.show();
            let _ = win.set_focus();
            return;
        }
        let app = self.app.clone();
        // Window creation must happen on the main thread on Windows. Built
        // visible (the reliable native path) - React fills it in immediately.
        let _ = app.clone().run_on_main_thread(move || {
            if let Ok(win) = tauri::WebviewWindowBuilder::new(
                &app,
                "capture",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("Apex: Approve download")
            .inner_size(440.0, 516.0)
            .resizable(false)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .center()
            .build()
            {
                let _ = win.show();
                let _ = win.set_focus();
            }
        });
    }

    /// Show a browser capture that has started downloading in the progress
    /// window (when the setting is on). The window picks rows up from
    /// `progress:track` and keeps them current from `download:changed`.
    pub fn track_progress(&self, d: &Download) {
        if !self.get_settings().show_progress_window {
            return;
        }
        {
            let mut list = self.progress_tracked.lock().unwrap();
            if !list.contains(&d.id) {
                list.push(d.id.clone());
            }
        }
        self.ensure_progress_window();
        let _ = self.app.emit("progress:track", d.id.clone());
    }

    /// The main window was minimized: show every running download in the
    /// progress window, so they can still be watched. Nothing running,
    /// nothing shown. An explicit action, so it ignores the capture setting.
    pub fn show_progress_for_active(&self) {
        let Ok(all) = self.list() else { return };
        let ids: Vec<String> = all
            .iter()
            .filter(|d| matches!(d.status, DownloadStatus::Downloading | DownloadStatus::Queued))
            .map(|d| d.id.clone())
            .collect();
        if ids.is_empty() {
            return;
        }
        {
            let mut list = self.progress_tracked.lock().unwrap();
            for id in &ids {
                if !list.contains(id) {
                    list.push(id.clone());
                }
            }
        }
        self.progress_from_minimize.store(true, Ordering::SeqCst);
        self.ensure_progress_window();
        for id in ids {
            let _ = self.app.emit("progress:track", id);
        }
    }

    /// The main window is back: close the progress window if minimizing is
    /// what opened it (one opened by a capture stays).
    pub fn hide_progress_after_restore(&self) {
        if self.progress_from_minimize.swap(false, Ordering::SeqCst) {
            self.dismiss_progress();
        }
    }

    /// Ids in the progress window, oldest first, for a window that mounts
    /// after the events it would have caught.
    pub fn list_progress_tracked(&self) -> Vec<String> {
        self.progress_tracked.lock().unwrap().clone()
    }

    /// The window was closed (by the user or after everything finished):
    /// forget its rows so the next capture starts a fresh list.
    pub fn dismiss_progress(&self) {
        self.progress_tracked.lock().unwrap().clear();
        if let Some(win) = self.app.get_webview_window("progress") {
            let _ = win.hide();
        }
    }

    /// Fit the progress window to its content. Until the user moves it, its
    /// bottom-right corner stays pinned above the taskbar so it grows upward;
    /// after a move it keeps the user's spot, nudged only to stay on screen.
    pub fn fit_progress_window(&self, height: f64) {
        let Some(win) = self.app.get_webview_window("progress") else {
            return;
        };
        // NaN would pass through clamp() and reach the OS window.
        if !height.is_finite() {
            return;
        }
        let h = height.clamp(80.0, 560.0);
        let _ = win.set_size(tauri::LogicalSize::new(PROGRESS_W, h));
        let Ok(Some(mon)) = win.current_monitor() else {
            return;
        };
        let scale = mon.scale_factor();
        let area = mon.work_area();
        let left = area.position.x as f64 / scale;
        let top = area.position.y as f64 / scale;
        let right = left + area.size.width as f64 / scale;
        let bottom = top + area.size.height as f64 / scale;

        // Not where we last put it: the user dragged it.
        let mut placed = self.progress_placed.lock().unwrap();
        if let (Some((px, py)), Ok(cur)) = (*placed, win.outer_position()) {
            let (cx, cy) = (cur.x as f64 / scale, cur.y as f64 / scale);
            if (cx - px).abs() > 2.0 || (cy - py).abs() > 2.0 {
                self.progress_user_moved.store(true, Ordering::SeqCst);
            }
        }

        if self.progress_user_moved.load(Ordering::SeqCst) {
            // Keep the user's spot; only pull it back if growing would push
            // it off the work area.
            if let Ok(cur) = win.outer_position() {
                let x = (cur.x as f64 / scale).clamp(left, (right - PROGRESS_W).max(left));
                let y = (cur.y as f64 / scale).clamp(top, (bottom - h).max(top));
                let _ = win.set_position(tauri::LogicalPosition::new(x, y));
            }
            return;
        }
        let x = right - PROGRESS_W - PROGRESS_MARGIN;
        let y = bottom - h - PROGRESS_MARGIN;
        let _ = win.set_position(tauri::LogicalPosition::new(x, y));
        *placed = Some((x, y));
    }

    fn ensure_progress_window(&self) {
        // Shown without focus: the user just approved a download and is
        // probably back in the browser, so this must not steal the keyboard.
        if let Some(win) = self.app.get_webview_window("progress") {
            let _ = win.show();
            return;
        }
        let app = self.app.clone();
        let _ = app.clone().run_on_main_thread(move || {
            const W: f64 = PROGRESS_W;
            const H: f64 = 160.0;
            const MARGIN: f64 = PROGRESS_MARGIN;
            let mut builder = tauri::WebviewWindowBuilder::new(
                &app,
                "progress",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("Apex: Download progress")
            .inner_size(W, H)
            .resizable(false)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            // The card colour from the first frame: without it the webview
            // shows white until React paints, a flash in the corner.
            .background_color(tauri::window::Color(15, 19, 26, 255));
            // Bottom-right of the primary monitor's work area, clear of the
            // taskbar, like a notification.
            if let Ok(Some(mon)) = app.primary_monitor() {
                let scale = mon.scale_factor();
                let area = mon.work_area();
                let x = (area.position.x as f64 + area.size.width as f64) / scale - W - MARGIN;
                let y = (area.position.y as f64 + area.size.height as f64) / scale - H - MARGIN;
                builder = builder.position(x, y);
            }
            if let Ok(win) = builder.build() {
                let _ = win.show();
            }
        });
    }

    /// A capture's size, if the server says so within a few seconds: used to
    /// leave small files to the browser. None when unknown or slow, in which
    /// case the capture goes ahead as usual.
    pub async fn capture_size(&self, url: &str, headers: &[(String, String)]) -> Option<u64> {
        let clients = self.clients.lock().unwrap().clone();
        match tokio::time::timeout(Duration::from_secs(4), clients.probe(url, headers)).await {
            Ok(Ok(p)) if p.size > 0 => Some(p.size),
            _ => None,
        }
    }

    /// Captures currently waiting for approval, in arrival order.
    pub fn list_pending_captures(&self) -> Vec<CaptureView> {
        let mut list = self.pending_captures.lock().unwrap();
        let now = now_millis();
        list.retain(|p| now - p.staged_at < MAX_PENDING_AGE_MS);
        list.iter()
            .map(|p| CaptureView {
                id: p.id.clone(),
                url: p.url.clone(),
                name: p.name.clone(),
                folder: p.folder.clone(),
                referrer: referrer_of(&p.request_headers),
                size_bytes: p.size_bytes,
                warning: p.warning.clone(),
            })
            .collect()
    }

    /// Approve or reject a staged capture. On approval it becomes a normal
    /// download (with the browser's headers); rejection drops it entirely.
    /// An unknown id (already resolved) is a no-op.
    pub fn resolve_capture(
        &self,
        id: &str,
        approved: bool,
        save_dir: Option<String>,
        file_name: Option<String>,
    ) -> Result<Option<Download>, String> {
        let pending = {
            let mut list = self.pending_captures.lock().unwrap();
            match list.iter().position(|p| p.id == id) {
                Some(i) => list.remove(i),
                None => return Ok(None),
            }
        };
        if !approved {
            return Ok(None);
        }
        let name = file_name
            .filter(|n| !n.trim().is_empty())
            .or(pending.file_name);
        let d = self.add(pending.url, save_dir, name, pending.request_headers)?;
        self.track_progress(&d);
        Ok(Some(d))
    }

    /// Cap one download's speed (KB/s, 0 = uncapped). Takes effect
    /// immediately when the download is running; yt-dlp downloads pick the
    /// new limit up on their next start.
    pub fn set_speed_limit(&self, id: &str, kbps: u64) -> Result<(), String> {
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        d.speed_limit_kbps = kbps;
        d.modified_at = now_millis();
        self.db.lock().unwrap().upsert_download(&d)?;
        if let Some(l) = self.task_limiters.lock().unwrap().get(id) {
            l.set_limit(kbps * 1024);
        }
        self.emit_changed(&d);
        Ok(())
    }

    pub fn pause(&self, id: &str) -> Result<(), String> {
        let handle = {
            let map = self.active.lock().unwrap();
            map.get(id).map(|h| (h.cancel.clone(), h.pausing.clone()))
        };
        if let Some((token, pausing)) = handle {
            // Show "Pausing" until the connections have actually stopped
            // (idea from iiAhmedYT, #53); the task itself writes Paused.
            pausing.store(true, Ordering::SeqCst);
            token.cancel();
            if let Ok(Some(mut d)) = self.db.lock().unwrap().get_download(id) {
                d.status = DownloadStatus::Pausing;
                d.speed_bytes_per_sec = 0;
                self.emit_changed(&d);
            }
            return Ok(());
        }
        // Not running (e.g. queued): flip it to paused directly.
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        if matches!(d.status, DownloadStatus::Queued | DownloadStatus::Downloading) {
            d.status = DownloadStatus::Paused;
            d.modified_at = now_millis();
            self.db.lock().unwrap().upsert_download(&d)?;
            self.emit_changed(&d);
        }
        Ok(())
    }

    /// Point a download at a fresh URL and carry on from the bytes already on
    /// disk. Signed CDN links expire while something sits paused or queued;
    /// without this the only way forward is to start the whole file again.
    ///
    /// The existing resume validation still has the last word: if the server
    /// behind the new address disagrees about the file (ETag/If-Range), the
    /// transfer restarts from zero exactly as it would have anyway.
    pub fn set_url(&self, id: &str, url: &str) -> Result<(), String> {
        let url = url.trim().to_string();
        if !url.starts_with("http://") && !url.starts_with("https://") {
            return Err("Only http(s) URLs are supported".into());
        }
        if self.active.lock().unwrap().contains_key(id) {
            return Err("Pause the download before changing its address".into());
        }
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        if d.status == DownloadStatus::Completed {
            return Err("That download has already finished".into());
        }
        if d.url == url {
            return Ok(());
        }

        d.request_headers = carry_headers(&d.url, &url, std::mem::take(&mut d.request_headers));
        ensure_referer(&url, &mut d.request_headers);
        d.url = url;
        d.error = None;
        d.modified_at = now_millis();
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);
        // The point of a fresh address is to keep going, so pick it back up -
        // try_start queues it instead if every slot is busy.
        self.resume(id)
    }

    /// Resume every download `pick` selects, in queue order (#75): the
    /// user's manual order first, then oldest added first, the same order
    /// the queue itself runs in. Each resume takes a free slot or queues, so
    /// going newest-first would let the latest additions jump the line.
    pub fn resume_where(&self, pick: impl Fn(&Download) -> bool) -> Result<(), String> {
        let mut list: Vec<Download> = self.list()?.into_iter().filter(|d| pick(d)).collect();
        list.sort_by_key(queue_key);
        for d in list {
            let _ = self.resume(&d.id);
        }
        Ok(())
    }

    pub fn resume(&self, id: &str) -> Result<(), String> {
        let d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        match d.status {
            DownloadStatus::Completed
            | DownloadStatus::Downloading
            | DownloadStatus::Pausing
            | DownloadStatus::Merging => Ok(()),
            _ => self.try_start(id),
        }
    }

    /// Schedule a download to start at `start_at` (unix millis), or clear the
    /// schedule (None = start as soon as a slot frees up).
    pub async fn schedule(&self, id: &str, start_at: Option<i64>) -> Result<(), String> {
        self.stop_and_join(id, false).await;
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        if d.status == DownloadStatus::Completed {
            return Err("download already completed".into());
        }
        d.start_at = start_at;
        d.status = DownloadStatus::Queued;
        d.modified_at = now_millis();
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);
        if start_at.map_or(true, |t| t <= now_millis()) {
            self.try_start(id)?;
        }
        Ok(())
    }

    pub async fn restart(&self, id: &str) -> Result<(), String> {
        self.stop_and_join(id, false).await;
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        crate::diag::log(&format!(
            "reset host={} reason=user-restart lost_bytes={}",
            host_of(&d.url).unwrap_or_default(),
            d.downloaded_bytes
        ));
        if d.kind == "video" {
            crate::ytdlp::remove_partials(&d);
        } else {
            let _ = std::fs::remove_file(temp_path(&d));
        }
        d.segment_states.clear();
        d.downloaded_bytes = 0;
        d.progress = 0.0;
        d.size_bytes = 0;
        d.error = None;
        d.etag = None;
        d.last_modified = None;
        d.status = DownloadStatus::Queued;
        d.modified_at = now_millis();
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);
        self.try_start(id)
    }

    pub async fn remove(&self, id: &str, delete_file: bool) -> Result<(), String> {
        self.stop_and_join(id, true).await;
        let d = self.db.lock().unwrap().get_download(id)?;
        if let Some(d) = d {
            // A half-finished temp file is useless without its record.
            if d.kind == "video" {
                crate::ytdlp::remove_partials(&d);
            } else {
                let _ = std::fs::remove_file(temp_path(&d));
            }
            // Only a finished download owns its final path. Before that, a
            // same-named file there is the user's own (names are deduped at
            // finalize), so deleting it would destroy an unrelated file.
            if delete_file && d.status == DownloadStatus::Completed {
                let _ = std::fs::remove_file(final_path(&d));
            }
            self.db.lock().unwrap().remove_download(id)?;
        }
        let _ = self.app.emit(EVENT_REMOVED, id.to_string());
        self.promote_queued();
        Ok(())
    }

    /// Completed downloads whose file is no longer there (#33), for a
    /// "File missing" marker. Only counted when the folder itself still
    /// exists: an unplugged USB drive or offline network share makes the
    /// file *unreachable*, not gone, and those entries must not be offered
    /// for removal. Reads the filesystem only.
    pub fn missing_files(&self) -> Result<Vec<String>, String> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|d| d.status == DownloadStatus::Completed && file_is_missing(d))
            .map(|d| d.id)
            .collect())
    }

    pub fn open_file(&self, id: &str) -> Result<(), String> {
        let d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        // Same reasoning as remove(): an unfinished download's final path may
        // be someone else's file.
        if d.status != DownloadStatus::Completed {
            return Err("This download has not finished yet".into());
        }
        let path = final_path(&d);
        // Apex only knows where it saved the file; Windows' own "os error 2"
        // says nothing useful about why it's missing.
        if !path.exists() {
            return Err("This file was moved or deleted since it downloaded.".into());
        }
        tauri_plugin_opener::open_path(path, None::<&str>).map_err(|e| e.to_string())
    }

    pub fn show_in_folder(&self, id: &str) -> Result<(), String> {
        let d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;
        let path = final_path(&d);
        let temp = temp_path(&d);
        let target = if path.exists() {
            path
        } else if temp.exists() {
            temp
        } else {
            // The file is gone (moved or deleted): open its folder instead,
            // or say plainly that the folder is gone too.
            let dir = path.parent().map(|p| p.to_path_buf());
            return match dir.filter(|p| p.is_dir()) {
                Some(dir) => {
                    tauri_plugin_opener::open_path(dir, None::<&str>).map_err(|e| e.to_string())
                }
                None => Err("This file and its folder were moved or deleted.".into()),
            };
        };
        tauri_plugin_opener::reveal_item_in_dir(target).map_err(|e| e.to_string())
    }

    async fn stop_and_join(&self, id: &str, removing: bool) {
        let handle = self.active.lock().unwrap().remove(id);
        if let Some(mut h) = handle {
            if removing {
                h.removing.store(true, Ordering::SeqCst);
            }
            h.cancel.cancel();
            if let Some(join) = h.join.take() {
                // Wait so the file handle is released before callers touch the file.
                let _ = tokio::time::timeout(Duration::from_secs(10), join).await;
            }
        }
    }

    /// Start `id` if a slot is free, otherwise leave it queued.
    fn try_start(&self, id: &str) -> Result<(), String> {
        let max = self.get_settings().max_concurrent as usize;
        let mut d = self
            .db
            .lock()
            .unwrap()
            .get_download(id)?
            .ok_or("download not found")?;

        let mut active = self.active.lock().unwrap();
        if active.contains_key(id) {
            return Ok(());
        }
        if active.len() >= max {
            if d.status != DownloadStatus::Queued {
                d.status = DownloadStatus::Queued;
                d.modified_at = now_millis();
                self.db.lock().unwrap().upsert_download(&d)?;
                self.emit_changed(&d);
            }
            return Ok(());
        }

        let cancel = CancellationToken::new();
        let removing = Arc::new(AtomicBool::new(false));
        let pausing = Arc::new(AtomicBool::new(false));
        let task_limiter = Arc::new(RateLimiter::new(d.speed_limit_kbps * 1024));
        self.task_limiters
            .lock()
            .unwrap()
            .insert(id.to_string(), task_limiter.clone());
        let ctx = TaskCtx {
            app: self.app.clone(),
            db: self.db.clone(),
            settings: self.settings.clone(),
            limiter: self.limiter.clone(),
            task_limiter,
            clients: self.clients.lock().unwrap().clone(),
            cancel: cancel.clone(),
            removing: removing.clone(),
            pausing: pausing.clone(),
        };
        let mgr = self.clone_ref();

        d.status = DownloadStatus::Downloading;
        d.error = None;
        d.start_at = None;
        d.modified_at = now_millis();
        self.db.lock().unwrap().upsert_download(&d)?;
        self.emit_changed(&d);

        let join = tauri::async_runtime::spawn(async move {
            run_download(ctx, mgr, d).await;
        });
        active.insert(
            id.to_string(),
            ActiveHandle {
                cancel,
                removing,
                pausing,
                join: Some(join),
            },
        );
        Ok(())
    }

    /// Fill any free slots with the oldest queued downloads.
    /// Move a waiting download within the queue. `direction` is one of
    /// "top", "up", "down", "bottom".
    ///
    /// Only queued downloads take part: something already running has no
    /// position to change, and reordering finished or failed rows would mean
    /// nothing. If the move frees the front of the queue and a slot is
    /// available, the new head starts immediately.
    pub fn move_in_queue(&self, id: &str, direction: &str) -> Result<(), String> {
        let mut queue = self.db.lock().unwrap().queued_in_order()?;
        let from = queue
            .iter()
            .position(|d| d.id == id)
            .ok_or_else(|| "that download is not waiting in the queue".to_string())?;
        let to = queue_target(from, queue.len() - 1, direction)?;
        if to == from {
            return Ok(());
        }
        let moved = queue.remove(from);
        queue.insert(to, moved);

        let ids: Vec<String> = queue.iter().map(|d| d.id.clone()).collect();
        self.db.lock().unwrap().set_queue_order(&ids)?;
        // Every row between the two positions shifted, so re-emit the lot -
        // the UI numbers each queued row from what it holds.
        for (i, d) in queue.iter_mut().enumerate() {
            d.queue_order = Some(i as i64);
            self.emit_changed(d);
        }
        // A new head only helps if there is room to run it.
        self.promote_queued();
        Ok(())
    }

    pub fn promote_queued(&self) {
        loop {
            let max = self.get_settings().max_concurrent as usize;
            let count = self.active.lock().unwrap().len();
            if count >= max {
                return;
            }
            let next = match self.db.lock().unwrap().oldest_queued(now_millis()) {
                Ok(Some(d)) => d,
                _ => return,
            };
            if self.try_start(&next.id).is_err() {
                return;
            }
        }
    }

    fn emit_changed(&self, d: &Download) {
        let _ = self.app.emit(EVENT_CHANGED, d);
    }
}

pub(crate) struct TaskCtx {
    pub(crate) app: AppHandle,
    pub(crate) db: Arc<Mutex<Db>>,
    pub(crate) settings: Arc<Mutex<Settings>>,
    pub(crate) limiter: Arc<RateLimiter>,
    /// This download's own cap, on top of the global limiter.
    pub(crate) task_limiter: Arc<RateLimiter>,
    pub(crate) clients: Arc<Clients>,
    pub(crate) cancel: CancellationToken,
    pub(crate) removing: Arc<AtomicBool>,
    /// Set by pause(): progress reports say Pausing until the task stops.
    pub(crate) pausing: Arc<AtomicBool>,
}

/// Whole-download retry attempts after a failure (on top of the per-segment
/// retries inside drive_download). Delays grow 5s → 15s → 45s.
const MAX_RETRIES: u32 = 3;

/// Where a queued download lands for a given move. `last` is the index of the
/// final item, so a move that would run off either end simply stays put.
fn queue_target(from: usize, last: usize, direction: &str) -> Result<usize, String> {
    Ok(match direction {
        "top" => 0,
        "up" => from.saturating_sub(1),
        "down" => (from + 1).min(last),
        "bottom" => last,
        other => return Err(format!("unknown queue move: {other}")),
    })
}

/// Errors worth retrying: transient network/server trouble. Permanent
/// conditions (bad disk path, gone/private content, missing tools) fail fast.
fn is_retryable(e: &str) -> bool {
    let e = e.to_lowercase();
    const PERMANENT: [&str; 9] = [
        "opened a web page",
        "cannot create",
        "cannot allocate",
        "cannot finalize",
        "only http",
        "not installed",
        "404",
        "video unavailable",
        "private video",
    ];
    !PERMANENT.iter().any(|p| e.contains(p))
}

async fn run_download(ctx: TaskCtx, mgr: DownloadManager, mut d: Download) {
    let mut attempt: u32 = 0;
    let outcome = loop {
        let r = if d.kind == "video" {
            crate::ytdlp::drive_video(&ctx, &mut d).await
        } else {
            drive_download(&ctx, &mut d).await
        };
        match &r {
            Err(e)
                if attempt < MAX_RETRIES
                    && is_retryable(e)
                    && !ctx.cancel.is_cancelled()
                    && !ctx.removing.load(Ordering::SeqCst) =>
            {
                attempt += 1;
                let delay = Duration::from_secs(5 * 3u64.pow(attempt - 1));
                crate::diag::log(&format!(
                    "retry host={} attempt={attempt}/{MAX_RETRIES} in={}s error={e}",
                    host_of(&d.url).unwrap_or_default(),
                    delay.as_secs()
                ));
                d.error = Some(format!(
                    "{e}; retrying in {}s ({attempt}/{MAX_RETRIES})",
                    delay.as_secs()
                ));
                d.speed_bytes_per_sec = 0;
                d.eta_seconds = 0;
                d.modified_at = now_millis();
                let _ = ctx.db.lock().unwrap().upsert_download(&d);
                let _ = ctx.app.emit(EVENT_CHANGED, &d);
                tokio::select! {
                    _ = ctx.cancel.cancelled() => break Ok(false),
                    _ = tokio::time::sleep(delay) => {}
                }
                d.error = None;
            }
            _ => break r,
        }
    };

    let removing = ctx.removing.load(Ordering::SeqCst);
    if !removing {
        match outcome {
            Ok(true) => {
                d.status = DownloadStatus::Completed;
                d.error = None;
                d.progress = 100.0;
                d.speed_bytes_per_sec = 0;
                d.eta_seconds = 0;
                // Session cookies were only needed for the transfer; don't let
                // them outlive the download in the on-disk database.
                d.request_headers
                    .retain(|(k, _)| !k.eq_ignore_ascii_case("cookie"));
                let (notify, sound) = {
                    let s = ctx.settings.lock().unwrap();
                    (s.notify_on_complete, s.sound_on_complete)
                };
                if notify {
                    let mut toast = ctx
                        .app
                        .notification()
                        .builder()
                        .title("Download complete")
                        .body(&d.name);
                    if sound {
                        toast = toast.sound(COMPLETE_SOUND);
                    }
                    let _ = toast.show();
                }
            }
            Ok(false) => {
                // Cancelled by the user - pause, keeping progress.
                d.status = DownloadStatus::Paused;
                d.speed_bytes_per_sec = 0;
                d.eta_seconds = 0;
            }
            Err(e) => {
                d.status = DownloadStatus::Failed;
                d.error = Some(e);
                d.speed_bytes_per_sec = 0;
                d.eta_seconds = 0;
            }
        }
        d.modified_at = now_millis();
        let _ = ctx.db.lock().unwrap().upsert_download(&d);
        let _ = ctx.app.emit(EVENT_CHANGED, &d);
        // Optional tidy-up (#33): drop the finished entry, never the file.
        if d.status == DownloadStatus::Completed && ctx.settings.lock().unwrap().remove_completed {
            if ctx.db.lock().unwrap().remove_download(&d.id).is_ok() {
                let _ = ctx.app.emit(EVENT_REMOVED, d.id.clone());
            }
        }
    }

    // Deregister (remove()/restart() may have already taken the entry).
    mgr.active.lock().unwrap().remove(&d.id);
    mgr.task_limiters.lock().unwrap().remove(&d.id);
    if !removing {
        mgr.promote_queued();

        // If this completion drained the queue, offer the configured
        // post-queue action (frontend shows a cancellable countdown).
        if d.status == DownloadStatus::Completed {
            let action = ctx.settings.lock().unwrap().queue_done_action.clone();
            if action != "none" {
                let busy = ctx
                    .db
                    .lock()
                    .unwrap()
                    .list_downloads()
                    .unwrap_or_default()
                    .iter()
                    .any(|x| {
                        matches!(
                            x.status,
                            DownloadStatus::Downloading
                                | DownloadStatus::Queued
                                | DownloadStatus::Merging
                        )
                    });
                if !busy {
                    let _ = ctx.app.emit("queue:empty", action);
                }
            }
        }
    }
}

/// What the resume check (`Range: bytes=0-0` + `If-Range`) told us.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum ResumeVerdict {
    /// 206 (or no usable answer): keep the progress.
    Unchanged,
    /// A 200 that still describes the same file: same total size, and the same
    /// ETag or Last-Modified. Some servers and CDNs ignore `If-Range` and send
    /// the whole body anyway; that alone is no reason to throw progress away.
    IgnoredIfRange,
    /// A 200 for a different file: start over.
    Changed,
}

fn resume_verdict(
    status: reqwest::StatusCode,
    body_len: Option<u64>,
    etag: Option<&str>,
    last_modified: Option<&str>,
    d: &Download,
) -> ResumeVerdict {
    if status != reqwest::StatusCode::OK {
        return ResumeVerdict::Unchanged;
    }
    // A 200 carries the whole file, so its length is the file size.
    let same_size = d.size_bytes > 0 && body_len == Some(d.size_bytes);
    let same_etag = matches!((etag, d.etag.as_deref()), (Some(a), Some(b)) if a == b);
    let same_date =
        matches!((last_modified, d.last_modified.as_deref()), (Some(a), Some(b)) if a == b);
    if same_size && (same_etag || same_date) {
        ResumeVerdict::IgnoredIfRange
    } else {
        ResumeVerdict::Changed
    }
}

/// A download that has to start over says so, instead of silently dropping
/// back to 0%.
fn notify_restart(ctx: &TaskCtx, name: &str, reason: &str) {
    let _ = ctx
        .app
        .notification()
        .builder()
        .title("Download started over")
        .body(format!("{name}: {reason}, so Apex is downloading it again."))
        .show();
}

/// Returns Ok(true) on completion, Ok(false) when cancelled, Err on failure.
async fn drive_download(ctx: &TaskCtx, d: &mut Download) -> Result<bool, String> {
    let tmp = temp_path(d);

    let host = host_of(&d.url).unwrap_or_default();
    let mut trust_if_range = true;

    // If the temp file disappeared, saved segment progress is meaningless.
    if !d.segment_states.is_empty() && d.downloaded_bytes > 0 && !tmp.exists() {
        crate::diag::log(&format!(
            "reset host={host} reason=temp-file-missing lost_bytes={}",
            d.downloaded_bytes
        ));
        notify_restart(ctx, &d.name, "its partial file was missing (moved, deleted or quarantined)");
        d.segment_states.clear();
        d.downloaded_bytes = 0;
        d.progress = 0.0;
    }

    // Resuming? Verify the remote file hasn't changed since we started, or we
    // would splice fresh bytes into a stale file and corrupt it silently.
    let has_progress = d.segment_states.iter().any(|s| s.downloaded > 0);
    if has_progress {
        if let Some(validator) = d.etag.clone().or_else(|| d.last_modified.clone()) {
            let client = ctx.clients.take(&host)?;
            let check = with_headers(client.get(&d.url), &d.request_headers)
                .header(header::RANGE, "bytes=0-0")
                .header(header::IF_RANGE, validator)
                .send();
            let verdict = tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(false),
                r = check => match r {
                    Ok(mut resp) => {
                        let h = resp.headers();
                        let text = |name: header::HeaderName| {
                            h.get(name).and_then(|v| v.to_str().ok()).map(str::to_owned)
                        };
                        let v = resume_verdict(
                            resp.status(),
                            resp.content_length(),
                            text(header::ETAG).as_deref(),
                            text(header::LAST_MODIFIED).as_deref(),
                            d,
                        );
                        crate::diag::log(&format!(
                            "resume-check host={host} status={} verdict={v:?}",
                            resp.status().as_u16()
                        ));
                        // An expired link often answers with a sign-in or
                        // error page. That is not a new version of the file:
                        // keep the progress for when the link is renewed.
                        if v == ResumeVerdict::Changed
                            && expects_file(&d.name)
                            && is_web_page(&mut resp).await
                        {
                            crate::diag::log(&format!("web page instead of file host={host}"));
                            return Err(WEB_PAGE_ERROR.into());
                        }
                        drop(resp);
                        ctx.clients.give_back(&host, client);
                        v
                    }
                    Err(e) => {
                        // Network hiccup: let the segments retry normally.
                        crate::diag::log(&format!("resume-check host={host} error={e}"));
                        ResumeVerdict::Unchanged
                    }
                },
            };
            if verdict == ResumeVerdict::IgnoredIfRange {
                // This server answers 200 whenever If-Range is sent, so the
                // connections must not send it either or every range request
                // would come back whole. The same-file check above already
                // did If-Range's job for this run.
                trust_if_range = false;
            }
            if verdict == ResumeVerdict::Changed {
                crate::diag::log(&format!(
                    "reset host={host} reason=file-changed lost_bytes={}",
                    d.downloaded_bytes
                ));
                notify_restart(ctx, &d.name, "the file on the server changed");
                d.segment_states.clear();
                d.downloaded_bytes = 0;
                d.progress = 0.0;
                d.size_bytes = 0;
                d.etag = None;
                d.last_modified = None;
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }

    // 1. Probe the server if we don't yet know size/range support.
    if d.segment_states.is_empty() {
        let probe = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(false),
            p = ctx.clients.probe(&d.url, &d.request_headers) => p?,
        };
        d.size_bytes = probe.size;
        d.supports_ranges = probe.supports_ranges;
        d.etag = probe.etag;
        d.last_modified = probe.last_modified;
        if let Some(name) = probe.file_name {
            // Adopt the server's name unless we already have a real one -
            // tokenized CDN URLs (Google video links etc.) put hundreds of
            // random chars and no extension in the last path segment.
            if d.name.is_empty()
                || d.name == "download"
                || Path::new(&d.name).extension().is_none()
            {
                d.name = sanitize_filename(&name);
                d.file_type = file_type_from_name(&d.name);
            }
        }
        if probe.web_page && expects_file(&d.name) {
            crate::diag::log(&format!("web page instead of file host={host}"));
            return Err(WEB_PAGE_ERROR.into());
        }
        // Still extensionless? Borrow the extension from Content-Type so the
        // file opens with the right app and the UI shows a real type.
        if Path::new(&d.name).extension().is_none() {
            if let Some(ext) = probe.content_type.as_deref().and_then(ext_for_content_type) {
                d.name = format!("{}.{ext}", d.name);
                d.file_type = file_type_from_name(&d.name);
            }
        }
        d.segment_states = plan_segments(
            d.size_bytes,
            d.supports_ranges,
            ctx.settings.lock().unwrap().segments_per_download,
        );
        d.segments = d.segment_states.len() as u32;
        let _ = ctx.db.lock().unwrap().upsert_download(d);
        let _ = ctx.app.emit(EVENT_CHANGED, &*d);
    }

    // 2. Prepare the temp file.
    std::fs::create_dir_all(&d.save_path).map_err(|e| format!("cannot create folder: {e}"))?;
    let tmp = temp_path(d);
    {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&tmp)
            .map_err(|e| format!("cannot create file: {e}"))?;
        if d.size_bytes > 0 {
            // Fail fast on a file that can't fit instead of dying mid-transfer
            // (or letting a bogus multi-terabyte Content-Length fill the disk).
            if let Ok(free) = fs2::free_space(&d.save_path) {
                if d.size_bytes > free {
                    return Err(format!(
                        "cannot allocate file: needs {:.1} GB but only {:.1} GB free",
                        d.size_bytes as f64 / 1e9,
                        free as f64 / 1e9
                    ));
                }
            }
            mark_sparse(&file);
            file.set_len(d.size_bytes)
                .map_err(|e| format!("cannot allocate file: {e}"))?;
        }
    }

    // 3. Build the live segment table and launch one connection per
    //    unfinished segment. The table can grow while the download runs:
    //    whenever a connection finishes its range, the largest remaining
    //    range is split and the freed connection takes the second half
    //    (dynamic re-splitting), so no connection idles through the tail.
    let table: SegTable = Arc::new(Mutex::new(
        d.segment_states
            .iter()
            .map(|s| {
                Arc::new(SegCell {
                    start: s.start,
                    end: AtomicU64::new(s.end),
                    downloaded: AtomicU64::new(s.downloaded),
                })
            })
            .collect(),
    ));
    let splittable = d.supports_ranges && d.size_bytes > 0;
    let wanted = ctx.settings.lock().unwrap().segments_per_download.clamp(1, 32) as usize;
    // A host that refused extra connections recently gets what it allowed
    // plus one probe connection (#74). If the host has lifted its limit the
    // probe succeeds and splitting carries on upward; if not, it is refused
    // once and retires, which is cheap.
    let remembered = host_cap(&host);
    d.host_limit = remembered.filter(|&cap| cap < wanted).map(|cap| cap as u32);
    let wanted = remembered.map_or(wanted, |cap| wanted.min(cap + 1));
    if let Some(cap) = remembered {
        crate::diag::log(&format!("host limit id={} host={host} connections={cap}", d.id));
    }

    // A resumed download may have only a couple of unfinished segments left;
    // split until every allowed connection has work, so the tail gets the
    // same parallelism as a fresh start.
    if splittable {
        while unfinished_count(&table) < wanted {
            if try_split(&table).is_none() {
                break;
            }
        }
    }

    let fail_cancel = ctx.cancel.child_token();
    let supports_ranges = d.supports_ranges;
    let wants_file = expects_file(&d.name);
    let request_headers = Arc::new(d.request_headers.clone());
    let mut set: tokio::task::JoinSet<(usize, Result<(), String>)> = tokio::task::JoinSet::new();
    // The tasks in `set`, by the index they hand back. A connection the server
    // refused leaves its range here for a healthy connection to adopt (#74).
    let mut workers: HashMap<usize, Worker> = HashMap::new();
    let mut spawn_worker = {
        let clients = ctx.clients.clone();
        let host = host.clone();
        let url = d.url.clone();
        let tmp = tmp.clone();
        let limiter = ctx.limiter.clone();
        let task_limiter = ctx.task_limiter.clone();
        let all = fail_cancel.clone();
        let siblings = Arc::new(Siblings::new());
        let mut next_index: usize = 0;
        let if_range = if trust_if_range {
            d.etag.clone().or_else(|| d.last_modified.clone())
        } else {
            None
        };
        move |set: &mut tokio::task::JoinSet<(usize, Result<(), String>)>,
              workers: &mut HashMap<usize, Worker>,
              cell: Arc<SegCell>,
              // For a helper: the piece it helps with, and whether to do that
              // on a new connection rather than one that is free.
              helps: Option<(Arc<SegCell>, bool)>| {
            let index = next_index;
            next_index += 1;
            let all = all.clone();
            let stop = all.child_token();
            let siblings = siblings.clone();
            siblings.live.fetch_add(1, Ordering::SeqCst);
            let fresh = helps.as_ref().is_some_and(|(_, fresh)| *fresh);
            let helper = helps.is_some();
            let worker = Worker::new(cell.clone(), helps.map(|(piece, _)| piece), stop.clone());
            workers.insert(index, worker);
            let fut = download_segment(
                clients.clone(),
                host.clone(),
                url.clone(),
                tmp.clone(),
                cell,
                index,
                limiter.clone(),
                task_limiter.clone(),
                stop,
                supports_ranges,
                wants_file,
                if_range.clone(),
                request_headers.clone(),
                siblings.clone(),
                fresh,
            );
            set.spawn(async move {
                let res = fut.await;
                siblings.live.fetch_sub(1, Ordering::SeqCst);
                if let Err(e) = &res {
                    // A disk or protocol failure dooms every connection, so
                    // abort siblings (user-cancel is distinguished later). A
                    // refused or dropped connection only retires itself: the
                    // monitor decides whether the others can carry on. So does
                    // a helper, whatever went wrong.
                    if !helper && !is_connection_error(e) {
                        all.cancel();
                    }
                }
                (index, res)
            });
        }
    };
    // Ranges waiting for a connection: those the server refused or dropped
    // (#74), and those beyond a remembered host limit. File hosts often allow
    // one or two connections per user and cut the rest off. They stay in the
    // table with their progress and are adopted, whole, by the next
    // connection that finishes.
    let mut orphans: Vec<Arc<SegCell>> = Vec::new();
    {
        let cells: Vec<Arc<SegCell>> = table.lock().unwrap().iter().cloned().collect();
        for cell in cells {
            let finished = supports_ranges
                && cell.start + cell.downloaded.load(Ordering::Relaxed)
                    > cell.end.load(Ordering::Relaxed);
            if finished {
                continue; // resumed segment already complete
            }
            if splittable && set.len() >= wanted {
                orphans.push(cell);
                continue;
            }
            spawn_worker(&mut set, &mut workers, cell, None);
        }
        orphans.reverse(); // adopted with pop(): keep file order
    }

    // 4. Monitor progress until every connection settles. Each finished
    //    connection triggers a split of the largest remaining range, keeping
    //    all allowed connections busy until nothing is worth splitting. From
    //    then on free connections help with pieces that hold up the end.
    let mut ticker = tokio::time::interval(Duration::from_millis(500));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_bytes: u64 = d.downloaded_bytes;
    let mut last_time = Instant::now();
    let mut speed_ema: f64 = 0.0;
    // The speed to expect, and how many connections made it: as it was lately
    // while `all_busy`, which ends when one finds nothing left to split.
    let mut meter = Meter::new(last_bytes);
    let (mut usual, mut crew, mut all_busy) = (0.0_f64, 1, true);
    let mut tick_n: u32 = 0;
    let mut first_err: Option<String> = None;
    // `limit` drops to the number of connections still alive when one is
    // refused, so splitting never reopens what was refused.
    let mut limit = wanted.max(1);
    let mut last_conn_err: Option<String> = None;
    // Off once a helper fails: the server may not want more requests.
    let mut helping = splittable;
    let unfinished = |c: &SegCell| {
        c.start + c.downloaded.load(Ordering::Relaxed) <= c.end.load(Ordering::Relaxed)
    };

    loop {
        tokio::select! {
            joined = set.join_next() => match joined {
                None => break,
                Some(Ok((index, res))) => {
                    let Some(worker) = workers.remove(&index) else {
                        continue;
                    };
                    worker.credit();
                    // First one wins: whoever else is on this piece stops.
                    let covered = splittable && worker.piece().left() == 0;
                    if covered {
                        for w in workers.values().filter(|w| w.is_on(worker.piece())) {
                            w.stop.cancel();
                        }
                    }
                    let failed = match res {
                        // It only came to help: the connection that had the
                        // piece before carries on.
                        Err(e) if worker.helps.is_some() => {
                            helping = false;
                            crate::diag::log(&format!(
                                "helper gave up id={} error={}",
                                d.id,
                                crate::diag::redact(&e)
                            ));
                            continue;
                        }
                        // A helper had the whole piece before this one failed.
                        Err(e) if covered && is_connection_error(&e) => None,
                        res => res.err(),
                    };
                    let Some(e) = failed else {
                        if splittable && first_err.is_none() && !fail_cancel.is_cancelled() {
                            // An orphaned range first, then a fresh split if
                            // the server has shown it tolerates this many
                            // connections.
                            let mut adopted = false;
                            while let Some(cell) = orphans.pop() {
                                if unfinished(&cell) {
                                    spawn_worker(&mut set, &mut workers, cell, None);
                                    adopted = true;
                                    break;
                                }
                            }
                            if !adopted && set.len() < limit {
                                match try_split(&table) {
                                    Some(cell) => spawn_worker(&mut set, &mut workers, cell, None),
                                    None => all_busy = false,
                                }
                            }
                        }
                        continue;
                    };
                    if splittable
                        && first_err.is_none()
                        && is_connection_error(&e)
                        && !set.is_empty()
                        && !fail_cancel.is_cancelled()
                    {
                        limit = set.len().max(1);
                        // Only a real "too many connections" answer is
                        // remembered for the host. A dropped or stalled
                        // connection may be the user's own network, and must
                        // not slow the site down beyond this download.
                        if is_refusal(&e) {
                            remember_host_cap(&host, limit);
                            d.host_limit = Some(limit as u32);
                        }
                        crate::diag::log(&format!(
                            "connection retired id={} live={} limit={limit} error={}",
                            d.id,
                            set.len(),
                            crate::diag::redact(&e)
                        ));
                        orphans.push(worker.cell);
                        last_conn_err = Some(e);
                    } else if first_err.is_none() {
                        first_err = Some(e);
                        fail_cancel.cancel();
                    }
                }
                Some(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(format!("task panicked: {e}"));
                        fail_cancel.cancel();
                    }
                }
            },
            _ = ticker.tick() => {
                tick_n += 1;
                let now = Instant::now();
                for w in workers.values_mut() {
                    w.look(now);
                    w.credit();
                }
                let (segs, total) = snapshot_segments(&table);
                let dt = now.duration_since(last_time).as_secs_f64();
                if dt > 0.0 {
                    let inst = (total.saturating_sub(last_bytes)) as f64 / dt;
                    speed_ema = if speed_ema == 0.0 { inst } else { 0.7 * speed_ema + 0.3 * inst };
                }
                last_bytes = total;
                last_time = now;
                sync_progress(d, segs, total, speed_ema);
                if ctx.pausing.load(Ordering::SeqCst) {
                    d.status = DownloadStatus::Pausing;
                }
                if tick_n % 4 == 0 {
                    let _ = ctx.db.lock().unwrap().upsert_download(d);
                }
                let _ = ctx.app.emit(EVENT_CHANGED, &*d);

                meter.look(now, total);
                let (lately, _) = meter.speed(LATELY);
                if all_busy {
                    (usual, crew) = (lately, set.len().max(1));
                } else {
                    // A small file can run out of pieces before it is at speed.
                    usual = usual.max(lately);
                }
                // Connections are free, because nothing is left to split, and
                // the download has dropped below half of its usual speed: it
                // is waiting for pieces on slow or silent connections. Free
                // ones fetch those too, and whoever has a piece first wins.
                if helping
                    && !all_busy
                    && set.len() < limit
                    && orphans.is_empty()
                    && first_err.is_none()
                    && !fail_cancel.is_cancelled()
                    && speed_ema < usual / 2.0
                {
                    for (piece, on_it) in held_up(&workers, usual / crew as f64) {
                        if set.len() >= limit {
                            break;
                        }
                        crate::diag::log(&format!(
                            "helping with a slow piece id={} left={} connections_on_it={on_it}",
                            d.id,
                            piece.left()
                        ));
                        let cell = Arc::new(piece.rest());
                        spawn_worker(&mut set, &mut workers, cell, Some((piece, on_it > 1)));
                    }
                }
            }
        }
    }

    // Final state sync from the table.
    let (segs, total) = snapshot_segments(&table);
    sync_progress(d, segs, total, 0.0);

    if ctx.cancel.is_cancelled() {
        // If the server can't resume, partial data is useless - start over next time.
        if !d.supports_ranges {
            for s in d.segment_states.iter_mut() {
                s.downloaded = 0;
            }
            d.downloaded_bytes = 0;
            d.progress = 0.0;
        }
        return Ok(false);
    }
    // Which connection met the web page doesn't matter to the user.
    let tidy = |e: String| {
        if e.ends_with(WEB_PAGE_ERROR) {
            crate::diag::log(&format!("web page instead of file host={host}"));
            WEB_PAGE_ERROR.to_string()
        } else {
            e
        }
    };
    if let Some(e) = first_err {
        return Err(tidy(e));
    }
    // Every connection ended but a range is missing, because a refused one was
    // never adopted: report the refusal rather than finalizing a file with a
    // hole in it.
    if splittable && unfinished_count(&table) > 0 {
        return Err(last_conn_err.map_or_else(|| "connections refused".into(), tidy));
    }

    // A no-range server may have served a different byte count than the
    // probe predicted (dynamic bodies); the bytes on disk are the real size.
    if !d.supports_ranges && total > 0 && d.size_bytes != total {
        d.size_bytes = total;
        d.progress = 100.0;
    }

    // 5. All segments done - move the temp file into place.
    d.status = DownloadStatus::Merging;
    let _ = ctx.app.emit(EVENT_CHANGED, &*d);
    let mut target = final_path(d);
    if target.exists() {
        target = dedupe_path(&target);
        if let Some(name) = target.file_name() {
            d.name = name.to_string_lossy().to_string();
        }
    }
    std::fs::rename(&tmp, &target).map_err(|e| format!("cannot finalize file: {e}"))?;
    if d.size_bytes == 0 {
        d.size_bytes = d.downloaded_bytes;
    }

    // Mark-of-the-Web: tag the file as internet-sourced so SmartScreen and
    // Defender apply the same scrutiny they would to a browser download.
    #[cfg(windows)]
    write_motw(&target, &d.url);

    Ok(true)
}

/// Mark-of-the-Web: tag a completed file as internet-sourced so SmartScreen
/// and Defender apply the same scrutiny they would to a browser download.
/// Only the origin goes into HostUrl - full URLs often carry signed auth
/// tokens in their query string, which shouldn't sit in an ADS next to the
/// file forever (browsers redact the same way).
#[cfg(windows)]
pub fn write_motw(target: &Path, url: &str) {
    let origin = reqwest::Url::parse(url)
        .ok()
        .map(|u| u.origin().ascii_serialization())
        .filter(|o| o != "null")
        .unwrap_or_else(|| "about:internet".into());
    let ads = format!("{}:Zone.Identifier", target.display());
    let content = format!("[ZoneTransfer]\r\nZoneId=3\r\nHostUrl={origin}/\r\n");
    let _ = std::fs::write(ads, content);
}

fn sync_progress(d: &mut Download, segs: Vec<Segment>, total: u64, speed: f64) {
    d.segment_states = segs;
    d.segments = (d.segment_states.len() as u32).max(1);
    d.downloaded_bytes = total;
    d.progress = if d.size_bytes > 0 {
        (total as f64 / d.size_bytes as f64 * 100.0).min(100.0)
    } else {
        0.0
    };
    d.speed_bytes_per_sec = speed as u64;
    d.eta_seconds = if speed > 1.0 && d.size_bytes > total {
        ((d.size_bytes - total) as f64 / speed) as u64
    } else {
        0
    };
    d.modified_at = now_millis();
}

struct ProbeResult {
    size: u64,
    supports_ranges: bool,
    file_name: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    content_type: Option<String>,
    /// The answer is a web page: a sign-in form, an error, an expired link.
    web_page: bool,
}

/// Shown on the download, so it says what to do next. The UI looks for
/// "web page" to offer "Paste a new address" (utils.ts).
const WEB_PAGE_ERROR: &str =
    "The link opened a web page, not the file. It may have expired, or the site may need you to sign in.";

/// Whether a download by this name should be a file rather than a web page.
/// Page types may really be pages, and a name with no extension says nothing.
fn expects_file(name: &str) -> bool {
    const PAGES: [&str; 11] = [
        "html", "htm", "xhtml", "shtml", "mhtml", "php", "asp", "aspx", "jsp", "do", "cgi",
    ];
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| !PAGES.contains(&e.to_ascii_lowercase().as_str()))
}

fn says_html(headers: &header::HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
        .is_some_and(|v| v == "text/html" || v == "application/xhtml+xml")
}

/// Whether content starts the way browsers recognise HTML (the WHATWG MIME
/// sniffing list, plus <meta> for redirect pages). The label alone proves
/// little: some servers send every file as text/html.
fn looks_like_html(start: &[u8]) -> bool {
    const TAGS: [&str; 18] = [
        "<!doctype html", "<html", "<head", "<script", "<iframe", "<h1", "<div", "<font",
        "<table", "<a", "<style", "<title", "<b", "<body", "<br", "<p", "<meta", "<!--",
    ];
    let start = start.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(start);
    let start = &start[..start.len().min(1024)];
    let text = String::from_utf8_lossy(start).to_ascii_lowercase();
    let text = text.trim_start();
    if text.starts_with("<?xml") {
        return text.contains("<html") || text.contains("<!doctype html");
    }
    TAGS.iter().any(|tag| {
        text.strip_prefix(tag).is_some_and(|rest| {
            *tag == "<!--" || rest.starts_with(|c: char| c.is_ascii_whitespace() || c == '>')
        })
    })
}

/// Reads the start of an answer labelled HTML to see whether it really is a
/// web page. Uses up the response's body.
async fn is_web_page(resp: &mut reqwest::Response) -> bool {
    if !says_html(resp.headers()) {
        return false;
    }
    let mut start = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), async {
        while start.len() < 1024 {
            match resp.chunk().await {
                Ok(Some(c)) => start.extend_from_slice(&c),
                _ => break,
            }
        }
    })
    .await;
    looks_like_html(&start)
}

/// Give downloads that arrived without a Referer (manual adds, direct URL
/// navigations) one matching the URL's origin. Some WAF configurations
/// (observed on Cloudflare) refuse ranged requests that carry no Referer,
/// so a bare header set would break both the probe and segmented transfer.
/// Which captured browser headers survive an address change.
///
/// They were collected for the old address, so moving to another host must
/// not hand that host's session cookies (or its Referer) to the new one:
/// both are dropped and the referer is rebuilt from the new URL. A same-host
/// swap - the usual case, a re-signed CDN link - keeps the browser context
/// that made the original download work. An address that will not parse is
/// treated as a different host, which is the cautious reading.
fn carry_headers(
    old_url: &str,
    new_url: &str,
    headers: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let old_host = host_of(old_url);
    if old_host.is_some() && old_host == host_of(new_url) {
        return headers;
    }
    headers
        .into_iter()
        .filter(|(k, _)| {
            !k.eq_ignore_ascii_case("cookie") && !k.eq_ignore_ascii_case("referer")
        })
        .collect()
}

/// How long a host's refused-connection limit is remembered (in memory
/// only, never saved): long enough to cover a batch of downloads from one
/// file host, short enough that a lifted limit is picked up again.
const HOST_CAP_TTL: Duration = Duration::from_secs(60 * 60);

static HOST_CAPS: std::sync::LazyLock<Mutex<HashMap<String, (usize, Instant)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Connections a host allowed when it last refused extra ones, if recent.
fn host_cap(host: &str) -> Option<usize> {
    if host.is_empty() {
        return None;
    }
    let mut caps = HOST_CAPS.lock().unwrap();
    match caps.get(host) {
        Some(&(n, at)) if at.elapsed() < HOST_CAP_TTL => Some(n),
        Some(_) => {
            caps.remove(host);
            None
        }
        None => None,
    }
}

fn remember_host_cap(host: &str, n: usize) {
    if !host.is_empty() {
        HOST_CAPS.lock().unwrap().insert(host.to_string(), (n.max(1), Instant::now()));
    }
}

/// Seconds form of `Retry-After`, clamped to 1-60 s so a hostile or
/// confused server can't park a connection for hours. The HTTP-date form is
/// rare on 503/429 and falls back to the normal backoff.
fn parse_retry_after(v: &str) -> Option<Duration> {
    v.trim().parse::<u64>().ok().map(|s| Duration::from_secs(s.clamp(1, 60)))
}

/// Sort key matching the queue's SQL order:
/// `COALESCE(queue_order, created_at) ASC, created_at ASC`.
fn queue_key(d: &Download) -> (i64, i64) {
    (d.queue_order.unwrap_or(d.created_at), d.created_at)
}

/// Lowercased host of a URL, or None if it will not parse.
fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_ascii_lowercase()))
}

fn ensure_referer(url: &str, headers: &mut Vec<(String, String)>) {
    if headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("referer"))
    {
        return;
    }
    if let Ok(u) = reqwest::Url::parse(url) {
        if let Some(host) = u.host_str() {
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            headers.push((
                "referer".to_string(),
                format!("{}://{host}{port}/", u.scheme()),
            ));
        }
    }
}

/// Apply browser-captured headers (Cookie, Referer, User-Agent). Invalid
/// names/values are skipped rather than failing the download; reqwest strips
/// sensitive headers itself if a redirect leaves the original host.
fn with_headers(
    mut req: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (k, v) in headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(k.as_bytes()),
            header::HeaderValue::from_str(v),
        ) {
            req = req.header(name, value);
        }
    }
    req
}

async fn probe_url(
    client: &reqwest::Client,
    url: &str,
    request_headers: &[(String, String)],
) -> Result<ProbeResult, String> {
    let mut resp = with_headers(client.get(url), request_headers)
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| format!("connection failed: {e}"))?;
    // Some WAFs refuse a ranged request they would serve plain. Retry without
    // Range once; range support then comes from Accept-Ranges instead of the
    // 206 (headers only - the body is never read, so no full transfer here).
    let mut via_plain_retry = false;
    if !resp.status().is_success() {
        let ranged_status = resp.status();
        match with_headers(client.get(url), request_headers).send().await {
            Ok(r) if r.status().is_success() => {
                resp = r;
                via_plain_retry = true;
            }
            _ => return Err(format!("server returned {ranged_status}")),
        }
    }
    let status = resp.status();
    let file_name = filename_from_headers(resp.headers());
    let header_str = |name: header::HeaderName| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
    };
    let etag = header_str(header::ETAG);
    let last_modified = header_str(header::LAST_MODIFIED);
    let content_type = header_str(header::CONTENT_TYPE);
    let labelled_html = says_html(resp.headers());
    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        // Content-Range: bytes 0-0/123456
        let size = resp
            .headers()
            .get(header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next())
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0);
        // One byte is too little to judge by, so ask for a few more.
        let web_page = labelled_html
            && match with_headers(client.get(url), request_headers)
                .header(header::RANGE, "bytes=0-1023")
                .send()
                .await
            {
                Ok(mut r) => r.status().is_success() && is_web_page(&mut r).await,
                Err(_) => false,
            };
        Ok(ProbeResult {
            size,
            supports_ranges: size > 0,
            file_name,
            etag,
            last_modified,
            content_type,
            web_page,
        })
    } else {
        let size = resp.content_length().unwrap_or(0);
        // On the plain retry the server never saw our Range header, so its
        // Accept-Ranges claim is the only signal. A 200 to the ranged probe,
        // by contrast, is the server demonstrating it ignores Range - don't
        // trust Accept-Ranges there.
        let supports_ranges = via_plain_retry
            && size > 0
            && resp
                .headers()
                .get(header::ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.eq_ignore_ascii_case("bytes"));
        let web_page = is_web_page(&mut resp).await;
        Ok(ProbeResult {
            size,
            supports_ranges,
            file_name,
            etag,
            last_modified,
            content_type,
            web_page,
        })
    }
}

/// Map a Content-Type to a filename extension. Returns None for generic or
/// unrecognizable types (octet-stream and friends).
fn ext_for_content_type(ct: &str) -> Option<String> {
    let essence = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let (kind, sub) = essence.split_once('/')?;
    let mapped = match (kind, sub) {
        (_, "octet-stream") => return None,
        ("video", "x-matroska" | "matroska") => "mkv",
        ("video", "quicktime") => "mov",
        ("video", "x-msvideo") => "avi",
        ("audio", "mpeg") => "mp3",
        ("audio", "x-wav") => "wav",
        ("image", "jpeg") => "jpg",
        ("image", "svg+xml") => "svg",
        ("text", "plain") => "txt",
        ("text", "html") => "html",
        ("application", "x-msdownload" | "x-msdos-program") => "exe",
        ("application", "x-7z-compressed") => "7z",
        ("application", "vnd.rar" | "x-rar-compressed") => "rar",
        ("application", "gzip" | "x-gzip") => "gz",
        ("application", "x-tar") => "tar",
        ("application", "x-iso9660-image") => "iso",
        // mp4, mkv, webm, zip, pdf, png, json, … already look like extensions.
        _ => sub,
    };
    if !mapped.is_empty() && mapped.len() <= 5 && mapped.chars().all(|c| c.is_ascii_alphanumeric())
    {
        Some(mapped.to_string())
    } else {
        None
    }
}

/// Live byte range owned by one connection. `end` is atomic because the
/// monitor shrinks it when donating the tail of a slow segment to a freed
/// connection (re-splitting); the owning worker re-reads it every chunk.
struct SegCell {
    start: u64,
    end: AtomicU64,
    downloaded: AtomicU64,
}

impl SegCell {
    /// Bytes still missing.
    fn left(&self) -> u64 {
        let next = self.start + self.downloaded.load(Ordering::Relaxed);
        self.end.load(Ordering::Relaxed).saturating_add(1).saturating_sub(next)
    }

    /// The part still missing, as a cell of its own.
    fn rest(&self) -> SegCell {
        SegCell {
            start: self.start + self.downloaded.load(Ordering::Relaxed),
            end: AtomicU64::new(self.end.load(Ordering::Relaxed)),
            downloaded: AtomicU64::new(0),
        }
    }

    /// Record that its first `on_disk` bytes have reached the file.
    ///
    /// Never more than its length: a re-split can move the end below bytes
    /// already written, and the segment that took over the tail counts those.
    /// Never less than before: with two connections on one piece, the one
    /// that is behind reports as well.
    fn publish(&self, on_disk: u64) {
        let len = self.end.load(Ordering::Relaxed).saturating_add(1).saturating_sub(self.start);
        let _ = self
            .downloaded
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |before| {
                Some(before.max(on_disk).min(len))
            });
    }
}

type SegTable = Arc<Mutex<Vec<Arc<SegCell>>>>;

/// Measures speed from the progress at the last few looks, oldest first.
struct Meter(VecDeque<(Instant, u64)>);

/// How far back a meter remembers.
const LOOK_BACK: Duration = Duration::from_secs(60);

/// What counts as lately for the speed of a whole download: long enough to
/// even out, short enough to notice that the line has become slower.
const LATELY: Duration = Duration::from_secs(5);

impl Meter {
    fn new(bytes: u64) -> Self {
        Meter(VecDeque::from([(Instant::now(), bytes)]))
    }

    fn look(&mut self, now: Instant, bytes: u64) {
        self.0.push_back((now, bytes));
        while now.duration_since(self.0[0].0) > LOOK_BACK {
            self.0.pop_front();
        }
    }

    /// Bytes per second over the last `span`, and the time that was really
    /// looked at: less than `span` while the meter is new.
    fn speed(&self, span: Duration) -> (f64, Duration) {
        let (now, bytes) = self.0[self.0.len() - 1];
        let past = self.0.iter().rev().find(|(t, _)| now.duration_since(*t) >= span);
        let (since, before) = *past.unwrap_or(&self.0[0]);
        let over = now.duration_since(since);
        let gained = bytes.saturating_sub(before) as f64;
        (gained / over.as_secs_f64().max(0.001), over)
    }
}

/// A running connection, as the monitor sees it.
struct Worker {
    /// What it fetches. A helper has a cell of its own, outside the table.
    cell: Arc<SegCell>,
    /// Set on a helper: the piece it fetches a second time, because the
    /// connection that has it is slow.
    helps: Option<Arc<SegCell>>,
    stop: CancellationToken,
    meter: Meter,
}

/// A connection is judged by its speed over at least this long...
const SPEED_WINDOW: Duration = Duration::from_secs(2);

/// ...and over the time in which it should have received this many bytes. Data
/// comes in chunks of up to 16 KB, which are seconds apart at a low speed.
const SPEED_SAMPLE: f64 = 128.0 * 1024.0;

/// Connections that may be busy with the same piece, helpers included.
const MAX_ON_ONE_PIECE: usize = 3;

impl Worker {
    fn new(cell: Arc<SegCell>, helps: Option<Arc<SegCell>>, stop: CancellationToken) -> Self {
        let meter = Meter::new(cell.downloaded.load(Ordering::Relaxed));
        Worker { cell, helps, stop, meter }
    }

    /// The piece of the file it works on: a cell from the table.
    fn piece(&self) -> &Arc<SegCell> {
        self.helps.as_ref().unwrap_or(&self.cell)
    }

    fn is_on(&self, piece: &Arc<SegCell>) -> bool {
        Arc::ptr_eq(self.piece(), piece)
    }

    /// Count what a helper has fetched as progress of the piece. It started
    /// where that progress stood, so there is no gap in between.
    fn credit(&self) {
        if let Some(piece) = &self.helps {
            let fetched = self.cell.downloaded.load(Ordering::Relaxed);
            piece.publish(self.cell.start - piece.start + fetched);
        }
    }

    fn look(&mut self, now: Instant) {
        self.meter.look(now, self.cell.downloaded.load(Ordering::Relaxed));
    }

    /// Below half the usual speed, and more than two seconds from done. False
    /// while it is too new to tell.
    fn is_slow(&self, usual: f64) -> bool {
        let enough = SPEED_WINDOW.max(Duration::from_secs_f64(SPEED_SAMPLE / usual.max(1.0)));
        let (speed, watched) = self.meter.speed(enough);
        watched >= enough && speed < usual / 2.0 && self.cell.left() as f64 > speed * 2.0
    }
}

/// The pieces that keep a download waiting, longest wait ahead first: every
/// connection on them is slow or silent. With the number of those. Only pieces
/// too small to split, so there is never much to fetch twice.
fn held_up(workers: &HashMap<usize, Worker>, usual: f64) -> Vec<(Arc<SegCell>, usize)> {
    let mut pieces: Vec<(Arc<SegCell>, usize)> = workers
        .values()
        .filter(|w| w.helps.is_none() && w.cell.left() < 2 * MIN_SEGMENT_BYTES)
        .filter_map(|w| {
            let on_it: Vec<&Worker> = workers.values().filter(|o| o.is_on(&w.cell)).collect();
            let stuck = on_it.len() < MAX_ON_ONE_PIECE && on_it.iter().all(|o| o.is_slow(usual));
            stuck.then(|| (w.cell.clone(), on_it.len()))
        })
        .collect();
    pieces.sort_by_key(|(piece, _)| std::cmp::Reverse(piece.left()));
    pieces
}

/// What the connections of one download know about each other.
struct Siblings {
    /// How many are running.
    live: AtomicUsize,
    /// Chunks of data that all of them together have received.
    chunks: AtomicU64,
}

/// A connection that is silent for this long while others receive data has a
/// problem of its own, and a new one is tried. Doubles with every silent try
/// in a row: some servers need long to reach a far part of a file.
const SILENT_LIMIT: Duration = Duration::from_secs(10);

/// When all of them are silent it is the network or a busy server, which a new
/// connection wouldn't change. A download that stops halfway gets this long.
const STALL_LIMIT: Duration = Duration::from_secs(60);

impl Siblings {
    fn new() -> Self {
        Siblings {
            live: AtomicUsize::new(0),
            chunks: AtomicU64::new(0),
        }
    }

    fn received(&self) {
        self.chunks.fetch_add(1, Ordering::Relaxed);
    }

    /// Waits for `answer`, but not on a connection that went silent: None once
    /// the others have received data for as long as `patience`, and after
    /// `at_most` anyway.
    ///
    /// Time counts only while they get a chunk each, on average. When many
    /// connections share a slow line, a healthy one waits long for its turn,
    /// and replacing it would throw away the chunk that is on its way.
    async fn unless_silent<T>(
        &self,
        answer: impl Future<Output = T>,
        patience: Duration,
        at_most: Option<Duration>,
    ) -> Option<T> {
        const LOOKS: u32 = 10;
        let since = Instant::now();
        let mut chunks = self.chunks.load(Ordering::Relaxed);
        let mut silent_looks = 0;
        tokio::pin!(answer);
        loop {
            tokio::select! {
                biased;
                a = &mut answer => return Some(a),
                _ = tokio::time::sleep(patience / LOOKS) => {}
            }
            let before = std::mem::replace(&mut chunks, self.chunks.load(Ordering::Relaxed));
            if chunks - before >= self.live.load(Ordering::SeqCst) as u64 {
                silent_looks += 1;
            }
            if silent_looks == LOOKS || at_most.is_some_and(|m| since.elapsed() >= m) {
                return None;
            }
        }
    }
}

/// Hard cap on how many segments a download may fan out to over its
/// lifetime - bounds the persisted layout and the UI. Re-splitting stops on
/// its own long before this (remainders drop under 2×MIN_SEGMENT_BYTES).
const MAX_TOTAL_SEGMENTS: usize = 128;

/// A segment error that is about this one connection (the server refused it,
/// throttled it to a stall, or dropped it), as opposed to the disk or a
/// protocol problem that would fail every connection the same way. Connection
/// errors carry download_segment's "segment N: " prefix; of those, a failed
/// flush is the disk and an ignored Range header is the server for everyone.
/// A server's explicit "too many connections / come back later" answer, as
/// opposed to a connection that dropped or stalled on the way.
fn is_refusal(e: &str) -> bool {
    e.contains("503 Service Unavailable") || e.contains("429 Too Many Requests")
}

fn is_connection_error(e: &str) -> bool {
    e.starts_with("segment ") && !e.contains("flush failed") && !e.contains("ignored range")
}

fn unfinished_count(table: &SegTable) -> usize {
    table
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.start + c.downloaded.load(Ordering::Relaxed) <= c.end.load(Ordering::Relaxed))
        .count()
}

/// Consistent copy of the layout (for persistence/UI) plus the byte total.
fn snapshot_segments(table: &SegTable) -> (Vec<Segment>, u64) {
    let mut segs: Vec<Segment> = table
        .lock()
        .unwrap()
        .iter()
        .map(|c| Segment {
            start: c.start,
            end: c.end.load(Ordering::Relaxed),
            downloaded: c.downloaded.load(Ordering::Relaxed),
        })
        .collect();
    segs.sort_by_key(|s| s.start);
    let total = segs.iter().map(|s| s.downloaded).sum();
    (segs, total)
}

/// Split the unfinished segment with the most bytes left and hand its second
/// half to a new connection. Returns None when nothing is worth splitting:
/// every remainder is under 2×MIN_SEGMENT_BYTES (both halves must stay
/// useful) or the table hit its cap.
///
/// Only the monitor task splits, so a donor's `end` moves once at a time.
/// The split point sits ≥ MIN_SEGMENT_BYTES ahead of the donor's position at
/// selection time and there is no await between the load and the store, so
/// the donor cannot cross it mid-split; even a pathological overlap would
/// only rewrite identical bytes (both sides fetch the same validated URL).
fn try_split(table: &SegTable) -> Option<Arc<SegCell>> {
    let mut table = table.lock().unwrap();
    if table.len() >= MAX_TOTAL_SEGMENTS {
        return None;
    }
    let mut best: Option<(usize, u64)> = None;
    for (i, c) in table.iter().enumerate() {
        let end = c.end.load(Ordering::Relaxed);
        let pos = c.start + c.downloaded.load(Ordering::Relaxed);
        if pos > end {
            continue; // finished
        }
        let remaining = end - pos + 1;
        if remaining >= 2 * MIN_SEGMENT_BYTES && best.map_or(true, |(_, r)| remaining > r) {
            best = Some((i, remaining));
        }
    }
    let (i, _) = best?;
    let donor = &table[i];
    let end = donor.end.load(Ordering::Relaxed);
    let pos = donor.start + donor.downloaded.load(Ordering::Relaxed);
    let remaining = (end + 1).saturating_sub(pos);
    if remaining < 2 * MIN_SEGMENT_BYTES {
        return None;
    }
    // `downloaded` can trail the worker's buffered write position by up to
    // WRITE_BUFFER_BYTES, and each half here is at least MIN_SEGMENT_BYTES
    // (the same size), so the split point never lands behind bytes the donor
    // has already written.
    let mid = pos + remaining / 2;
    donor.end.store(mid - 1, Ordering::Relaxed);
    let cell = Arc::new(SegCell {
        start: mid,
        end: AtomicU64::new(end),
        downloaded: AtomicU64::new(0),
    });
    table.push(cell.clone());
    Some(cell)
}

fn plan_segments(size: u64, supports_ranges: bool, wanted: u32) -> Vec<Segment> {
    if !supports_ranges || size == 0 {
        return vec![Segment {
            start: 0,
            end: if size > 0 { size - 1 } else { 0 },
            downloaded: 0,
        }];
    }
    let max_by_size = (size / MIN_SEGMENT_BYTES).max(1);
    let n = (wanted as u64).clamp(1, 32).min(max_by_size);
    let chunk = size / n;
    (0..n)
        .map(|i| {
            let start = i * chunk;
            let end = if i == n - 1 { size - 1 } else { (i + 1) * chunk - 1 };
            Segment {
                start,
                end,
                downloaded: 0,
            }
        })
        .collect()
}

/// Flush buffered bytes to the file and publish the new resumable offset.
///
/// `cell.downloaded` is the resume cursor, and the saved segment layout is
/// built from it, so it must only cover bytes that actually reached the file.
/// Counting a buffered write would let a hard kill (or a short-lived write
/// error) leave a hole that the next resume skips over.
async fn flush_segment<W: AsyncWrite + Unpin>(
    file: &mut BufWriter<W>,
    cell: &SegCell,
    durable: &mut u64,
    written: u64,
    index: usize,
) -> Result<(), String> {
    file.flush()
        .await
        .map_err(|e| format!("segment {index}: flush failed: {e}"))?;
    *durable = written;
    cell.publish(written);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn download_segment(
    clients: Arc<Clients>,
    host: String,
    url: String,
    tmp: PathBuf,
    cell: Arc<SegCell>,
    index: usize,
    limiter: Arc<RateLimiter>,
    task_limiter: Arc<RateLimiter>,
    token: CancellationToken,
    supports_ranges: bool,
    // The name says this is a file, so a web page can't be it.
    wants_file: bool,
    if_range: Option<String>,
    request_headers: Arc<Vec<(String, String)>>,
    siblings: Arc<Siblings>,
    // Start on a new connection, not on one that is free.
    fresh: bool,
) -> Result<(), String> {
    // The owned range can shrink while this runs (re-splitting donates this
    // segment's tail to a freed connection), so the target length is re-read
    // from the cell every chunk rather than captured once.
    let ranged_target = || (cell.end.load(Ordering::Relaxed) + 1).saturating_sub(cell.start);
    // A no-range body's target comes from that response's own Content-Length
    // instead (set after send; None = a clean EOF is the completion signal).
    let mut body_expected: Option<u64> = None;

    let mut done = cell.downloaded.load(Ordering::Relaxed);
    // Bytes confirmed on disk; `done` may be ahead while they sit in BufWriter.
    let mut durable = done;
    let mut last_flush = Instant::now();
    if supports_ranges && done >= ranged_target() {
        return Ok(());
    }

    // This connection's own client: see `Clients`.
    let mut client = if fresh { clients.fresh()? } else { clients.take(&host)? };
    let mut attempts: u32 = 0;
    let patience = |attempts: u32| {
        (SILENT_LIMIT * 2u32.pow(attempts.saturating_sub(1).min(3))).min(STALL_LIMIT)
    };
    // Set when a 503/429 said how long to wait; replaces the backoff once.
    let mut server_wait: Option<Duration> = None;
    'attempt: loop {
        if token.is_cancelled() {
            return Ok(());
        }
        // A split may have shrunk this range to what's already written while
        // we were retrying; asking for bytes={start+done}-{end} would then be
        // an empty (416) range (#69).
        if supports_ranges && done >= ranged_target() {
            return Ok(());
        }
        if attempts > 0 {
            tokio::select! {
                _ = token.cancelled() => return Ok(()),
                _ = tokio::time::sleep(server_wait.take().unwrap_or_else(|| {
                    Duration::from_secs(2u64.pow(attempts.min(4)))
                })) => {}
            }
        }
        attempts += 1;

        let mut req = with_headers(client.get(&url), &request_headers);
        if supports_ranges {
            req = req.header(
                header::RANGE,
                format!(
                    "bytes={}-{}",
                    cell.start + done,
                    cell.end.load(Ordering::Relaxed)
                ),
            );
            if let Some(v) = &if_range {
                req = req.header(header::IF_RANGE, v);
            }
        } else if done > 0 {
            // Can't resume mid-stream on a no-range server: start over.
            done = 0;
            durable = 0;
            cell.downloaded.store(0, Ordering::Relaxed);
        }

        let resp = tokio::select! {
            _ = token.cancelled() => return Ok(()),
            r = siblings.unless_silent(req.send(), patience(attempts), None) => r,
        };
        let Some(resp) = resp else {
            crate::diag::log(&format!("no answer, trying a new connection host={host}"));
            client = clients.fresh()?;
            if attempts >= 4 {
                return Err(format!("segment {index}: connection stalled"));
            }
            continue 'attempt;
        };
        if let Ok(r) = &resp {
            let s = r.status();
            if s == reqwest::StatusCode::SERVICE_UNAVAILABLE
                || s == reqwest::StatusCode::TOO_MANY_REQUESTS
            {
                // Refused while other connections are downloading: the host
                // caps connections (#74). Retire now so the monitor learns
                // the limit, rather than knocking until a slot frees up.
                if supports_ranges && siblings.live.load(Ordering::SeqCst) > 1 {
                    return Err(format!("segment {index}: connection refused ({s})"));
                }
                server_wait = r
                    .headers()
                    .get(header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_retry_after);
            }
        }
        let mut resp = match resp.and_then(|r| r.error_for_status()) {
            Ok(r) => r,
            Err(e) => {
                if attempts >= 4 {
                    return Err(format!("segment {index}: {e}"));
                }
                continue 'attempt;
            }
        };
        if supports_ranges && resp.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            // Counts as a refused connection: some file hosts answer one
            // connection too many with a page, and the others can carry on.
            if wants_file && is_web_page(&mut resp).await {
                return Err(format!("segment {index}: {WEB_PAGE_ERROR}"));
            }
            return Err(format!("segment {index}: server ignored range request"));
        }
        if !supports_ranges {
            // A no-range server can serve a body that differs from the probe's
            // (the probe carried a Range header some servers vary on). This
            // response's own Content-Length is the real target; without one,
            // EOF is the completion signal - hyper errors on premature close,
            // so a clean EOF genuinely means the body is complete.
            body_expected = resp.content_length().filter(|cl| *cl > 0);
        }
        // Without ranges nothing but the content tells a page from the file.
        let mut check_page = !supports_ranges && wants_file && says_html(resp.headers());

        let file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&tmp)
            .await
            .map_err(|e| format!("cannot open file: {e}"))?;
        let mut file = BufWriter::with_capacity(WRITE_BUFFER_BYTES, file);
        file.seek(SeekFrom::Start(cell.start + done))
            .await
            .map_err(|e| e.to_string())?;

        loop {
            let chunk = tokio::select! {
                _ = token.cancelled() => {
                    flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                    return Ok(());
                }
                c = siblings.unless_silent(resp.chunk(), patience(attempts), Some(STALL_LIMIT)) => c,
            };
            let chunk = match chunk {
                None => {
                    // Gone silent - retry from the current offset. Flush
                    // first so the retry request starts at bytes we kept.
                    crate::diag::log(&format!("silent, trying a new connection host={host}"));
                    flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                    // Over HTTP/2 the retry would go out on the silent
                    // connection again; a fresh client opens a new one.
                    client = clients.fresh()?;
                    if attempts >= 4 {
                        return Err(format!("segment {index}: connection stalled"));
                    }
                    continue 'attempt;
                }
                Some(Err(e)) => {
                    flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                    if attempts >= 4 {
                        return Err(format!("segment {index}: {e}"));
                    }
                    continue 'attempt;
                }
                Some(Ok(c)) => c,
            };
            match chunk {
                Some(bytes) => {
                    siblings.received();
                    if std::mem::take(&mut check_page) && looks_like_html(&bytes) {
                        return Err(format!("segment {index}: {WEB_PAGE_ERROR}"));
                    }
                    limiter.acquire(bytes.len() as u64, &token).await;
                    task_limiter.acquire(bytes.len() as u64, &token).await;
                    let expected = if supports_ranges {
                        Some(ranged_target())
                    } else {
                        body_expected
                    };
                    // Never write past our range - the boundary may have
                    // moved closer since the request went out (re-splitting),
                    // and sloppy servers overshoot.
                    let bytes = if let Some(exp) = expected {
                        if done >= exp {
                            flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                            break 'attempt;
                        }
                        let remaining = exp - done;
                        if (bytes.len() as u64) > remaining {
                            bytes.slice(0..remaining as usize)
                        } else {
                            bytes
                        }
                    } else {
                        bytes
                    };
                    if bytes.is_empty() {
                        continue;
                    }
                    file.write_all(&bytes)
                        .await
                        .map_err(|e| format!("write failed: {e}"))?;
                    done += bytes.len() as u64;
                    // Batching is worth it only until the buffer fills or the
                    // UI has waited a beat: flushing here keeps the saved
                    // resume point within one buffer of what the user sees.
                    if done - durable >= WRITE_BUFFER_BYTES as u64
                        || last_flush.elapsed() >= FLUSH_INTERVAL
                    {
                        flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                        last_flush = Instant::now();
                    }
                    // Data is flowing again - only consecutive dead attempts
                    // should count toward the retry limit, or multi-hour
                    // downloads die from a handful of scattered hiccups.
                    attempts = 0;
                    let expected = if supports_ranges {
                        Some(ranged_target())
                    } else {
                        body_expected
                    };
                    if let Some(exp) = expected {
                        if done >= exp {
                            flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                            if !supports_ranges {
                                // Preallocation used the probe's size; cut
                                // any stale tail past the real body.
                                let _ = file.get_mut().set_len(done).await;
                            }
                            break 'attempt;
                        }
                    }
                }
                None => {
                    flush_segment(&mut file, &cell, &mut durable, done, index).await?;
                    let expected = if supports_ranges {
                        Some(ranged_target())
                    } else {
                        body_expected
                    };
                    match expected {
                        Some(exp) if done < exp => {
                            if attempts >= 4 {
                                return Err(format!("segment {index}: connection closed early"));
                            }
                            continue 'attempt;
                        }
                        _ => {
                            if !supports_ranges {
                                let _ = file.get_mut().set_len(done).await;
                            }
                            break 'attempt;
                        }
                    }
                }
            }
        }
    }
    // It ended well, so the next connection to this host can carry on with
    // it. Not after a pause: people pause a download that hangs, and resuming
    // on the connection that hung would not help.
    clients.give_back(&host, client);
    Ok(())
}

// ---------- rate limiter ----------

pub struct RateLimiter {
    limit_bps: AtomicU64,
    state: tokio::sync::Mutex<LimiterState>,
}

struct LimiterState {
    tokens: f64,
    last: Instant,
}

impl RateLimiter {
    fn new(limit_bps: u64) -> Self {
        RateLimiter {
            limit_bps: AtomicU64::new(limit_bps),
            state: tokio::sync::Mutex::new(LimiterState {
                tokens: 0.0,
                last: Instant::now(),
            }),
        }
    }

    fn set_limit(&self, limit_bps: u64) {
        self.limit_bps.store(limit_bps, Ordering::Relaxed);
    }

    async fn acquire(&self, n: u64, token: &CancellationToken) {
        loop {
            let limit = self.limit_bps.load(Ordering::Relaxed);
            if limit == 0 {
                return;
            }
            {
                let mut st = self.state.lock().await;
                let now = Instant::now();
                let dt = now.duration_since(st.last).as_secs_f64();
                st.last = now;
                // Cap the bucket at one second of budget to avoid bursts.
                st.tokens = (st.tokens + dt * limit as f64).min(limit as f64);
                if st.tokens >= n as f64 {
                    st.tokens -= n as f64;
                    return;
                }
            }
            tokio::select! {
                _ = token.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
            }
        }
    }
}

// ---------- path & name helpers ----------

/// The download's folder is reachable but its file is not there.
fn file_is_missing(d: &Download) -> bool {
    !d.save_path.trim().is_empty() && Path::new(&d.save_path).is_dir() && !final_path(d).exists()
}

pub fn final_path(d: &Download) -> PathBuf {
    Path::new(&d.save_path).join(&d.name)
}

/// Mark the temp file sparse before it is sized (#52). NTFS otherwise zero-
/// fills everything below a write past the data written so far, inside that
/// one write call: the connection starting near the end of a 20 GB file
/// blocks for minutes on a hard drive, and the blocked write holds up pause
/// and even Task Manager's End task. Sparse files skip the zero-fill.
/// Best effort: on a file system without sparse support it just stays slow.
/// (Linux file systems already leave the gap unwritten.)
#[cfg(windows)]
fn mark_sparse(file: &std::fs::File) {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows::Win32::System::IO::DeviceIoControl;
    let mut returned = 0u32;
    // SAFETY: a valid open handle and no in/out buffers (the default
    // FILE_SET_SPARSE_BUFFER means "make sparse").
    let _ = unsafe {
        DeviceIoControl(
            HANDLE(file.as_raw_handle()),
            FSCTL_SET_SPARSE,
            None,
            0,
            None,
            0,
            Some(&mut returned),
            None,
        )
    };
}

#[cfg(not(windows))]
fn mark_sparse(_file: &std::fs::File) {}

pub fn temp_path(d: &Download) -> PathBuf {
    Path::new(&d.save_path).join(format!("{}{}", d.name, TEMP_SUFFIX))
}

fn dedupe_path(path: &Path) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".into());
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    for i in 1..1000 {
        let candidate = dir.join(format!("{stem} ({i}){ext}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{stem} ({}){ext}", uuid::Uuid::new_v4()))
}

/// Invisible characters that reorder or hide text. A right-to-left override
/// makes "invoice\u{202E}fdp.exe" read as "invoiceexe.pdf". The zero-width
/// joiners (U+200C/D) stay: Persian and emoji names need them.
fn is_deceptive_char(c: char) -> bool {
    matches!(
        c,
        '\u{7F}'..='\u{9F}'
            | '\u{061C}'
            | '\u{200B}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
    )
}

/// Files Windows Explorer acts on just by listing their folder: it loads
/// the icon or target they name, which can send the user's login hash to a
/// remote server. Browsers save these with ".download" appended too.
fn is_shell_active(name: &str) -> bool {
    const EXTENSIONS: [&str; 6] =
        ["lnk", "url", "scf", "local", "library-ms", "searchconnector-ms"];
    if name.eq_ignore_ascii_case("desktop.ini") {
        return true;
    }
    let Some((_, ext)) = name.rsplit_once('.') else {
        return false;
    };
    // "name.{CLSID}" turns a file into a shell object.
    EXTENSIONS.iter().any(|e| ext.eq_ignore_ascii_case(e))
        || (ext.starts_with('{') && ext.ends_with('}'))
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .filter(|c| !is_deceptive_char(*c))
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect();
    // Dots and spaces together: Windows drops both from the end of a name, so
    // "a.lnk ." would otherwise slip past the check below and land as "a.lnk".
    let mut cleaned = cleaned
        .trim_matches(|c: char| c == '.' || c.is_whitespace())
        .to_string();
    if cfg!(windows) && is_shell_active(&cleaned) {
        cleaned.push_str(".download");
    }
    // Windows reserved device names (CON, NUL, COM1…) are special even with
    // an extension ("CON.txt"); prefix rather than fight the Win32 namespace.
    const RESERVED: [&str; 22] = [
        "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
        "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    ];
    let stem = cleaned.split('.').next().unwrap_or("").trim();
    if RESERVED.iter().any(|r| stem.eq_ignore_ascii_case(r)) {
        cleaned = format!("_{cleaned}");
    }
    if cleaned.chars().count() > MAX_NAME_CHARS {
        let ext = Path::new(&cleaned)
            .extension()
            .map(|e| e.to_string_lossy().to_string())
            .filter(|e| e.chars().count() <= 12)
            .map(|e| format!(".{e}"))
            .unwrap_or_default();
        let stem: String = cleaned
            .chars()
            .take(MAX_NAME_CHARS - ext.chars().count())
            .collect();
        cleaned = format!("{}{ext}", stem.trim_end_matches(['.', ' ']));
    }
    if cleaned.is_empty() {
        "download".into()
    } else {
        cleaned
    }
}

fn filename_from_url(url: &str) -> String {
    let no_query = url.split(['?', '#']).next().unwrap_or(url);
    // "https://example.com" has no path, so its last piece is the site itself.
    let path = no_query.split_once("://").map_or(no_query, |(_, rest)| {
        rest.split_once('/').map_or("", |(_, path)| path)
    });
    let last = path.rsplit('/').next().unwrap_or("");
    let decoded = percent_decode(last);
    let name = sanitize_filename(&decoded);
    if name == "download" || name.is_empty() {
        "download".into()
    } else {
        name
    }
}

fn filename_from_headers(headers: &header::HeaderMap) -> Option<String> {
    let cd = headers.get(header::CONTENT_DISPOSITION)?.to_str().ok()?;
    // filename*=UTF-8''encoded takes priority over filename="plain"
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename*=") {
            let rest = rest.trim_matches('"');
            let encoded = rest.splitn(2, "''").nth(1).unwrap_or(rest);
            let decoded = percent_decode(encoded);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        }
    }
    for part in cd.split(';') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("filename=") {
            let name = rest.trim_matches('"').trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h = (bytes[i + 1] as char).to_digit(16);
            let l = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (h, l) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_name_or_no_extension_may_be_a_page() {
        for n in ["a.zip", "Setup.EXE", "README.md", "x.tar.gz", "clip.mp4"] {
            assert!(expects_file(n), "{n}");
        }
        for n in ["index.html", "a.HTM", "get.php", "download", "", ".hidden"] {
            assert!(!expects_file(n), "{n}");
        }
    }

    #[test]
    fn html_is_recognised_by_its_start() {
        for s in [
            "<!DOCTYPE html><html>",
            "\r\n  <html lang=\"en\">",
            "\u{feff}<!doctype HTML>",
            "<!-- login --><html>",
            "<br />\n<b>Warning</b>",
            "<meta http-equiv=\"refresh\">",
            "<?xml version=\"1.0\"?><!DOCTYPE html PUBLIC>",
        ] {
            assert!(looks_like_html(s.as_bytes()), "{s}");
        }
        for s in [
            &b"PK\x03\x04\x14\x00"[..],
            b"MZ\x90\x00",
            b"%PDF-1.7",
            b"",
            b"plain text <html>",
            b"<svg xmlns=\"http://www.w3.org/2000/svg\">",
            b"<?xml version=\"1.0\"?><rss>",
            b"<binary",
        ] {
            assert!(!looks_like_html(s), "{s:?}");
        }
    }

    /// One answer per path, one connection per request.
    async fn page_server() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_ascii_lowercase();
                let path = req.split(' ').nth(1).unwrap_or("").to_string();
                const PAGE: &str = "<!DOCTYPE html><title>Sign in</title>";
                let (kind, body) = match path.as_str() {
                    "/expired.zip" | "/static.zip" => ("text/html; charset=utf-8", PAGE),
                    "/mislabelled.zip" => ("text/html", "PK\u{3}\u{4}not a page"),
                    _ => ("application/zip", "PK\u{3}\u{4}zip"),
                };
                // "/static.zip" is a page served by a host that knows ranges.
                let one_byte = req.contains("range: bytes=0-0");
                let head = if path == "/static.zip" && req.contains("range:") {
                    let len = if one_byte { 1 } else { body.len() };
                    format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-{}/{}\r\nContent-Length: {len}\r\n",
                        len - 1,
                        body.len()
                    )
                } else {
                    format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n", body.len())
                };
                let body = if path == "/static.zip" && one_byte { &body[..1] } else { body };
                let _ = s
                    .write_all(
                        format!("{head}Content-Type: {kind}\r\nConnection: close\r\n\r\n{body}")
                            .as_bytes(),
                    )
                    .await;
            }
        });
        base
    }

    #[tokio::test]
    async fn the_probe_tells_a_page_from_a_mislabelled_file() {
        let base = page_server().await;
        let client = reqwest::Client::new();
        for (path, page) in [
            ("expired.zip", true),
            ("static.zip", true),
            ("mislabelled.zip", false),
            ("real.zip", false),
        ] {
            let p = probe_url(&client, &format!("{base}/{path}"), &[]).await.unwrap();
            assert_eq!(p.web_page, page, "{path}");
        }
    }

    /// Answers every request with one byte, keeps connections open, and counts
    /// them.
    async fn one_byte_server() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/f.bin", l.local_addr().unwrap());
        let opened = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let count = opened.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    while s.read(&mut buf).await.is_ok_and(|n| n > 0) {
                        let _ = s
                            .write_all(
                                b"HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 0-0/9\r\n\
                                  Content-Length: 1\r\n\r\nx",
                            )
                            .await;
                    }
                });
            }
        });
        (url, opened)
    }

    #[tokio::test]
    async fn the_next_connection_to_a_host_carries_on_with_the_last_one() {
        let (url, opened) = one_byte_server().await;
        let clients = Clients::new("").unwrap();
        for _ in 0..3 {
            assert_eq!(clients.probe(&url, &[]).await.unwrap().size, 9);
            // The connection is free again a moment after the answer.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(opened.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_client_is_only_kept_for_its_own_host() {
        let clients = Clients::new("").unwrap();
        let hosts = || -> Vec<String> {
            clients.idle.lock().unwrap().iter().map(|(h, _)| h.clone()).collect()
        };
        clients.give_back("a.com", clients.fresh().unwrap());
        clients.give_back("b.com", clients.fresh().unwrap());
        clients.take("c.com").unwrap();
        assert_eq!(hosts(), ["a.com", "b.com"]);
        clients.take("a.com").unwrap();
        assert_eq!(hosts(), ["b.com"]);
        // The oldest makes room.
        for _ in 0..MAX_IDLE_CLIENTS {
            clients.give_back("c.com", clients.fresh().unwrap());
        }
        assert_eq!(hosts(), vec!["c.com"; MAX_IDLE_CLIENTS]);
    }

    #[test]
    fn a_web_page_is_not_retried_and_only_costs_its_own_connection() {
        assert!(!is_retryable(WEB_PAGE_ERROR));
        assert!(is_connection_error(&format!("segment 3: {WEB_PAGE_ERROR}")));
        assert!(!is_refusal(WEB_PAGE_ERROR));
    }

    fn resumable(size: u64, etag: Option<&str>, date: Option<&str>) -> Download {
        Download {
            id: "id".into(),
            name: "f.bin".into(),
            url: "https://example.com/f.bin".into(),
            file_type: "other".into(),
            size_bytes: size,
            downloaded_bytes: size / 4,
            progress: 25.0,
            speed_bytes_per_sec: 0,
            eta_seconds: 0,
            status: DownloadStatus::Downloading,
            segments: 8,
            modified_at: 0,
            save_path: String::new(),
            supports_ranges: true,
            error: None,
            created_at: 0,
            start_at: None,
            kind: "http".into(),
            speed_limit_kbps: 0,
            video_format: None,
            etag: etag.map(Into::into),
            last_modified: date.map(Into::into),
            segment_states: Vec::new(),
            request_headers: Vec::new(),
            host_limit: None,
            queue_order: None,
            subtitle_lang: None,
        }
    }

    #[test]
    fn a_206_keeps_progress() {
        let d = resumable(1000, Some("\"a\""), None);
        let v = resume_verdict(reqwest::StatusCode::PARTIAL_CONTENT, Some(1), Some("\"a\""), None, &d);
        assert_eq!(v, ResumeVerdict::Unchanged);
    }

    #[test]
    fn a_200_for_the_same_file_keeps_progress() {
        // Server ignored If-Range: whole body, same size, same ETag.
        let d = resumable(1000, Some("\"a\""), Some("Sat, 24 Oct 2026 05:12:51 GMT"));
        let v = resume_verdict(reqwest::StatusCode::OK, Some(1000), Some("\"a\""), None, &d);
        assert_eq!(v, ResumeVerdict::IgnoredIfRange);
        // Same size and same date also counts (ETag can differ between CDN edges).
        let v = resume_verdict(
            reqwest::StatusCode::OK,
            Some(1000),
            Some("\"other-edge\""),
            Some("Sat, 24 Oct 2026 05:12:51 GMT"),
            &d,
        );
        assert_eq!(v, ResumeVerdict::IgnoredIfRange);
    }

    #[test]
    fn a_200_for_a_different_file_resets() {
        let d = resumable(1000, Some("\"a\""), Some("Sat, 24 Oct 2026 05:12:51 GMT"));
        // New size.
        let v = resume_verdict(reqwest::StatusCode::OK, Some(2000), Some("\"a\""), None, &d);
        assert_eq!(v, ResumeVerdict::Changed);
        // Same size but new validators.
        let v = resume_verdict(reqwest::StatusCode::OK, Some(1000), Some("\"b\""), Some("Sun, 25 Oct 2026 00:00:00 GMT"), &d);
        assert_eq!(v, ResumeVerdict::Changed);
        // No length to compare: can't prove it's the same file.
        let v = resume_verdict(reqwest::StatusCode::OK, None, Some("\"a\""), None, &d);
        assert_eq!(v, ResumeVerdict::Changed);
    }

    fn hdrs() -> Vec<(String, String)> {
        vec![
            ("Cookie".into(), "session=secret".into()),
            ("Referer".into(), "https://cdn.example.com/".into()),
            ("User-Agent".into(), "Apex".into()),
        ]
    }

    #[test]
    fn a_resigned_link_on_the_same_host_keeps_its_browser_context() {
        let kept = carry_headers(
            "https://cdn.example.com/f.bin?token=old",
            "https://cdn.example.com/f.bin?token=new",
            hdrs(),
        );
        assert_eq!(kept.len(), 3);
    }

    #[test]
    fn moving_to_another_host_drops_cookies_and_referer() {
        let kept = carry_headers(
            "https://cdn.example.com/f.bin",
            "https://other.example.net/f.bin",
            hdrs(),
        );
        assert_eq!(kept.len(), 1);
        assert!(kept.iter().all(|(k, _)| k == "User-Agent"));
    }

    #[test]
    fn host_comparison_ignores_case_and_unparseable_urls() {
        // Same host, different casing: still the same session.
        assert_eq!(
            carry_headers("https://CDN.Example.com/a", "https://cdn.example.com/b", hdrs()).len(),
            3
        );
        // Junk in either slot is treated as a different host.
        assert_eq!(carry_headers("not a url", "https://cdn.example.com/b", hdrs()).len(), 1);
        assert_eq!(carry_headers("https://cdn.example.com/a", "not a url", hdrs()).len(), 1);
    }

    #[test]
    fn queue_moves_land_where_expected() {
        // Queue of five, moving the middle item.
        assert_eq!(queue_target(2, 4, "top"), Ok(0));
        assert_eq!(queue_target(2, 4, "up"), Ok(1));
        assert_eq!(queue_target(2, 4, "down"), Ok(3));
        assert_eq!(queue_target(2, 4, "bottom"), Ok(4));
    }

    #[test]
    fn queue_moves_stay_put_at_the_ends() {
        // Nothing above the head or below the tail: the move is a no-op
        // rather than an error, so a menu click at the end does nothing.
        assert_eq!(queue_target(0, 4, "up"), Ok(0));
        assert_eq!(queue_target(0, 4, "top"), Ok(0));
        assert_eq!(queue_target(4, 4, "down"), Ok(4));
        assert_eq!(queue_target(4, 4, "bottom"), Ok(4));
        // A queue of one has nowhere to go in any direction.
        for dir in ["top", "up", "down", "bottom"] {
            assert_eq!(queue_target(0, 0, dir), Ok(0));
        }
    }

    #[test]
    fn unknown_queue_move_is_rejected() {
        assert!(queue_target(1, 3, "sideways").is_err());
    }

    #[test]
    fn retry_after_seconds_are_clamped_and_dates_ignored() {
        assert_eq!(parse_retry_after("5"), Some(Duration::from_secs(5)));
        assert_eq!(parse_retry_after(" 0 "), Some(Duration::from_secs(1)));
        assert_eq!(parse_retry_after("86400"), Some(Duration::from_secs(60)));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("-3"), None);
    }

    #[test]
    fn only_server_refusals_count_as_refusals() {
        assert!(is_refusal("segment 3: connection refused (503 Service Unavailable)"));
        assert!(is_refusal(
            "segment 1: HTTP status client error (429 Too Many Requests) for url (x)"
        ));
        assert!(!is_refusal("segment 2: connection stalled"));
        assert!(!is_refusal("segment 4: error decoding response body"));
        assert!(!is_refusal("segment 5: HTTP status server error (500 Internal Server Error)"));
    }

    #[test]
    fn resume_order_follows_the_queue() {
        let mk = |id: &str, created: i64, order: Option<i64>| {
            let mut d = resumable(1, None, None);
            d.id = id.into();
            d.created_at = created;
            d.queue_order = order;
            d
        };
        let mut v = vec![mk("new", 300, None), mk("old", 100, None), mk("mid", 200, None)];
        v.sort_by_key(queue_key);
        let ids: Vec<&str> = v.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(ids, ["old", "mid", "new"]);
    }

    #[test]
    fn host_limit_is_remembered_per_host() {
        assert_eq!(host_cap("caps-test-a.example"), None);
        remember_host_cap("caps-test-a.example", 2);
        assert_eq!(host_cap("caps-test-a.example"), Some(2));
        assert_eq!(host_cap("caps-test-b.example"), None);
        remember_host_cap("caps-test-a.example", 0);
        assert_eq!(host_cap("caps-test-a.example"), Some(1));
        remember_host_cap("", 2);
        assert_eq!(host_cap(""), None);
    }

    #[test]
    fn refused_connections_retire_but_disk_errors_fail() {
        // #74: a host that refuses extra connections, throttles one to a
        // stall, or cuts it off must not fail the whole download.
        assert!(is_connection_error("segment 3: HTTP status server error (503 Service Unavailable) for url (x)"));
        assert!(is_connection_error("segment 1: HTTP status client error (429 Too Many Requests) for url (x)"));
        assert!(is_connection_error("segment 5: connection stalled"));
        assert!(is_connection_error("segment 0: connection closed early"));
        // Everyone would hit these the same way: fail fast as before.
        assert!(!is_connection_error("segment 2: flush failed: disk full"));
        assert!(!is_connection_error("segment 2: server ignored range request"));
        assert!(!is_connection_error("cannot open file: access denied"));
        assert!(!is_connection_error("write failed: disk full"));
    }

    #[test]
    fn sanitize_strips_path_traversal() {
        assert_eq!(sanitize_filename("../../evil.exe"), "_.._evil.exe");
        assert_eq!(sanitize_filename("..\\..\\evil.exe"), "_.._evil.exe");
        assert_eq!(
            sanitize_filename("/Windows/System32/cmd.exe"),
            "_Windows_System32_cmd.exe"
        );
        assert!(!sanitize_filename("a/../b").contains('/'));
    }

    #[test]
    fn sanitize_neutralizes_reserved_device_names() {
        assert_eq!(sanitize_filename("CON"), "_CON");
        assert_eq!(sanitize_filename("con.txt"), "_con.txt");
        assert_eq!(sanitize_filename("NUL.tar.gz"), "_NUL.tar.gz");
        assert_eq!(sanitize_filename("COM1.log"), "_COM1.log");
        assert_eq!(sanitize_filename("LpT9"), "_LpT9");
        // Similar-but-legal names pass through untouched.
        assert_eq!(sanitize_filename("CONFIG.txt"), "CONFIG.txt");
        assert_eq!(sanitize_filename("COM10.txt"), "COM10.txt");
        assert_eq!(sanitize_filename("console.log"), "console.log");
    }

    #[test]
    fn sanitize_handles_control_chars_and_empties() {
        assert_eq!(sanitize_filename("a\r\nb\x00c"), "a__b_c");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(sanitize_filename("..."), "download");
        assert_eq!(sanitize_filename("   "), "download");
    }

    #[test]
    fn sanitize_removes_characters_that_disguise_the_extension() {
        assert_eq!(sanitize_filename("invoice\u{202E}fdp.exe"), "invoicefdp.exe");
        assert_eq!(sanitize_filename("a\u{2066}b\u{200B}.zip"), "ab.zip");
        assert_eq!(filename_from_url("https://x.com/a%E2%80%AEfdp.exe"), "afdp.exe");
        // Real names keep their letters and the joiners they need.
        assert_eq!(sanitize_filename("\u{645}\u{6CC}\u{200C}\u{62E}.pdf"), "\u{645}\u{6CC}\u{200C}\u{62E}.pdf");
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_defuses_files_explorer_acts_on() {
        assert_eq!(sanitize_filename("a.lnk"), "a.lnk.download");
        assert_eq!(sanitize_filename("A.URL"), "A.URL.download");
        assert_eq!(sanitize_filename("a.scf"), "a.scf.download");
        assert_eq!(sanitize_filename("a.lnk ."), "a.lnk.download");
        assert_eq!(sanitize_filename("a.lnk\u{200B}"), "a.lnk.download");
        assert_eq!(sanitize_filename("desktop.ini"), "desktop.ini.download");
        // Applied twice (staging, then add) it must not stack.
        assert_eq!(sanitize_filename("a.lnk.download"), "a.lnk.download");
        // A very long name is shortened without losing the suffix.
        let long = sanitize_filename(&format!("{}.lnk", "a".repeat(400)));
        assert!(long.ends_with(".download"), "{long}");
        assert_eq!(sanitize_filename("url.txt"), "url.txt");
        assert_eq!(sanitize_filename("setup.exe"), "setup.exe");
    }

    #[test]
    fn filename_from_url_ignores_query_and_decodes() {
        assert_eq!(
            filename_from_url("https://x.com/dl/setup.exe?token=secret#frag"),
            "setup.exe"
        );
        assert_eq!(
            filename_from_url("https://x.com/f/My%20File.zip"),
            "My File.zip"
        );
        assert_eq!(filename_from_url("https://x.com/"), "download");
        assert_eq!(filename_from_url("https://x.com"), "download");
        assert_eq!(filename_from_url("https://x.com?file=a.zip"), "download");
        assert_eq!(filename_from_url("https://x.com/a.zip"), "a.zip");
    }

    fn piece(start: u64, end: u64) -> Arc<SegCell> {
        Arc::new(SegCell {
            start,
            end: AtomicU64::new(end),
            downloaded: AtomicU64::new(0),
        })
    }

    /// A connection that got `gained` bytes while it was watched.
    fn watched(
        cell: &Arc<SegCell>,
        helps: Option<&Arc<SegCell>>,
        gained: u64,
        over: Duration,
    ) -> Worker {
        let mut w = Worker::new(cell.clone(), helps.cloned(), CancellationToken::new());
        cell.publish(gained);
        w.look(Instant::now() + over);
        w
    }

    #[test]
    fn only_pieces_that_hold_up_the_end_get_help() {
        const KB: u64 = 1024;
        let usual = 100.0 * KB as f64;
        let window = SPEED_WINDOW;
        let healthy = piece(0, 500 * KB - 1);
        let nearly_done = piece(1000 * KB, 1018 * KB - 1);
        let silent = piece(2000 * KB, 2100 * KB - 1);
        let slow = piece(3000 * KB, 3400 * KB - 1);
        let new = piece(4000 * KB, 4400 * KB - 1);
        let too_big = piece(5000 * KB, 9000 * KB - 1);
        let mut workers = HashMap::from([
            (9, watched(&too_big, None, 0, window)),
            (0, watched(&healthy, None, 200 * KB, window)),
            (1, watched(&nearly_done, None, 10 * KB, window)),
            (2, watched(&silent, None, 0, window)),
            (3, watched(&slow, None, 20 * KB, window)),
            (4, watched(&new, None, 0, window / 2)),
        ]);
        let starts = |workers: &HashMap<usize, Worker>| -> Vec<(u64, usize)> {
            held_up(workers, usual).iter().map(|(p, n)| (p.start / KB, *n)).collect()
        };
        assert_eq!(starts(&workers), [(3000, 1), (2000, 1)]);

        // Help that is quick is enough, slow help is not.
        let quick = Arc::new(slow.rest());
        workers.insert(5, watched(&quick, Some(&slow), 150 * KB, window));
        let lame = Arc::new(silent.rest());
        workers.insert(6, watched(&lame, Some(&silent), 0, window));
        assert_eq!(starts(&workers), [(2000, 2)]);

        // There is an end to it.
        let lame_too = Arc::new(silent.rest());
        workers.insert(7, watched(&lame_too, Some(&silent), 0, window));
        assert!(starts(&workers).is_empty());
    }

    #[test]
    fn a_meter_forgets_how_fast_it_was_before() {
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mut meter = Meter::new(0);
        meter.look(at(20), 200_000); // 10 KB/s, then the line gets slower
        meter.look(at(25), 205_000);
        meter.look(at(30), 210_000);
        assert_eq!(meter.speed(LATELY), (1000.0, LATELY));
        assert_eq!(meter.speed(LATELY * 2), (1000.0, LATELY * 2));

        // Asked for more than it has seen, it takes what it has.
        let (speed, over) = meter.speed(Duration::from_secs(50));
        assert!((6990.0..7010.0).contains(&speed), "{speed}");
        assert!(over <= Duration::from_secs(30));
    }

    #[test]
    fn at_a_low_speed_it_takes_longer_to_call_a_connection_slow() {
        let secs = Duration::from_secs;
        let usual = 4.0 * 1024.0; // one chunk every four seconds
        let cell = piece(0, 1 << 20);
        assert!(!watched(&cell, None, 0, secs(10)).is_slow(usual));
        assert!(watched(&cell, None, 0, secs(40)).is_slow(usual));
        assert!(!watched(&cell, None, 160 * 1024, secs(40)).is_slow(usual));
    }

    #[test]
    fn what_a_helper_fetched_counts_for_the_piece() {
        let slow = piece(1000, 1999);
        slow.publish(100);
        let cell = Arc::new(slow.rest());
        assert_eq!((cell.start, cell.left()), (1100, 900));
        let helper = Worker::new(cell.clone(), Some(slow.clone()), CancellationToken::new());
        assert!(helper.is_on(&slow));

        cell.publish(400);
        helper.credit();
        assert_eq!(slow.left(), 500);
        // The slow connection is behind by now; that takes nothing away.
        slow.publish(150);
        assert_eq!(slow.left(), 500);
        cell.publish(900);
        helper.credit();
        assert_eq!(slow.left(), 0);
    }

    #[tokio::test]
    async fn a_silent_connection_is_only_given_up_while_others_receive() {
        let ms = Duration::from_millis;
        let never = std::future::pending::<()>;
        let siblings = Arc::new(Siblings::new());
        siblings.live.store(2, Ordering::SeqCst);

        assert_eq!(siblings.unless_silent(async { 7 }, ms(50), None).await, Some(7));

        // Nobody receives: that's the network, so keep waiting...
        let waiting = siblings.unless_silent(never(), ms(50), None);
        assert!(tokio::time::timeout(ms(400), waiting).await.is_err());
        // ...unless there is a limit to it.
        let limited = siblings.unless_silent(never(), ms(50), Some(ms(100)));
        assert!(tokio::time::timeout(ms(5000), limited).await.unwrap().is_none());

        // The others do receive data, but it is little for so many of them: a
        // slow line, where a healthy connection waits long for its turn.
        let busy = siblings.clone();
        let others = tokio::spawn(async move {
            loop {
                (0..10).for_each(|_| busy.received());
                tokio::time::sleep(ms(5)).await;
            }
        });
        siblings.live.store(10_000, Ordering::SeqCst);
        let waiting = siblings.unless_silent(never(), ms(300), None);
        assert!(tokio::time::timeout(ms(900), waiting).await.is_err());

        // Plenty for everyone, except for this connection.
        siblings.live.store(2, Ordering::SeqCst);
        let silent = siblings.unless_silent(never(), ms(300), None);
        assert!(tokio::time::timeout(ms(5000), silent).await.unwrap().is_none());
        others.abort();
    }

    #[test]
    fn flush_errors_do_not_advance_the_resume_cursor() {
        use std::io;
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct FullDisk;
        impl AsyncWrite for FullDisk {
            fn poll_write(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &[u8],
            ) -> Poll<io::Result<usize>> {
                Poll::Ready(Err(io::Error::other("disk full")))
            }
            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Err(io::Error::other("disk full")))
            }
            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                Poll::Ready(Ok(()))
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let cell = SegCell {
                start: 0,
                end: AtomicU64::new(1024),
                downloaded: AtomicU64::new(0),
            };
            let mut file = BufWriter::with_capacity(WRITE_BUFFER_BYTES, FullDisk);
            let mut durable = 0;
            let err = flush_segment(&mut file, &cell, &mut durable, 512, 3)
                .await
                .unwrap_err();
            assert!(err.contains("flush failed"), "unexpected error: {err}");
            assert_eq!(durable, 0);
            assert_eq!(cell.downloaded.load(Ordering::Relaxed), 0);
        });
    }

    #[test]
    fn published_progress_never_exceeds_the_split_range() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            // 100..=199 is 100 bytes; `written` is past where a re-split moved
            // the end, so only the range length may be published.
            let cell = SegCell {
                start: 100,
                end: AtomicU64::new(199),
                downloaded: AtomicU64::new(0),
            };
            let mut file = BufWriter::with_capacity(16, tokio::io::sink());
            let mut durable = 0;
            flush_segment(&mut file, &cell, &mut durable, 250, 0)
                .await
                .unwrap();
            assert_eq!(durable, 250);
            assert_eq!(cell.downloaded.load(Ordering::Relaxed), 100);
        });
    }

    #[cfg(windows)]
    #[test]
    fn preallocated_temp_file_is_sparse_and_far_writes_are_fast() {
        use std::io::{Seek, SeekFrom, Write};
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_SPARSE_FILE: u32 = 0x200;
        let size = 8u64 << 30;
        let path = std::env::temp_dir().join(format!("apex-sparse-{}.adm", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .open(&path)
            .unwrap();
        super::mark_sparse(&file);
        file.set_len(size).unwrap();
        let sparse = file.metadata().unwrap().file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE != 0;

        // The last connection's first write: without the sparse flag NTFS
        // zero-fills ~8 GB inside this call (seconds on NVMe, minutes on HDD).
        let started = std::time::Instant::now();
        file.seek(SeekFrom::Start(size - 4096)).unwrap();
        file.write_all(&[1u8; 4096]).unwrap();
        file.sync_all().unwrap();
        let took = started.elapsed();
        drop(file);
        let _ = std::fs::remove_file(&path);

        assert!(sparse, "temp file should carry the sparse attribute");
        assert!(took < std::time::Duration::from_millis(500), "far write took {took:?}");
    }
}
