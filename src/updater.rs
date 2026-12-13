use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const CURRENT_VERSION: &str = env!("APP_VERSION");
pub const GITHUB_REPO: &str = "Alitabluu/YouTubeDownloader";
pub const RELEASE_ASSET_NAME: &str = "yt-downloader.exe";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    Checking,
    UpToDate,
    Downloading,
    Installing,
    Restarting,
    Failed,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppUpdateStatus {
    pub phase: UpdatePhase,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
    pub progress_percent: Option<f64>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
    pub message: String,
    pub blocking: bool,
    pub error: Option<String>,
}

impl AppUpdateStatus {
    pub fn initial() -> Self {
        Self {
            phase: UpdatePhase::Checking,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            release_url: None,
            progress_percent: None,
            downloaded_bytes: 0,
            total_bytes: None,
            message: format!("Checking for updates (v{CURRENT_VERSION})..."),
            blocking: false,
            error: None,
        }
    }

    pub fn up_to_date(latest: Option<String>) -> Self {
        Self {
            phase: UpdatePhase::UpToDate,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: latest.or_else(|| Some(CURRENT_VERSION.to_string())),
            release_url: Some(format!("https://github.com/{GITHUB_REPO}/releases")),
            progress_percent: None,
            downloaded_bytes: 0,
            total_bytes: None,
            message: format!("Up to date (v{CURRENT_VERSION})"),
            blocking: false,
            error: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub release_url: String,
    pub download_url: String,
    pub expected_size: Option<u64>,
    pub expected_sha256: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    size: Option<u64>,
    digest: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let cleaned = raw.trim().trim_start_matches(['v', 'V']);
    let without_build = cleaned.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) if !p.is_empty() => (c, Some(p.to_string())),
        _ => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    Some(SemVer {
        major,
        minor,
        patch,
        prerelease: pre,
    })
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (&self.prerelease, &other.prerelease) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater, // stable > prerelease
                (Some(_), None) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(b),
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub fn normalize_version_str(raw: &str) -> String {
    raw.trim().trim_start_matches(['v', 'V']).to_string()
}

pub fn is_newer_version(current: &str, candidate: &str) -> bool {
    match (parse_semver(current), parse_semver(candidate)) {
        (Some(cur), Some(cand)) => cand > cur,
        _ => false,
    }
}

/// Removes a leftover `<exe>.old` binary left behind after a previous self-update.
pub fn cleanup_old_executable_async() {
    let Ok(current_exe) = std::env::current_exe() else {
        return;
    };
    let old_exe = sibling_suffixed_path(&current_exe, "old");
    if !old_exe.exists() {
        return;
    }

    tokio::spawn(async move {
        for _ in 0..12 {
            if !old_exe.exists() {
                break;
            }
            if tokio::fs::remove_file(&old_exe).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
    });
}

fn sibling_suffixed_path(exe_path: &Path, suffix: &str) -> PathBuf {
    let file_name = exe_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| RELEASE_ASSET_NAME.to_string());
    exe_path.with_file_name(format!("{file_name}.{suffix}"))
}

fn parse_sha256_digest(digest: Option<&str>) -> Option<String> {
    let raw = digest?.trim();
    let hex_part = raw
        .strip_prefix("sha256:")
        .or_else(|| raw.strip_prefix("SHA256:"))?;
    if hex_part.len() == 64 && hex_part.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(hex_part.to_ascii_lowercase())
    } else {
        None
    }
}

/// Checks GitHub Releases for the latest version of this application.
/// Uses the GitHub REST API first and falls back to the HTML redirect URL if API rate-limited.
pub async fn fetch_latest_release(client: &reqwest::Client) -> Result<Option<ReleaseInfo>, String> {
    let api_url = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let user_agent = format!("yt-downloader/{CURRENT_VERSION}");

    let api_resp = client
        .get(&api_url)
        .header("User-Agent", &user_agent)
        .header("Accept", "application/vnd.github+json")
        .timeout(Duration::from_secs(15))
        .send()
        .await;

    match api_resp {
        Ok(resp) if resp.status().is_success() => {
            let body = resp
                .text()
                .await
                .map_err(|e| format!("Failed reading release response: {e}"))?;
            let release: GitHubRelease = serde_json::from_str(&body)
                .map_err(|e| format!("Failed parsing GitHub release JSON: {e}"))?;

            if release.draft || release.prerelease {
                return Ok(None);
            }

            let asset = release
                .assets
                .iter()
                .find(|a| a.name.eq_ignore_ascii_case(RELEASE_ASSET_NAME));

            let Some(asset) = asset else {
                return Ok(None);
            };

            let version = normalize_version_str(&release.tag_name);
            return Ok(Some(ReleaseInfo {
                version,
                release_url: release.html_url,
                download_url: asset.browser_download_url.clone(),
                expected_size: asset.size,
                expected_sha256: parse_sha256_digest(asset.digest.as_deref()),
            }));
        }
        Ok(resp) if resp.status().as_u16() == 404 => {
            // Repository has no published releases yet.
            return Ok(None);
        }
        _ => {
            // Fall back to following the GitHub releases/latest redirect (no REST API rate limit).
            fetch_latest_release_via_redirect(client, &user_agent).await
        }
    }
}

async fn fetch_latest_release_via_redirect(
    client: &reqwest::Client,
    user_agent: &str,
) -> Result<Option<ReleaseInfo>, String> {
    let latest_url = format!("https://github.com/{GITHUB_REPO}/releases/latest");
    let resp = client
        .get(&latest_url)
        .header("User-Agent", user_agent)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|e| format!("Failed checking GitHub releases: {e}"))?;

