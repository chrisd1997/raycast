//! Connects to a Beam host, nudges the mouse one pixel back and forth, and
//! prints once a second how many pictures came back. Used to check that the
//! host keeps sending pictures in response to input.
//!
//! With `active` and `idle` seconds it alternates moving and pausing, and
//! reports how long the first picture takes after each pause.
//!
//! cargo run --release -p beam-app --example probe -- <pin> [address] [seconds] [active idle]

use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let mut args = std::env::args().skip(1);
    let pin = args.next().ok_or_else(|| anyhow::anyhow!("usage: probe <pin> [address] [seconds]"))?;
    let addr = args.next().unwrap_or_else(|| "127.0.0.1:47900".into()).parse()?;
    let seconds: u64 = args.next().map_or(Ok(30), |s| s.parse())?;
    let active: u64 = args.next().map_or(Ok(seconds), |s| s.parse())?;
    let idle: u64 = args.next().map_or(Ok(0), |s| s.parse())?;
    let cycle = Duration::from_secs(active + idle);
    let opts = beam_client::ConnectOptions {
        addr,
        pin,
        client_name: "probe".into(),
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate_kbps: 0,
        audio: false,
    };
    let session = beam_client::Session::connect(opts, || {}, |_, _, _| {})?;
    println!("connected to {}", session.welcome.host_name);

    let start = Instant::now();
    let mut next_move = start;
    let mut next_report = start + Duration::from_secs(1);
    let mut frames = 0u32;
    let mut direction = 1;
    let mut was_active = false;
    let mut phase_start = start;
    let mut first_picture: Option<Duration> = None;
    while start.elapsed() < Duration::from_secs(seconds) {
        let now = Instant::now();
        let in_cycle = Duration::from_nanos((now - start).as_nanos() as u64 % cycle.as_nanos().max(1) as u64);
        let is_active = idle == 0 || in_cycle < Duration::from_secs(active);
        if is_active && !was_active {
            phase_start = now;
            first_picture = None;
            next_move = now;
        }
        if !is_active && was_active {
            println!(
                "t={:>3}s  after a pause: first picture {}",
                start.elapsed().as_secs(),
                first_picture.map_or("never came".to_string(), |d| format!("after {:.0} ms", d.as_secs_f64() * 1000.0))
            );
        }
        was_active = is_active;
        if is_active && now >= next_move {
            session.mouse_move(direction, 0);
            direction = -direction;
            next_move += Duration::from_millis(16);
        }
        if session.take_frame(None).is_some() {
            frames += 1;
            if is_active && first_picture.is_none() {
                first_picture = Some(now - phase_start);
            }
        }
        if now >= next_report && (idle == 0 || is_active) {
            let s = session.stats();
            println!(
                "t={:>2}s  pictures {:>3}/s  longest gap {:>4.0} ms  network {:.1} ms",
                start.elapsed().as_secs(),
                frames,
                s.max_frame_gap_ms,
                s.rtt_ms
            );
            frames = 0;
            next_report = now + Duration::from_secs(1);
        } else if now >= next_report {
            frames = 0;
            next_report = now + Duration::from_secs(1);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    session.disconnect();
    Ok(())
}
