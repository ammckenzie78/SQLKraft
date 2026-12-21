//! Self-update for the portable Windows build.
//!
//! On startup a background thread asks GitHub Releases for the newest release on the chosen
//! channel (stable, or beta to include pre-releases). If it is newer than this build, it
//! downloads the release's bare `sqlkraft-vX.Y.Z-windows-x64.exe`, checks it against the
//! release's `SHA256SUMS` and its `--version` output, and stages it next to the running exe as
//! `sqlkraft-update.exe`. When the app closes, [`Updater::apply_on_exit`] swaps it in: Windows
//! won't overwrite a running exe but will rename it, so the running exe becomes
//! `sqlkraft.exe.old-<pid>` (deleted on the next start) and the staged one takes its name.
//!
//! Linux updates through APT and macOS has no updater yet, so outside Windows this only
//! exposes the release-picking logic (which the tests cover on every platform).

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow, bail};
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Which releases the updater offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum UpdateChannel {
    /// Releases only.
    #[default]
    Stable,
    /// Releases and pre-releases (tags with a hyphen, such as `v0.3.0-beta.1`).
    Beta,
    /// Never check.
    Off,
}

impl UpdateChannel {
    pub fn label(self) -> &'static str {
        match self {
            UpdateChannel::Stable => "Stable",
            UpdateChannel::Beta => "Beta (pre-releases)",
            UpdateChannel::Off => "Off",
        }
    }
}

/// A release that can be installed.
#[derive(Debug, Clone, PartialEq)]
pub struct Release {
    pub tag: String,
    pub version: Version,
    pub exe_name: String,
    pub exe_url: String,
    pub sums_url: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
}

/// The release asset the Windows updater downloads.
pub fn exe_asset_name(tag: &str) -> String {
    format!("sqlkraft-{tag}-windows-x64.exe")
}

/// The newest release in `releases_json` (the GitHub "list releases" response) on `channel`
/// that is newer than `current` and has a Windows exe and `SHA256SUMS`.
pub fn pick_release(releases_json: &str, channel: UpdateChannel, current: &Version) -> Result<Option<Release>> {
    if channel == UpdateChannel::Off {
        return Ok(None);
    }
    let releases: Vec<GhRelease> = serde_json::from_str(releases_json).context("unexpected response from GitHub")?;
    let best = releases
        .into_iter()
        .filter(|r| !r.draft && (channel == UpdateChannel::Beta || !r.prerelease))
        .filter_map(|r| {
            let version = Version::parse(r.tag_name.strip_prefix('v').unwrap_or(&r.tag_name)).ok()?;
            // A stable-channel user never gets a pre-release, even one GitHub didn't flag.
            if channel == UpdateChannel::Stable && !version.pre.is_empty() {
                return None;
            }
            if version <= *current {
                return None;
            }
            let exe_name = exe_asset_name(&r.tag_name);
            let url = |name: &str| r.assets.iter().find(|a| a.name == name).map(|a| a.browser_download_url.clone());
            Some(Release { exe_url: url(&exe_name)?, sums_url: url("SHA256SUMS")?, exe_name, version, tag: r.tag_name })
        })
        .max_by(|a, b| a.version.cmp(&b.version));
    Ok(best)
}

/// The lowercase hex SHA-256 that a `sha256sum` listing gives for `file`.
pub fn expected_sha256(sums: &str, file: &str) -> Option<String> {
    sums.lines().find_map(|line| {
        let (hash, name) = line.trim().split_once(char::is_whitespace)?;
        // `sha256sum` marks binary-mode entries with a leading '*'.
        let name = name.trim_start().trim_start_matches('*');
        (name == file && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_ascii_lowercase())
    })
}

pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The version that `sqlkraft --version` printed.
pub fn parse_version_output(out: &str) -> Option<Version> {
    Version::parse(out.trim().strip_prefix("sqlkraft ")?.trim()).ok()
}

pub fn current_version() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("Cargo.toml version is semver")
}

