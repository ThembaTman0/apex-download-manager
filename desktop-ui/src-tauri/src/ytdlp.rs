//! yt-dlp integration: tool discovery/installation, format probing, and the
//! process-driven download path for `kind == "video"` downloads.
//!
//! yt-dlp (and optionally ffmpeg, for merging separate video+audio streams)
//! live in `<app-data>/tools/`. They can also be picked up from PATH if the
//! user already has them installed.

// The one-click yt-dlp installer covers Windows and Linux, FFmpeg's only
// Windows (Linux users get it from their package manager), so on other
// platforms the download and checksum helpers go unused.
#![cfg_attr(not(any(windows, target_os = "linux")), allow(dead_code))]

use crate::engine::{TaskCtx, EVENT_CHANGED};
use crate::models::{file_type_from_name, now_millis, Download};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// yt-dlp is fetched from an explicit release tag so the binary and the
/// SHA2-256SUMS it is checked against always come from the same release.
const YTDLP_RELEASE_BASE: &str = "https://github.com/yt-dlp/yt-dlp/releases/download";
#[cfg_attr(not(windows), allow(dead_code))]
const FFMPEG_ZIP_NAME: &str = "ffmpeg-master-latest-win64-gpl.zip";
#[cfg_attr(not(windows), allow(dead_code))]
const FFMPEG_RELEASE_BASE: &str =
    "https://github.com/yt-dlp/FFmpeg-Builds/releases/latest/download";

#[cfg(windows)]
const YTDLP_EXE: &str = "yt-dlp.exe";
#[cfg(not(windows))]
const YTDLP_EXE: &str = "yt-dlp";
#[cfg(windows)]
const FFMPEG_EXE: &str = "ffmpeg.exe";
#[cfg(not(windows))]
const FFMPEG_EXE: &str = "ffmpeg";

/// The yt-dlp release asset for this platform. On Linux it is the standalone
/// build (no system Python needed), saved locally as plain `yt-dlp`.
#[cfg(windows)]
const YTDLP_ASSET: Option<&str> = Some("yt-dlp.exe");
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const YTDLP_ASSET: Option<&str> = Some("yt-dlp_linux");
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const YTDLP_ASSET: Option<&str> = Some("yt-dlp_linux_aarch64");
#[cfg(not(any(
    windows,
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
)))]
const YTDLP_ASSET: Option<&str> = None;

/// Deno is the JavaScript runtime yt-dlp needs to unlock YouTube's full
/// format list; without one YouTube often hands out only a few formats.
const DENO_RELEASE_BASE: &str = "https://github.com/denoland/deno/releases/download";
#[cfg(windows)]
const DENO_EXE: &str = "deno.exe";
#[cfg(not(windows))]
const DENO_EXE: &str = "deno";
#[cfg(all(windows, target_arch = "x86_64"))]
const DENO_ASSET: Option<&str> = Some("deno-x86_64-pc-windows-msvc.zip");
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const DENO_ASSET: Option<&str> = Some("deno-x86_64-unknown-linux-gnu.zip");
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const DENO_ASSET: Option<&str> = Some("deno-aarch64-unknown-linux-gnu.zip");
#[cfg(not(any(
    all(windows, target_arch = "x86_64"),
    all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))
)))]
const DENO_ASSET: Option<&str> = None;

pub fn tools_dir(app: &AppHandle) -> PathBuf {
    crate::data_dir(app)
        .unwrap_or_else(|_| std::env::temp_dir())
        .join("tools")
}

/// Locate a tool: our tools dir first, then PATH.
fn find_tool(app: &AppHandle, exe: &str) -> Option<PathBuf> {
    let local = tools_dir(app).join(exe);
    if local.exists() {
        return Some(local);
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|p| p.join(exe))
        .find(|p| p.exists())
}

pub fn find_ytdlp(app: &AppHandle) -> Option<PathBuf> {
    find_tool(app, YTDLP_EXE)
}

pub fn find_ffmpeg(app: &AppHandle) -> Option<PathBuf> {
    find_tool(app, FFMPEG_EXE)
}

pub fn find_deno(app: &AppHandle) -> Option<PathBuf> {
    find_tool(app, DENO_EXE)
}

/// Point yt-dlp at Deno explicitly: ours lives in the tools dir, which is
/// not on PATH, so yt-dlp would not find it by itself.
fn push_js_runtime_arg(app: &AppHandle, cmd: &mut tokio::process::Command) {
    if let Some(deno) = find_deno(app) {
        cmd.arg("--js-runtimes").arg(format!("deno:{}", deno.display()));
    }
}

/// Any program on the PC can read another's command line, and a proxy URL may
/// hold a password, so yt-dlp gets it as a config file on stdin instead.
const CONFIG_FROM_STDIN: [&str; 2] = ["--config-locations", "-"];

/// The config line for the proxy, quoted the way yt-dlp (shlex) reads it.
/// yt-dlp decodes stdin with the system code page, so other characters are
/// percent-encoded, which a URL allows.
fn proxy_config(proxy_url: &str) -> String {
    let mut out = String::from("--proxy \"");
    for c in proxy_url.chars() {
        match c {
            '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            c if c.is_ascii_control() => {}
            c if c.is_ascii() => out.push(c),
            c => {
                for b in c.to_string().bytes() {
                    out.push_str(&format!("%{b:02X}"));
                }
            }
        }
    }
    out.push_str("\"\n");
    out
}

/// Write the proxy to a yt-dlp started with CONFIG_FROM_STDIN, then close its
/// stdin so it carries on. Does nothing when no proxy is set.
async fn send_proxy(child: &mut tokio::process::Child, proxy_url: &str) -> Result<(), String> {
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(proxy_config(proxy_url).as_bytes())
            .await
            .map_err(|e| format!("cannot pass the proxy to yt-dlp: {e}"))?;
    }
    Ok(())
}

fn command(program: &Path) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(program);
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    // The AppImage runtime points these at its bundled libraries, and the
    // system Python inside yt-dlp then dies with <no-python-frame>.
    #[cfg(target_os = "linux")]
    if std::env::var_os("APPIMAGE").is_some() {
        for var in APPIMAGE_LEAKED_ENV {
            cmd.env_remove(var);
        }
    }
    cmd
}

#[cfg(target_os = "linux")]
const APPIMAGE_LEAKED_ENV: [&str; 3] = ["LD_LIBRARY_PATH", "PYTHONHOME", "PYTHONPATH"];

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ToolsStatus {
    pub ytdlp_path: Option<String>,
    pub ytdlp_version: Option<String>,
    pub ffmpeg_path: Option<String>,
    pub ffmpeg_version: Option<String>,
    pub deno_path: Option<String>,
    pub deno_version: Option<String>,
}

/// "deno 2.5.6 (stable, release, x86_64-pc-windows-msvc)" becomes "2.5.6".
fn parse_deno_version(first_line: &str) -> Option<String> {
    first_line.strip_prefix("deno ")?.split_whitespace().next().map(str::to_string)
}

/// "ffmpeg version 7.1.1-essentials_build-www.gyan.dev Copyright ..." becomes
/// "7.1.1". Builds named after a date or git commit keep the whole token
/// minus the build-flavour suffix.
fn parse_ffmpeg_version(first_line: &str) -> Option<String> {
    let token = first_line.strip_prefix("ffmpeg version ")?.split_whitespace().next()?;
    let token = token.split("-full_build").next()?.split("-essentials_build").next()?;
    // Nightly builds ("N-127588-g0b19c65afe-20261016") read best as their date.
    if let Some(date) = token
        .strip_prefix("N-")
        .and_then(|rest| rest.rsplit('-').next())
        .filter(|d| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()))
    {
        return Some(format!("nightly {}-{}-{}", &date[..4], &date[4..6], &date[6..]));
    }
    (!token.is_empty()).then(|| token.to_string())
}

