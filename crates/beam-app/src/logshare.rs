//! "Share logs with developer": sends this computer's log to Beam's
//! developer, to look into a problem. During a stream the host is asked to
//! send its log too, under the same reference, so both sides are filed
//! together.
//!
//! The server and upload key are baked in at build time (`BEAM_LOG_URL`,
//! `BEAM_LOG_KEY`); release builds get the key from a GitHub Actions secret.
//! A build without a key can't share logs, and says so.

use anyhow::{Context, Result, anyhow, bail};
use std::io::Write;
use std::sync::{Arc, Mutex};

const URL: &str = match option_env!("BEAM_LOG_URL") {
    Some(url) => url,
    None => "https://cwdekker.com/beam/logs",
};
const KEY: Option<&str> = option_env!("BEAM_LOG_KEY");
/// Most of the log that's sent (its newest part), before compression; the
/// upload is about a tenth of this.
const MAX_LOG: usize = 6 << 20;

#[derive(Debug, Clone)]
pub enum State {
    Idle,
    Sending,
    Sent { reference: String },
    Failed(String),
}

#[derive(Clone)]
pub struct LogShare {
    state: Arc<Mutex<State>>,
    wake: Arc<dyn Fn() + Send + Sync>,
}

impl LogShare {
    pub fn new(wake: impl Fn() + Send + Sync + 'static) -> Self {
        LogShare { state: Arc::new(Mutex::new(State::Idle)), wake: Arc::new(wake) }
    }

    /// Whether this copy of Beam was built able to share logs.
    pub fn available() -> bool {
        KEY.is_some_and(|k| !k.is_empty())
    }

    pub fn state(&self) -> State {
        self.state.lock().unwrap().clone()
    }

    /// A fresh reference for one problem's logs: six hex digits.
    pub fn new_reference() -> String {
        format!("{:06x}", rand::random::<u32>() & 0xff_ffff)
    }

    /// Sends this computer's log in the background, unless a send is
    /// already under way. `note` says why, e.g. "asked by mac-1 while streaming".
    pub fn send(&self, name: &str, reference: String, note: &str) {
        {
            let mut state = self.state.lock().unwrap();
            if matches!(*state, State::Sending) {
                return;
            }
            *state = State::Sending;
        }
        (self.wake)();
        let (state, wake) = (self.state.clone(), self.wake.clone());
        let (name, note) = (header_text(name), header_text(note));
        std::thread::spawn(move || {
            let next = match upload(&name, &reference, &note) {
                Ok(reference) => {
                    log::info!("shared this computer's log with Beam's developer (reference {reference})");
                    State::Sent { reference }
                }
                Err(e) => {
                    log::warn!("sharing the log failed: {e:#}");
                    State::Failed(format!("{e:#}"))
                }
            };
            *state.lock().unwrap() = next;
            wake();
        });
    }
}

/// The previous log (if it was moved aside at startup) and the current one,
/// keeping the newest `MAX_LOG` bytes from the start of a line.
fn read_log() -> Result<Vec<u8>> {
    let path = crate::logfile::path().context("there's no log file on this computer")?;
    let mut data = std::fs::read(path.with_file_name("beam.old.log")).unwrap_or_default();
    data.extend(std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?);
    if data.len() > MAX_LOG {
        let cut = data.len() - MAX_LOG;
        let start = data[cut..].iter().position(|&b| b == b'\n').map_or(cut, |i| cut + i + 1);
        data.drain(..start);
    }
    Ok(data)
}

fn upload(name: &str, reference: &str, note: &str) -> Result<String> {
    let key = KEY.filter(|k| !k.is_empty()).ok_or_else(|| anyhow!("this copy of Beam can't share logs (it was built without the upload key)"))?;
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    gz.write_all(&read_log()?)?;
    let body = gz.finish()?;
    let agent = crate::updater::agent_for(concat!("Beam/", env!("CARGO_PKG_VERSION")));
    let response = agent
        .post(URL)
        .header("Content-Type", "application/gzip")
        .header("X-Beam-Key", key)
        .header("X-Beam-Name", name)
        .header("X-Beam-Version", env!("CARGO_PKG_VERSION"))
        .header("X-Beam-Os", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH))
        .header("X-Beam-Ref", reference)
        .header("X-Beam-Note", note)
        .send(&body[..]);
    match response {
        Ok(mut r) => {
            let text = r.body_mut().read_to_string().context("reading the log server's answer")?;
            Ok(text.trim().to_string())
        }
        Err(ureq::Error::StatusCode(413)) => bail!("the log is too large to send"),
        Err(ureq::Error::StatusCode(429)) => bail!("too many logs were shared in the last hour; try again later"),
        Err(ureq::Error::StatusCode(code)) => bail!("the log server answered with error {code}"),
        Err(e) => Err(e).context("couldn't reach the log server"),
    }
}

/// Header values must be plain ASCII: a computer's name may not be.
fn header_text(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '-' }).take(120).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_plain_ascii() {
        assert_eq!(header_text("Chris’s MacBook Pro"), "Chris-s MacBook Pro");
        assert_eq!(header_text("pc\r\nX-Evil: 1"), "pc--X-Evil: 1");
    }

    /// Sends this computer's real log to the server. Needs the key:
    /// `BEAM_LOG_KEY=… cargo test -p beam-app uploads_to_the_server -- --ignored`
    #[test]
    #[ignore]
    fn uploads_to_the_server() {
        let reference = upload("beam-test", &LogShare::new_reference(), "cargo test").expect("upload");
        assert_eq!(reference.len(), 6, "{reference}");
    }

    #[test]
    fn references_are_six_hex_digits() {
        for _ in 0..100 {
            let r = LogShare::new_reference();
            assert_eq!(r.len(), 6);
            assert!(r.chars().all(|c| c.is_ascii_hexdigit()));
        }
    }
}
