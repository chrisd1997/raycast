// No console window for the release build on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod driver;
mod gfx;
mod keymap;
mod settings;
mod theme;
mod ui;
mod updater;
mod wifi;

use egui_winit::winit::event_loop::EventLoop;

/// Command-line options, handy for shortcuts and scripting.
#[derive(Default)]
pub struct Args {
    /// Start sharing this computer (without changing the saved preference).
    pub share: bool,
    /// Connect to this address on start.
    pub connect: Option<String>,
    pub pin: Option<String>,
    /// Check for and install an update from the terminal, then exit.
    pub update: bool,
    /// Started by the updater after installing a new version.
    pub updated: bool,
}

/// Release builds on Windows have no console; borrow the terminal's so
/// command-line output (`--update`, `--help`) is visible.
fn attach_console() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn AttachConsole(process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = u32::MAX;
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
    }
}

fn parse_args() -> Args {
    let mut args = Args::default();
    let mut it = std::env::args().skip(1);
    while let Some(a) = it.next() {
        match a.as_str() {
            "--share" => args.share = true,
            "--connect" => args.connect = it.next(),
            "--pin" => args.pin = it.next(),
            "--update" => args.update = true,
            "--updated" => args.updated = true,
            "-h" | "--help" => {
                attach_console();
                println!("beam [--share] [--connect <address>] [--pin <pin>] [--update]");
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
    updater::clean_up_previous();
    if args.update {
        attach_console();
        let settings = settings::Settings::load();
        let token = std::env::var("BEAM_GITHUB_TOKEN").unwrap_or(settings.github_token);
        if let Err(e) = updater::run_cli(token.trim()) {
            eprintln!("Update failed: {e:#}");
            std::process::exit(1);
        }
        return Ok(());
    }
    if args.updated && cfg!(windows) {
        // The previous version is still shutting down; let it free the network ports.
        std::thread::sleep(std::time::Duration::from_millis(1500));
    }
    let event_loop = EventLoop::<app::UserEvent>::with_user_event().build()?;
    let mut app = app::App::new(event_loop.create_proxy(), args);
    event_loop.run_app(&mut app)?;
    Ok(())
}
