use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, Semaphore};

const GITHUB_LATEST_API: &str = "https://api.github.com/repos/QinIndexCode/PortalLAN/releases/latest";
const GITHUB_LATEST_WEB: &str = "https://github.com/QinIndexCode/PortalLAN/releases/latest";
const GITHUB_TAG_PREFIX: &str = "https://github.com/QinIndexCode/PortalLAN/releases/tag/";
const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];
const MIN_APK_BYTES: u64 = 1024 * 1024;
const MAX_APK_BYTES: u64 = 300 * 1024 * 1024;
const MAX_CONCURRENT_HTTP: usize = 16;
pub const TEMP_SHARE_TTL_SECS: u64 = 180;

#[derive(Debug, Clone, serde::Serialize)]
pub struct CachedApkInfo {
    pub path: String,
    pub version: String,
    pub size_bytes: u64,
    pub sha256_hex: String,
    pub verified: bool,
    pub source: String,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct TempShareInfo {
    pub page_url: String,
    pub primary_ip: String,
    pub candidate_urls: Vec<String>,
    pub port: u16,
    pub version: String,
    pub size_bytes: u64,
    pub sha256_hex: String,
    pub expires_at_unix: i64,
    pub ttl_secs: u64,
    pub verified: bool,
}

pub struct TempApkServerHandle {
    pub info: TempShareInfo,
    shutdown_tx: broadcast::Sender<()>,
    stopped: AtomicBool,
}

impl TempApkServerHandle {
    pub fn stop(&self) {
        if !self.stopped.swap(true, Ordering::SeqCst) {
            let _ = self.shutdown_tx.send(());
        }
    }
}

impl Drop for TempApkServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn is_allowed_https_url(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("https://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.split('@').next_back().unwrap_or("");
    let host_only = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    ALLOWED_GITHUB_HOSTS.contains(&host_only.as_str())
}

pub fn compute_sha256_and_verify_apk(path: &Path) -> Result<(u64, String), String> {
    let meta = std::fs::metadata(path).map_err(|e| format!("Failed reading APK metadata: {e}"))?;
    if !meta.is_file() {
        return Err("Selected path is not a regular file.".into());
    }
    let size = meta.len();
    if !(MIN_APK_BYTES..=MAX_APK_BYTES).contains(&size) {
        return Err(format!("APK file size out of expected bounds ({size} bytes)."));
    }
    let mut f = File::open(path).map_err(|e| format!("Failed opening APK: {e}"))?;
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)
        .map_err(|e| format!("Failed reading APK header: {e}"))?;
    if magic != [0x50, 0x4B, 0x03, 0x04] {
        return Err("Invalid APK format (missing ZIP/PK header).".into());
    }
    let mut hasher = Sha256::new();
    hasher.update(magic);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f
            .read(&mut buf)
            .map_err(|e| format!("Failed hashing APK: {e}"))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        hex.push_str(&format!("{b:02x}"));
    }
    Ok((size, hex))
}

fn hidden_curl_cmd() -> Command {
    let mut cmd = Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

fn parse_sha256sums(text: &str, asset_name: &str) -> Option<String> {
    for line in text.lines() {
        let trimmed = line.trim();
        let mut parts = trimmed.split_whitespace();
        let (Some(hash), Some(fname)) = (parts.next(), parts.next()) else {
            continue;
        };
        let fname_clean = fname.trim_start_matches('*');
        if fname_clean == asset_name
            && hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

fn extract_api_digest_sha256(asset: &serde_json::Value) -> Option<String> {
    let raw = asset.get("digest")?.as_str()?;
    let hex = raw
        .strip_prefix("sha256:")
        .or_else(|| raw.strip_prefix("SHA256:"))?;
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex.to_ascii_lowercase())
    } else {
        None
    }
}

pub fn extract_tag_from_redirect_headers(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        if k.trim().eq_ignore_ascii_case("location") {
            let loc = v.trim();
            let raw_tag = loc.strip_prefix(GITHUB_TAG_PREFIX)?;
            let tag = raw_tag.split(['/', '?', '#']).next()?.trim();
            if !tag.is_empty()
                && tag.len() <= 32
                && !tag.contains("..")
                && !tag.starts_with('.')
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            {
                return Some(tag.to_string());
            }
        }
    }
    None
}

fn sanitize_tag(tag: &str) -> Result<String, String> {
    let safe_tag: String = tag
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .collect();
    if safe_tag.is_empty() || safe_tag.len() > 32 {
        return Err("Invalid release tag characters.".into());
    }
    Ok(safe_tag)
}

