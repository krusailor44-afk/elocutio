use std::cmp::Ordering;
use std::time::Duration;

use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

pub const GITHUB_LATEST_RELEASE_API_URL: &str =
    "https://api.github.com/repos/pri-te-sh/elocutio/releases/latest";
pub const GITHUB_RELEASES_PAGE_URL: &str = "https://github.com/pri-te-sh/elocutio/releases";
const UPDATE_CHECK_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub update_available: bool,
    pub release_url: String,
    pub release_name: Option<String>,
    pub published_at: Option<String>,
    pub no_releases_published: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreId {
    Num(u64),
    Text(String),
}

impl Ord for PreId {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Num(a), Self::Num(b)) => a.cmp(b),
            (Self::Num(_), Self::Text(_)) => Ordering::Less,
            (Self::Text(_), Self::Num(_)) => Ordering::Greater,
            (Self::Text(a), Self::Text(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreId {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
    pub pre: Vec<PreId>,
}

impl Ord for ParsedVersion {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                // A normal release has higher precedence than a pre-release (SemVer 2.0.0 §11.3).
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => self.pre.cmp(&other.pre),
            })
    }
}

impl PartialOrd for ParsedVersion {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Normalizes a release tag or version string by trimming whitespace and stripping a leading `v`/`V`.
pub fn normalize_version_tag(raw: &str) -> String {
    raw.trim()
        .strip_prefix('v')
        .or_else(|| raw.trim().strip_prefix('V'))
        .unwrap_or_else(|| raw.trim())
        .to_string()
}

/// Parses a SemVer-compatible version string (with optional leading `v`/`V`, optional `+build`
/// metadata, and optional `-prerelease` suffix).
pub fn parse_semver(raw: &str) -> Option<ParsedVersion> {
    let cleaned = normalize_version_tag(raw);
    if cleaned.is_empty() {
        return None;
    }
    let without_build = cleaned.split('+').next().unwrap_or(&cleaned);
    let (core, pre_str) = match without_build.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, Some(pre)),
        Some((_, _)) => return None,
        None => (without_build, None),
    };

    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse::<u64>().ok()?,
        None => 0,
    };
    if parts.next().is_some() {
        return None;
    }

    let mut pre = Vec::new();
    if let Some(pre_raw) = pre_str {
        for segment in pre_raw.split('.') {
            if segment.is_empty() {
                return None;
            }
            if let Ok(num) = segment.parse::<u64>() {
                pre.push(PreId::Num(num));
            } else {
                pre.push(PreId::Text(segment.to_string()));
            }
        }
    }

    Some(ParsedVersion {
        major,
        minor,
        patch,
        pre,
    })
}

/// Returns whether `candidate_tag` represents a strictly newer version than `current_version`.
pub fn is_newer_version(current_version: &str, candidate_tag: &str) -> Result<bool, String> {
    let current = parse_semver(current_version)
        .ok_or_else(|| format!("Invalid current version '{current_version}'."))?;
    let candidate = parse_semver(candidate_tag)
        .ok_or_else(|| format!("Unrecognized release tag '{candidate_tag}'."))?;
    Ok(candidate > current)
}

#[derive(Debug, Deserialize)]
pub struct GithubReleasePayload {
    pub tag_name: String,
    pub name: Option<String>,
    pub html_url: Option<String>,
    pub published_at: Option<String>,
}

/// Validates that a GitHub release URL points to the upstream `pri-te-sh/elocutio` repository.
pub fn sanitize_github_release_url(raw: Option<String>) -> String {
    raw.map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("https://github.com/pri-te-sh/elocutio/"))
        .unwrap_or_else(|| GITHUB_RELEASES_PAGE_URL.to_string())
}

/// Converts a GitHub Releases payload into an [`UpdateCheckResult`] against `current_version`.
pub fn build_update_result_from_release(
    current_version: &str,
    release: GithubReleasePayload,
) -> Result<UpdateCheckResult, String> {
    let update_available = is_newer_version(current_version, &release.tag_name)?;
    let normalized_current = normalize_version_tag(current_version);
    let normalized_latest = normalize_version_tag(&release.tag_name);
    let release_url = sanitize_github_release_url(release.html_url);
    let release_name = release
        .name
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let published_at = release
        .published_at
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Ok(UpdateCheckResult {
        current_version: normalized_current,
        latest_version: Some(normalized_latest),
        update_available,
        release_url,
        release_name,
        published_at,
        no_releases_published: false,
    })
}