// ---------------------------------------------------------------------------------------------
// The background updater
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Status {
    /// Not checked (or updates are off or unsupported here).
    #[default]
    Idle,
    Checking,
    Downloading(Version),
    /// Staged; installs when the app closes.
    Ready(Version),
    UpToDate,
    Failed(String),
}

#[derive(Default)]
struct Shared {
    status: Status,
    /// The user asked for this check (Help → Check for Updates), so report how it ended.
    manual: bool,
}

/// Runs update checks on a background thread; the UI reads [`Updater::status`].
#[derive(Default, Clone)]
pub struct Updater {
    shared: Arc<Mutex<Shared>>,
}

/// Why updates can't run here, or `None` when they can.
pub fn unsupported_reason() -> Option<&'static str> {
    if !cfg!(windows) {
        return Some("Automatic updates are only available in the Windows build.");
    }
    if cfg!(debug_assertions) {
        return Some("Automatic updates are disabled in debug builds.");
    }
    if std::env::var_os("SQLKRAFT_NO_UPDATE").is_some_and(|v| !v.is_empty()) {
        return Some("Automatic updates are disabled by SQLKRAFT_NO_UPDATE.");
    }
    match std::env::current_exe() {
        // `cargo build --release` output: don't replace a developer's build.
        Ok(exe) if exe.ancestors().skip(1).take(4).any(|d| d.join("Cargo.toml").is_file()) => {
            Some("Automatic updates are disabled for builds run from a source checkout.")
        }
        Ok(_) => None,
        Err(_) => Some("Can't find the running executable."),
    }
}

impl Updater {
    pub fn status(&self) -> Status {
        self.shared.lock().unwrap().status.clone()
    }

    fn set(&self, status: Status) {
        self.shared.lock().unwrap().status = status;
    }

    /// The outcome of a check the user asked for, once, when it has finished.
    pub fn take_report(&self) -> Option<String> {
        let mut s = self.shared.lock().unwrap();
        if !s.manual {
            return None;
        }
        let msg = match &s.status {
            Status::Idle | Status::Checking | Status::Downloading(_) => return None,
            Status::Ready(v) => format!("SQLKraft {v} is ready and installs when you close SQLKraft."),
            Status::UpToDate => format!("SQLKraft {} is the latest version.", env!("CARGO_PKG_VERSION")),
            Status::Failed(e) => format!("Update check failed: {e}"),
        };
        s.manual = false;
        Some(msg)
    }

    /// Starts a check on a background thread unless one is running. `manual` checks report
    /// their outcome through [`Updater::take_report`]; automatic ones fail quietly.
    pub fn check(&self, channel: UpdateChannel, manual: bool, repaint: impl Fn() + Send + 'static) {
        {
            let mut s = self.shared.lock().unwrap();
            if matches!(s.status, Status::Checking | Status::Downloading(_)) {
                s.manual |= manual;
                return;
            }
            if let Some(reason) = unsupported_reason() {
                if manual {
                    s.status = Status::Failed(reason.to_owned());
                    s.manual = true;
                }
                return;
            }
            if channel == UpdateChannel::Off && !manual {
                return;
            }
            // Keep showing a staged update while checking for a newer one.
            if !matches!(s.status, Status::Ready(_)) {
                s.status = Status::Checking;
            }
            s.manual = manual;
        }
        #[cfg(windows)]
        {
            let this = self.clone();
            // A manual check on the Off channel still looks for stable releases.
            let channel = if channel == UpdateChannel::Off { UpdateChannel::Stable } else { channel };
            std::thread::Builder::new()
                .name("sqlkraft-update".into())
                .spawn(move || {
                    let status = match windows::run(&this, channel) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!("update check failed: {e:#}");
                            match this.status() {
                                // A staged update is still good when a later check fails.
                                ready @ Status::Ready(_) => ready,
                                _ => Status::Failed(format!("{e:#}")),
                            }
                        }
                    };
                    this.set(status);
                    repaint();
                })
                .ok();
        }
        #[cfg(not(windows))]
        {
            let _ = (channel, repaint);
        }
    }

    /// When an update is staged, swap it in for the running exe and return the exe's path (to
    /// relaunch it). Call when the app is closing.
    pub fn apply_on_exit(&self) -> Option<PathBuf> {
        if !matches!(self.status(), Status::Ready(_)) {
            return None;
        }
        #[cfg(windows)]
        match windows::apply() {
            Ok(exe) => return Some(exe),
            Err(e) => tracing::warn!("installing the update failed: {e:#}"),
        }
        None
    }
}