fn fetch_sums_sha256(sums_url: &str, apk_name: &str, ua: &str) -> Option<String> {
    if !is_allowed_https_url(sums_url) {
        return None;
    }
    let sums_out = hidden_curl_cmd()
        .args([
            "-sSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "15",
            "--max-redirs",
            "5",
            "-w",
            "\n%{url_effective}\n%{http_code}",
            "-H",
            &format!("User-Agent: {ua}"),
            sums_url,
        ])
        .output()
        .ok()?;
    if !sums_out.status.success() {
        return None;
    }
    let txt = String::from_utf8(sums_out.stdout).ok()?;
    let mut lines = txt.rsplitn(3, '\n');
    let code = lines.next().unwrap_or("").trim();
    let eff = lines.next().unwrap_or("").trim();
    let body = lines.next().unwrap_or("");
    if code != "200" || !is_allowed_https_url(eff) {
        return None;
    }
    parse_sha256sums(body, apk_name)
}

fn resolve_latest_via_web(ua: &str) -> Result<(String, String, String, Option<String>), String> {
    let out = hidden_curl_cmd()
        .args([
            "-sSI",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "15",
            "--max-redirs",
            "0",
            "-H",
            &format!("User-Agent: {ua}"),
            GITHUB_LATEST_WEB,
        ])
        .output()
        .map_err(|e| format!("Failed invoking curl.exe: {e}"))?;
    if !out.status.success() {
        return Err("Failed reaching GitHub Releases. Check PC network or pick a local APK.".into());
    }
    let headers = String::from_utf8_lossy(&out.stdout);
    let tag = extract_tag_from_redirect_headers(&headers)
        .ok_or_else(|| "Unable to determine latest release tag from GitHub redirect.".to_string())?;
    let safe_tag = sanitize_tag(&tag)?;
    let apk_name = format!("PortalLAN-{safe_tag}-android-universal.apk");
    let apk_url = format!(
        "https://github.com/QinIndexCode/PortalLAN/releases/download/{safe_tag}/{apk_name}"
    );
    let sums_url = format!(
        "https://github.com/QinIndexCode/PortalLAN/releases/download/{safe_tag}/SHA256SUMS.txt"
    );
    if !is_allowed_https_url(&apk_url) {
        return Err("Blocked non-official APK download host.".into());
    }
    let expected_sha = fetch_sums_sha256(&sums_url, &apk_name, ua);
    Ok((tag, safe_tag, apk_url, expected_sha))
}

fn resolve_latest_via_api(ua: &str) -> Result<(String, String, String, Option<String>), String> {
    if !is_allowed_https_url(GITHUB_LATEST_API) {
        return Err("Blocked non-official API URL.".into());
    }
    let out = hidden_curl_cmd()
        .args([
            "-sSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "20",
            "--max-redirs",
            "5",
            "-w",
            "\n%{url_effective}\n%{http_code}",
            "-H",
            &format!("User-Agent: {ua}"),
            "-H",
            "Accept: application/vnd.github+json",
            GITHUB_LATEST_API,
        ])
        .output()
        .map_err(|e| format!("Failed invoking curl.exe: {e}"))?;
    if !out.status.success() {
        return Err("Failed reaching GitHub Releases. Check PC network or pick a local APK.".into());
    }
    let body_full = String::from_utf8(out.stdout)
        .map_err(|_| "Invalid UTF-8 response from GitHub API.".to_string())?;
    let mut lines = body_full.rsplitn(3, '\n');
    let status_str = lines.next().unwrap_or("").trim();
    let eff_url = lines.next().unwrap_or("").trim();
    let json_body = lines.next().unwrap_or("").trim();
    if !is_allowed_https_url(eff_url) {
        return Err(format!("Blocked unexpected API redirect: {eff_url}"));
    }
    if status_str == "403" || status_str == "429" {
        return Err("GitHub API rate limit reached (HTTP 403/429).".into());
    }
    if status_str != "200" {
        return Err(format!("GitHub API returned HTTP {status_str}."));
    }
    let rel: serde_json::Value =
        serde_json::from_str(json_body).map_err(|e| format!("Invalid GitHub JSON: {e}"))?;
    if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
        || rel.get("prerelease").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        return Err("Latest release is not a stable release.".into());
    }
    let tag = rel
        .get("tag_name")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s.len() <= 32)
        .ok_or_else(|| "Missing tag_name in GitHub release.".to_string())?;
    let safe_tag = sanitize_tag(&tag)?;
    let assets = rel
        .get("assets")
        .and_then(|v| v.as_array())
        .ok_or_else(|| "No release assets found.".to_string())?;
    let apk_asset = assets
        .iter()
        .find(|a| {
            a.get("name")
                .and_then(|v| v.as_str())
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".apk"))
        })
        .ok_or_else(|| format!("Release {tag} has no Android APK asset."))?;
    let apk_name = apk_asset
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("PortalLAN.apk");
    let apk_url = apk_asset
        .get("browser_download_url")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "APK asset missing download URL.".to_string())?
        .to_string();
    if !is_allowed_https_url(&apk_url) {
        return Err("Blocked non-official APK download host.".into());
    }
    let mut expected_sha = extract_api_digest_sha256(apk_asset);
    if expected_sha.is_none() {
        if let Some(sums_url) = assets
            .iter()
            .find(|a| {
                a.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n == "SHA256SUMS.txt")
            })
            .and_then(|a| a.get("browser_download_url"))
            .and_then(|v| v.as_str())
        {
            expected_sha = fetch_sums_sha256(sums_url, apk_name, ua);
        }
    }
    Ok((tag, safe_tag, apk_url, expected_sha))
}

