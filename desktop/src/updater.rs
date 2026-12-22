//! Zero-cloud GitHub Releases update checker for the PrimeCortex desktop app.

use serde::Deserialize;
use std::time::Duration;

pub const RELEASES_API_URL: &str =
    "https://api.github.com/repos/Marco-Lu2508/primecortex/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub release_url: String,
    pub download_url: Option<String>,
    pub asset_name: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

#[derive(Debug, Deserialize)]
struct LatestRelease {
    tag_name: String,
    html_url: String,
    #[serde(default)]
    assets: Vec<ReleaseAsset>,
}

/// Parse a `major.minor.patch` tuple, stripping leading `v`/`V` and any
/// `-prerelease` or `+build` suffix.
pub fn parse_semver_tuple(v: &str) -> Option<(u64, u64, u64)> {
    let trimmed = v.trim();
    let no_v = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let core = no_v.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next().unwrap_or("0").parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

pub fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver_tuple(current), parse_semver_tuple(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

pub fn pick_platform_asset<'a>(
    assets: &'a [(String, String)],
    is_windows: bool,
) -> Option<(&'a str, &'a str)> {
    let suffix = if is_windows {
        "-windows-Setup.exe"
    } else {
        "-amd64.deb"
    };
    assets
        .iter()
        .find(|(name, _)| name.ends_with(suffix))
        .map(|(n, u)| (n.as_str(), u.as_str()))
}

/// Check GitHub Releases for a newer version. Returns `None` when offline,
/// rate-limited, malformed, or already up-to-date.
pub fn check_latest_update(current_version: &str, timeout_ms: u64) -> Option<UpdateInfo> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_millis(timeout_ms))
        .user_agent(format!("primecortex-desktop/{current_version}"))
        .build()
        .ok()?;
    let resp = client.get(RELEASES_API_URL).send().ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let rel: LatestRelease = resp.json().ok()?;
    if !is_newer_version(current_version, &rel.tag_name) {
        return None;
    }
    let pairs: Vec<(String, String)> = rel
        .assets
        .into_iter()
        .map(|a| (a.name, a.browser_download_url))
        .collect();
    let picked = pick_platform_asset(&pairs, cfg!(windows));
    Some(UpdateInfo {
        current_version: current_version.to_owned(),
        latest_version: rel.tag_name.trim_start_matches(['v', 'V']).to_owned(),
        release_url: rel.html_url,
        asset_name: picked.map(|(n, _)| n.to_owned()),
        download_url: picked.map(|(_, u)| u.to_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semver_parsing_and_comparison_work() {
        assert_eq!(parse_semver_tuple("v1.6.0"), Some((1, 6, 0)));
        assert_eq!(parse_semver_tuple("V2.0.1-rc.1+build7"), Some((2, 0, 1)));
        assert_eq!(parse_semver_tuple("1.6"), Some((1, 6, 0)));
        assert_eq!(parse_semver_tuple("invalid"), None);
        assert!(is_newer_version("1.6.0", "v1.6.1"));
        assert!(!is_newer_version("1.6.0", "v1.6.0"));
        assert!(!is_newer_version("2.0.0", "v1.9.9"));
    }

    #[test]
    fn picks_setup_exe_on_windows_and_deb_on_linux() {
        let assets = vec![
            (
                "PrimeCortex-v1.6.2-x86_64-windows-Setup.exe".to_owned(),
                "https://example/win".to_owned(),
            ),
            (
                "PrimeCortex-v1.6.2-amd64.deb".to_owned(),
                "https://example/deb".to_owned(),
            ),
        ];
        assert_eq!(
            pick_platform_asset(&assets, true).map(|(_, u)| u),
            Some("https://example/win")
        );
        assert_eq!(
            pick_platform_asset(&assets, false).map(|(_, u)| u),
            Some("https://example/deb")
        );
    }
}
