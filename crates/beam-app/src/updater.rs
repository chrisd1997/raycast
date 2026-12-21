//! Updates Beam from the project's GitHub releases.
//!
//! Checks `releases/latest`, downloads this platform's zip, swaps it in for the
//! running copy (`Beam.app` on macOS, `beam.exe` on Windows) and relaunches.
//! While the repository is private, GitHub needs an access token to show its
//! releases; set one in Settings (or `BEAM_GITHUB_TOKEN`).

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// "owner/name", from the workspace's `repository` field.
fn repo() -> &'static str {
    env!("CARGO_PKG_REPOSITORY").trim_start_matches("https://github.com/").trim_end_matches('/')
}

/// The release file for this platform.
fn asset_name() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("Beam-macOS.zip")
    } else if cfg!(all(windows, target_arch = "x86_64")) {
        Some("Beam-Windows-x64.zip")
    } else {
        None
    }
}

#[derive(Debug, Clone)]
pub struct Release {
    pub version: String,
    /// Release notes as plain text.
    pub notes: String,
    pub page: String,
    asset: Option<(String, u64)>,
}

impl Release {
    pub fn installable(&self) -> bool {
        self.asset.is_some()
    }
}

#[derive(Debug, Clone)]
pub enum State {
    Idle,
    Checking,
    UpToDate,
    Available(Release),
    Downloading { release: Release, done: u64, total: u64 },
    Installing(Release),
    /// The new version is in place; Beam restarts into it.
    Installed { relaunch: PathBuf },
    Failed { message: String, release: Option<Release> },
}

pub struct Updater {
    state: Arc<Mutex<State>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    last_check: Mutex<Option<Instant>>,
}

impl Updater {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Updater { state: Arc::new(Mutex::new(State::Idle)), wake: Arc::new(wake), last_check: Mutex::new(None) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    fn busy(&self) -> bool {
        matches!(
            self.state(),
            State::Checking | State::Downloading { .. } | State::Installing(_) | State::Installed { .. }
        )
    }

    /// When the last check started, if any.
    pub fn last_check(&self) -> Option<Instant> {
        *self.last_check.lock().unwrap()
    }

    /// Looks for a newer release in the background.
    pub fn check(&self, token: String, delay: Duration) {
        if self.busy() {
            return;
        }
        *self.last_check.lock().unwrap() = Some(Instant::now());
        *self.state.lock().unwrap() = State::Checking;
        let (state, wake) = (self.state.clone(), self.wake.clone());
        std::thread::spawn(move || {
            std::thread::sleep(delay);
            let next = match latest_release(&token) {
                Ok(Some(r)) => State::Available(r),
                Ok(None) => State::UpToDate,
                Err(e) => {
                    log::info!("update check failed: {e:#}");
                    State::Failed { message: format!("{e:#}"), release: None }
                }
            };
            *state.lock().unwrap() = next;
            wake();
        });
    }

    /// Downloads and installs `release` in the background.
    pub fn install(&self, release: Release, token: String) {
        if self.busy() {
            return;
        }
        *self.state.lock().unwrap() = State::Downloading { release: release.clone(), done: 0, total: 0 };
        let (state, wake) = (self.state.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let progress = |done, total| {
                if let State::Downloading { done: d, total: t, .. } = &mut *state.lock().unwrap() {
                    (*d, *t) = (done, total);
                }
                wake();
            };
            let result = download_and_install(&release, &token, progress, || {
                *state.lock().unwrap() = State::Installing(release.clone());
                wake();
            });
            *state.lock().unwrap() = match result {
                Ok(relaunch) => State::Installed { relaunch },
                Err(e) => {
                    log::warn!("update failed: {e:#}");
                    State::Failed { message: format!("{e:#}"), release: Some(release) }
                }
            };
            wake();
        });
    }