/// Deletes what earlier updates left behind next to the exe. Call once at startup.
pub fn clean_up() {
    #[cfg(windows)]
    if unsupported_reason().is_none() {
        windows::clean_up();
    }
}

#[cfg(windows)]
mod windows {
    use std::fs;
    use std::io::{Read, Write};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, SystemTime};

    use super::*;

    /// Largest exe download accepted.
    const MAX_DOWNLOAD: u64 = 300 * 1024 * 1024;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    struct Paths {
        exe: PathBuf,
        /// The verified update, waiting to be swapped in.
        staged: PathBuf,
        /// This process's download in progress.
        part: PathBuf,
    }

    fn paths() -> Result<Paths> {
        let exe = std::env::current_exe().context("can't find the running executable")?;
        let stem = exe.file_stem().and_then(|s| s.to_str()).unwrap_or("sqlkraft").to_owned();
        Ok(Paths {
            staged: exe.with_file_name(format!("{stem}-update.exe")),
            part: exe.with_file_name(format!("{stem}-update-{}.exe", std::process::id())),
            exe,
        })
    }

    fn agent() -> ureq::Agent {
        // The platform verifier trusts the Windows certificate store, so corporate TLS
        // inspection proxies work too.
        let tls = ureq::tls::TlsConfig::builder().root_certs(ureq::tls::RootCerts::PlatformVerifier).build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .timeout_global(Some(Duration::from_secs(300)))
            .user_agent(concat!("sqlkraft/", env!("CARGO_PKG_VERSION")))
            .build()
            .into()
    }

    fn releases_url() -> String {
        // A stand-in for the GitHub releases list, for testing the updater end to end.
        if let Some(url) = std::env::var("SQLKRAFT_UPDATE_FEED").ok().filter(|u| !u.is_empty()) {
            return url;
        }
        let repo = env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/").trim_end_matches('/');
        format!("https://api.github.com/repos/{repo}/releases?per_page=30")
    }

    pub(super) fn run(updater: &Updater, channel: UpdateChannel) -> Result<Status> {
        let paths = paths()?;
        let current = current_version();

        // An update staged by an earlier run (or another window) that hasn't been installed.
        let mut baseline = current.clone();
        if paths.staged.is_file() {
            match exe_version(&paths.staged) {
                Some(v) if v > current => {
                    updater.set(Status::Ready(v.clone()));
                    baseline = v;
                }
                _ => {
                    let _ = fs::remove_file(&paths.staged);
                }
            }
        }

        let agent = agent();
        let json = agent
            .get(&releases_url())
            .header("Accept", "application/vnd.github+json")
            .call()
            .context("can't reach GitHub")?
            .body_mut()
            .with_config()
            .limit(10 * 1024 * 1024)
            .read_to_string()?;
        let Some(release) = pick_release(&json, channel, &baseline)? else {
            return Ok(if baseline > current { Status::Ready(baseline) } else { Status::UpToDate });
        };

        if !matches!(updater.status(), Status::Ready(_)) {
            updater.set(Status::Downloading(release.version.clone()));
        }
        let result = download(&agent, &release, &paths);
        let _ = fs::remove_file(&paths.part);
        result?;
        Ok(Status::Ready(release.version))
    }

    fn download(agent: &ureq::Agent, release: &Release, paths: &Paths) -> Result<()> {
        let sums = agent.get(&release.sums_url).call()?.body_mut().read_to_string()?;
        let want = expected_sha256(&sums, &release.exe_name)
            .ok_or_else(|| anyhow!("{} is not listed in the release's SHA256SUMS", release.exe_name))?;

        let mut response = agent.get(&release.exe_url).call()?;
        let mut body = response.body_mut().with_config().limit(MAX_DOWNLOAD).reader();
        let mut file = fs::File::create(&paths.part).with_context(|| {
            format!("can't write to {} (download new versions from the Releases page instead)", paths.part.parent().unwrap_or(&paths.part).display())
        })?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            let n = body.read(&mut buf).context("download interrupted")?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            file.write_all(&buf[..n])?;
        }
        file.sync_all()?;
        drop(file);

        let got = hex(&hasher.finalize());
        if got != want {
            bail!("the downloaded file's checksum doesn't match SHA256SUMS");
        }
        match exe_version(&paths.part) {
            Some(v) if v == release.version => {}
            other => bail!("the downloaded exe reports version {other:?}, expected {}", release.version),
        }
        fs::rename(&paths.part, &paths.staged).context("can't stage the update")?;
        Ok(())
    }

    /// What `exe --version` prints. (A GUI-subsystem exe answers when its output is piped.)
    fn exe_version(exe: &Path) -> Option<Version> {
        let out = Command::new(exe)
            .arg("--version")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;
        out.status.success().then(|| parse_version_output(&String::from_utf8_lossy(&out.stdout))).flatten()
    }

    pub(super) fn apply() -> Result<PathBuf> {
        let paths = paths()?;
        // Another window may have installed it already.
        if !paths.staged.is_file() {
            bail!("no staged update");
        }
        let name = paths.exe.file_name().and_then(|n| n.to_str()).unwrap_or("sqlkraft.exe");
        let old = paths.exe.with_file_name(format!("{name}.old-{}", std::process::id()));
        fs::rename(&paths.exe, &old).context("can't move the running exe aside")?;
        if let Err(e) = fs::rename(&paths.staged, &paths.exe) {
            let _ = fs::rename(&old, &paths.exe);
            return Err(e).context("can't move the update into place");
        }
        Ok(paths.exe)
    }

    pub(super) fn clean_up() {
        let Ok(paths) = paths() else { return };
        let Some(dir) = paths.exe.parent() else { return };
        let name = paths.exe.file_name().and_then(|n| n.to_str()).unwrap_or("sqlkraft.exe").to_ascii_lowercase();
        let stem = paths.exe.file_stem().and_then(|n| n.to_str()).unwrap_or("sqlkraft").to_ascii_lowercase();
        let old_prefix = format!("{name}.old-");
        let part_prefix = format!("{stem}-update-");
        let Ok(entries) = fs::read_dir(dir) else { return };
        for entry in entries.flatten() {
            let file = entry.file_name().to_string_lossy().to_ascii_lowercase();
            // An exe replaced by an update: deleting fails while it is still running.
            let old = file.starts_with(&old_prefix);
            // A download that never finished. Another window may be writing one right now,
            // so only remove those an hour old.
            let stale_part = file.starts_with(&part_prefix)
                && file.ends_with(".exe")
                && entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| SystemTime::now().duration_since(t).unwrap_or_default() > Duration::from_secs(3600));
            if old || stale_part {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(tag: &str, pre: bool, assets: &[&str]) -> serde_json::Value {
        serde_json::json!({
            "tag_name": tag,
            "draft": false,
            "prerelease": pre,
            "assets": assets.iter().map(|a| {
                let name = a.replace("{tag}", tag);
                serde_json::json!({ "name": name, "browser_download_url": format!("https://example.invalid/{name}") })
            }).collect::<Vec<_>>(),
        })
    }

    const FULL: &[&str] = &["sqlkraft-{tag}-windows-x64.exe", "sqlkraft-{tag}-windows-x64.zip", "SHA256SUMS"];

    fn feed() -> String {
        serde_json::Value::Array(vec![
            release("v0.4.0-beta.1", true, FULL),
            release("v0.3.0", false, FULL),
            release("v0.2.0", false, FULL),
            // Older releases have only the zip.
            release("v0.1.1", false, &["sqlkraft-{tag}-windows-x64.zip", "SHA256SUMS"]),
        ])
        .to_string()
    }

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    #[test]
    fn stable_skips_pre_releases() {
        let r = pick_release(&feed(), UpdateChannel::Stable, &v("0.2.0")).unwrap().unwrap();
        assert_eq!(r.tag, "v0.3.0");
        assert_eq!(r.exe_name, "sqlkraft-v0.3.0-windows-x64.exe");
        assert_eq!(r.exe_url, "https://example.invalid/sqlkraft-v0.3.0-windows-x64.exe");
        assert_eq!(r.sums_url, "https://example.invalid/SHA256SUMS");
    }

    #[test]
    fn beta_takes_the_newest_pre_release() {
        let r = pick_release(&feed(), UpdateChannel::Beta, &v("0.2.0")).unwrap().unwrap();
        assert_eq!(r.version, v("0.4.0-beta.1"));
    }

    #[test]
    fn a_beta_moves_on_to_its_release() {
        let json = serde_json::Value::Array(vec![release("v0.4.0", false, FULL), release("v0.4.0-beta.1", true, FULL)]).to_string();
        let r = pick_release(&json, UpdateChannel::Stable, &v("0.4.0-beta.1")).unwrap().unwrap();
        assert_eq!(r.version, v("0.4.0"));
    }

    #[test]
    fn nothing_newer() {
        assert_eq!(pick_release(&feed(), UpdateChannel::Stable, &v("0.3.0")).unwrap(), None);
        assert_eq!(pick_release(&feed(), UpdateChannel::Beta, &v("0.4.0")).unwrap(), None);
        assert_eq!(pick_release(&feed(), UpdateChannel::Off, &v("0.0.1")).unwrap(), None);
    }

    #[test]
    fn needs_the_exe_and_checksums() {
        let json =
            serde_json::Value::Array(vec![release("v0.9.0", false, &["SHA256SUMS"]), release("v0.8.0", false, &["sqlkraft-{tag}-windows-x64.exe"])])
                .to_string();
        assert_eq!(pick_release(&json, UpdateChannel::Stable, &v("0.2.0")).unwrap(), None);
    }

    #[test]
    fn skips_drafts_odd_tags_and_unflagged_pre_releases_on_stable() {
        let mut draft = release("v0.9.0", false, FULL);
        draft["draft"] = true.into();
        let json = serde_json::Value::Array(vec![
            draft,
            release("nightly", false, FULL),
            release("v0.8.0-rc1", false, FULL),
            release("v0.3.0", false, FULL),
        ])
        .to_string();
        assert_eq!(pick_release(&json, UpdateChannel::Stable, &v("0.2.0")).unwrap().unwrap().tag, "v0.3.0");
    }

    #[test]
    fn bad_json_is_an_error() {
        assert!(pick_release("{\"message\":\"API rate limit exceeded\"}", UpdateChannel::Stable, &v("0.2.0")).is_err());
    }

    #[test]
    fn checksums() {
        let a = "a".repeat(64);
        let b = "B".repeat(64);
        let sums = format!("{a}  sqlkraft_0.3.0_amd64.deb\n{b} *sqlkraft-v0.3.0-windows-x64.exe\n");
        assert_eq!(expected_sha256(&sums, "sqlkraft-v0.3.0-windows-x64.exe"), Some("b".repeat(64)));
        assert_eq!(expected_sha256(&sums, "sqlkraft_0.3.0_amd64.deb"), Some(a));
        assert_eq!(expected_sha256(&sums, "missing.exe"), None);
        assert_eq!(expected_sha256("xyz  file.exe", "file.exe"), None);
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn version_output() {
        assert_eq!(parse_version_output("sqlkraft 0.3.0\r\n"), Some(v("0.3.0")));
        assert_eq!(parse_version_output("sqlkraft 0.4.0-beta.1"), Some(v("0.4.0-beta.1")));
        assert_eq!(parse_version_output("something else"), None);
    }

    #[test]
    fn channel_setting_round_trips() {
        let s = serde_json::to_string(&UpdateChannel::Beta).unwrap();
        assert_eq!(serde_json::from_str::<UpdateChannel>(&s).unwrap(), UpdateChannel::Beta);
    }
}