pub async fn status(app: &AppHandle) -> ToolsStatus {
    let ytdlp = find_ytdlp(app);
    let version = match &ytdlp {
        Some(p) => command(p)
            .arg("--version")
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()),
        None => None,
    };
    let ffmpeg = find_ffmpeg(app);
    let ffmpeg_version = match &ffmpeg {
        Some(p) => command(p)
            .arg("-version")
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let out = String::from_utf8_lossy(&o.stdout);
                out.lines().next().and_then(parse_ffmpeg_version)
            }),
        None => None,
    };
    let deno = find_deno(app);
    let deno_version = match &deno {
        Some(p) => command(p)
            .arg("--version")
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .and_then(|o| {
                let out = String::from_utf8_lossy(&o.stdout);
                out.lines().next().and_then(parse_deno_version)
            }),
        None => None,
    };
    ToolsStatus {
        ytdlp_path: ytdlp.map(|p| p.to_string_lossy().to_string()),
        ytdlp_version: version,
        ffmpeg_path: ffmpeg.map(|p| p.to_string_lossy().to_string()),
        ffmpeg_version,
        deno_path: deno.map(|p| p.to_string_lossy().to_string()),
        deno_version,
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateCheck {
    pub current: Option<String>,
    pub latest: Option<String>,
    pub outdated: bool,
}

/// Compare the installed yt-dlp against the newest GitHub release. yt-dlp
/// breaks whenever sites change their players, so staleness is the #1 cause
/// of grabber failures.
pub async fn check_update(app: &AppHandle) -> UpdateCheck {
    let s = status(app).await;
    let latest = latest_ytdlp_version(app).await;
    let outdated = matches!(
        (&s.ytdlp_version, &latest),
        (Some(cur), Some(new)) if cur != new
    );
    UpdateCheck {
        current: s.ytdlp_version,
        latest,
        outdated,
    }
}

async fn latest_ytdlp_version(app: &AppHandle) -> Option<String> {
    latest_release_tag(app, "https://github.com/yt-dlp/yt-dlp/releases/latest").await
}

/// Latest release tag, read from the releases/latest redirect (no API quota).
/// Goes through the user's proxy like the tool downloads themselves; this
/// check used to connect directly, so behind a proxy it silently found
/// nothing and yt-dlp never looked out of date.
async fn latest_release_tag(app: &AppHandle, latest_url: &str) -> Option<String> {
    let proxy = app
        .try_state::<crate::engine::DownloadManager>()
        .map(|m| m.get_settings().proxy_url)
        .unwrap_or_default();
    let mut builder = reqwest::Client::builder()
        .user_agent("ApexDownloadManager/1.0")
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10));
    if !proxy.trim().is_empty() {
        builder = builder.proxy(reqwest::Proxy::all(proxy.trim()).ok()?);
    }
    let client = builder.build().ok()?;
    let resp = client
        .get(latest_url)
        .send()
        .await
        .ok()?;
    let loc = resp.headers().get(reqwest::header::LOCATION)?.to_str().ok()?;
    let tag = loc.trim_end_matches('/').rsplit('/').next()?.trim();
    (!tag.is_empty() && tag != "releases").then(|| tag.to_string())
}

/// Stream `url` to `dest`, emitting `tools:progress` so the UI can show a bar.
/// Returns the lowercase hex SHA-256 of what was written.
async fn fetch_to_file(
    app: &AppHandle,
    url: &str,
    dest: &Path,
    tool: &str,
) -> Result<String, String> {
    use sha2::{Digest, Sha256};
    let resp = tool_client(app)?
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("download failed: {}", error_chain(&e)))?;
    let total = resp.content_length().unwrap_or(0);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut file = tokio::fs::File::create(dest)
        .await
        .map_err(|e| format!("cannot create {}: {e}", dest.display()))?;
    let mut stream = resp.bytes_stream();
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();
    let mut last_emit = Instant::now();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| format!("download failed: {}", error_chain(&e)))?;
        downloaded += chunk.len() as u64;
        hasher.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        if last_emit.elapsed() > Duration::from_millis(300) {
            last_emit = Instant::now();
            let _ = app.emit(
                "tools:progress",
                serde_json::json!({ "tool": tool, "downloaded": downloaded, "total": total }),
            );
        }
    }
    file.flush().await.map_err(|e| e.to_string())?;
    let _ = app.emit(
        "tools:progress",
        serde_json::json!({ "tool": tool, "downloaded": downloaded, "total": downloaded }),
    );
    Ok(format!("{:x}", hasher.finalize()))
}

/// HTTP client for tool installs: the download engine's (rustls with the
/// bundled Mozilla roots, so Windows' lazily filled root store can't break
/// it) and the user's proxy setting, which tool installs used to ignore.
fn tool_client(app: &AppHandle) -> Result<reqwest::Client, String> {
    let proxy = app
        .try_state::<crate::engine::DownloadManager>()
        .map(|m| m.get_settings().proxy_url)
        .unwrap_or_default();
    crate::engine::build_client(&proxy)
}

/// "error sending request for url (...)" alone hid why an install failed;
/// append each underlying cause (connection reset, certificate, DNS...).
fn error_chain(e: &dyn std::error::Error) -> String {
    let mut msg = e.to_string();
    let mut source = e.source();
    while let Some(s) = source {
        let part = s.to_string();
        if !msg.contains(&part) {
            msg.push_str(": ");
            msg.push_str(&part);
        }
        source = s.source();
    }
    msg
}

/// Fetch a small text file (a checksum list).
async fn fetch_text(app: &AppHandle, url: &str) -> Result<String, String> {
    tool_client(app)?
        .get(url)
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("cannot download checksums: {}", error_chain(&e)))?
        .text()
        .await
        .map_err(|e| format!("cannot download checksums: {}", error_chain(&e)))
}

/// The SHA-256 listed for `file` in a sha256sum-style list
/// ("<hex>  <name>" or "<hex> *<name>"), lowercased.
fn expected_sha256(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let mut parts = line.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file && hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

/// Refuse a tool whose bytes do not match its published checksum, and
/// delete the download so nothing unverified is left to run.
fn verify_sha256(tool: &str, path: &Path, actual: &str, sums: &str, file: &str) -> Result<(), String> {
    let ok = expected_sha256(sums, file).is_some_and(|e| e == actual);
    if !ok {
        let _ = std::fs::remove_file(path);
        return Err(format!(
            "{tool} failed its checksum check and was not installed. Please try again later."
        ));
    }
    Ok(())
}

/// The download finished but the file is gone before we could use it. Some
/// antivirus products (Kaspersky in particular) quarantine yt-dlp as a "risk
/// tool" seconds after it lands; Windows then reports a bare "file not found".
fn removed_after_download(tool: &str, dir: &Path) -> String {
    format!(
        "{tool} was downloaded, but the file was removed before it could be installed. \
         This is usually an antivirus scanning it: wait a minute and check again, since \
         the file often comes back. If it doesn't, check the antivirus quarantine, or add \
         an exclusion for {}",
        dir.display()
    )
}

pub async fn install_ytdlp(app: &AppHandle) -> Result<ToolsStatus, String> {
    let Some(asset) = YTDLP_ASSET else {
        return Err("Automatic install isn't available on this system; install yt-dlp from your package manager".into());
    };
    {
        let dir = tools_dir(app);
        let dest = dir.join(YTDLP_EXE);
        let tmp = dir.join(format!("{YTDLP_EXE}.tmp"));
        let tag = latest_ytdlp_version(app)
            .await
            .ok_or("cannot find the latest yt-dlp release. Check your connection and try again.")?;
        let sums = fetch_text(app, &format!("{YTDLP_RELEASE_BASE}/{tag}/SHA2-256SUMS")).await?;
        let actual =
            fetch_to_file(app, &format!("{YTDLP_RELEASE_BASE}/{tag}/{asset}"), &tmp, "yt-dlp")
                .await?;
        if !tmp.exists() {
            return Err(removed_after_download("yt-dlp", &dir));
        }
        verify_sha256("yt-dlp", &tmp, &actual, &sums, asset)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("cannot install yt-dlp: {e}"))?;
        }
        // Replace atomically so a running yt-dlp never gets half a binary.
        std::fs::rename(&tmp, &dest).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                removed_after_download("yt-dlp", &dir)
            } else {
                format!("cannot install yt-dlp: {e}")
            }
        })?;
        if !dest.exists() {
            return Err(removed_after_download("yt-dlp", &dir));
        }
        Ok(status(app).await)
    }
}