fn is_managed_apk_cache_entry(name: &str) -> bool {
    name.starts_with("PortalLAN-") && (name.ends_with(".apk") || name.ends_with(".apk.part"))
}

/// Removes stale cached `PortalLAN-*.apk` versions and `*.apk.part` files inside `apk_dir`,
/// keeping `keep_file` (when specified). Returns `(removed_count, freed_bytes)`.
pub fn prune_old_cached_apks(apk_dir: &Path, keep_file: Option<&Path>) -> (usize, u64) {
    let Ok(entries) = std::fs::read_dir(apk_dir) else {
        return (0, 0);
    };
    let mut removed = 0usize;
    let mut freed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if keep_file.is_some_and(|k| k == path.as_path()) {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !is_managed_apk_cache_entry(name) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
            freed = freed.saturating_add(meta.len());
        }
    }
    (removed, freed)
}

pub fn reclaimable_apk_cache_bytes(cache_dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(cache_dir.join("apk")) else {
        return 0;
    };
    entries
        .flatten()
        .filter_map(|e| {
            let p = e.path();
            let name = p.file_name()?.to_str()?;
            if !is_managed_apk_cache_entry(name) {
                return None;
            }
            let meta = e.metadata().ok()?;
            meta.is_file().then_some(meta.len())
        })
        .sum()
}

pub fn clear_apk_cache(cache_dir: &Path) -> (usize, u64) {
    prune_old_cached_apks(&cache_dir.join("apk"), None)
}

/// Downloads the latest official Android APK from GitHub Releases (using system HTTPS/proxy),
/// preferring the rate-limit-free `github.com/.../releases/latest` redirect + `SHA256SUMS.txt`
/// and falling back to the REST API if needed. Strictly allowlists GitHub hosts and verifies SHA-256.
pub fn fetch_latest_official_apk(cache_dir: &Path, current_app_ver: &str) -> Result<CachedApkInfo, String> {
    let ua = format!("PortalLAN/{current_app_ver}");
    // Prefer web redirect (no 60 req/hr unauthenticated API limit) whenever SHA256SUMS.txt is present.
    let (tag, safe_tag, apk_url, expected_sha) = match resolve_latest_via_web(&ua) {
        Ok(res) if res.3.is_some() => res,
        Ok(web_res) => match resolve_latest_via_api(&ua) {
            Ok(api_res) => api_res,
            Err(_) => web_res,
        },
        Err(web_err) => resolve_latest_via_api(&ua).map_err(|_| web_err)?,
    };

    let apk_dir = cache_dir.join("apk");
    std::fs::create_dir_all(&apk_dir)
        .map_err(|e| format!("Failed creating APK cache dir: {e}"))?;
    let final_path = apk_dir.join(format!("PortalLAN-{safe_tag}.apk"));

    // Reuse cached file immediately if integrity matches.
    if final_path.exists() {
        if let Ok((sz, actual)) = compute_sha256_and_verify_apk(&final_path) {
            if expected_sha.as_deref().is_none_or(|exp| exp == actual) {
                let _ = prune_old_cached_apks(&apk_dir, Some(&final_path));
                return Ok(CachedApkInfo {
                    path: final_path.display().to_string(),
                    version: tag,
                    size_bytes: sz,
                    sha256_hex: actual,
                    verified: expected_sha.is_some(),
                    source: "github_cache".into(),
                });
            }
        }
    }

    let part_path = apk_dir.join(format!("PortalLAN-{safe_tag}.apk.part"));
    let _ = std::fs::remove_file(&part_path);
    let dl = hidden_curl_cmd()
        .args([
            "-sSL",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "180",
            "--max-redirs",
            "5",
            "--max-filesize",
            &MAX_APK_BYTES.to_string(),
            "-H",
            &format!("User-Agent: {ua}"),
            "-w",
            "%{url_effective}\n%{http_code}",
            "-o",
            &part_path.to_string_lossy(),
            &apk_url,
        ])
        .output()
        .map_err(|e| format!("Failed downloading APK via curl.exe: {e}"))?;
    if !dl.status.success() {
        let _ = std::fs::remove_file(&part_path);
        return Err("APK download failed. Check PC network/proxy or pick a local APK.".into());
    }
    let meta_out = String::from_utf8_lossy(&dl.stdout);
    let mut mlines = meta_out.trim().lines();
    let dl_eff = mlines.next().unwrap_or("").trim();
    let dl_code = mlines.next().unwrap_or("").trim();
    if !is_allowed_https_url(dl_eff) || dl_code != "200" {
        let _ = std::fs::remove_file(&part_path);
        return Err(format!("Blocked or failed APK download (HTTP {dl_code})."));
    }

    let (size, actual_sha) = match compute_sha256_and_verify_apk(&part_path) {
        Ok(v) => v,
        Err(e) => {
            let _ = std::fs::remove_file(&part_path);
            return Err(e);
        }
    };
    if let Some(ref exp) = expected_sha {
        if exp != &actual_sha {
            let _ = std::fs::remove_file(&part_path);
            return Err("SHA-256 verification failed! Downloaded file deleted.".into());
        }
    }

    let _ = std::fs::remove_file(&final_path);
    std::fs::rename(&part_path, &final_path)
        .map_err(|e| format!("Failed finalizing cached APK: {e}"))?;
    let _ = prune_old_cached_apks(&apk_dir, Some(&final_path));

    Ok(CachedApkInfo {
        path: final_path.display().to_string(),
        version: tag,
        size_bytes: size,
        sha256_hex: actual_sha,
        verified: expected_sha.is_some(),
        source: "github".into(),
    })
}

