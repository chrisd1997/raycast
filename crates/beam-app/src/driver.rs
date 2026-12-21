//! One-click install of the virtual controller driver on Windows.
//!
//! Games only see controllers that Windows believes are plugged in, which takes
//! a driver. Beam uses ViGEmBus (the same one Sunshine uses). We download the
//! official signed installer from its GitHub release, check it against a
//! pinned SHA-256, and run it with the standard administrator prompt.

use anyhow::{Context, Result, bail};
use sha2::{Digest, Sha256};
use std::io::{Read, Write};
use std::sync::{Arc, Mutex};

const URL: &str = "https://github.com/nefarius/ViGEmBus/releases/download/v1.22.0/ViGEmBus_1.22.0_x64_x86_arm64.exe";
const SHA256: &str = "89220a7865076b342892f98865f3499fb7c4cfd673159e89d352c360fd014c6a";
const SIZE: u64 = 6_278_576;

#[derive(Debug, Clone)]
pub enum State {
    Idle,
    Downloading { done: u64 },
    /// Waiting for the user to approve the Windows prompt and the installer to finish.
    Installing,
    Installed { restart_needed: bool },
    Failed(String),
}

pub struct DriverInstaller {
    state: Arc<Mutex<State>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl DriverInstaller {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        DriverInstaller { state: Arc::new(Mutex::new(State::Idle)), wake: Arc::new(wake) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    pub fn progress(done: u64) -> f32 {
        done as f32 / SIZE as f32
    }

    /// Returns `Some(restart_needed)` once, after a successful install.
    pub fn take_installed(&self) -> Option<bool> {
        let mut state = self.state.lock().unwrap();
        if let State::Installed { restart_needed } = *state {
            *state = State::Idle;
            Some(restart_needed)
        } else {
            None
        }
    }

    pub fn start(&self) {
        if matches!(self.state(), State::Downloading { .. } | State::Installing) {
            return;
        }
        *self.state.lock().unwrap() = State::Downloading { done: 0 };
        let (state, wake) = (self.state.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let result = (|| -> Result<bool> {
                let path = download(|done| {
                    *state.lock().unwrap() = State::Downloading { done };
                    wake();
                })?;
                *state.lock().unwrap() = State::Installing;
                wake();
                let restart_needed = install(&path)?;
                let _ = std::fs::remove_file(&path);
                Ok(restart_needed)
            })();
            *state.lock().unwrap() = match result {
                Ok(restart_needed) => State::Installed { restart_needed },
                Err(e) => {
                    log::warn!("controller driver install failed: {e:#}");
                    State::Failed(format!("{e:#}"))
                }
            };
            wake();
        });
    }
}

fn download(mut progress: impl FnMut(u64)) -> Result<std::path::PathBuf> {
    let agent = crate::updater::agent();
    let mut resp = agent.get(URL).call().context("downloading the driver")?;
    let mut reader = resp.body_mut().with_config().limit(SIZE + 1).reader();
    let dir = std::env::temp_dir().join("beam-controller-driver");
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("ViGEmBus_1.22.0_setup.exe");
    let mut file = std::fs::File::create(&path).context("saving the driver installer")?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 128 * 1024];
    let mut done = 0u64;
    loop {
        let n = reader.read(&mut buf).context("downloading the driver")?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        done += n as u64;
        progress(done);
    }
    file.sync_all()?;
    drop(file);
    let digest: String = hasher.finalize().iter().map(|b| format!("{b:02x}")).collect();
    if digest != SHA256 {
        let _ = std::fs::remove_file(&path);
        bail!("the downloaded driver didn't match the expected file, so it wasn't installed");
    }
    Ok(path)
}

/// Runs the installer elevated and waits. Returns whether Windows needs a restart.
#[cfg(windows)]
fn install(path: &std::path::Path) -> Result<bool> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // Advanced Installer bootstrapper: progress bar only, never reboot on its own.
    let code = run_elevated(path.as_os_str(), "/exebasicui /qb /norestart", SW_SHOWNORMAL).context("couldn't install the driver")?;
    match code {
        0 => Ok(false),
        3010 => Ok(true), // success, restart required
        1602 => bail!("the driver installer was cancelled"),
        other => bail!("the driver installer reported error {other}"),
    }
}

/// Runs `file` with `params` as administrator (Windows asks first), waits for
/// it and returns its exit code.
#[cfg(windows)]
pub(crate) fn run_elevated(file: &std::ffi::OsStr, params: &str, show: i32) -> Result<u32> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
    use windows_sys::Win32::UI::Shell::{SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW};

    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain(Some(0)).collect::<Vec<u16>>();
    let verb = wide("runas".as_ref());
    let file = wide(file);
    let params = wide(params.as_ref());

    let mut info: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
    info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    info.lpVerb = verb.as_ptr();
    info.lpFile = file.as_ptr();
    info.lpParameters = params.as_ptr();
    info.nShow = show;
    if unsafe { ShellExecuteExW(&mut info) } == 0 {
        let err = unsafe { GetLastError() };
        if err == ERROR_CANCELLED {
            bail!("the Windows prompt was declined, so nothing changed");
        }
        bail!("couldn't start it (Windows error {err})");
    }
    if info.hProcess.is_null() {
        return Ok(0);
    }
    let mut code = 0u32;
    unsafe {
        WaitForSingleObject(info.hProcess, INFINITE);
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
    }
    Ok(code)
}

#[cfg(not(windows))]
fn install(_path: &std::path::Path) -> Result<bool> {
    bail!("the controller driver is only for Windows")
}

#[cfg(test)]
mod tests {
    /// Downloads the real installer and checks the pinned hash (doesn't run it).
    /// `cargo test -p beam-app driver_download -- --ignored`
    #[test]
    #[ignore]
    fn driver_download_matches_pin() {
        let mut last = 0;
        let path = super::download(|d| last = d).expect("download and verify");
        assert_eq!(last, super::SIZE);
        std::fs::remove_file(path).unwrap();
    }
}