pub async fn install_ffmpeg(app: &AppHandle) -> Result<ToolsStatus, String> {
    // Every Linux distro packages a current FFmpeg, so Settings points there.
    #[cfg(not(windows))]
    return Err("Install FFmpeg from your package manager, for example: sudo apt install ffmpeg".into());
    #[cfg(windows)]
    {
        let dir = tools_dir(app);
        let zip_path = dir.join("ffmpeg.zip.tmp");
        let sums = fetch_text(app, &format!("{FFMPEG_RELEASE_BASE}/checksums.sha256")).await?;
        let actual = fetch_to_file(
            app,
            &format!("{FFMPEG_RELEASE_BASE}/{FFMPEG_ZIP_NAME}"),
            &zip_path,
            "ffmpeg",
        )
        .await?;
        if !zip_path.exists() {
            return Err(removed_after_download("ffmpeg", &dir));
        }
        verify_sha256("ffmpeg", &zip_path, &actual, &sums, FFMPEG_ZIP_NAME)?;
        let dir2 = dir.clone();
        let zip2 = zip_path.clone();
        // Pull just ffmpeg.exe/ffprobe.exe out of the ~180 MB build zip.
        tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
            let file = std::fs::File::open(&zip2).map_err(|e| e.to_string())?;
            let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
            let mut extracted = 0;
            for i in 0..archive.len() {
                let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
                // zip 9 reports names it can't decode as an error; such an
                // entry can't be one of the two files we want, so skip it.
                let Ok(full) = entry.name() else { continue };
                let name = full.rsplit('/').next().unwrap_or("").to_string();
                if name == "ffmpeg.exe" || name == "ffprobe.exe" {
                    let mut out =
                        std::fs::File::create(dir2.join(&name)).map_err(|e| e.to_string())?;
                    std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
                    extracted += 1;
                }
            }
            if extracted == 0 {
                return Err("ffmpeg.exe not found in the downloaded archive".into());
            }
            Ok(())
        })
        .await
        .map_err(|e| e.to_string())??;
        let _ = std::fs::remove_file(&zip_path);
        Ok(status(app).await)
    }
}

/// Deno's Linux checksum files are sha256sum lines, but the Windows one is
/// PowerShell `Get-FileHash` output ("Hash : CBA8..."). Normalize the latter
/// to a sha256sum line so `verify_sha256` reads both.
fn deno_sums(raw: &str, asset: &str) -> String {
    if expected_sha256(raw, asset).is_some() {
        return raw.to_string();
    }
    raw.lines()
        .find_map(|l| {
            let (key, value) = l.split_once(':')?;
            (key.trim() == "Hash").then(|| format!("{}  {asset}", value.trim()))
        })
        .unwrap_or_default()
}

/// Install Deno into the tools dir from the official release zip, checked
/// against the `.sha256sum` published next to it in the same release.
pub async fn install_deno(app: &AppHandle) -> Result<ToolsStatus, String> {
    let Some(asset) = DENO_ASSET else {
        return Err("Automatic install isn't available on this system; install Deno from deno.com".into());
    };
    let dir = tools_dir(app);
    let zip_path = dir.join("deno.zip.tmp");
    let tag = latest_release_tag(app, "https://github.com/denoland/deno/releases/latest")
        .await
        .ok_or("cannot find the latest Deno release. Check your connection and try again.")?;
    let sums = deno_sums(
        &fetch_text(app, &format!("{DENO_RELEASE_BASE}/{tag}/{asset}.sha256sum")).await?,
        asset,
    );
    let actual =
        fetch_to_file(app, &format!("{DENO_RELEASE_BASE}/{tag}/{asset}"), &zip_path, "deno").await?;
    if !zip_path.exists() {
        return Err(removed_after_download("Deno", &dir));
    }
    verify_sha256("Deno", &zip_path, &actual, &sums, asset)?;
    let dest = dir.join(DENO_EXE);
    let tmp = dir.join(format!("{DENO_EXE}.tmp"));
    let zip2 = zip_path.clone();
    let tmp2 = tmp.clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<(), String> {
        let file = std::fs::File::open(&zip2).map_err(|e| e.to_string())?;
        let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
        let mut entry = archive
            .by_name(DENO_EXE)
            .map_err(|_| format!("{DENO_EXE} not found in the downloaded archive"))?;
        let mut out = std::fs::File::create(&tmp2).map_err(|e| e.to_string())?;
        std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    let _ = std::fs::remove_file(&zip_path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755))
            .map_err(|e| format!("cannot install Deno: {e}"))?;
    }
    std::fs::rename(&tmp, &dest).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            removed_after_download("Deno", &dir)
        } else {
            format!("cannot install Deno: {e}")
        }
    })?;
    Ok(status(app).await)
}

// ---------------------------------------------------------------------------
// Browser cookies for sign-in-gated videos
// ---------------------------------------------------------------------------

/// One cookie handed over by the browser extension with a /grab request.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GrabCookie {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub domain: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub secure: bool,
    /// Unix seconds; 0 = session cookie.
    #[serde(default)]
    pub expires: u64,
}

pub struct JarEntry {
    host: String,
    cookies: Vec<GrabCookie>,
    /// Set once a cookie-assisted probe succeeds; same-host video downloads
    /// then run yt-dlp with the cookies too, so the queued download doesn't
    /// fail on the same sign-in wall the probe just cleared.
    armed: bool,
}

/// Cookies from the latest extension /grab, memory only. A single slot is
/// enough: the Grab Video dialog handles one page at a time, and each new
/// /grab replaces the previous entry. Nothing here ever reaches the DB; an
/// app restart simply forgets them.
#[derive(Default)]
pub struct GrabCookieJar(std::sync::Mutex<Option<JarEntry>>);

const MAX_JAR_COOKIES: usize = 200;

impl GrabCookieJar {
    /// Replace the jar with this grab's cookies (or clear it when empty).
    pub fn store(&self, host: String, mut cookies: Vec<GrabCookie>) {
        cookies.truncate(MAX_JAR_COOKIES);
        *self.0.lock().unwrap() = (!cookies.is_empty()).then_some(JarEntry {
            host,
            cookies,
            armed: false,
        });
    }

    fn for_host(&self, host: &str, armed_only: bool) -> Option<Vec<GrabCookie>> {
        self.0
            .lock()
            .unwrap()
            .as_ref()
            .filter(|e| host_matches(&e.host, host) && (!armed_only || e.armed))
            .map(|e| e.cookies.clone())
    }

    fn arm(&self, host: &str) {
        if let Some(e) = self.0.lock().unwrap().as_mut() {
            if host_matches(&e.host, host) {
                e.armed = true;
            }
        }
    }
}

/// Same site, ignoring a leading "www." (a grab from www.youtube.com must
/// cover playlist entry URLs on youtube.com and vice versa).
fn host_matches(a: &str, b: &str) -> bool {
    fn norm(h: &str) -> &str {
        h.strip_prefix("www.").unwrap_or(h)
    }
    norm(&a.to_ascii_lowercase()) == norm(&b.to_ascii_lowercase())
}