    /// Takes the finished install, so the app can restart into it.
    pub fn take_installed(&self) -> Option<PathBuf> {
        let mut state = self.state.lock().unwrap();
        if let State::Installed { relaunch, .. } = &*state {
            let path = relaunch.clone();
            *state = State::Idle;
            Some(path)
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// GitHub
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    body: Option<String>,
    html_url: String,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    /// API URL; with `Accept: application/octet-stream` it serves the file,
    /// including from private repositories when a token is sent.
    url: String,
    size: u64,
}

pub(crate) fn agent() -> ureq::Agent {
    agent_for("Beam-updater")
}

/// An HTTP client using the operating system's TLS stack and certificate store.
pub(crate) fn agent_for(user_agent: &str) -> ureq::Agent {
    let tls = ureq::tls::TlsConfig::builder()
        .provider(ureq::tls::TlsProvider::NativeTls)
        .root_certs(ureq::tls::RootCerts::PlatformVerifier)
        .build();
    ureq::Agent::config_builder()
        .tls_config(tls)
        .user_agent(user_agent)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .build()
        .into()
}

fn request(agent: &ureq::Agent, url: &str, token: &str, accept: &str) -> Result<ureq::http::Response<ureq::Body>> {
    let mut req = agent.get(url).header("Accept", accept).header("X-GitHub-Api-Version", "2022-11-28");
    if !token.is_empty() {
        req = req.header("Authorization", &format!("Bearer {token}"));
    }
    req.call().map_err(|e| match e {
        ureq::Error::StatusCode(404) if token.is_empty() => anyhow!(
            "GitHub didn't show Beam's releases. The repository is private: add an access token under Settings → Updates"
        ),
        ureq::Error::StatusCode(404) => anyhow!("no releases found, or the access token can't read the repository"),
        ureq::Error::StatusCode(401) => anyhow!("GitHub rejected the access token (it may have expired)"),
        ureq::Error::StatusCode(403 | 429) => anyhow!("GitHub is limiting requests right now; try again later"),
        ureq::Error::StatusCode(code) => anyhow!("GitHub answered with error {code}"),
        other => anyhow!("couldn't reach GitHub: {other}"),
    })
}

/// The newest release if it's newer than this build.
fn latest_release(token: &str) -> Result<Option<Release>> {
    let agent = agent();
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo());
    let mut resp = request(&agent, &url, token, "application/vnd.github+json")?;
    let gh: GhRelease = resp.body_mut().read_json().context("reading release information")?;
    let version = gh.tag_name.trim_start_matches('v').to_string();
    if !is_newer(&version, CURRENT_VERSION) {
        return Ok(None);
    }
    let asset = asset_name().and_then(|want| gh.assets.iter().find(|a| a.name == want)).map(|a| (a.url.clone(), a.size));
    Ok(Some(Release { version, notes: plain_notes(gh.body.as_deref().unwrap_or("")), page: gh.html_url, asset }))
}

fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let core = v.trim().trim_start_matches('v').split(['-', '+']).next()?;
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    Some((parts.next()??, parts.next().flatten().unwrap_or(0), parts.next().flatten().unwrap_or(0)))
}

pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Release notes are Markdown; show them as tidy plain text.
fn plain_notes(md: &str) -> String {
    let text: Vec<String> = md
        .lines()
        .map(|l| {
            let l = l.trim_end().trim_start_matches('#').trim_start();
            let l = if let Some(rest) = l.strip_prefix("* ").or_else(|| l.strip_prefix("- ")) {
                format!("• {rest}")
            } else {
                l.to_string()
            };
            l.replace("**", "").replace('`', "")
        })
        .collect();
    let mut out = text.join("\n").trim().to_string();
    // The notes repeat download instructions that don't matter in the app.
    if let Some(cut) = out.find("\nDownload\n") {
        out.truncate(cut);
    }
    out.trim().to_string()
}

// ---------------------------------------------------------------------------
// Download & install
// ---------------------------------------------------------------------------