    if resp.status().as_u16() == 404 {
        return Ok(None);
    }
    if !resp.status().is_success() {
        return Err(format!(
            "GitHub releases check returned HTTP {}",
            resp.status()
        ));
    }

    let final_url = resp.url().as_str().to_string();
    let Some((_, tag_part)) = final_url.rsplit_once("/releases/tag/") else {
        return Ok(None);
    };
    let tag_name = tag_part
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    if tag_name.is_empty() {
        return Ok(None);
    }

    let version = normalize_version_str(&tag_name);
    let download_url = format!(
        "https://github.com/{GITHUB_REPO}/releases/download/{tag_name}/{RELEASE_ASSET_NAME}"
    );

    Ok(Some(ReleaseInfo {
        version,
        release_url: final_url,
        download_url,
        expected_size: None,
        expected_sha256: None,
    }))
}

/// Downloads the updated executable next to the running binary, verifies PE header/size/SHA-256,
/// atomically swaps the running `.exe` via rename, and launches the new process.
pub async fn download_and_install_update<F>(
    client: &reqwest::Client,
    release: &ReleaseInfo,
    mut on_progress: F,
) -> Result<(), String>
where
    F: FnMut(u64, Option<u64>, Option<f64>),
{
    let current_exe = std::env::current_exe()
        .map_err(|e| format!("Could not resolve current executable path: {e}"))?;
    let parent_dir = current_exe
        .parent()
        .ok_or_else(|| "Could not resolve executable directory.".to_string())?;

    let new_exe = sibling_suffixed_path(&current_exe, "new");
    let old_exe = sibling_suffixed_path(&current_exe, "old");

    // Pre-flight write check before downloading megabytes.
    let mut file = std::fs::File::create(&new_exe).map_err(|e| {
        format!(
            "Cannot write update into '{}' (folder may be read-only): {e}",
            parent_dir.display()
        )
    })?;

    let user_agent = format!("yt-downloader/{CURRENT_VERSION}");
    let resp = client
        .get(&release.download_url)
        .header("User-Agent", &user_agent)
        .send()
        .await
        .map_err(|e| {
            let _ = std::fs::remove_file(&new_exe);
            format!("Failed downloading update: {e}")
        })?;

    if !resp.status().is_success() {
        let _ = std::fs::remove_file(&new_exe);
        return Err(format!(
            "Update download failed with HTTP {}",
            resp.status()
        ));
    }

    let total_bytes = resp.content_length().or(release.expected_size);
    let mut downloaded: u64 = 0;
    let mut hasher = Sha256::new();
    let mut header_bytes = [0u8; 2];
    let mut header_filled = 0usize;
    let mut last_emit = Instant::now();

    on_progress(0, total_bytes, Some(0.0));

    let mut stream = resp.bytes_stream();
    while let Some(chunk_res) = stream.next().await {
        let chunk = chunk_res.map_err(|e| {
            let _ = std::fs::remove_file(&new_exe);
            format!("Network error while downloading update: {e}")
        })?;

        if header_filled < 2 {
            let need = 2 - header_filled;
            let take = need.min(chunk.len());
            header_bytes[header_filled..header_filled + take].copy_from_slice(&chunk[..take]);
            header_filled += take;
        }

        hasher.update(&chunk);
        file.write_all(&chunk).map_err(|e| {
            let _ = std::fs::remove_file(&new_exe);
            format!("Failed writing update file: {e}")
        })?;
        downloaded += chunk.len() as u64;

        if last_emit.elapsed() >= Duration::from_millis(120) {
            let pct = total_bytes
                .filter(|&t| t > 0)
                .map(|t| (downloaded as f64 / t as f64 * 100.0).min(100.0));
            on_progress(downloaded, total_bytes, pct);
            last_emit = Instant::now();
        }
    }

    file.flush().map_err(|e| {
        let _ = std::fs::remove_file(&new_exe);
        format!("Failed flushing update file: {e}")
    })?;
    drop(file);

    on_progress(downloaded, total_bytes, Some(100.0));

    // Integrity checks before touching the running binary.
    if downloaded < 100 * 1024 || header_filled < 2 || &header_bytes != b"MZ" {
        let _ = std::fs::remove_file(&new_exe);
        return Err("Downloaded update file is not a valid Windows executable.".to_string());
    }

    if let Some(expected_sz) = release.expected_size {
        if downloaded != expected_sz {
            let _ = std::fs::remove_file(&new_exe);
            return Err(format!(
                "Update download size mismatch (expected {expected_sz} bytes, got {downloaded})."
            ));
        }
    }

    if let Some(ref expected_hash) = release.expected_sha256 {
        let actual_hash = hex::encode(hasher.finalize());
        if !actual_hash.eq_ignore_ascii_case(expected_hash) {
            let _ = std::fs::remove_file(&new_exe);
            return Err("Update SHA-256 verification failed. Aborting install.".to_string());
        }
    }

    // Atomic Windows swap: rename running exe -> .old, rename .new -> current exe.
    let _ = std::fs::remove_file(&old_exe);

    if let Err(e) = std::fs::rename(&current_exe, &old_exe) {
        let _ = std::fs::remove_file(&new_exe);
        return Err(format!("Could not prepare executable swap: {e}"));
    }

    if let Err(e) = std::fs::rename(&new_exe, &current_exe) {
        // Attempt rollback so the user is never left without an executable.
        let _ = std::fs::rename(&old_exe, &current_exe);
        let _ = std::fs::remove_file(&new_exe);
        return Err(format!("Could not place updated executable: {e}"));
    }

    // Launch the updated executable.
    let mut relaunch = std::process::Command::new(&current_exe);
    relaunch.current_dir(parent_dir);
    for arg in std::env::args_os().skip(1) {
        relaunch.arg(arg);
    }
    if let Err(e) = relaunch.spawn() {
        return Err(format!(
            "Update installed, but auto-restart failed ({e}). Please reopen yt-downloader.exe manually."
        ));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_versions_correctly() {
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.2.0", "v0.10.0"));
        assert!(is_newer_version("0.1.0-beta.1", "0.1.0"));
        assert!(!is_newer_version("0.1.0", "v0.1.0"));
        assert!(!is_newer_version("0.2.0", "v0.1.9"));
        assert!(!is_newer_version("0.2.0", "0.2.0-rc.1"));
    }

    #[test]
    fn parses_github_sha256_digest() {
        let valid = "sha256:d8e373b57c9c89b0c9f4be03bb0076995da1f621b82fef69d4314d831e76603e";
        assert_eq!(
            parse_sha256_digest(Some(valid)).as_deref(),
            Some("d8e373b57c9c89b0c9f4be03bb0076995da1f621b82fef69d4314d831e76603e")
        );
        assert_eq!(parse_sha256_digest(Some("sha256:short")), None);
        assert_eq!(parse_sha256_digest(None), None);
    }
}
