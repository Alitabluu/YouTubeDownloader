use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::time::Duration;

pub const CURRENT_VERSION: &str = env!("APP_VERSION");
pub const GITHUB_REPO: &str = "Alitabluu/YouTubeDownloader";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateState {
    Checking,
    UpToDate,
    UpdateAvailable,
}

#[derive(Debug, Clone, Serialize)]
pub struct AppUpdateStatus {
    pub state: UpdateState,
    pub current_version: String,
    pub latest_version: Option<String>,
    pub release_url: Option<String>,
}

impl AppUpdateStatus {
    pub fn checking() -> Self {
        Self {
            state: UpdateState::Checking,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: None,
            release_url: Some(format!("https://github.com/{GITHUB_REPO}/releases")),
        }
    }

    pub fn up_to_date(latest: Option<String>) -> Self {
        Self {
            state: UpdateState::UpToDate,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: latest.or_else(|| Some(CURRENT_VERSION.to_string())),
            release_url: Some(format!("https://github.com/{GITHUB_REPO}/releases")),
        }
    }

    pub fn available(latest: String, release_url: String) -> Self {
        Self {
            state: UpdateState::UpdateAvailable,
            current_version: CURRENT_VERSION.to_string(),
            latest_version: Some(latest),
            release_url: Some(release_url),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ReleaseInfo {
    pub version: String,
    pub release_url: String,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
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

/// Checks GitHub Releases (read-only) for the latest published version of this app.
/// Uses the GitHub REST API first and falls back to following the releases/latest redirect
/// if the unauthenticated API rate limit is reached.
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

            Ok(Some(ReleaseInfo {
                version: normalize_version_str(&release.tag_name),
                release_url: release.html_url,
            }))
        }
        Ok(resp) if resp.status().as_u16() == 404 => Ok(None),
        _ => fetch_latest_release_via_redirect(client, &user_agent).await,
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

    Ok(Some(ReleaseInfo {
        version: normalize_version_str(&tag_name),
        release_url: final_url,
    }))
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
}