pub fn prepare_local_apk(path: &Path) -> Result<CachedApkInfo, String> {
    let (size, sha) = compute_sha256_and_verify_apk(path)?;
    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "local".into());
    Ok(CachedApkInfo {
        path: path.display().to_string(),
        version: name,
        size_bytes: size,
        sha256_hex: sha,
        verified: false,
        source: "local".into(),
    })
}

pub async fn start_temp_apk_server(
    apk: CachedApkInfo,
    candidate_ips: Vec<String>,
    ttl_secs: u64,
) -> Result<TempApkServerHandle, String> {
    let listener = TcpListener::bind("0.0.0.0:0")
        .await
        .map_err(|e| format!("Failed binding temporary download port: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| e.to_string())?
        .port();
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );
    let primary_ip = candidate_ips
        .first()
        .cloned()
        .unwrap_or_else(|| "127.0.0.1".into());
    let page_path = format!("/d/{token}/");
    let apk_route = format!("/d/{token}/PortalLAN.apk");
    let page_url = format!("http://{primary_ip}:{port}{page_path}");
    let candidate_urls: Vec<String> = candidate_ips
        .iter()
        .map(|ip| format!("http://{ip}:{port}{page_path}"))
        .collect();
    let ttl = if ttl_secs == 0 {
        TEMP_SHARE_TTL_SECS
    } else {
        ttl_secs
    };
    let now_unix = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let expires_at_unix = now_unix + ttl as i64;

    let (shutdown_tx, mut shutdown_rx) = broadcast::channel::<()>(2);
    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_HTTP));
    let apk_path = PathBuf::from(&apk.path);
    let version = apk.version.clone();
    let sha_hex = apk.sha256_hex.clone();
    let size_bytes = apk.size_bytes;
    let verified = apk.verified;
    let ip_label = primary_ip.clone();
    let sd_timer = shutdown_tx.clone();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(ttl)).await;
        let _ = sd_timer.send(());
    });

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_rx.recv() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else { continue };
                    let Ok(permit) = sem.clone().try_acquire_owned() else { continue };
                    let page_p = page_path.clone();
                    let page_no_slash = page_p.trim_end_matches('/').to_string();
                    let apk_r = apk_route.clone();
                    let fpath = apk_path.clone();
                    let ver = version.clone();
                    let sha = sha_hex.clone();
                    let ip_lbl = ip_label.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let _ = tokio::time::timeout(
                            Duration::from_secs(120),
                            handle_http_conn(
                                stream,
                                &page_p,
                                &page_no_slash,
                                &apk_r,
                                &fpath,
                                &ver,
                                &sha,
                                size_bytes,
                                verified,
                                &ip_lbl,
                                expires_at_unix,
                                ttl,
                            ),
                        )
                        .await;
                    });
                }
            }
        }
    });

    Ok(TempApkServerHandle {
        info: TempShareInfo {
            page_url,
            primary_ip,
            candidate_urls,
            port,
            version: apk.version,
            size_bytes: apk.size_bytes,
            sha256_hex: apk.sha256_hex,
            expires_at_unix,
            ttl_secs: ttl,
            verified: apk.verified,
        },
        shutdown_tx,
        stopped: AtomicBool::new(false),
    })
}

