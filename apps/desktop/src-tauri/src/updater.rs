use serde::{Deserialize, Serialize};
use std::process::Command;

const GITHUB_LATEST_API: &str = "https://api.github.com/repos/QinIndexCode/PortalLAN/releases/latest";
const GITHUB_LATEST_WEB: &str = "https://github.com/QinIndexCode/PortalLAN/releases/latest";

fn check_via_web_redirect(current_version: &str) -> Result<UpdateCheckResult, String> {
    let mut cmd = Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let ua = format!("PortalLAN/{current_version}");
    let out = cmd
        .args([
            "-sSI",
            "--proto",
            "=https",
            "--tlsv1.2",
            "--max-time",
            "12",
            "--max-redirs",
            "0",
            "-H",
            &format!("User-Agent: {ua}"),
            GITHUB_LATEST_WEB,
        ])
        .output()
        .map_err(|e| format!("Failed invoking curl.exe: {e}"))?;
    if !out.status.success() {
        return Err("Unable to reach GitHub Releases.".into());
    }
    let headers = String::from_utf8_lossy(&out.stdout);
    let Some(tag) = crate::apk_share::extract_tag_from_redirect_headers(&headers) else {
        return Err("Unable to determine latest release tag.".into());
    };
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if !is_newer_version(&tag, current_version) {
        return Ok(UpdateCheckResult::UpToDate { etag: None });
    }
    Ok(UpdateCheckResult::UpdateAvailable(UpdateInfo {
        html_url: format!("https://github.com/QinIndexCode/PortalLAN/releases/tag/{tag}"),
        tag_name: tag,
        version,
        notes_preview: String::new(),
        has_apk_asset: true,
        etag: None,
    }))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdateInfo {
    pub tag_name: String,
    pub version: String,
    pub html_url: String,
    pub notes_preview: String,
    pub has_apk_asset: bool,
    pub etag: Option<String>,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    UpToDate { etag: Option<String> },
    NotModified,
    UpdateAvailable(UpdateInfo),
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let s = raw.trim().trim_start_matches(['v', 'V']);
    let core = s.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    match (parse_semver(candidate), parse_semver(current)) {
        (Some(c), Some(cur)) => c > cur,
        _ => false,
    }
}

pub fn check_latest_release(current_version: &str, cached_etag: Option<&str>) -> Result<UpdateCheckResult, String> {
    let mut cmd = Command::new("curl.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    let ua = format!("PortalLAN/{current_version}");
    cmd.args([
        "-sSL",
        "--proto",
        "=https",
        "--tlsv1.2",
        "--max-time",
        "12",
        "--max-redirs",
        "4",
        "-i",
        "-H",
        &format!("User-Agent: {ua}"),
        "-H",
        "Accept: application/vnd.github+json",
    ]);
    if let Some(etag) = cached_etag.filter(|s| !s.trim().is_empty()) {
        cmd.args(["-H", &format!("If-None-Match: {etag}")]);
    }
    cmd.arg(GITHUB_LATEST_API);

    let out = cmd
        .output()
        .map_err(|e| format!("Failed invoking curl.exe: {e}"))?;
    if !out.status.success() {
        return Err("Unable to reach GitHub Releases.".into());
    }
    let raw = String::from_utf8(out.stdout)
        .map_err(|_| "Invalid UTF-8 response from GitHub API.".to_string())?;

    // Take the final HTTP header/body block (in case curl followed a redirect).
    let mut status_code = 0u16;
    let mut new_etag: Option<String> = None;
    let body;
    let mut rest = raw.as_str();
    loop {
        if rest.starts_with("HTTP/") {
            let split = rest
                .find("\r\n\r\n")
                .map(|i| (i, 4))
                .or_else(|| rest.find("\n\n").map(|i| (i, 2)));
            if let Some((idx, sep_len)) = split {
                let hdr_block = &rest[..idx];
                let after = &rest[idx + sep_len..];
                status_code = hdr_block
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(0);
                for line in hdr_block.lines().skip(1) {
                    if let Some((k, v)) = line.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("etag") {
                            new_etag = Some(v.trim().to_string());
                        }
                    }
                }
                if after.starts_with("HTTP/") {
                    rest = after;
                    continue;
                }
                body = after;
                break;
            }
        }
        body = rest;
        break;
    }

    if status_code == 304 {
        return Ok(UpdateCheckResult::NotModified);
    }
    if status_code == 403 || status_code == 429 {
        // Unauthenticated api.github.com hit the 60 req/hr IP cap; fall back to the web redirect.
        return check_via_web_redirect(current_version);
    }
    if status_code != 200 {
        return Err(format!("GitHub API returned HTTP {status_code}."));
    }

    let rel: serde_json::Value =
        serde_json::from_str(body.trim()).map_err(|e| format!("Invalid GitHub JSON: {e}"))?;
    if rel.get("draft").and_then(|v| v.as_bool()).unwrap_or(false)
        || rel.get("prerelease").and_then(|v| v.as_bool()).unwrap_or(false)
    {
        return Ok(UpdateCheckResult::UpToDate { etag: new_etag });
    }
    let tag = rel
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let version = tag.trim_start_matches(['v', 'V']).to_string();
    if !is_newer_version(&tag, current_version) {
        return Ok(UpdateCheckResult::UpToDate { etag: new_etag });
    }
    let html_url = rel
        .get("html_url")
        .and_then(|v| v.as_str())
        .filter(|u| u.starts_with("https://github.com/QinIndexCode/PortalLAN/"))
        .unwrap_or("https://github.com/QinIndexCode/PortalLAN/releases/latest")
        .to_string();
    let notes_preview: String = rel
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .chars()
        .take(400)
        .collect();
    let has_apk_asset = rel
        .get("assets")
        .and_then(|v| v.as_array())
        .is_some_and(|arr| {
            arr.iter().any(|a| {
                a.get("name")
                    .and_then(|v| v.as_str())
                    .is_some_and(|n| n.to_ascii_lowercase().ends_with(".apk"))
            })
        });

    Ok(UpdateCheckResult::UpdateAvailable(UpdateInfo {
        tag_name: tag,
        version,
        html_url,
        notes_preview,
        has_apk_asset,
        etag: new_etag,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_ordering() {
        assert!(is_newer_version("v1.10.0", "1.2.0"));
        assert!(is_newer_version("1.1.1", "v1.1.0"));
        assert!(!is_newer_version("v1.1.0", "1.1.0"));
        assert!(!is_newer_version("v0.9.9", "1.1.0"));
    }
}
