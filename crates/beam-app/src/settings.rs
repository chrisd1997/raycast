//! Preferences saved between runs.

use beam_proto::Platform;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Resolution {
    P720,
    P1080,
    P1440,
    P2160,
    /// The client's display size.
    Native,
}

impl Resolution {
    pub const ALL: [Resolution; 5] =
        [Resolution::Native, Resolution::P2160, Resolution::P1440, Resolution::P1080, Resolution::P720];

    pub fn label(self) -> &'static str {
        match self {
            Resolution::P720 => "720p",
            Resolution::P1080 => "1080p",
            Resolution::P1440 => "1440p",
            Resolution::P2160 => "4K",
            Resolution::Native => "Display",
        }
    }

    /// Largest stream size, or `None` to use the display's size.
    pub fn size(self) -> Option<(u32, u32)> {
        match self {
            Resolution::P720 => Some((1280, 720)),
            Resolution::P1080 => Some((1920, 1080)),
            Resolution::P1440 => Some((2560, 1440)),
            Resolution::P2160 => Some((3840, 2160)),
            Resolution::Native => None,
        }
    }
}

/// A computer the user connected to before.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KnownHost {
    /// From discovery; `None` for computers added by address that never answered discovery.
    pub host_id: Option<u64>,
    pub name: String,
    pub addr: String,
    pub pin: String,
    pub platform: Option<Platform>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub device_name: String,
    pub host_id: u64,
    pub host_pin: String,
    pub share_on_start: bool,
    pub resolution: Resolution,
    pub fps: u32,
    /// Let the host pick the bitrate for the stream's size and frame rate.
    pub auto_bitrate: bool,
    /// Used when `auto_bitrate` is off.
    pub bitrate_mbps: u32,
    pub audio: bool,
    pub low_latency: bool,
    pub show_stats: bool,
    /// Look for a new version on start.
    pub check_updates: bool,
    /// GitHub token for reading releases while the repository is private.
    pub github_token: String,
    pub known_hosts: Vec<KnownHost>,
    /// Bumped when defaults change in a way existing installs should pick up.
    /// Missing in older files, so it must read as 0, not the current version.
    #[serde(default)]
    pub defaults_version: u32,
}

/// v2: stream at the display's resolution with automatic bitrate (was 1080p / 20 Mbps).
const DEFAULTS_VERSION: u32 = 2;

impl Default for Settings {
    fn default() -> Self {
        Settings {
            device_name: default_device_name(),
            host_id: rand::random(),
            host_pin: beam_host::random_pin(),
            share_on_start: false,
            resolution: Resolution::Native,
            fps: 60,
            auto_bitrate: true,
            bitrate_mbps: 40,
            audio: true,
            low_latency: false,
            show_stats: false,
            check_updates: true,
            github_token: String::new(),
            known_hosts: Vec::new(),
            defaults_version: DEFAULTS_VERSION,
        }
    }
}

fn default_device_name() -> String {
    let name = gethostname::gethostname().to_string_lossy().to_string();
    let name = name.trim_end_matches(".local").trim();
    if name.is_empty() { "My computer".to_string() } else { name.to_string() }
}

fn path() -> Option<PathBuf> {
    Some(dirs::config_dir()?.join("Beam").join("settings.json"))
}

impl Settings {
    pub fn load() -> Settings {
        let loaded: Option<Settings> =
            path().and_then(|p| std::fs::read_to_string(p).ok()).and_then(|s| serde_json::from_str(&s).ok());
        let Some(mut settings) = loaded else {
            let s = Settings::default();
            s.save();
            return s;
        };
        if settings.defaults_version < 2 {
            // Older versions defaulted to 1080p at 20 Mbps, which looks soft on
            // high-resolution screens. Move existing installs to the new defaults.
            settings.resolution = Resolution::Native;
            settings.auto_bitrate = true;
            settings.defaults_version = DEFAULTS_VERSION;
            settings.save();
        }
        settings
    }

    pub fn save(&self) {
        let Some(p) = path() else { return };
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(self) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&p, json) {
                    log::warn!("couldn't save settings: {e}");
                }
            }
            Err(e) => log::warn!("couldn't serialise settings: {e}"),
        }
    }

    pub fn known_host(&self, host_id: Option<u64>, addr: &str) -> Option<&KnownHost> {
        self.known_hosts.iter().find(|k| match (host_id, k.host_id) {
            (Some(a), Some(b)) => a == b,
            _ => k.addr == addr,
        })
    }

    pub fn remember_host(&mut self, host: KnownHost) {
        self.known_hosts.retain(|k| match (host.host_id, k.host_id) {
            (Some(a), Some(b)) => a != b,
            _ => k.addr != host.addr,
        });
        self.known_hosts.insert(0, host);
        self.save();
    }

    pub fn forget_pin(&mut self, host_id: Option<u64>, addr: &str) {
        for k in &mut self.known_hosts {
            let same = match (host_id, k.host_id) {
                (Some(a), Some(b)) => a == b,
                _ => k.addr == addr,
            };
            if same {
                k.pin.clear();
            }
        }
        self.save();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_settings_files_read_as_version_zero() {
        // A file written by 0.1.0: no defaults_version, 1080p.
        let old = r#"{ "device_name": "PC", "resolution": "P1080", "bitrate_mbps": 20 }"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert_eq!(s.defaults_version, 0);
        assert_eq!(s.resolution, Resolution::P1080);
        assert!(s.auto_bitrate);
    }
}