#[allow(clippy::too_many_arguments)]
async fn handle_http_conn(
    stream: TcpStream,
    page_path: &str,
    page_no_slash: &str,
    apk_route: &str,
    apk_path: &Path,
    version: &str,
    sha256_hex: &str,
    size_bytes: u64,
    verified: bool,
    host_ip: &str,
    expires_at_unix: i64,
    ttl_secs: u64,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut req_line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut req_line))
        .await
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "req timeout"))??;
    if n == 0 || req_line.len() > 4096 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let path = raw_target.split('?').next().unwrap_or("");

    let mut is_zh = true;
    for _ in 0..64 {
        let mut h = String::new();
        let hn = tokio::time::timeout(Duration::from_secs(3), reader.read_line(&mut h))
            .await
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "hdr timeout"))??;
        if hn == 0 || h == "\r\n" || h == "\n" {
            break;
        }
        if h.len() > 4096 {
            return Ok(());
        }
        if let Some((k, v)) = h.split_once(':') {
            if k.trim().eq_ignore_ascii_case("accept-language") {
                let first = v.trim().to_ascii_lowercase();
                is_zh = first.starts_with("zh");
            }
        }
    }

    let sock = reader.get_mut();
    if method != "GET" && method != "HEAD" {
        let body = b"Method Not Allowed";
        let resp = format!(
            "HTTP/1.1 405 Method Not Allowed\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        sock.write_all(resp.as_bytes()).await?;
        if method != "HEAD" {
            sock.write_all(body).await?;
        }
        return sock.flush().await;
    }

    if path == page_path || path == page_no_slash {
        let now_unix = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let remaining = (expires_at_unix - now_unix).max(0) as u64;
        let html = render_landing_html(
            version,
            size_bytes,
            sha256_hex,
            verified,
            host_ip,
            apk_route,
            remaining,
            ttl_secs,
            is_zh,
        );
        let bytes = html.into_bytes();
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'\r\nConnection: close\r\n\r\n",
            bytes.len()
        );
        sock.write_all(hdr.as_bytes()).await?;
        if method == "GET" {
            sock.write_all(&bytes).await?;
        }
        return sock.flush().await;
    }

    if path == apk_route {
        let mut f = tokio::fs::File::open(apk_path).await?;
        let meta = f.metadata().await?;
        let hdr = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.android.package-archive\r\nContent-Disposition: attachment; filename=\"PortalLAN.apk\"\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
            meta.len()
        );
        sock.write_all(hdr.as_bytes()).await?;
        if method == "GET" {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                let n = f.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                sock.write_all(&buf[..n]).await?;
            }
        }
        return sock.flush().await;
    }

    let body = b"Not Found";
    let hdr = format!(
        "HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
        body.len()
    );
    sock.write_all(hdr.as_bytes()).await?;
    if method == "GET" {
        sock.write_all(body).await?;
    }
    sock.flush().await
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn fmt_mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

