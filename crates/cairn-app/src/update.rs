//! In-app release discovery and update download/verification.
//!
//! What this module does and does not promise:
//!
//! * It only talks to the configured GitHub Releases feed for this repository.
//!   Checking reads public release metadata; nothing about the user's cluster or
//!   profile is sent.
//! * An update is downloaded only after two clicks (Check now, then Download &
//!   install) and only after its SHA-256 matches the release's checksum file.
//!   A mismatch deletes the partial download and refuses to install.
//! * On Windows the verified Inno Setup installer is started with `/VERYSILENT`
//!   and Cairn exits so the files can be replaced. On macOS the verified DMG is
//!   opened for the operator to drag into Applications; there is no silent
//!   self-replacement outside an app bundle.
use std::cmp::Ordering;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const RELEASES_PAGE: &str = "https://github.com/youjia0721/cairn/releases";
pub const RELEASES_API: &str = "https://api.github.com/repos/youjia0721/cairn/releases?per_page=30";
/// Upper bound for a downloaded update asset. The installer is ~100 MB; a
/// response larger than this is a wrong asset or a broken mirror, not an update.
pub const MAX_ASSET_BYTES: u64 = 512 * 1024 * 1024;
const MAX_FEED_BYTES: u64 = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Stable,
    Beta,
}