fn url_host(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()?
        .host_str()
        .map(|h| h.to_ascii_lowercase())
}

/// Delete cookie files a previous run left behind. The Drop guard below
/// cannot run if the app is killed or the machine loses power mid-download.
pub fn sweep_stale_cookie_files() {
    if let Ok(rd) = std::fs::read_dir(std::env::temp_dir()) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with("apex-grab-") && name.ends_with(".txt") {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}

/// Netscape cookies.txt written for a single yt-dlp run; deleted on drop so
/// the cookies never outlive the process call.
struct TempCookieFile(PathBuf);

impl Drop for TempCookieFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Create a file only the current user can read. /tmp is shared on Linux and
/// the default mode lets everyone read it; on Windows the temp folder is
/// already private to the user.
fn write_private(path: &Path, contents: &str) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(contents.as_bytes())
}

fn write_cookie_file(url: &str, cookies: &[GrabCookie]) -> Result<TempCookieFile, String> {
    fn clean(s: &str) -> String {
        s.replace(['\t', '\r', '\n'], "")
    }
    let fallback_host = url_host(url).unwrap_or_default();
    let mut out = String::from("# Netscape HTTP Cookie File\n");
    for c in cookies {
        let name = clean(&c.name);
        if name.is_empty() {
            continue;
        }
        let domain = if c.domain.is_empty() {
            fallback_host.clone()
        } else {
            clean(&c.domain)
        };
        let include_sub = if domain.starts_with('.') { "TRUE" } else { "FALSE" };
        let path = if c.path.is_empty() { "/".into() } else { clean(&c.path) };
        let secure = if c.secure { "TRUE" } else { "FALSE" };
        out.push_str(&format!(
            "{domain}\t{include_sub}\t{path}\t{secure}\t{}\t{name}\t{}\n",
            c.expires,
            clean(&c.value)
        ));
    }
    let file = std::env::temp_dir().join(format!("apex-grab-{}.txt", uuid::Uuid::new_v4()));
    write_private(&file, &out).map_err(|e| format!("cannot write cookie file: {e}"))?;
    Ok(TempCookieFile(file))
}

// ---------------------------------------------------------------------------
// Sniffed streams
// ---------------------------------------------------------------------------

/// A stream manifest the extension saw the page's player fetch, with the
/// headers it went out with. Script-built players never put this URL in the
/// page, and the stream host commonly 403s without the player's Referer.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct GrabStream {
    pub url: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub user_agent: String,
}

/// Recent sniffed streams, memory only, so the probe of a stream URL from
/// the Grab Video dialog can send the headers it needs. add_video copies
/// them onto the download row, where they survive restarts like any
/// captured download's headers.
#[derive(Default)]
pub struct StreamHints(std::sync::Mutex<Vec<GrabStream>>);

const MAX_STREAM_HINTS: usize = 20;

impl StreamHints {
    pub fn store(&self, s: GrabStream) {
        let mut v = self.0.lock().unwrap();
        v.retain(|x| x.url != s.url);
        v.push(s);
        if v.len() > MAX_STREAM_HINTS {
            v.remove(0);
        }
    }

    /// Headers for exactly this URL, as stored on a download row.
    pub fn headers_for(&self, url: &str) -> Vec<(String, String)> {
        let v = self.0.lock().unwrap();
        let Some(s) = v.iter().rev().find(|s| s.url == url) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (k, val) in [("referer", &s.referer), ("user-agent", &s.user_agent)] {
            let val = val.replace(['\r', '\n'], "");
            if !val.trim().is_empty() {
                out.push((k.to_string(), val));
            }
        }
        out
    }
}

/// --referer / --user-agent for a yt-dlp run. Only these two: cookies have
/// their own opt-in path, and nothing else from the browser is trusted here.
fn push_header_args(cmd: &mut tokio::process::Command, headers: &[(String, String)]) {
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("referer") {
            cmd.arg("--referer").arg(v);
        } else if k.eq_ignore_ascii_case("user-agent") {
            cmd.arg("--user-agent").arg(v);
        }
    }
}

