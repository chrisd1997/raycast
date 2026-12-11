//! End-to-end smoke test: shares this computer and connects to itself over
//! 127.0.0.1, then reports what came through.
//!
//! cargo run --release -p beam-app --example loopback

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    let host = beam_host::Host::start(beam_host::HostConfig {
        name: "loopback-test".into(),
        host_id: 1,
        pin: "424242".into(),
    })?;
    println!("host gamepad note: {:?}", host.status().gamepad_note);

    // Wrong PIN must be rejected.
    let mut opts = beam_client::ConnectOptions {
        addr: "127.0.0.1:47900".parse()?,
        pin: "000000".into(),
        client_name: "loopback-client".into(),
        max_width: 1920,
        max_height: 1080,
        fps: 60,
        bitrate_kbps: 0, // let the host choose
        audio: true,
    };
    match beam_client::Session::connect(opts.clone(), || {}, |_, _, _| {}) {
        Err(e) => println!("wrong PIN rejected as expected: {e}"),
        Ok(_) => anyhow::bail!("wrong PIN was accepted"),
    }

    opts.pin = "424242".into();
    let frames = Arc::new(AtomicU32::new(0));
    let f = frames.clone();
    let session = beam_client::Session::connect(opts, move || { f.fetch_add(1, Ordering::Relaxed); }, |_, _, _| {})?;
    println!("welcome: {:?}", session.welcome);

    let start = Instant::now();
    let mut first: Option<Duration> = None;
    let mut size = (0, 0);
    while start.elapsed() < Duration::from_secs(6) {
        if let Some(frame) = session.take_frame(None) {
            first.get_or_insert(start.elapsed());
            size = (frame.width, frame.height);
            // Sanity-check that the picture isn't empty: luma should vary.
            let (min, max) = frame.y.iter().fold((255u8, 0u8), |(a, b), &y| (a.min(y), b.max(y)));
            if start.elapsed() > Duration::from_secs(5) {
                println!("last frame luma range {min}..{max}");
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    println!("first picture after {:?}, decoded size {:?}", first, size);
    println!("client stats: {:?}", session.stats());
    println!("host status: {:?}", host.status().session);
    println!("frame callbacks: {}", frames.load(Ordering::Relaxed));
    session.disconnect();
    std::thread::sleep(Duration::from_millis(500));
    println!("after disconnect, host session: {:?}", host.status().session.map(|s| s.client_name));
    Ok(())
}