/// Queries the upstream GitHub Releases API (`pri-te-sh/elocutio`) for the latest release and
/// compares it cleanly against `current_version`.
pub async fn check_github_latest_release(
    current_version: &str,
    local_only: bool,
) -> Result<UpdateCheckResult, String> {
    if local_only {
        return Err("Update checks are disabled while local-only mode is enabled.".to_string());
    }
    let current_norm = normalize_version_tag(current_version);
    let client = reqwest::Client::builder()
        .timeout(UPDATE_CHECK_TIMEOUT)
        .user_agent(format!(
            "Elocutio/{current_norm} (+https://github.com/pri-te-sh/elocutio)"
        ))
        .build()
        .map_err(|error| format!("Could not initialize HTTP client for update check: {error}"))?;

    let response = client
        .get(GITHUB_LATEST_RELEASE_API_URL)
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                "Update check timed out while contacting GitHub Releases.".to_string()
            } else {
                format!("Could not reach GitHub Releases: {error}")
            }
        })?;

    let status = response.status();
    let status_code = status.as_u16();
    let ok = status.is_success() || status == StatusCode::NOT_FOUND;
    let _ = crate::network_log::record(crate::network_log::NetworkEntry {
        at: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        host: "api.github.com".to_string(),
        provider: "github".to_string(),
        model: None,
        kind: crate::network_log::RequestKind::UpdateCheck,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: None,
        ok,
        status: Some(status_code),
        error: (!ok).then(|| format!("HTTP {status_code}")),
    });

    if status == StatusCode::NOT_FOUND {
        return Ok(UpdateCheckResult {
            current_version: current_norm,
            latest_version: None,
            update_available: false,
            release_url: GITHUB_RELEASES_PAGE_URL.to_string(),
            release_name: None,
            published_at: None,
            no_releases_published: true,
        });
    }
    if status == StatusCode::FORBIDDEN || status == StatusCode::TOO_MANY_REQUESTS {
        return Err(
            "GitHub API rate limit reached while checking for updates. Please try again later."
                .to_string(),
        );
    }
    if !status.is_success() {
        return Err(format!(
            "GitHub Releases returned unexpected HTTP status {}.",
            status.as_u16()
        ));
    }

    let payload: GithubReleasePayload = response
        .json()
        .await
        .map_err(|error| format!("Could not parse GitHub release metadata: {error}"))?;

    build_update_result_from_release(&current_norm, payload)
}

#[cfg(test)]
mod tests {
    use super::{
        GITHUB_RELEASES_PAGE_URL, GithubReleasePayload, build_update_result_from_release,
        is_newer_version, normalize_version_tag, parse_semver,
    };

    #[test]
    fn normalizes_and_parses_semver_tags() {
        assert_eq!(normalize_version_tag(" v0.1.0 "), "0.1.0");
        assert_eq!(normalize_version_tag("V1.2.3-rc.1"), "1.2.3-rc.1");

        let parsed = parse_semver("v1.2.3-beta.4+build.9").expect("valid semver");
        assert_eq!((parsed.major, parsed.minor, parsed.patch), (1, 2, 3));
        assert!(parse_semver("not-a-version").is_none());
        assert!(parse_semver("1.2.3-").is_none());
    }

    #[test]
    fn compares_versions_including_v_prefix_and_prereleases() {
        assert!(!is_newer_version("0.1.0", "v0.1.0").expect("same version"));
        assert!(is_newer_version("0.1.0", "v0.2.0").expect("minor upgrade"));
        assert!(!is_newer_version("1.0.0", "0.9.9").expect("older release"));
        assert!(is_newer_version("0.9.9", "V1.0.0").expect("major upgrade"));

        // Pre-release ordering per SemVer 2.0.0
        assert!(is_newer_version("0.2.0-rc.1", "v0.2.0").expect("rc to stable"));
        assert!(!is_newer_version("0.2.0", "v0.2.0-rc.1").expect("stable over rc"));
        assert!(is_newer_version("0.2.0-alpha.1", "0.2.0-alpha.2").expect("pre bump"));
        assert!(!is_newer_version("0.1.0", "v0.1.0+build.42").expect("build metadata ignored"));
    }

    #[test]
    fn builds_update_payload_with_fallback_url_and_trimmed_metadata() {
        let result = build_update_result_from_release(
            "0.1.0",
            GithubReleasePayload {
                tag_name: "v0.2.0".to_string(),
                name: Some("  Elocutio v0.2.0  ".to_string()),
                html_url: Some("   ".to_string()),
                published_at: Some("2026-12-01T12:00:00Z".to_string()),
            },
        )
        .expect("payload builds cleanly");

        assert_eq!(result.current_version, "0.1.0");
        assert_eq!(result.latest_version.as_deref(), Some("0.2.0"));
        assert!(result.update_available);
        assert_eq!(result.release_url, GITHUB_RELEASES_PAGE_URL);
        assert_eq!(result.release_name.as_deref(), Some("Elocutio v0.2.0"));
        assert_eq!(result.published_at.as_deref(), Some("2026-12-01T12:00:00Z"));
        assert!(!result.no_releases_published);
    }

    #[test]
    fn rejects_non_upstream_release_urls() {
        assert_eq!(
            super::sanitize_github_release_url(Some(
                "https://github.com/pri-te-sh/elocutio/releases/tag/v0.2.0".to_string()
            )),
            "https://github.com/pri-te-sh/elocutio/releases/tag/v0.2.0"
        );
        assert_eq!(
            super::sanitize_github_release_url(Some("https://evil.example/phish".to_string())),
            GITHUB_RELEASES_PAGE_URL
        );
    }

    #[tokio::test]
    async fn local_only_blocks_update_check() {
        let err = super::check_github_latest_release("0.1.0", true)
            .await
            .expect_err("local-only mode must block outbound update check");
        assert!(err.contains("local-only"));
    }
}
