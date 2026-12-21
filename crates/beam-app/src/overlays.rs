//! "Capture frame generation" (Windows): turns off Windows' multiplane
//! overlays, so frame generation's extra frames reach the stream.
//!
//! Desktop Duplication only sees frames that go through Windows' compositor.
//! While streaming, Beam keeps a tiny window over the game to make Windows
//! compose it (beam-host's compose.rs), but with multiplane overlays a GPU
//! can still show the game on a display plane of its own, past the
//! compositor. This turns them off the way NVIDIA documents it,
//! `HKLM\SOFTWARE\Microsoft\Windows\Dwm` `OverlayTestMode = 5`, and back on
//! by deleting the value. It needs administrator rights and applies after a
//! restart. It affects the whole computer: a little more GPU work for video
//! and full-screen apps, and variable refresh may not engage on this screen
//! while something is streamed.

use anyhow::{Result, bail};
use std::sync::{Arc, Mutex};

#[cfg(windows)]
const KEY: &str = r"SOFTWARE\Microsoft\Windows\Dwm";
#[cfg(windows)]
const VALUE: &str = "OverlayTestMode";

#[derive(Debug, Clone, PartialEq)]
pub enum State {
    Idle,
    Working,
    /// Changed; Windows needs a restart to apply it.
    RestartNeeded,
    Failed(String),
}

#[derive(Clone)]
pub struct OverlayPlanes {
    state: Arc<Mutex<State>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl OverlayPlanes {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        OverlayPlanes { state: Arc::new(Mutex::new(State::Idle)), wake: Arc::new(wake) }
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// Whether multiplane overlays are set to off (they may still be on
    /// until Windows restarts).
    pub fn turned_off() -> bool {
        read_value() == Some(5)
    }

    /// Turns multiplane overlays off (`off`) or back on, in the background:
    /// Windows asks for permission.
    pub fn set(&self, off: bool) {
        {
            let mut state = self.state.lock().unwrap();
            if *state == State::Working {
                return;
            }
            *state = State::Working;
        }
        (self.wake)();
        let (state, wake) = (self.state.clone(), self.wake.clone());
        std::thread::spawn(move || {
            let next = match write_value(off) {
                Ok(()) => {
                    log::info!("multiplane overlays turned {}; applies after a restart", if off { "off" } else { "back on" });
                    State::RestartNeeded
                }
                Err(e) => {
                    log::warn!("couldn't change multiplane overlays: {e:#}");
                    State::Failed(format!("{e:#}"))
                }
            };
            *state.lock().unwrap() = next;
            wake();
        });
    }
}

#[cfg(windows)]
fn read_value() -> Option<u32> {
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (key, value) = (wide(KEY), wide(VALUE));
    let mut data = 0u32;
    let mut size = 4u32;
    // SAFETY: valid strings and a 4-byte buffer for a REG_DWORD.
    let status = unsafe {
        RegGetValueW(HKEY_LOCAL_MACHINE, key.as_ptr(), value.as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), (&raw mut data).cast(), &mut size)
    };
    (status == ERROR_SUCCESS).then_some(data)
}

#[cfg(windows)]
fn write_value(off: bool) -> Result<()> {
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_HIDE;
    // reg.exe by full path, so nothing earlier on PATH runs as administrator
    let windir = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
    let reg = std::path::Path::new(&windir).join("System32").join("reg.exe");
    let params = if off {
        format!(r#"add "HKLM\{KEY}" /v {VALUE} /t REG_DWORD /d 5 /f"#)
    } else {
        format!(r#"delete "HKLM\{KEY}" /v {VALUE} /f"#)
    };
    let code = crate::driver::run_elevated(reg.as_os_str(), &params, SW_HIDE)?;
    // Deleting a value that isn't there also fails, which is fine
    if code != 0 && (off || read_value().is_some()) {
        bail!("Windows' registry tool reported error {code}");
    }
    if (read_value() == Some(5)) != off {
        bail!("the setting didn't change");
    }
    Ok(())
}

#[cfg(not(windows))]
fn read_value() -> Option<u32> {
    None
}

#[cfg(not(windows))]
fn write_value(_off: bool) -> Result<()> {
    bail!("only for Windows")
}

#[cfg(all(test, windows))]
mod tests {
    /// Reads the setting the same way Windows' own tool does.
    #[test]
    fn reads_the_setting_like_reg_exe() {
        let out = std::process::Command::new("reg").args(["query", &format!(r"HKLM\{}", super::KEY), "/v", super::VALUE]).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let expected = text.split_whitespace().skip_while(|w| *w != "REG_DWORD").nth(1).and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok());
        assert_eq!(super::read_value(), expected, "reg.exe said: {text}");
    }
}
