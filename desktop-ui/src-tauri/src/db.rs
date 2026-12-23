use crate::models::{Download, DownloadStatus, Segment, Settings};
use rusqlite::{params, Connection};
use std::path::Path;

/// Where the settings row keeps the encrypted proxy password. Not part of
/// `Settings`: the rest of the app only ever sees the complete `proxy_url`.
#[cfg(windows)]
const PROXY_PASSWORD_KEY: &str = "proxyPassword";

pub struct Db {
    conn: Connection,
}

impl Db {
    pub fn open(path: &Path) -> Result<Db, String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let conn = Connection::open(path).map_err(|e| e.to_string())?;
        // Sign-in cookies of unfinished downloads and the proxy password live
        // here; keep other users out. SQLite gives the -wal and -shm files it
        // creates the same mode; ones left by an older version are fixed too.
        #[cfg(unix)]
        for suffix in ["", "-wal", "-shm"] {
            use std::os::unix::fs::PermissionsExt;
            let mut file = path.as_os_str().to_owned();
            file.push(suffix);
            let _ = std::fs::set_permissions(file, std::fs::Permissions::from_mode(0o600));
        }
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA secure_delete = ON;
             CREATE TABLE IF NOT EXISTS downloads (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                url TEXT NOT NULL,
                file_type TEXT NOT NULL,
                size_bytes INTEGER NOT NULL DEFAULT 0,
                downloaded_bytes INTEGER NOT NULL DEFAULT 0,
                status TEXT NOT NULL,
                segments INTEGER NOT NULL DEFAULT 1,
                modified_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                save_path TEXT NOT NULL,
                supports_ranges INTEGER NOT NULL DEFAULT 0,
                error TEXT,
                segment_states TEXT NOT NULL DEFAULT '[]'
             );
             CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
             );",
        )
        .map_err(|e| e.to_string())?;

        // Additive migrations - ignore "duplicate column" on existing DBs.
        for ddl in [
            "ALTER TABLE downloads ADD COLUMN etag TEXT",
            "ALTER TABLE downloads ADD COLUMN last_modified TEXT",
            "ALTER TABLE downloads ADD COLUMN start_at INTEGER",
            "ALTER TABLE downloads ADD COLUMN request_headers TEXT",
            "ALTER TABLE downloads ADD COLUMN kind TEXT",
            "ALTER TABLE downloads ADD COLUMN video_format TEXT",
            "ALTER TABLE downloads ADD COLUMN speed_limit_kbps INTEGER",
            "ALTER TABLE downloads ADD COLUMN queue_order INTEGER",
            "ALTER TABLE downloads ADD COLUMN subtitle_lang TEXT",
        ] {
            let _ = conn.execute(ddl, []);
        }

        // Anything left "downloading"/"merging" from a previous session was
        // interrupted - surface it as paused so it can be resumed. Scheduled
        // items (with a start time) stay queued for the ticker to pick up.
        conn.execute(
            "UPDATE downloads SET status = 'paused'
             WHERE status IN ('downloading', 'merging')
                OR (status = 'queued' AND start_at IS NULL)",
            [],
        )
        .map_err(|e| e.to_string())?;

        Ok(Db { conn })
    }

    pub fn upsert_download(&self, d: &Download) -> Result<(), String> {
        let segs = serde_json::to_string(&d.segment_states).map_err(|e| e.to_string())?;
        let req_headers = serde_json::to_string(&d.request_headers).map_err(|e| e.to_string())?;
        self.conn
            .execute(
                "INSERT INTO downloads (id, name, url, file_type, size_bytes, downloaded_bytes, status,
                    segments, modified_at, created_at, save_path, supports_ranges, error, segment_states,
                    etag, last_modified, start_at, request_headers, kind, video_format, speed_limit_kbps,
                    queue_order, subtitle_lang)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)
                 ON CONFLICT(id) DO UPDATE SET
                    name = ?2, url = ?3, file_type = ?4, size_bytes = ?5, downloaded_bytes = ?6,
                    status = ?7, segments = ?8, modified_at = ?9, save_path = ?11,
                    supports_ranges = ?12, error = ?13, segment_states = ?14,
                    etag = ?15, last_modified = ?16, start_at = ?17, request_headers = ?18,
                    kind = ?19, video_format = ?20, speed_limit_kbps = ?21,
                    queue_order = ?22, subtitle_lang = ?23",
                params![
                    d.id,
                    d.name,
                    d.url,
                    d.file_type,
                    d.size_bytes as i64,
                    d.downloaded_bytes as i64,
                    d.status.as_str(),
                    d.segments as i64,
                    d.modified_at,
                    d.created_at,
                    d.save_path,
                    d.supports_ranges as i64,
                    d.error,
                    segs,
                    d.etag,
                    d.last_modified,
                    d.start_at,
                    req_headers,
                    d.kind,
                    d.video_format,
                    d.speed_limit_kbps as i64,
                    d.queue_order,
                    d.subtitle_lang,
                ],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn remove_download(&self, id: &str) -> Result<(), String> {
        self.conn
            .execute("DELETE FROM downloads WHERE id = ?1", params![id])
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_download(&self, id: &str) -> Result<Option<Download>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM downloads WHERE id = ?1")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query_map(params![id], row_to_download)
            .map_err(|e| e.to_string())?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| e.to_string())?)),
            None => Ok(None),
        }
    }

    pub fn list_downloads(&self) -> Result<Vec<Download>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM downloads ORDER BY created_at DESC")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], row_to_download)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Everything still waiting, in the order it will actually start.
    /// Scheduled items are included: they hold a place in the queue even
    /// though the ticker will not start them until their time comes.
    pub fn queued_in_order(&self) -> Result<Vec<Download>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT * FROM downloads WHERE status = 'queued'
                 ORDER BY COALESCE(queue_order, created_at) ASC, created_at ASC",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], row_to_download)
            .map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Write the queue positions back after a move. Renumbering the whole
    /// queue from zero (rather than nudging one key) keeps the values dense
    /// and collision-free no matter how often things are shuffled.
    pub fn set_queue_order(&self, ids_in_order: &[String]) -> Result<(), String> {
        for (i, id) in ids_in_order.iter().enumerate() {
            self.conn
                .execute(
                    "UPDATE downloads SET queue_order = ?1 WHERE id = ?2",
                    params![i as i64, id],
                )
                .map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    pub fn oldest_queued(&self, now_millis: i64) -> Result<Option<Download>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT * FROM downloads
                 WHERE status = 'queued' AND (start_at IS NULL OR start_at <= ?1)
                 ORDER BY COALESCE(queue_order, created_at) ASC, created_at ASC LIMIT 1",
            )
            .map_err(|e| e.to_string())?;
        let mut rows = stmt
            .query_map(params![now_millis], row_to_download)
            .map_err(|e| e.to_string())?;
        match rows.next() {
            Some(r) => Ok(Some(r.map_err(|e| e.to_string())?)),
            None => Ok(None),
        }
    }

    pub fn load_settings(&self) -> Settings {
        let value: Result<String, _> = self.conn.query_row(
            "SELECT value FROM settings WHERE key = 'settings'",
            [],
            |row| row.get(0),
        );
        let Ok(json) = value else {
            return Settings::default();
        };
        let settings: Settings = serde_json::from_str(&json).unwrap_or_default();
        #[cfg(windows)]
        let settings = self.reveal_proxy_password(settings, &json);
        settings
    }

    /// Put the decrypted password back into `proxy_url`. If it can't be read
    /// (database moved to another PC or account) the proxy stays set without
    /// it, so downloads fail at the proxy rather than quietly going direct.
    #[cfg(windows)]
    fn reveal_proxy_password(&self, mut settings: Settings, json: &str) -> Settings {
        let stored = serde_json::from_str::<serde_json::Value>(json)
            .ok()
            .and_then(|v| v[PROXY_PASSWORD_KEY].as_str().map(str::to_owned));
        if let Some(stored) = stored {
            if let Some(password) = crate::secret::decrypt(&stored) {
                settings.proxy_url = crate::secret::join_password(&settings.proxy_url, &password);
            }
        } else if crate::secret::split_password(&settings.proxy_url).is_some() {
            // Saved as plain text by 1.2.5 or older: encrypt it now, and empty
            // the write-ahead log so no readable copy is left in it.
            if self.save_settings(&settings).is_ok() {
                let _ = self
                    .conn
                    .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            }
        }
        settings
    }

    pub fn save_settings(&self, s: &Settings) -> Result<(), String> {
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut value = serde_json::to_value(s).map_err(|e| e.to_string())?;
        #[cfg(windows)]
        if let Some((url, password)) = crate::secret::split_password(&s.proxy_url) {
            value["proxyUrl"] = url.into();
            value[PROXY_PASSWORD_KEY] = crate::secret::encrypt(&password)?.into();
        }
        let json = value.to_string();
        self.conn
            .execute(
                "INSERT INTO settings (key, value) VALUES ('settings', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = ?1",
                params![json],
            )
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Small UI flags (e.g. last version whose notes were shown), stored as
    /// their own rows beside the settings blob. They lived in the webview's
    /// localStorage before 1.1.1, which a corrupted WebView2 log could wipe
    /// on every launch.
    pub fn get_ui_value(&self, key: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT value FROM settings WHERE key = ?1",
                params![format!("ui.{key}")],
                |row| row.get(0),
            )
            .ok()
    }

    pub fn set_ui_value(&self, key: &str, value: Option<&str>) -> Result<(), String> {
        let key = format!("ui.{key}");
        match value {
            Some(v) => self.conn.execute(
                "INSERT INTO settings (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = ?2",
                params![key, v],
            ),
            None => self
                .conn
                .execute("DELETE FROM settings WHERE key = ?1", params![key]),
        }
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

fn row_to_download(row: &rusqlite::Row) -> rusqlite::Result<Download> {
    let status: String = row.get("status")?;
    let segs_json: String = row.get("segment_states")?;
    let segment_states: Vec<Segment> = serde_json::from_str(&segs_json).unwrap_or_default();
    let kind: Option<String> = row.get("kind")?;
    let video_format: Option<String> = row.get("video_format")?;
    let headers_json: Option<String> = row.get("request_headers")?;
    let speed_limit_kbps: Option<i64> = row.get("speed_limit_kbps")?;
    let request_headers: Vec<(String, String)> = headers_json
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let size_bytes: i64 = row.get("size_bytes")?;
    let downloaded_bytes: i64 = row.get("downloaded_bytes")?;
    let size_bytes = size_bytes.max(0) as u64;
    let downloaded_bytes = downloaded_bytes.max(0) as u64;
    let progress = if size_bytes > 0 {
        (downloaded_bytes as f64 / size_bytes as f64 * 100.0).min(100.0)
    } else if status == "completed" {
        100.0
    } else {
        0.0
    };
    let segments: i64 = row.get("segments")?;
    let supports_ranges: i64 = row.get("supports_ranges")?;
    Ok(Download {
        id: row.get("id")?,
        name: row.get("name")?,
        url: row.get("url")?,
        file_type: row.get("file_type")?,
        size_bytes,
        downloaded_bytes,
        progress,
        speed_bytes_per_sec: 0,
        eta_seconds: 0,
        status: DownloadStatus::from_str(&status),
        segments: segments.max(1) as u32,
        modified_at: row.get("modified_at")?,
        save_path: row.get("save_path")?,
        supports_ranges: supports_ranges != 0,
        error: row.get("error")?,
        created_at: row.get("created_at")?,
        start_at: row.get("start_at")?,
        kind: kind.filter(|k| !k.is_empty()).unwrap_or_else(crate::models::default_kind),
        speed_limit_kbps: speed_limit_kbps.unwrap_or(0).max(0) as u64,
        video_format,
        etag: row.get("etag")?,
        last_modified: row.get("last_modified")?,
        segment_states,
        request_headers,
        host_limit: None,
        queue_order: row.get("queue_order")?,
        subtitle_lang: row.get("subtitle_lang")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder of its own per test, cleaned up afterwards.
    struct TestDir(std::path::PathBuf);
    impl TestDir {
        fn new() -> Self {
            TestDir(std::env::temp_dir().join(format!("apex-db-test-{}", uuid::Uuid::new_v4())))
        }
        fn open(&self) -> Db {
            Db::open(&self.0.join("apex.db")).unwrap()
        }
        /// Whether any database file holds `text` in readable form.
        #[cfg(windows)]
        fn contains(&self, text: &str) -> bool {
            std::fs::read_dir(&self.0).unwrap().flatten().any(|e| {
                let bytes = std::fs::read(e.path()).unwrap_or_default();
                bytes.windows(text.len()).any(|w| w == text.as_bytes())
            })
        }
    }
    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const PROXY: &str = "http://bob:hunter2secret@proxy:8080";

    fn with_proxy(url: &str) -> Settings {
        Settings { proxy_url: url.into(), ..Default::default() }
    }

    #[cfg(windows)]
    fn insert_raw(db: &Db, json: String) {
        db.conn
            .execute("INSERT INTO settings (key, value) VALUES ('settings', ?1)", params![json])
            .unwrap();
    }

    #[test]
    fn proxy_survives_a_save_and_load() {
        let dir = TestDir::new();
        let db = dir.open();
        for url in [PROXY, "http://proxy:8080", ""] {
            db.save_settings(&with_proxy(url)).unwrap();
            assert_eq!(db.load_settings().proxy_url, url);
        }
    }

    #[cfg(windows)]
    #[test]
    fn proxy_password_is_never_readable_on_disk() {
        let dir = TestDir::new();
        let db = dir.open();
        db.save_settings(&with_proxy(PROXY)).unwrap();
        assert!(dir.contains("bob@proxy"));
        assert!(!dir.contains("hunter2secret"));
    }

    #[cfg(windows)]
    #[test]
    fn a_plain_text_password_from_an_older_version_is_encrypted() {
        let dir = TestDir::new();
        let db = dir.open();
        insert_raw(&db, serde_json::to_string(&with_proxy(PROXY)).unwrap());
        assert!(dir.contains("hunter2secret"));
        assert_eq!(db.load_settings().proxy_url, PROXY);
        assert!(!dir.contains("hunter2secret"));
        assert_eq!(db.load_settings().proxy_url, PROXY);
    }

    #[cfg(windows)]
    #[test]
    fn an_unreadable_password_keeps_the_proxy() {
        let dir = TestDir::new();
        let db = dir.open();
        let mut v = serde_json::to_value(with_proxy("http://bob@proxy:8080")).unwrap();
        v[PROXY_PASSWORD_KEY] = "00ff".into();
        insert_raw(&db, v.to_string());
        assert_eq!(db.load_settings().proxy_url, "http://bob@proxy:8080");
    }

    #[cfg(unix)]
    #[test]
    fn database_files_are_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TestDir::new();
        let db = dir.open();
        db.save_settings(&Settings::default()).unwrap();
        for e in std::fs::read_dir(&dir.0).unwrap().flatten() {
            let mode = e.metadata().unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{:?}", e.path());
        }
    }
}