// ---------------------------------------------------------------------------
// Probing
// ---------------------------------------------------------------------------

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct FormatOption {
    /// yt-dlp -f selector string.
    pub selector: String,
    pub label: String,
    pub ext: String,
    pub audio_only: bool,
    pub size_bytes: Option<u64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PlaylistEntry {
    pub url: String,
    pub title: String,
    pub duration_seconds: Option<f64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SubtitleTrack {
    /// Language code as yt-dlp knows it ("en", "pt-BR").
    pub lang: String,
    /// The extractor's own name for the track when it gives one.
    pub label: String,
    /// A machine transcript rather than a published track. These need
    /// --write-auto-subs, and are worth marking: the quality is not the same.
    pub auto: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VideoProbe {
    pub title: String,
    pub uploader: Option<String>,
    pub duration_seconds: Option<f64>,
    pub thumbnail: Option<String>,
    pub has_ffmpeg: bool,
    pub options: Vec<FormatOption>,
    /// Present when the URL is a playlist: its videos, in playlist order.
    /// `options` then holds generic quality ladders (per-video formats vary).
    pub playlist: Option<Vec<PlaylistEntry>>,
    /// Subtitle tracks on offer, published ones first. Empty for playlists:
    /// the flat probe never looks inside the individual videos.
    pub subtitles: Vec<SubtitleTrack>,
}

const MAX_PLAYLIST_ENTRIES: usize = 200;

pub async fn probe(
    app: &AppHandle,
    url: &str,
    use_browser_cookies: bool,
) -> Result<VideoProbe, String> {
    let ytdlp = find_ytdlp(app)
        .ok_or("yt-dlp is not installed; install it under Settings → Video Grabber")?;
    let proxy_url = app
        .try_state::<crate::engine::DownloadManager>()
        .map(|m| m.get_settings().proxy_url)
        .unwrap_or_default();
    // Opt-in only: the user clicked "Retry using your browser sign-in" after
    // a sign-in-gated failure. The cookies came in with the extension's /grab
    // and sit in the memory-only jar.
    let host = url_host(url);
    let cookie_file = if use_browser_cookies {
        let cookies = host
            .as_deref()
            .and_then(|h| app.state::<GrabCookieJar>().for_host(h, false))
            .ok_or(
                "No browser cookies are available for this site. Use Grab video from the browser extension again.",
            )?;
        Some(write_cookie_file(url, &cookies)?)
    } else {
        None
    };
    // --flat-playlist: playlist URLs list their entries without probing each
    // video (fast); plain video URLs still return full format data.
    let mut cmd = command(&ytdlp);
    cmd.args(["-J", "--flat-playlist", "--no-warnings"]);
    push_js_runtime_arg(app, &mut cmd);
    if !proxy_url.is_empty() {
        cmd.args(CONFIG_FROM_STDIN).stdin(Stdio::piped());
    }
    if let Some(f) = &cookie_file {
        cmd.arg("--cookies").arg(&f.0);
    }
    if let Some(hints) = app.try_state::<StreamHints>() {
        push_header_args(&mut cmd, &hints.headers_for(url));
    }
    cmd.arg("--").arg(url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    let mut child = cmd.spawn().map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    send_proxy(&mut child, &proxy_url).await?;
    let output = tokio::time::timeout(Duration::from_secs(90), child.wait_with_output())
        .await
        .map_err(|_| "yt-dlp timed out while analyzing the URL".to_string())?
        .map_err(|e| format!("cannot run yt-dlp: {e}"))?;

    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr);
        let last = err
            .lines()
            .rev()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("yt-dlp failed");
        return Err(last.trim().trim_start_matches("ERROR: ").to_string());
    }

    let json: serde_json::Value =
        serde_json::from_slice(&output.stdout).map_err(|e| format!("bad yt-dlp output: {e}"))?;
    // The cookies worked here, so the queued download for this site will hit
    // the same wall; arm the jar so drive_video runs with them too.
    if use_browser_cookies {
        if let Some(h) = &host {
            app.state::<GrabCookieJar>().arm(h);
        }
    }
    let has_ffmpeg = find_ffmpeg(app).is_some();
    if json["_type"].as_str() == Some("playlist") {
        Ok(build_playlist_probe(&json, has_ffmpeg))
    } else {
        Ok(build_probe(&json, has_ffmpeg))
    }
}

fn build_playlist_probe(json: &serde_json::Value, has_ffmpeg: bool) -> VideoProbe {
    let entries = json["entries"]
        .as_array()
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|e| {
            let title = e["title"].as_str().unwrap_or("video").to_string();
            let url = e["webpage_url"]
                .as_str()
                .or_else(|| e["url"].as_str())
                .filter(|u| u.starts_with("http"))
                .map(String::from)
                .or_else(|| {
                    // Flat YouTube entries sometimes carry only the video id.
                    let id = e["id"].as_str()?;
                    let ie = e["ie_key"].as_str().unwrap_or_default().to_lowercase();
                    ie.contains("youtube")
                        .then(|| format!("https://www.youtube.com/watch?v={id}"))
                })?;
            Some(PlaylistEntry {
                url,
                title,
                duration_seconds: e["duration"].as_f64(),
            })
        })
        .take(MAX_PLAYLIST_ENTRIES)
        .collect::<Vec<_>>();

    // Generic ladder - per-video formats differ, so offer height caps.
    let sel = |h: u64| {
        if has_ffmpeg {
            format!("bv*[height<={h}]+ba/b[height<={h}]")
        } else {
            format!("b[height<={h}]")
        }
    };
    let mut options = vec![FormatOption {
        selector: if has_ffmpeg { "bv*+ba/b".into() } else { "b".into() },
        label: "Best available".into(),
        ext: "mp4".into(),
        audio_only: false,
        size_bytes: None,
    }];
    for h in [1080u64, 720, 480, 360] {
        options.push(FormatOption {
            selector: sel(h),
            label: format!("Up to {h}p"),
            ext: "mp4".into(),
            audio_only: false,
            size_bytes: None,
        });
    }
    options.push(FormatOption {
        selector: "ba[ext=m4a]/ba/b".into(),
        label: "Audio only".into(),
        ext: "m4a".into(),
        audio_only: true,
        size_bytes: None,
    });

    VideoProbe {
        title: json["title"].as_str().unwrap_or("Playlist").to_string(),
        uploader: json["uploader"]
            .as_str()
            .or_else(|| json["channel"].as_str())
            .map(String::from),
        duration_seconds: None,
        thumbnail: json["thumbnails"]
            .as_array()
            .and_then(|t| t.last())
            .and_then(|t| t["url"].as_str())
            .map(String::from),
        has_ffmpeg,
        options,
        playlist: Some(entries),
        subtitles: Vec::new(),
    }
}

fn build_probe(json: &serde_json::Value, has_ffmpeg: bool) -> VideoProbe {
    let title = json["title"].as_str().unwrap_or("video").to_string();
    let formats: Vec<&serde_json::Value> = json["formats"]
        .as_array()
        .map(|a| a.iter().collect())
        .unwrap_or_default();

    fn size_of(f: &serde_json::Value) -> Option<u64> {
        f["filesize"]
            .as_u64()
            .or_else(|| f["filesize_approx"].as_u64())
    }
    fn is_video(f: &serde_json::Value) -> bool {
        f["vcodec"].as_str().map_or(false, |v| v != "none") && f["height"].as_u64().is_some()
    }
    fn is_audio_only(f: &serde_json::Value) -> bool {
        f["acodec"].as_str().map_or(false, |a| a != "none")
            && f["vcodec"].as_str().map_or(true, |v| v == "none")
    }
    fn is_progressive(f: &serde_json::Value) -> bool {
        is_video(f) && f["acodec"].as_str().map_or(false, |a| a != "none")
    }

    // Best audio-stream size, used to estimate merged sizes.
    let best_audio_size = formats
        .iter()
        .copied()
        .filter(|f| is_audio_only(f))
        .filter_map(size_of)
        .max();

    // With ffmpeg any video stream can be merged with audio; without it only
    // progressive (audio+video in one file) formats play back correctly.
    let candidates: Vec<&serde_json::Value> = if has_ffmpeg {
        formats.iter().copied().filter(|f| is_video(f)).collect()
    } else {
        formats.iter().copied().filter(|f| is_progressive(f)).collect()
    };

    let mut heights: Vec<u64> = candidates
        .iter()
        .filter_map(|f| f["height"].as_u64())
        .collect();
    heights.sort_unstable();
    heights.dedup();
    heights.reverse();
    heights.truncate(8);

    let mut options = Vec::new();
    for h in &heights {
        // Size estimate: the largest stream at this height (+ audio if merging).
        let vsize = candidates
            .iter()
            .copied()
            .filter(|f| f["height"].as_u64() == Some(*h))
            .filter_map(size_of)
            .max();
        let (selector, ext, size) = if has_ffmpeg {
            (
                format!("bv*[height<={h}]+ba/b[height<={h}]"),
                "mp4".to_string(),
                vsize.map(|v| v + best_audio_size.unwrap_or(0)),
            )
        } else {
            let ext = candidates
                .iter()
                .copied()
                .filter(|f| f["height"].as_u64() == Some(*h))
                .last()
                .and_then(|f| f["ext"].as_str())
                .unwrap_or("mp4")
                .to_string();
            (format!("b[height<={h}]"), ext, vsize)
        };
        let fps = candidates
            .iter()
            .copied()
            .filter(|f| f["height"].as_u64() == Some(*h))
            .filter_map(|f| f["fps"].as_f64())
            .fold(0.0f64, f64::max);
        let fps_label = if fps > 40.0 {
            format!("{}", fps.round() as u64)
        } else {
            String::new()
        };
        options.push(FormatOption {
            selector,
            label: format!("{h}p{fps_label}"),
            ext,
            audio_only: false,
            size_bytes: size,
        });
    }

    if best_audio_size.is_some() || !formats.is_empty() {
        let audio_ext = formats
            .iter()
            .copied()
            .filter(|f| is_audio_only(f))
            .max_by_key(|f| size_of(f).unwrap_or(0))
            .and_then(|f| f["ext"].as_str())
            .unwrap_or("m4a")
            .to_string();
        options.push(FormatOption {
            selector: "ba[ext=m4a]/ba/b".into(),
            label: "Audio only".into(),
            ext: audio_ext,
            audio_only: true,
            size_bytes: best_audio_size,
        });
    }

    // No parseable formats at all (some extractors return a single URL):
    // offer plain "best".
    if options.is_empty() {
        options.push(FormatOption {
            selector: "b".into(),
            label: "Best available".into(),
            ext: json["ext"].as_str().unwrap_or("mp4").to_string(),
            audio_only: false,
            size_bytes: size_of(json),
        });
    }

    VideoProbe {
        title,
        uploader: json["uploader"]
            .as_str()
            .or_else(|| json["channel"].as_str())
            .map(String::from),
        duration_seconds: json["duration"].as_f64(),
        thumbnail: json["thumbnail"].as_str().map(String::from),
        has_ffmpeg,
        options,
        playlist: None,
        subtitles: subtitle_tracks(json),
    }
}

/// Flatten yt-dlp's `subtitles` and `automatic_captions` maps into one list.
///
/// Published tracks come first; auto-captions follow, minus any language the
/// publisher already covers. YouTube offers machine translation into ~190
/// languages, so the tail is long by nature - it is capped rather than
/// truncated arbitrarily in the middle of the alphabet.
fn subtitle_tracks(json: &serde_json::Value) -> Vec<SubtitleTrack> {
    const MAX_SUBTITLE_TRACKS: usize = 300;

    fn collect(v: &serde_json::Value, auto: bool) -> Vec<SubtitleTrack> {
        let mut out: Vec<SubtitleTrack> = v
            .as_object()
            .map(|m| {
                m.iter()
                    // "live_chat" is a transcript of the chat replay, not
                    // subtitles, and yt-dlp lists it alongside them.
                    .filter(|(lang, _)| lang.as_str() != "live_chat")
                    .map(|(lang, entries)| {
                        let label = entries
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(|e| e["name"].as_str())
                            .unwrap_or(lang)
                            .to_string();
                        SubtitleTrack {
                            lang: lang.clone(),
                            label,
                            auto,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.sort_by(|a, b| a.label.to_lowercase().cmp(&b.label.to_lowercase()));
        out
    }

    let mut tracks = collect(&json["subtitles"], false);
    let published: std::collections::HashSet<String> =
        tracks.iter().map(|t| t.lang.clone()).collect();
    tracks.extend(
        collect(&json["automatic_captions"], true)
            .into_iter()
            .filter(|t| !published.contains(&t.lang)),
    );
    tracks.truncate(MAX_SUBTITLE_TRACKS);
    tracks
}

// ---------------------------------------------------------------------------
// Downloading
// ---------------------------------------------------------------------------

/// Drive a `kind == "video"` download through a yt-dlp child process.
/// Returns Ok(true) on completion, Ok(false) when cancelled, Err on failure -
/// the same contract as the HTTP engine's `drive_download`.
pub(crate) async fn drive_video(ctx: &TaskCtx, d: &mut Download) -> Result<bool, String> {
    let ytdlp = find_ytdlp(&ctx.app)
        .ok_or("yt-dlp is not installed; install it under Settings → Video Grabber")?;
    let ffmpeg = find_ffmpeg(&ctx.app);

    std::fs::create_dir_all(&d.save_path).map_err(|e| format!("cannot create folder: {e}"))?;

    // Output template: our chosen stem + yt-dlp's real extension (merging can
    // change it). Literal '%' in a title would be read as a template field.
    let stem = Path::new(&d.name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| d.name.clone());
    // yt-dlp never overwrites - an existing "<stem>.mp4" would make it report
    // instant success without downloading. Mirror the HTTP engine: pick a
    // free " (n)" stem. Partials (.part/.ytdl) don't count, so resumes keep
    // their stem and continue.
    let stem = dedupe_stem(&d.save_path, &without_expansions(&stem));
    if let Some(ext) = Path::new(&d.name).extension() {
        d.name = format!("{}.{}", stem, ext.to_string_lossy());
    }
    let template = format!("{}.%(ext)s", stem.replace('%', "%%"));

    let selector = d
        .video_format
        .clone()
        .unwrap_or_else(|| "bv*+ba/b".to_string());
    let (global_limit, proxy_url) = {
        let s = ctx.settings.lock().unwrap();
        (s.speed_limit_kbps, s.proxy_url.clone())
    };
    // yt-dlp takes a single -r, so honor the tighter of the two caps.
    let speed_limit = match (d.speed_limit_kbps, global_limit) {
        (0, g) => g,
        (t, 0) => t,
        (t, g) => t.min(g),
    };

    // The audio-only ladder entry is the one selector that asks for no video.
    let audio_only = d.video_format.as_deref().unwrap_or("").contains("ba[ext");

    let mut cmd = command(&ytdlp);
    cmd.args([
        "--no-playlist",
        "--no-warnings",
        "--quiet",
        "--progress",
        "--newline",
        "--progress-template",
        "download:APEXP|%(progress.downloaded_bytes)s|%(progress.total_bytes)s|%(progress.total_bytes_estimate)s|%(progress.speed)s|%(progress.eta)s|%(info.filesize,info.filesize_approx)s",
        "--print",
        "after_move:filepath",
        "-N",
        "4",
    ]);
    cmd.arg("-f").arg(&selector);
    cmd.arg("-P").arg(&d.save_path);
    cmd.arg("-o").arg(&template);
    if let Some(ff) = &ffmpeg {
        if let Some(dir) = ff.parent() {
            cmd.arg("--ffmpeg-location").arg(dir);
        }
        if !audio_only {
            // Only meaningful when streams are merged; mp4 plays everywhere.
            cmd.arg("--merge-output-format").arg("mp4");
        }
    }
    // Subtitles, when one was picked in the quality dialog. Skipped for
    // audio-only pulls, where there is no picture to caption and no
    // container that would take an embedded track.
    if let (Some(track), false) = (d.subtitle_lang.as_deref(), audio_only) {
        let (flag, lang) = match track.strip_prefix("auto:") {
            Some(lang) => ("--write-auto-subs", lang),
            None => ("--write-subs", track),
        };
        cmd.arg(flag);
        cmd.arg("--sub-langs").arg(lang);
        if ffmpeg.is_some() {
            // Both need ffmpeg: srt is the format every player reads, and
            // embedding puts the track inside the file so it travels with it.
            // The sidecar file is kept as well - some players prefer it.
            cmd.args(["--convert-subs", "srt", "--embed-subs"]);
        }
    }
    if speed_limit > 0 {
        cmd.arg("-r").arg(format!("{speed_limit}K"));
    }
    push_js_runtime_arg(&ctx.app, &mut cmd);
    if !proxy_url.is_empty() {
        cmd.args(CONFIG_FROM_STDIN).stdin(Stdio::piped());
    }
    // Armed jar (the user's cookie-assisted probe succeeded for this site):
    // run the download with the same browser cookies. The temp file lives
    // only as long as this function; a restart loses the jar and the
    // download fails with the plain sign-in error instead.
    let cookie_guard = url_host(&d.url)
        .and_then(|h| ctx.app.try_state::<GrabCookieJar>()?.for_host(&h, true))
        .and_then(|cookies| write_cookie_file(&d.url, &cookies).ok());
    if let Some(f) = &cookie_guard {
        cmd.arg("--cookies").arg(&f.0);
    }
    push_header_args(&mut cmd, &d.request_headers);
    cmd.arg("--").arg(&d.url);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    let mut child = cmd.spawn().map_err(|e| format!("cannot run yt-dlp: {e}"))?;
    send_proxy(&mut child, &proxy_url).await?;
    let stdout = child.stdout.take().ok_or("no stdout from yt-dlp")?;
    let stderr = child.stderr.take().ok_or("no stderr from yt-dlp")?;

    // Collect stderr in the background for error reporting.
    let stderr_task = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut tail: Vec<String> = Vec::new();
        while let Ok(Some(line)) = lines.next_line().await {
            if !line.trim().is_empty() {
                tail.push(line);
                if tail.len() > 20 {
                    tail.remove(0);
                }
            }
        }
        tail
    });

    let mut lines = BufReader::new(stdout).lines();
    let mut final_file: Option<String> = None;
    let mut last_emit = Instant::now();
    let mut last_save = Instant::now();
    // Never shrink below what an earlier run of this download reached: a
    // resume starts a fresh yt-dlp whose own counts only cover what's left.
    let mut peak_total: u64 = d.size_bytes;
    let mut phase_base: u64 = 0; // bytes finished in earlier phases (video, then audio)
    let mut prev_downloaded: u64 = 0;

    let cancelled = loop {
        let line = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                let _ = child.start_kill();
                let _ = tokio::time::timeout(Duration::from_secs(5), child.wait()).await;
                break true;
            }
            l = lines.next_line() => match l {
                Ok(Some(l)) => l,
                _ => break false, // stdout closed: process is done
            },
        };
        if let Some(rest) = line.strip_prefix("APEXP|") {
            let mut it = rest.split('|');
            let num = |s: Option<&str>| s.and_then(|v| v.trim().parse::<f64>().ok());
            let downloaded = num(it.next()).unwrap_or(0.0) as u64;
            let total = num(it.next());
            let estimate = num(it.next());
            let speed = num(it.next()).unwrap_or(0.0);
            let eta = num(it.next()).unwrap_or(0.0);
            // Size of the whole download: for a merged format, yt-dlp sums
            // the video and audio streams. Without it the total only knew
            // the streams seen so far, so the video part ran to 100% and the
            // bar fell back when the audio started. "NA" when the site gives
            // no size; the per-stream totals below remain the fallback.
            let whole = num(it.next()).unwrap_or(0.0) as u64;

            // A merged download runs as two sequential files (video then
            // audio); a new file resets downloaded_bytes. Accumulate phases so
            // the visible progress never jumps backwards.
            if downloaded < prev_downloaded {
                phase_base = phase_base.saturating_add(prev_downloaded);
            }
            prev_downloaded = downloaded;

            let this_total = total.or(estimate).unwrap_or(0.0) as u64;
            peak_total = peak_total.max(phase_base.saturating_add(this_total)).max(whole);
            d.downloaded_bytes = phase_base.saturating_add(downloaded);
            d.size_bytes = peak_total.max(d.downloaded_bytes);
            d.progress = if d.size_bytes > 0 {
                (d.downloaded_bytes as f64 / d.size_bytes as f64 * 100.0).min(100.0)
            } else {
                0.0
            };
            d.speed_bytes_per_sec = speed as u64;
            d.eta_seconds = eta as u64;
            d.modified_at = now_millis();

            if last_emit.elapsed() > Duration::from_millis(400) {
                last_emit = Instant::now();
                let _ = ctx.app.emit(EVENT_CHANGED, &*d);
            }
            if last_save.elapsed() > Duration::from_secs(2) {
                last_save = Instant::now();
                let _ = ctx.db.lock().unwrap().upsert_download(d);
            }
        } else if !line.trim().is_empty() {
            // The only non-progress stdout line is --print after_move:filepath.
            final_file = Some(line.trim().to_string());
        }
    };

    if cancelled {
        // yt-dlp keeps .part files; a resume re-runs it and continues.
        return Ok(false);
    }

    let status = child
        .wait()
        .await
        .map_err(|e| format!("yt-dlp did not exit cleanly: {e}"))?;
    let stderr_tail = stderr_task.await.unwrap_or_default();

    if !status.success() {
        let msg = stderr_tail
            .iter()
            .rev()
            .find(|l| l.contains("ERROR") || l.contains("error"))
            .or_else(|| stderr_tail.last())
            .cloned()
            .unwrap_or_else(|| format!("yt-dlp exited with {status}"));
        return Err(msg.trim().trim_start_matches("ERROR: ").to_string());
    }

    // Adopt the real output file (extension may differ from our guess).
    let target = final_file
        .map(PathBuf::from)
        .filter(|p| p.exists())
        .or_else(|| newest_file_with_stem(&d.save_path, &stem))
        .ok_or("yt-dlp finished but the output file was not found")?;
    if let Some(name) = target.file_name() {
        d.name = name.to_string_lossy().to_string();
        d.file_type = file_type_from_name(&d.name);
    }
    if let Ok(meta) = std::fs::metadata(&target) {
        d.size_bytes = meta.len();
        d.downloaded_bytes = meta.len();
    }

    // Mark-of-the-Web, same as engine downloads.
    #[cfg(windows)]
    crate::engine::write_motw(&target, &d.url);

    Ok(true)
}

/// yt-dlp expands environment variables and a leading "~" in its output
/// template, so a video titled "$APPDATA" would be saved outside the chosen
/// folder. There is no escape for either, so replace them. ("%NAME%" is safe:
/// the template doubles every "%".)
fn without_expansions(stem: &str) -> String {
    let s = stem.replace('$', "_");
    match s.strip_prefix('~') {
        Some(rest) => format!("_{rest}"),
        None => s,
    }
}

/// First stem with no completed file ("<stem>.<ext>") in `dir`. In-flight
/// partials don't claim a stem, so a paused download resumes under its own.
fn dedupe_stem(dir: &str, stem: &str) -> String {
    let taken = |s: &str| -> bool {
        let prefix = format!("{s}.");
        std::fs::read_dir(dir).ok().is_some_and(|rd| {
            rd.flatten().any(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                name.strip_prefix(&prefix).is_some_and(|rest| {
                    !rest.contains('.') && !rest.is_empty()
                }) && !name.contains(".part")
                    && !name.ends_with(".ytdl")
            })
        })
    };
    if !taken(stem) {
        return stem.to_string();
    }
    for i in 1..1000 {
        let candidate = format!("{stem} ({i})");
        if !taken(&candidate) {
            return candidate;
        }
    }
    format!("{stem} ({})", uuid::Uuid::new_v4())
}

/// Fallback when --print gave us nothing: the most recent non-partial file in
/// the save dir whose name starts with our stem.
fn newest_file_with_stem(dir: &str, stem: &str) -> Option<PathBuf> {
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with(stem) || name.ends_with(".part") || name.ends_with(".ytdl") {
            continue;
        }
        let modified = e.metadata().and_then(|m| m.modified()).ok()?;
        if best.as_ref().map_or(true, |(t, _)| modified > *t) {
            best = Some((modified, e.path()));
        }
    }
    best.map(|(_, p)| p)
}