fn download_and_install(
    release: &Release,
    token: &str,
    mut progress: impl FnMut(u64, u64),
    installing: impl FnOnce(),
) -> Result<PathBuf> {
    let (url, size) = release.asset.clone().context("this release has no download for this computer")?;
    let work = std::env::temp_dir().join(format!("beam-update-{}", release.version));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).context("creating a temporary folder")?;
    let zip = work.join("update.zip");

    let agent = agent();
    let mut resp = request(&agent, &url, token, "application/octet-stream")?;
    let mut reader = resp.body_mut().with_config().limit(size + 1).reader();
    let mut file = std::fs::File::create(&zip).context("saving the download")?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf).context("downloading the update")?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n]).context("saving the download")?;
        done += n as u64;
        progress(done, size);
    }
    file.sync_all()?;
    drop(file);
    if done != size {
        bail!("the download was incomplete ({done} of {size} bytes)");
    }

    installing();
    let relaunch = platform::install(&zip, &work)?;
    let _ = std::fs::remove_dir_all(&work);
    Ok(relaunch)
}

/// Starts the freshly installed copy once this process has exited.
pub fn relaunch(path: &Path) {
    if let Err(e) = platform::relaunch(path) {
        log::warn!("couldn't restart Beam: {e:#}");
    }
}