#[allow(clippy::too_many_arguments)]
fn render_landing_html(
    version: &str,
    size_bytes: u64,
    sha256_hex: &str,
    verified: bool,
    host_ip: &str,
    apk_href: &str,
    remaining_secs: u64,
    ttl_secs: u64,
    is_zh: bool,
) -> String {
    let ver = escape_html(version);
    let ip = escape_html(host_ip);
    let sha = escape_html(sha256_hex);
    let short_sha = if sha256_hex.len() >= 14 {
        format!("{}…{}", &sha256_hex[..8], &sha256_hex[sha256_hex.len() - 6..])
    } else {
        sha.clone()
    };
    let size_str = fmt_mb(size_bytes);
    let rem_m = remaining_secs / 60;
    let rem_s = remaining_secs % 60;
    let pct = if ttl_secs > 0 {
        ((remaining_secs as f64 / ttl_secs as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };

    let copy = crate::i18n::apk_page_copy(is_zh, verified);
    let lang = copy.lang;
    let title = copy.title;
    let sub = copy.subtitle;
    let rem_lbl = copy.ttl_label;
    let btn_lbl = copy.download_btn;
    let copy_lbl = copy.copy_btn;
    let copied_lbl = copy.copied_btn;
    let hint_title = copy.guide_title;
    let h1 = copy.guide_step_1;
    let h2 = copy.guide_step_2;
    let foot_lbl = copy.footer_label;
    let verify_tag = copy.verify_tag;
    let led_color = if verified { "var(--led)" } else { "var(--ink-3)" };

    format!(
        r##"<!doctype html>
<html lang="{lang}">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1,viewport-fit=cover">
<title>PortalLAN · {title}</title>
<style>
  :root {{
    --canvas:#F4F3EF; --surface:#FCFBF9; --tint:#ECEAE4;
    --border:#E3E0D8; --border-strong:#CFCBC0;
    --ink:#161618; --ink-2:#5C5A55; --ink-3:#8C8982;
    --accent:#1A1A1D; --accent-ink:#FCFBF9; --led:#2E855A; --mark-bg:#141416;
    --ease:cubic-bezier(0.22,1,0.36,1);
  }}
  @media (prefers-color-scheme:dark) {{
    :root {{
      --canvas:#0E0E10; --surface:#151518; --tint:#1E1E22;
      --border:#252529; --border-strong:#35353B;
      --ink:#ECEBE6; --ink-2:#9A9891; --ink-3:#686661;
      --accent:#ECEBE6; --accent-ink:#111113; --led:#48A878;
    }}
  }}
  * {{ box-sizing:border-box; margin:0; padding:0; }}
  html,body {{
    min-height:100%; background:var(--canvas); color:var(--ink);
    font-family:-apple-system,BlinkMacSystemFont,"Segoe UI Variable Text","PingFang SC","Microsoft YaHei UI",system-ui,sans-serif;
    -webkit-font-smoothing:antialiased;
  }}
  body {{
    min-height:100vh; display:flex; flex-direction:column; align-items:center; justify-content:center; padding:28px 20px;
  }}
  .mono {{ font-family:ui-monospace,SFMono-Regular,"JetBrains Mono","Cascadia Mono",Consolas,monospace; font-variant-numeric:tabular-nums; }}
  .shell {{ width:100%; max-width:360px; display:flex; flex-direction:column; gap:16px; animation:rise .28s var(--ease) both; }}
  @keyframes rise {{ from {{ opacity:0; transform:translateY(8px); }} to {{ opacity:1; transform:none; }} }}
  .card {{ background:var(--surface); border:1px solid var(--border); border-radius:16px; overflow:hidden; }}
  .head {{ display:flex; align-items:center; justify-content:space-between; padding:16px 20px; border-bottom:1px solid var(--border); }}
  .brand {{ display:flex; align-items:center; gap:10px; }}
  .mark {{ width:28px; height:28px; border-radius:8px; background:var(--mark-bg); border:1px solid var(--border-strong); display:grid; place-items:center; flex-shrink:0; }}
  .brand-name {{ font-size:14px; font-weight:600; letter-spacing:-0.02em; }}
  .host {{ display:inline-flex; align-items:center; gap:6px; font-size:11px; color:var(--ink-3); }}
  .dot {{ width:6px; height:6px; border-radius:50%; background:var(--led); }}
  .body {{ padding:28px 22px 24px; display:flex; flex-direction:column; gap:20px; }}
  .hero h1 {{ font-size:20px; font-weight:600; letter-spacing:-0.03em; line-height:1.25; }}
  .hero p {{ margin-top:6px; font-size:13px; color:var(--ink-2); line-height:1.5; }}
  .meta-line {{ display:flex; align-items:center; justify-content:space-between; font-size:12px; color:var(--ink-2); padding:11px 0; border-top:1px solid var(--border); border-bottom:1px solid var(--border); }}
  .meta-line strong {{ color:var(--ink); font-weight:600; }}
  .meta-sep {{ color:var(--border-strong); }}
  .btn {{
    width:100%; height:46px; border:0; border-radius:10px; background:var(--accent); color:var(--accent-ink);
    font-size:14px; font-weight:600; letter-spacing:-0.01em; display:flex; align-items:center; justify-content:center; gap:8px;
    text-decoration:none; transition:opacity .15s var(--ease), transform .15s var(--ease);
  }}
  .btn:active {{ opacity:.86; transform:scale(0.99); }}
  .ttl-track {{ height:2px; background:var(--tint); width:100%; }}
  .ttl-fill {{ height:100%; width:{pct:.1}%; background:var(--accent); transition:width .95s linear; }}
  .verify-row {{ display:flex; align-items:center; justify-content:space-between; gap:10px; padding:13px 20px; border-bottom:1px solid var(--border); }}
  .verify-left {{ display:flex; align-items:center; gap:8px; min-width:0; }}
  .verify-label {{ font-size:11.5px; color:var(--ink-2); white-space:nowrap; }}
  .verify-digest {{ font-size:11px; color:var(--ink-3); overflow:hidden; text-overflow:ellipsis; white-space:nowrap; }}
  .ghost-btn {{ border:0; background:transparent; color:var(--ink-2); font-size:11.5px; font-weight:500; padding:4px 6px; border-radius:6px; cursor:pointer; transition:background .15s var(--ease), color .15s var(--ease); }}
  .ghost-btn:hover {{ background:var(--tint); color:var(--ink); }}
  .acc-trigger {{
    width:100%; border:0; background:transparent; color:var(--ink-2); font:inherit; font-size:12px;
    display:flex; align-items:center; justify-content:space-between; padding:13px 20px; cursor:pointer;
    transition:background .15s var(--ease), color .15s var(--ease);
  }}
  .acc-trigger:hover {{ background:rgba(128,128,128,0.04); color:var(--ink); }}
  .chev {{ color:var(--ink-3); transition:transform .24s var(--ease); display:grid; place-items:center; }}
  .acc[data-open="true"] .chev {{ transform:rotate(90deg); }}
  .acc-panel {{ display:grid; grid-template-rows:0fr; transition:grid-template-rows .26s var(--ease); }}
  .acc[data-open="true"] .acc-panel {{ grid-template-rows:1fr; }}
  .acc-inner {{ overflow:hidden; }}
  .hint-list {{
    padding:0 20px 15px; display:flex; flex-direction:column; gap:6px; font-size:12px; color:var(--ink-2); line-height:1.5;
    opacity:0; transform:translateY(-4px); transition:opacity .22s var(--ease), transform .24s var(--ease);
  }}
  .acc[data-open="true"] .hint-list {{ opacity:1; transform:none; }}
  .footer {{ text-align:center; font-size:11px; color:var(--ink-3); }}
  .footer a {{ color:var(--ink-2); text-decoration:none; border-bottom:1px solid var(--border-strong); padding-bottom:1px; }}
  @media (prefers-reduced-motion:reduce) {{ *, .shell, .ttl-fill, .chev, .acc-panel, .hint-list {{ transition:none !important; animation:none !important; }} }}
</style>
</head>
<body>
  <main class="shell">
    <section class="card">
      <div class="head">
        <div class="brand">
          <div class="mark">
            <svg viewBox="0 0 108 108" width="20" height="20" xmlns="http://www.w3.org/2000/svg">
              <g transform="translate(54 54) scale(0.95) translate(-54 -54)">
                <path d="M35.0,28.0 H56.0 A7,7 0 0 1 63.0,35.0 V56.0 A7,7 0 0 1 56.0,63.0 H35.0 A7,7 0 0 1 28.0,56.0 V35.0 A7,7 0 0 1 35.0,28.0 Z" fill="none" stroke="#8D8A82" stroke-width="5.2"/>
                <path d="M52.0,45.0 H73.0 A7,7 0 0 1 80.0,52.0 V73.0 A7,7 0 0 1 73.0,80.0 H52.0 A7,7 0 0 1 45.0,73.0 V52.0 A7,7 0 0 1 52.0,45.0 Z" fill="none" stroke="#F2F1EC" stroke-width="5.2"/>
                <path d="M51.5,45.0 H63.0 V56.5 A6.5,6.5 0 0 1 56.5,63.0 H45.0 V51.5 A6.5,6.5 0 0 1 51.5,45.0 Z" fill="#F2F1EC"/>
              </g>
            </svg>
          </div>
          <span class="brand-name">PortalLAN</span>
        </div>
        <span class="host mono"><span class="dot"></span>{ip}</span>
      </div>
      <div class="body">
        <div class="hero">
          <h1>{title}</h1>
          <p>{sub}</p>
        </div>
        <div class="meta-line mono">
          <span><strong>{ver}</strong></span>
          <span class="meta-sep">·</span>
          <span>{size_str}</span>
          <span class="meta-sep">·</span>
          <span>{rem_lbl} <strong id="ttl">{rem_m:02}:{rem_s:02}</strong></span>
        </div>
        <a class="btn" href="{apk_href}" download="PortalLAN.apk">
          <svg width="16" height="16" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7 10 12 15 17 10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>
          {btn_lbl}
        </a>
      </div>
      <div class="ttl-track"><div class="ttl-fill" id="bar"></div></div>
      <div class="verify-row">
        <div class="verify-left">
          <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="{led_color}" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round"><polyline points="20 6 9 17 4 12"/></svg>
          <span class="verify-label">{verify_tag}</span>
          <span class="verify-digest mono" id="hash" data-full="{sha}">{short_sha}</span>
        </div>
        <button class="ghost-btn" type="button" id="copyBtn">{copy_lbl}</button>
      </div>
      <div class="acc" id="acc" data-open="false">
        <button class="acc-trigger" type="button" id="accBtn" aria-expanded="false">
          <span>{hint_title}</span>
          <span class="chev">
            <svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polyline points="9 18 15 12 9 6"/></svg>
          </span>
        </button>
        <div class="acc-panel">
          <div class="acc-inner">
            <div class="hint-list">
              <span>{h1}</span>
              <span>{h2}</span>
            </div>
          </div>
        </div>
      </div>
    </section>
    <div class="footer">
      {foot_lbl} · <a href="https://github.com/QinIndexCode/PortalLAN/releases/latest">GitHub Releases</a>
    </div>
  </main>
<script>
const acc = document.getElementById("acc");
const accBtn = document.getElementById("accBtn");
accBtn.addEventListener("click", () => {{
  const open = acc.getAttribute("data-open") === "true";
  acc.setAttribute("data-open", String(!open));
  accBtn.setAttribute("aria-expanded", String(!open));
}});
const copyBtn = document.getElementById("copyBtn");
copyBtn.addEventListener("click", () => {{
  const full = document.getElementById("hash").dataset.full;
  if (navigator.clipboard && navigator.clipboard.writeText) {{
    navigator.clipboard.writeText(full).then(() => {{
      copyBtn.textContent = "{copied_lbl}";
      setTimeout(() => {{ copyBtn.textContent = "{copy_lbl}"; }}, 1400);
    }});
  }}
}});
let rem = {remaining_secs};
const ttl = {ttl_secs};
const ttlEl = document.getElementById("ttl");
const barEl = document.getElementById("bar");
setInterval(() => {{
  if (rem <= 0) return;
  rem--;
  ttlEl.textContent = String(Math.floor(rem/60)).padStart(2,"0") + ":" + String(rem%60).padStart(2,"0");
  barEl.style.width = (ttl > 0 ? Math.max(0, (rem/ttl)*100) : 0) + "%";
}}, 1000);
</script>
</body>
</html>"##
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_rejects_http_and_foreign_hosts() {
        assert!(is_allowed_https_url("https://github.com/QinIndexCode/PortalLAN/releases/latest"));
        assert!(is_allowed_https_url("https://objects.githubusercontent.com/foo.apk"));
        assert!(!is_allowed_https_url("http://github.com/foo.apk"));
        assert!(!is_allowed_https_url("https://evil.example.com/foo.apk"));
        assert!(!is_allowed_https_url("https://github.com@evil.example.com/foo.apk"));
    }

    #[test]
    fn landing_html_has_smooth_accordion_and_no_proxy_copy() {
        let html_zh = render_landing_html(
            "v1.1.0<script>",
            48 * 1024 * 1024,
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            true,
            "192.168.1.10",
            "/d/tok/PortalLAN.apk",
            175,
            180,
            true,
        );
        assert!(html_zh.contains("grid-template-rows:0fr"));
        assert!(html_zh.contains("rotate(90deg)"));
        assert!(html_zh.contains("v1.1.0&lt;script&gt;"));
        assert!(!html_zh.contains("代理"));
        assert!(!html_zh.contains("VPN"));
        let html_en = render_landing_html(
            "v1.1.0",
            1024,
            "abcdef",
            false,
            "192.168.1.10",
            "/d/tok/PortalLAN.apk",
            10,
            180,
            false,
        );
        assert!(!html_en.to_ascii_lowercase().contains("proxy"));
        assert!(!html_en.to_ascii_lowercase().contains("vpn"));
    }

    #[test]
    fn parse_sha256sums_handles_binary_marker() {
        let hash = "a".repeat(64);
        let sums = format!("{hash} *PortalLAN-v1.1.0-android-universal.apk\n");
        assert_eq!(
            parse_sha256sums(&sums, "PortalLAN-v1.1.0-android-universal.apk"),
            Some(hash)
        );
    }

    #[test]
    fn redirect_tag_extraction_rejects_spoofed_hosts() {
        let ok = "HTTP/1.1 302 Found\r\nLocation: https://github.com/QinIndexCode/PortalLAN/releases/tag/v1.1.1\r\n";
        assert_eq!(extract_tag_from_redirect_headers(ok), Some("v1.1.1".into()));
        let bad = "HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/QinIndexCode/PortalLAN/releases/tag/v9.9.9\r\n";
        assert_eq!(extract_tag_from_redirect_headers(bad), None);
        let bad2 = "HTTP/1.1 302 Found\r\nLocation: https://github.com/QinIndexCode/PortalLAN/releases/tag/../../x\r\n";
        assert_eq!(extract_tag_from_redirect_headers(bad2), None);
    }

    #[test]
    fn prune_old_cached_apks_keeps_only_current_and_clears_parts() {
        let dir = std::env::temp_dir().join(format!("portallan_apk_prune_{}", uuid::Uuid::new_v4()));
        let apk_dir = dir.join("apk");
        std::fs::create_dir_all(&apk_dir).unwrap();
        let old_apk = apk_dir.join("PortalLAN-v1.1.1.apk");
        let cur_apk = apk_dir.join("PortalLAN-v1.1.2.apk");
        let part = apk_dir.join("PortalLAN-v1.1.2.apk.part");
        let other = apk_dir.join("unrelated.txt");
        std::fs::write(&old_apk, vec![1u8; 100]).unwrap();
        std::fs::write(&cur_apk, vec![2u8; 250]).unwrap();
        std::fs::write(&part, vec![3u8; 50]).unwrap();
        std::fs::write(&other, b"keep").unwrap();

        let (removed, freed) = prune_old_cached_apks(&apk_dir, Some(&cur_apk));
        assert_eq!(removed, 2);
        assert_eq!(freed, 150);
        assert!(!old_apk.exists());
        assert!(!part.exists());
        assert!(cur_apk.exists());
        assert!(other.exists());
        assert_eq!(reclaimable_apk_cache_bytes(&dir), 250);

        let (removed2, freed2) = clear_apk_cache(&dir);
        assert_eq!(removed2, 1);
        assert_eq!(freed2, 250);
        assert!(!cur_apk.exists());
        assert!(other.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