impl Channel {
    pub fn id(self) -> &'static str {
        match self {
            Channel::Stable => "stable",
            Channel::Beta => "beta",
        }
    }

    pub fn from_id(id: &str) -> Channel {
        if id.eq_ignore_ascii_case("beta") {
            Channel::Beta
        } else {
            Channel::Stable
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Channel::Stable => "Stable",
            Channel::Beta => "Beta",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub tag: String,
    pub version: String,
    pub prerelease: bool,
    pub published_at: String,
    pub html_url: String,
    pub notes: String,
    pub assets: Vec<ReleaseAsset>,
}

impl ReleaseInfo {
    pub fn published_date(&self) -> String {
        self.published_at
            .split('T')
            .next()
            .unwrap_or(&self.published_at)
            .to_string()
    }

    /// The notes with GitHub's HTML comments stripped, bounded for the panel.
    pub fn summary(&self) -> String {
        let mut out = String::new();
        let mut in_comment = false;
        for line in self.notes.lines() {
            let mut line = line;
            loop {
                if in_comment {
                    match line.find("-->") {
                        Some(index) => {
                            line = &line[index + 3..];
                            in_comment = false;
                        }
                        None => {
                            line = "";
                            break;
                        }
                    }
                } else if let Some(index) = line.find("<!--") {
                    let before = &line[..index];
                    match line[index + 4..].find("-->") {
                        Some(end) => {
                            let after = &line[index + 4 + end + 3..];
                            out.push_str(before);
                            line = after;
                        }
                        None => {
                            out.push_str(before);
                            in_comment = true;
                            break;
                        }
                    }
                } else {
                    break;
                }
            }
            if !in_comment || !line.is_empty() {
                out.push_str(line);
                out.push('\n');
            }
        }
        let trimmed = out.trim();
        trimmed.chars().take(1400).collect()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckResult {
    pub current: String,
    pub latest: Option<ReleaseInfo>,
    pub update_available: bool,
}

/// The verified file waiting to be installed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedUpdate {
    pub path: PathBuf,
    pub name: String,
    pub version: String,
    pub sha256: String,
}

fn feed_url() -> String {
    std::env::var("CAIRN_RELEASES_URL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| RELEASES_API.to_string())
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout_read(Duration::from_secs(60))
        .user_agent(&format!("Cairn/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

fn http_error(context: &str, error: ureq::Error) -> String {
    match error {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            let snippet: String = body
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(160)
                .collect();
            if snippet.is_empty() {
                format!("{context}: HTTP {code}")
            } else {
                format!("{context}: HTTP {code} ({snippet})")
            }
        }
        ureq::Error::Transport(error) => format!("{context}: {error}"),
    }
}

fn fetch_text(url: &str, limit: u64) -> Result<String, String> {
    let response = agent().get(url).call().map_err(|error| http_error("request failed", error))?;
    let mut bytes = Vec::new();
    response
        .into_reader()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read response: {error}"))?;
    if bytes.len() as u64 > limit {
        return Err("response is larger than expected".into());
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub fn parse_release(value: &Value) -> Option<ReleaseInfo> {
    if value.get("draft").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let tag = value.get("tag_name").and_then(Value::as_str)?.trim().to_string();
    if tag.is_empty() {
        return None;
    }
    let version = tag.trim_start_matches('v').to_string();
    let assets = value
        .get("assets")
        .and_then(Value::as_array)
        .map(|assets| {
            assets
                .iter()
                .filter_map(|asset| {
                    let name = asset.get("name").and_then(Value::as_str)?.to_string();
                    let download_url = asset
                        .get("browser_download_url")
                        .and_then(Value::as_str)?
                        .to_string();
                    let size = asset.get("size").and_then(Value::as_u64).unwrap_or(0);
                    Some(ReleaseAsset {
                        name,
                        download_url,
                        size,
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    Some(ReleaseInfo {
        tag,
        version,
        prerelease: value
            .get("prerelease")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        published_at: value
            .get("published_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        html_url: value
            .get("html_url")
            .and_then(Value::as_str)
            .unwrap_or(RELEASES_PAGE)
            .to_string(),
        notes: value
            .get("body")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        assets,
    })
}

pub fn parse_releases(value: &Value) -> Vec<ReleaseInfo> {
    value
        .as_array()
        .map(|items| items.iter().filter_map(parse_release).collect())
        .unwrap_or_default()
}

/// Pick the newest release for a channel. Stable ignores prereleases; beta
/// includes them. Releases that are not valid versions are ignored.
pub fn pick_release(releases: Vec<ReleaseInfo>, channel: Channel) -> Option<ReleaseInfo> {
    releases
        .into_iter()
        .filter(|release| channel == Channel::Beta || !release.prerelease)
        .filter(|release| parse_version(&release.version).is_some())
        .max_by(|a, b| {
            compare_versions(&a.version, &b.version).unwrap_or(Ordering::Equal)
        })
}

/// Query GitHub for the newest release on `channel` and compare it with the
/// running version. Network or API failures are returned as text, never
/// treated as "up to date".
pub fn check(channel: Channel) -> Result<CheckResult, String> {
    let text = fetch_text(&feed_url(), MAX_FEED_BYTES)?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|error| format!("the release feed is not valid JSON: {error}"))?;
    if let Some(message) = value.get("message").and_then(Value::as_str) {
        // A rate-limited or not-found GitHub API call answers an object with a
        // message, not an array. Reporting it as "no releases" would be a lie.
        return Err(format!("GitHub API: {message}"));
    }
    let releases = parse_releases(&value);
    if releases.is_empty() {
        return Err("the release feed contains no published releases".into());
    }
    let latest = pick_release(releases, channel);
    let current = env!("CARGO_PKG_VERSION").to_string();
    let update_available = latest
        .as_ref()
        .and_then(|release| compare_versions(&release.version, &current))
        .is_some_and(|ordering| ordering == Ordering::Greater);
    Ok(CheckResult {
        current,
        latest,
        update_available,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Version {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<String>,
}

fn parse_version(text: &str) -> Option<Version> {
    let text = text.trim().trim_start_matches('v');
    let text = text.split('+').next().unwrap_or(text);
    let (core, pre) = match text.split_once('-') {
        Some((core, pre)) => (core, Some(pre)),
        None => (text, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    let pre = pre
        .map(|pre| pre.split('.').map(str::to_string).collect())
        .unwrap_or_default();
    Some(Version {
        major,
        minor,
        patch,
        pre,
    })
}

fn compare_pre(a: &[String], b: &[String]) -> Ordering {
    match (a.is_empty(), b.is_empty()) {
        (true, true) => return Ordering::Equal,
        (true, false) => return Ordering::Greater, // release > prerelease
        (false, true) => return Ordering::Less,
        (false, false) => {}
    }
    for (left, right) in a.iter().zip(b.iter()) {
        let left_numeric = left.chars().all(|c| c.is_ascii_digit());
        let right_numeric = right.chars().all(|c| c.is_ascii_digit());
        let ordering = match (left_numeric, right_numeric) {
            (true, true) => left
                .parse::<u64>()
                .unwrap_or(0)
                .cmp(&right.parse::<u64>().unwrap_or(0)),
            (true, false) => Ordering::Less,
            (false, true) => Ordering::Greater,
            (false, false) => left.cmp(right),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    a.len().cmp(&b.len())
}

/// Semantic-version comparison for `x.y.z[-pre]`. Build metadata is ignored
/// (it does not order releases).
pub fn compare_versions(a: &str, b: &str) -> Option<Ordering> {
    let a = parse_version(a)?;
    let b = parse_version(b)?;
    Some(
        (a.major, a.minor, a.patch)
            .cmp(&(b.major, b.minor, b.patch))
            .then_with(|| compare_pre(&a.pre, &b.pre)),
    )
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    compare_versions(candidate, current) == Some(Ordering::Greater)
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// Extract the checksum for `name` from a `sha256sum`-style file. Both
/// `hash  name` and `hash *name` forms are accepted.
pub fn checksum_for(sums: &str, name: &str) -> Option<String> {
    for line in sums.lines() {
        let mut parts = line.split_whitespace();
        let Some(hash) = parts.next() else {
            continue;
        };
        if hash.len() != 64 || !hash.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        let Some(file) = parts.next() else {
            continue;
        };
        let file = file.trim_start_matches('*').trim_start_matches("./");
        if file == name {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// The installer asset for the running platform.
pub fn platform_asset(release: &ReleaseInfo) -> Option<&ReleaseAsset> {
    #[cfg(windows)]
    {
        release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with("-windows-x64-setup.exe"))
    }
    #[cfg(target_os = "macos")]
    {
        release
            .assets
            .iter()
            .find(|asset| asset.name.ends_with("-macos-arm64.dmg"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = release;
        None
    }
}

/// The checksum file that covers [`platform_asset`].
pub fn platform_sums(release: &ReleaseInfo) -> Option<&ReleaseAsset> {
    #[cfg(windows)]
    let name = "SHA256SUMS.txt";
    #[cfg(target_os = "macos")]
    let name = "SHA256SUMS-macos.txt";
    #[cfg(not(any(windows, target_os = "macos")))]
    let name = "SHA256SUMS.txt";
    release.assets.iter().find(|asset| asset.name == name)
}

/// Where download artifacts are staged. `CAIRN_UPDATE_DIR` overrides it, which
/// is how tests keep a scratch directory.
pub fn updates_dir() -> PathBuf {
    std::env::var_os("CAIRN_UPDATE_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("cairn-updates"))
}

/// Download one asset to `dir/name.part`, check its SHA-256, and only then
/// rename it to `dir/name`. A mismatch removes the partial file.
pub fn download_verified(
    url: &str,
    name: &str,
    expected_sha: &str,
    dir: &Path,
) -> Result<(PathBuf, String), String> {
    if name.is_empty() || name.contains(['/', '\\', ':']) || name == "." || name == ".." {
        return Err("refusing an update asset with an unsafe file name".into());
    }
    std::fs::create_dir_all(dir)
        .map_err(|error| format!("cannot create {}: {error}", dir.display()))?;
    let part = dir.join(format!("{name}.part"));
    let target = dir.join(name);
    let response = agent()
        .get(url)
        .call()
        .map_err(|error| http_error("download failed", error))?;
    let mut reader = response.into_reader();
    let mut file = std::fs::File::create(&part)
        .map_err(|error| format!("cannot create {}: {error}", part.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|error| format!("download interrupted: {error}"))?;
        if read == 0 {
            break;
        }
        total += read as u64;
        if total > MAX_ASSET_BYTES {
            drop(file);
            let _ = std::fs::remove_file(&part);
            return Err("the update asset is larger than 512 MiB; refusing it".into());
        }
        hasher.update(&buffer[..read]);
        file.write_all(&buffer[..read])
            .map_err(|error| format!("cannot write {}: {error}", part.display()))?;
    }
    file.flush()
        .map_err(|error| format!("cannot write {}: {error}", part.display()))?;
    drop(file);
    let actual = hex(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_sha) {
        let _ = std::fs::remove_file(&part);
        return Err(format!(
            "SHA-256 mismatch for {name}: expected {expected_sha}, got {actual}"
        ));
    }
    std::fs::rename(&part, &target)
        .map_err(|error| format!("cannot finalize {}: {error}", target.display()))?;
    Ok((target, actual))
}

/// Fetch the release's checksum file, download the platform installer, verify
/// it, and return the verified path. Blocking; call from a worker thread.
pub fn prepare(release: &ReleaseInfo) -> Result<PreparedUpdate, String> {
    let asset = platform_asset(release).ok_or_else(|| {
        format!(
            "release {} has no installer for this platform; open the release page instead",
            release.tag
        )
    })?;
    let sums_asset = platform_sums(release)
        .ok_or_else(|| format!("release {} has no checksum file", release.tag))?;
    let sums = fetch_text(&sums_asset.download_url, 256 * 1024)?;
    let expected = checksum_for(&sums, &asset.name)
        .ok_or_else(|| format!("{} is not listed in {}", asset.name, sums_asset.name))?;
    let (path, sha256) = download_verified(&asset.download_url, &asset.name, &expected, &updates_dir())?;
    Ok(PreparedUpdate {
        path,
        name: asset.name.clone(),
        version: release.version.clone(),
        sha256,
    })
}

/// Start the verified installer (Windows) or open the verified disk image
/// (macOS). The caller closes the application on Windows once this succeeds.
pub fn launch(prepared: &PreparedUpdate) -> Result<(), String> {
    if !prepared.path.is_file() {
        return Err(format!(
            "the downloaded update is missing at {}",
            prepared.path.display()
        ));
    }
    #[cfg(windows)]
    {
        std::process::Command::new(&prepared.path)
            .args(["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART"])
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("cannot start the installer: {error}"))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(&prepared.path)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("cannot open the disk image: {error}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = prepared;
        Err("in-app updates are only available on Windows and macOS".into())
    }
}

/// Open a URL in the operator's default browser.
pub fn open_url(url: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut command = std::process::Command::new("cmd");
        command.args(["/C", "start", "", url]);
        command.creation_flags(0x0800_0000);
        command
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("cannot open the browser: {error}"))
    }
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("cannot open the browser: {error}"))
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = url;
        Err("cannot open a browser on this platform".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(tag: &str, prerelease: bool) -> ReleaseInfo {
        ReleaseInfo {
            tag: tag.into(),
            version: tag.trim_start_matches('v').into(),
            prerelease,
            published_at: "2026-12-29T10:00:00Z".into(),
            html_url: RELEASES_PAGE.into(),
            notes: String::new(),
            assets: Vec::new(),
        }
    }

    #[test]
    fn versions_compare_semantically_including_prereleases() {
        assert!(is_newer("0.1.9", "0.1.8"));
        assert!(is_newer("0.2.0", "0.1.9"));
        assert!(is_newer("0.1.8", "0.1.8-beta.1"));
        assert!(is_newer("0.1.8-beta.2", "0.1.8-beta.1"));
        assert!(is_newer("0.1.8-beta.10", "0.1.8-beta.2"));
        assert!(is_newer("1.0.0", "0.9.9"));
        assert!(!is_newer("0.1.8", "0.1.8"));
        assert!(!is_newer("0.1.8-beta.1", "0.1.8"));
        assert!(!is_newer("0.1.7", "0.1.8-beta.1"));
        assert_eq!(compare_versions("v0.1.8+build.5", "0.1.8"), Some(Ordering::Equal));
        assert_eq!(compare_versions("not-a-version", "0.1.8"), None);
    }

    #[test]
    fn channels_pick_the_newest_matching_release() {
        let releases = vec![
            release("v0.1.7", false),
            release("v0.1.8-beta.2", true),
            release("v0.1.8-beta.1", true),
        ];
        assert_eq!(
            pick_release(releases.clone(), Channel::Stable).unwrap().tag,
            "v0.1.7"
        );
        assert_eq!(
            pick_release(releases, Channel::Beta).unwrap().tag,
            "v0.1.8-beta.2"
        );
    }

    #[test]
    fn release_json_is_parsed_and_drafts_are_skipped() {
        let feed = json!([
            {"tag_name": "v9.9.9", "draft": true, "prerelease": false},
            {
                "tag_name": "v0.1.9",
                "prerelease": false,
                "published_at": "2026-12-29T10:00:00Z",
                "html_url": "https://example.test/release",
                "body": "Notes\n<!-- hidden -->\nmore",
                "assets": [{
                    "name": "Cairn-0.1.9-windows-x64-setup.exe",
                    "browser_download_url": "https://example.test/setup.exe",
                    "size": 123
                }]
            }
        ]);
        let releases = parse_releases(&feed);
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].version, "0.1.9");
        assert_eq!(releases[0].published_date(), "2026-12-29");
        assert_eq!(releases[0].assets[0].size, 123);
        let summary = releases[0].summary();
        assert!(summary.contains("Notes"));
        assert!(summary.contains("more"));
        assert!(!summary.contains("hidden"));
    }

    #[test]
    fn checksums_are_parsed_and_verified() {
        let digest = sha256_hex(b"cairn installer bytes");
        let sums = format!(
            "{digest} *Cairn-0.1.9-windows-x64-setup.exe\n0000  other.zip\n"
        );
        assert_eq!(
            checksum_for(&sums, "Cairn-0.1.9-windows-x64-setup.exe").as_deref(),
            Some(digest.as_str())
        );
        assert_eq!(checksum_for(&sums, "missing.zip"), None);
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn unsafe_asset_names_are_rejected_before_any_download() {
        let dir = std::env::temp_dir().join(format!(
            "cairn-update-test-{}",
            std::process::id()
        ));
        let good = sha256_hex(b"payload");
        assert!(
            download_verified("https://127.0.0.1:1/asset", "../evil.exe", &good, &dir).is_err()
        );
        assert!(!dir.exists());
        let digest = Sha256::digest(b"payload");
        assert_eq!(hex(&digest), good);
    }
}