/// Removes what a previous update left behind.
pub fn clean_up_previous() {
    platform::clean_up();
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use std::process::Command;

    fn run(cmd: &mut Command, what: &str) -> Result<()> {
        let out = cmd.output().with_context(|| format!("running {what}"))?;
        if !out.status.success() {
            bail!("{what} failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(())
    }

    fn current_bundle() -> Result<PathBuf> {
        let exe = std::env::current_exe()?;
        let bundle = exe
            .ancestors()
            .find(|p| p.extension().is_some_and(|e| e == "app"))
            .map(Path::to_path_buf)
            .context("Beam isn't running from an app bundle, so it can't update itself")?;
        if bundle.to_string_lossy().contains("/AppTranslocation/") {
            bail!("macOS is running Beam from a temporary location. Move Beam to the Applications folder, open it from there, and try again");
        }
        Ok(bundle)
    }

    pub fn install(zip: &Path, work: &Path) -> Result<PathBuf> {
        let bundle = current_bundle()?;
        let extracted = work.join("extracted");
        run(Command::new("/usr/bin/ditto").arg("-x").arg("-k").arg(zip).arg(&extracted), "unpacking the update")?;
        let new_app = extracted.join("Beam.app");
        if !new_app.join("Contents/MacOS/beam").is_file() {
            bail!("the download doesn't contain Beam.app");
        }
        // Integrity check. The download's size was already verified, so a
        // failure here (e.g. an unexpected trust quirk) is logged, not fatal.
        if let Err(e) = run(Command::new("/usr/bin/codesign").args(["--verify", "--deep", "--strict"]).arg(&new_app), "checking the update") {
            log::warn!("{e:#}");
        }

        // Swap bundles. The running process keeps its (now moved) files open.
        let parent = bundle.parent().context("app location")?;
        let old = parent.join(".Beam.app.old");
        let _ = std::fs::remove_dir_all(&old);
        std::fs::rename(&bundle, &old)
            .with_context(|| format!("can't replace Beam in {} (no write permission?)", parent.display()))?;
        let moved = std::fs::rename(&new_app, &bundle)
            .or_else(|_| run(Command::new("/usr/bin/ditto").arg(&new_app).arg(&bundle), "copying the update").map_err(std::io::Error::other));
        if let Err(e) = moved {
            let _ = std::fs::rename(&old, &bundle);
            return Err(anyhow!("installing the update: {e}"));
        }
        let _ = std::fs::remove_dir_all(&old);
        Ok(bundle)
    }

    pub fn relaunch(bundle: &Path) -> Result<()> {
        // Wait for this process to quit, then open the new bundle.
        let script = format!("while /bin/kill -0 {} 2>/dev/null; do sleep 0.2; done; /usr/bin/open -n \"$0\" --args --updated", std::process::id());
        Command::new("/bin/sh").arg("-c").arg(script).arg(bundle).spawn()?;
        Ok(())
    }

    pub fn clean_up() {
        if let Ok(bundle) = current_bundle()
            && let Some(parent) = bundle.parent()
        {
            let _ = std::fs::remove_dir_all(parent.join(".Beam.app.old"));
        }
    }
}

#[cfg(windows)]
mod platform {
    use super::*;
    use std::process::Command;

    fn old_path(exe: &Path) -> PathBuf {
        let mut s = exe.as_os_str().to_owned();
        s.push(".old");
        PathBuf::from(s)
    }

    pub fn install(zip: &Path, _work: &Path) -> Result<PathBuf> {
        let exe = std::env::current_exe()?;
        let mut archive = zip::ZipArchive::new(std::fs::File::open(zip)?).context("opening the update")?;
        let mut entry = archive.by_name("beam.exe").context("the download doesn't contain beam.exe")?;
        // Write next to the running exe: same drive, and fails early without write access.
        let new = exe.with_file_name("beam.exe.new");
        let mut out = std::fs::File::create(&new)
            .with_context(|| format!("can't write to {} (no permission?)", exe.parent().unwrap_or(&exe).display()))?;
        std::io::copy(&mut entry, &mut out).context("unpacking the update")?;
        out.sync_all()?;
        drop(out);

        // A running exe can't be overwritten, but it can be renamed.
        let old = old_path(&exe);
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&exe, &old).context("moving the old version aside")?;
        if let Err(e) = std::fs::rename(&new, &exe) {
            let _ = std::fs::rename(&old, &exe);
            return Err(anyhow!("installing the update: {e}"));
        }
        Ok(exe)
    }

    pub fn relaunch(exe: &Path) -> Result<()> {
        Command::new(exe).arg("--updated").spawn()?;
        Ok(())
    }

    pub fn clean_up() {
        if let Ok(exe) = std::env::current_exe() {
            let _ = std::fs::remove_file(old_path(&exe));
            let _ = std::fs::remove_file(exe.with_file_name("beam.exe.new"));
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;
    pub fn install(_zip: &Path, _work: &Path) -> Result<PathBuf> {
        bail!("automatic updates aren't available on this platform")
    }
    pub fn relaunch(_path: &Path) -> Result<()> {
        Ok(())
    }
    pub fn clean_up() {}
}

/// `beam --update`: check and install from a terminal, without the window.
pub fn run_cli(token: &str) -> Result<()> {
    println!("Beam {CURRENT_VERSION}: checking {} for updates…", repo());
    let Some(release) = latest_release(token)? else {
        println!("Already up to date.");
        return Ok(());
    };
    println!("Updating to {}…", release.version);
    let mut last = 0;
    let path = download_and_install(
        &release,
        token,
        |done, total| {
            let pct = done * 100 / total.max(1);
            if pct >= last + 10 {
                last = pct;
                println!("  {pct}%");
            }
        },
        || println!("Installing…"),
    )?;
    println!("Updated to {} at {}. Start Beam again to use it.", release.version, path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_compare() {
        assert!(is_newer("v0.2.1", "0.2.0"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "0.99.0"));
        assert!(!is_newer("v0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("garbage", "0.2.0"));
        assert!(is_newer("v0.3", "0.2.5"));
    }

    #[test]
    fn notes_become_plain_text() {
        let md = "Intro line.\n\n## What's new in 0.2\n\n* **Sharper picture.** Yes `code`.\n\n## Download\n\n| a | b |";
        let t = plain_notes(md);
        assert!(t.contains("What's new in 0.2"));
        assert!(t.contains("• Sharper picture. Yes code."));
        assert!(!t.contains("Download"));
    }

    #[test]
    fn repo_comes_from_cargo() {
        assert_eq!(repo(), "chrisd1997/raycast");
    }
}
