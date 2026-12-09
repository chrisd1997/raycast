// No console window for the release build on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod gfx;
mod keymap;
mod settings;
mod theme;
mod ui;

use egui_winit::winit::event_loop::EventLoop;

/// Command-line options, handy for shortcuts and scripting.
#[derive(Default)]
pub struct Args {
    /// Start sharing this computer (without changing the saved preference).
    pub share: bool,
    /// Connect to this address on start.
    pub connect: Option<String>,
    pub pin: Option<String>,
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--share" => args.share = true,
            "--connect" => args.connect = it.next(),
            "--pin" => args.pin = it.next(),
            "-h" | "--help" => {
                println!("beam [--share] [--connect <address>] [--pin <pin>]");
                std::process::exit(0);
            }
            other => eprintln!("ignoring unknown argument {other}"),
        }
    }
    args
}

fn main() -> anyhow::Result<()> {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("info,wgpu_core=warn,wgpu_hal=warn,naga=warn"),
    )
    .init();
    let args = parse_args();
    let event_loop = EventLoop::<app::UserEvent>::with_user_event().build()?;
    let mut app = app::App::new(event_loop.create_proxy(), args);
    event_loop.run_app(&mut app)?;
    Ok(())
}