/// Delete yt-dlp working files (.part, .ytdl, fragment leftovers) for `d`.
pub fn remove_partials(d: &Download) {
    let stem = Path::new(&d.name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| d.name.clone());
    if stem.is_empty() {
        return;
    }
    if let Ok(rd) = std::fs::read_dir(&d.save_path) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let is_partial =
                name.contains(".part") || name.ends_with(".ytdl") || name.ends_with(".temp.mp4");
            if name.starts_with(&stem) && is_partial && name != d.name {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    const HASH: &str = "3f786850e387550fdab836ed7e6dc881de23001b9b2d3c1c2a0e64c5b4bc2b7a";

    #[test]
    fn proxy_config_quotes_what_yt_dlp_would_misread() {
        assert_eq!(proxy_config("http://u:p#w@h:1"), "--proxy \"http://u:p#w@h:1\"\n");
        assert_eq!(proxy_config(r#"http://u:a"b\c@h"#), "--proxy \"http://u:a\\\"b\\\\c@h\"\n");
        assert_eq!(proxy_config("http://u:\u{e4}@h"), "--proxy \"http://u:%C3%A4@h\"\n");
        // A line break can't smuggle in a second option.
        assert_eq!(proxy_config("http://h\n--exec x"), "--proxy \"http://h--exec x\"\n");
    }

    #[test]
    fn video_names_cannot_expand_into_other_folders() {
        assert_eq!(without_expansions("$APPDATA evil"), "_APPDATA evil");
        assert_eq!(without_expansions("${HOME}evil"), "_{HOME}evil");
        assert_eq!(without_expansions("~evil"), "_evil");
        assert_eq!(without_expansions("5 ~ 10 minutes"), "5 ~ 10 minutes");
    }

    #[cfg(unix)]
    #[test]
    fn cookie_file_is_private_to_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let f = write_cookie_file("https://x.com/", &[]).unwrap();
        let mode = std::fs::metadata(&f.0).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn expected_sha256_finds_the_named_file() {
        let sums = format!("{}  yt-dlp\n{HASH}  yt-dlp.exe\n", "0".repeat(64));
        assert_eq!(expected_sha256(&sums, "yt-dlp.exe").as_deref(), Some(HASH));
        let starred = format!("{}  *ffmpeg.zip\n", HASH.to_uppercase());
        assert_eq!(expected_sha256(&starred, "ffmpeg.zip").as_deref(), Some(HASH));
    }

    #[test]
    fn deno_sums_reads_both_checksum_layouts() {
        let linux = format!("{HASH}  deno-x86_64-unknown-linux-gnu.zip\n");
        let asset = "deno-x86_64-unknown-linux-gnu.zip";
        assert_eq!(expected_sha256(&deno_sums(&linux, asset), asset).as_deref(), Some(HASH));

        let windows = format!(
            "\r\nAlgorithm : SHA256\r\nHash      : {}\r\nPath      : D:\\a\\deno\\deno-x86_64-pc-windows-msvc.zip\r\n",
            HASH.to_uppercase()
        );
        let asset = "deno-x86_64-pc-windows-msvc.zip";
        assert_eq!(expected_sha256(&deno_sums(&windows, asset), asset).as_deref(), Some(HASH));

        assert_eq!(expected_sha256(&deno_sums("garbage", asset), asset), None);
    }

    #[test]
    fn parse_deno_version_takes_the_number() {
        assert_eq!(
            parse_deno_version("deno 2.5.6 (stable, release, x86_64-pc-windows-msvc)").as_deref(),
            Some("2.5.6")
        );
        assert_eq!(parse_deno_version("v8 13.0"), None);
    }

    #[test]
    fn expected_sha256_rejects_missing_or_malformed_entries() {
        assert_eq!(expected_sha256(&format!("{HASH}  other.exe"), "yt-dlp.exe"), None);
        assert_eq!(expected_sha256("abc  yt-dlp.exe", "yt-dlp.exe"), None);
        assert_eq!(expected_sha256("", "yt-dlp.exe"), None);
    }

    #[test]
    fn verify_sha256_deletes_a_mismatched_download() {
        let path = std::env::temp_dir().join(format!("apex-verify-{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"x").unwrap();
        let sums = format!("{HASH}  tool.exe");
        assert!(verify_sha256("tool", &path, &"0".repeat(64), &sums, "tool.exe").is_err());
        assert!(!path.exists());
        std::fs::write(&path, b"x").unwrap();
        assert!(verify_sha256("tool", &path, HASH, &sums, "tool.exe").is_ok());
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn error_chain_appends_each_cause_once() {
        #[derive(Debug)]
        struct Outer(std::io::Error);
        impl std::fmt::Display for Outer {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "error sending request")
            }
        }
        impl std::error::Error for Outer {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let e = Outer(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "connection reset"));
        assert_eq!(error_chain(&e), "error sending request: connection reset");
    }

    #[test]
    fn ffmpeg_version_is_read_from_the_banner() {
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version 7.1.1-essentials_build-www.gyan.dev Copyright (c) 2000-2025"),
            Some("7.1.1".into())
        );
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version 2026-10-01-git-abc123-full_build-www.gyan.dev Copyright"),
            Some("2026-10-01-git-abc123".into())
        );
        assert_eq!(parse_ffmpeg_version("ffmpeg version n7.0 Copyright"), Some("n7.0".into()));
        assert_eq!(
            parse_ffmpeg_version("ffmpeg version N-127588-g0b19c65afe-20261016 Copyright (c) 2000-2026"),
            Some("nightly 2026-10-16".into())
        );
        assert_eq!(parse_ffmpeg_version("something else"), None);
    }

    #[test]
    fn removed_after_download_names_the_tool_and_folder() {
        let msg = removed_after_download("yt-dlp", Path::new(r"C:\Users\x\AppData\Roaming\app\tools"));
        assert!(msg.starts_with("yt-dlp was downloaded"));
        assert!(msg.contains("antivirus"));
        assert!(msg.ends_with(r"C:\Users\x\AppData\Roaming\app\tools"));
        assert!(!msg.contains('\u{2014}'), "no em dashes in user-facing text");
    }
    use serde_json::json;

    #[test]
    fn published_tracks_come_before_auto_captions() {
        let j = json!({
            "subtitles": { "de": [{ "name": "German" }] },
            "automatic_captions": { "af": [{ "name": "Afrikaans" }] },
        });
        let t = subtitle_tracks(&j);
        assert_eq!(t.len(), 2);
        assert_eq!((t[0].lang.as_str(), t[0].auto), ("de", false));
        assert_eq!((t[1].lang.as_str(), t[1].auto), ("af", true));
    }

    #[test]
    fn a_published_track_hides_the_machine_transcript_for_that_language() {
        // YouTube lists both for the original language; offering the
        // auto-generated twin of a real track is noise.
        let j = json!({
            "subtitles": { "en": [{ "name": "English" }] },
            "automatic_captions": {
                "en": [{ "name": "English (auto)" }],
                "zu": [{ "name": "Zulu" }],
            },
        });
        let t = subtitle_tracks(&j);
        assert_eq!(t.len(), 2);
        assert!(t.iter().any(|x| x.lang == "en" && !x.auto));
        assert!(t.iter().any(|x| x.lang == "zu" && x.auto));
        assert!(!t.iter().any(|x| x.lang == "en" && x.auto));
    }

    #[test]
    fn live_chat_is_not_a_subtitle_track() {
        let j = json!({
            "subtitles": { "live_chat": [{ "name": "Chat replay" }] },
            "automatic_captions": {},
        });
        assert!(subtitle_tracks(&j).is_empty());
    }

    #[test]
    fn a_video_without_subtitles_offers_none() {
        assert!(subtitle_tracks(&json!({})).is_empty());
        assert!(subtitle_tracks(&json!({ "subtitles": {}, "automatic_captions": {} })).is_empty());
    }

    #[test]
    fn a_track_without_a_name_falls_back_to_its_language_code() {
        let j = json!({ "subtitles": { "pt-BR": [{ "ext": "vtt" }] } });
        let t = subtitle_tracks(&j);
        assert_eq!(t[0].label, "pt-BR");
    }

    fn stream(url: &str, referer: &str) -> GrabStream {
        GrabStream { url: url.into(), referer: referer.into(), user_agent: "UA".into() }
    }

    #[test]
    fn stream_hints_match_exact_url_only() {
        let h = StreamHints::default();
        h.store(stream("https://cdn.example/a.m3u8?t=1", "https://site.example/watch/1"));
        assert_eq!(
            h.headers_for("https://cdn.example/a.m3u8?t=1"),
            vec![
                ("referer".to_string(), "https://site.example/watch/1".to_string()),
                ("user-agent".to_string(), "UA".to_string()),
            ]
        );
        assert!(h.headers_for("https://cdn.example/a.m3u8?t=2").is_empty());
    }

    #[test]
    fn stream_hints_strip_newlines_and_skip_empty() {
        let h = StreamHints::default();
        h.store(stream("https://cdn.example/a.m3u8", "https://x/\r\nX-Evil: 1"));
        h.store(GrabStream { user_agent: String::new(), ..stream("https://cdn.example/b.m3u8", "") });
        assert_eq!(h.headers_for("https://cdn.example/a.m3u8")[0].1, "https://x/X-Evil: 1");
        assert!(h.headers_for("https://cdn.example/b.m3u8").is_empty());
    }

    #[test]
    fn stream_hints_are_capped_and_refreshed() {
        let h = StreamHints::default();
        for i in 0..MAX_STREAM_HINTS + 5 {
            h.store(stream(&format!("https://cdn.example/{i}.m3u8"), "r"));
        }
        assert!(h.headers_for("https://cdn.example/0.m3u8").is_empty());
        assert!(!h.headers_for(&format!("https://cdn.example/{}.m3u8", MAX_STREAM_HINTS + 4)).is_empty());
        // re-storing replaces rather than duplicates
        h.store(stream("https://cdn.example/24.m3u8", "new"));
        assert_eq!(h.0.lock().unwrap().len(), MAX_STREAM_HINTS);
        assert_eq!(h.headers_for("https://cdn.example/24.m3u8")[0].1, "new");
    }
}
