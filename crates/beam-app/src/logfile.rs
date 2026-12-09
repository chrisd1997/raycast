//! Beam's log goes to the terminal (when there is one) and to a file, so a
//! problem can be looked into after it happens.
//!
//! macOS: `~/Library/Logs/Beam/beam.log` (also listed in Console.app).
//! Windows: `%LOCALAPPDATA%\Beam\logs\beam.log`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

/// Past this size at startup the log is moved to `beam.old.log`.
const MAX_BYTES: u64 = 4 << 20;
const FILTER: &str = "info,wgpu_core=warn,wgpu_hal=warn,naga=warn";

pub fn path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    let dir = dirs::home_dir().map(|h| h.join("Library").join("Logs").join("Beam"));
    #[cfg(windows)]
    let dir = dirs::data_local_dir().map(|d| d.join("Beam").join("logs"));
    #[cfg(not(any(target_os = "macos", windows)))]
    let dir = dirs::state_dir().or_else(dirs::data_local_dir).map(|d| d.join("beam"));
    dir.map(|d| d.join("beam.log"))
}

fn open() -> Option<File> {
    let path = path()?;
    std::fs::create_dir_all(path.parent()?).ok()?;
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
        let _ = std::fs::rename(&path, path.with_file_name("beam.old.log"));
    }
    OpenOptions::new().create(true).append(true).open(&path).ok()
}

/// Writes each log line to stderr and the file.
struct Tee {
    file: Option<File>,
}

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let _ = std::io::stderr().write_all(buf);
        if let Some(f) = &mut self.file {
            let _ = f.write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        let _ = std::io::stderr().flush();
        if let Some(f) = &mut self.file {
            let _ = f.flush();
        }
        Ok(())
    }
}

pub fn init() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(FILTER))
        .format_timestamp_millis()
        .target(env_logger::Target::Pipe(Box::new(Tee { file: open() })))
        .init();
    log::info!("Beam {} on {} ({})", env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH);
}

/// Shows the log file in Finder or Explorer.
pub fn reveal() {
    let Some(path) = path() else { return };
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("/usr/bin/open").arg("-R").arg(&path).spawn();
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = std::process::Command::new("explorer").raw_arg(format!("/select,\"{}\"", path.display())).spawn();
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    if let Some(dir) = path.parent() {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}
