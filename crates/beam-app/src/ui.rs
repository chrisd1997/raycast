//! All screens and dialogs.

use crate::app::{Action, BannerKind, Beam, Dialog, Screen, Target};
use crate::settings::Resolution;
use crate::theme::{self, ButtonKind};
use crate::wifi::Pause;
use beam_proto::Platform;
use egui::{
    Align, Align2, Color32, CornerRadius, Frame, Id, Layout, Margin, RichText, ScrollArea, Sense, Stroke, StrokeKind,
    TextEdit, Ui, UiBuilder, pos2, vec2,
};
use std::time::{Duration, Instant};

const CONTENT_WIDTH: f32 = 980.0;

pub fn draw(ctx: &egui::Context, beam: &mut Beam) {
    match &beam.screen {
        Screen::Home => home(ctx, beam),
        Screen::Connecting { .. } => connecting(ctx, beam),
        Screen::Streaming(_) => streaming(ctx, beam),
    }
    dialogs(ctx, beam);
    banner(ctx, beam);
}

fn hotkey_label() -> &'static str {
    if cfg!(target_os = "macos") { "Ctrl+Option+Shift" } else { "Ctrl+Alt+Shift" }
}

fn platform_glyph(p: Option<Platform>) -> &'static str {
    match p {
        Some(Platform::MacOs) => "💻",
        _ => "🖥",
    }
}

// ---------------------------------------------------------------------------
// Home
// ---------------------------------------------------------------------------

fn home(ctx: &egui::Context, beam: &mut Beam) {
    // Ctrl+, (Cmd+, on macOS) opens Settings, as in most desktop apps.
    if beam.dialog.is_none() && ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Comma)) {
        beam.dialog = Some(Dialog::Settings);
    }
    beam.maybe_recheck_updates();
    // Keep host status, the controller list and discovery fresh.
    ctx.request_repaint_after(Duration::from_millis(if beam.host.is_some() { 500 } else { 1000 }));
    egui::CentralPanel::default().frame(Frame::new().fill(theme::BG)).show(ctx, |ui| {
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            // Centered column. (Margins are i8 in egui, too small for wide windows.)
            let pad = 32.0;
            let avail = ui.available_width();
            let width = (avail - 2.0 * pad).clamp(200.0, CONTENT_WIDTH);
            let side = ((avail - width) / 2.0).max(pad);
            ui.horizontal_top(|ui| {
                ui.add_space(side);
                ui.vertical(|ui| {
                    ui.set_width(width);
                    top_bar(ui, beam);
                    update_card(ui, beam);
                    ui.add_space(6.0);
                    share_card(ui, beam);
                    ui.add_space(30.0);
                    hosts_section(ui, beam);
                    ui.add_space(30.0);
                    controllers_section(ui, beam);
                    ui.add_space(28.0);
                });
            });
        });
    });
}

fn top_bar(ui: &mut Ui, beam: &mut Beam) {
    ui.add_space(22.0);
    ui.horizontal(|ui| {
        logo(ui, 32.0);
        ui.add_space(4.0);
        ui.label(RichText::new("Beam").text_style(theme::title()).size(26.0));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::button(ui, ButtonKind::Ghost, "⚙  Settings").clicked() {
                beam.dialog = Some(Dialog::Settings);
            }
        });
    });
    ui.add_space(4.0);
    ui.label(theme::dim("Play games from another computer on your network."));
    ui.add_space(18.0);
}

/// The app mark, drawn from the same artwork as the app icon
/// (`cargo run -p beam-app --example make_icons`).
fn logo(ui: &mut Ui, size: f32) {
    const LOGO: &[u8] = include_bytes!("../assets/logo-128.rgba");
    let id = Id::new("beam-logo-texture");
    let ctx = ui.ctx().clone();
    let texture = match ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        Some(t) => t,
        None => {
            let image = egui::ColorImage::from_rgba_unmultiplied([128, 128], LOGO);
            let t = ctx.load_texture("beam-logo", image, egui::TextureOptions::LINEAR);
            ctx.data_mut(|d| d.insert_temp(id, t.clone()));
            t
        }
    };
    ui.add(egui::Image::new(egui::load::SizedTexture::new(texture.id(), vec2(size, size))));
}

fn section_title(ui: &mut Ui, title: &str) {
    ui.label(RichText::new(title).text_style(theme::subheading()));
}

fn share_card(ui: &mut Ui, beam: &mut Beam) {
    section_title(ui, "This computer");
    ui.add_space(4.0);
    theme::card().show(ui, |ui| {
        ui.set_width(ui.available_width());
        let mut sharing = beam.host.is_some();
        ui.horizontal(|ui| {
            theme::icon_tile(ui, platform_glyph(Some(Platform::current())), theme::ACCENT, 48.0);
            ui.add_space(6.0);
            ui.vertical(|ui| {
                ui.add_space(3.0);
                ui.label(theme::strong(&beam.settings.device_name).size(17.0));
                let sub = if sharing { "Sharing · others on your network can connect" } else { "Not sharing" };
                ui.label(theme::dim(format!("{} · {sub}", Platform::current().label())));
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if theme::toggle(ui, &mut sharing).changed() {
                    beam.set_sharing(sharing);
                }
                ui.label(theme::dim("Share this computer"));
            });
        });

        if let Some(err) = &beam.host_error {
            ui.add_space(10.0);
            note(ui, theme::BAD, &format!("Couldn't start sharing: {err}"));
        }
        let Some(host) = &beam.host else { return };
        let status = host.status();
        ui.add_space(14.0);
        ui.separator();
        ui.add_space(12.0);

        if let Some(s) = &status.session {
            ui.horizontal(|ui| {
                theme::status_dot(ui, theme::GOOD);
                ui.label(theme::strong(format!("Streaming to {}", s.client_name)).size(16.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::button(ui, ButtonKind::Danger, "Disconnect").clicked() {
                        host.disconnect_client();
                    }
                });
            });
            let mut parts = vec![
                format!("{}×{}", s.width, s.height),
                format!("{:.0} fps", s.fps),
                format!("{:.1} Mbps", s.bitrate_kbps / 1000.0),
                format!("{:.1} ms encode", s.encode_ms),
            ];
            if s.controllers > 0 {
                parts.push(format!("{} controller{}", s.controllers, if s.controllers == 1 { "" } else { "s" }));
            }
            if !s.audio {
                parts.push("no audio".into());
            }
            ui.label(theme::faint(parts.join("  ·  ")));
            if cfg!(target_os = "macos") && (beam.airdrop.state() != Pause::Off || crate::wifi::awdl_risk(s.client_addr.ip())) {
                ui.add_space(12.0);
                airdrop_fix(
                    ui,
                    beam,
                    &format!("If {} sees stutter about once a second, AirDrop and Handoff are briefly pausing this Mac's Wi-Fi.", s.client_name),
                );
            }
        } else {
            let mut regenerate = false;
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(theme::faint("PIN"));
                    ui.label(
                        RichText::new(theme::spaced_pin(&beam.settings.host_pin))
                            .family(theme::bold())
                            .size(34.0)
                            .color(theme::TEXT),
                    );
                    ui.label(theme::dim("Enter this PIN on the computer you're connecting from."));
                    let addrs = beam_client::discovery::local_addresses();
                    if !addrs.is_empty() {
                        let list: Vec<String> = addrs.iter().map(|a| a.to_string()).collect();
                        ui.label(theme::faint(format!("Address: {}", list.join(", "))));
                    }
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::button(ui, ButtonKind::Ghost, "New PIN").on_hover_text("Anyone using the old PIN will need the new one").clicked() {
                        regenerate = true;
                    }
                });
            });
            if regenerate {
                beam.new_pin();
            }
        }

        if let Some(note_text) = &status.gamepad_note {
            ui.add_space(10.0);
            if cfg!(windows) {
                controller_driver_row(ui, &beam.driver);
            } else {
                note(ui, theme::WARN, &format!("Controllers: {note_text}."));
            }
        }
        if let Some(err) = &status.last_error {
            ui.add_space(6.0);
            note(ui, theme::BAD, err);
        }
        let hints = beam_host::platform_hints();
        for hint in &hints {
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                theme::status_dot(ui, theme::WARN);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    // Right to left: the last action is placed first.
                    for action in hint.actions.iter().rev() {
                        match action {
                            beam_host::HintAction::OpenSettings(url) => {
                                if theme::button(ui, ButtonKind::Secondary, "Open Settings").clicked() {
                                    open_system_settings(url);
                                }
                            }
                            beam_host::HintAction::AllowThroughFirewall => {
                                if theme::button(ui, ButtonKind::Secondary, "Allow Beam")
                                    .on_hover_text("Adds Beam to the firewall's allowed apps. macOS asks for your password.")
                                    .clicked()
                                {
                                    beam_host::allow_through_firewall();
                                }
                            }
                            beam_host::HintAction::ResetPermissions => {
                                if theme::button(ui, ButtonKind::Ghost, "Reset")
                                    .on_hover_text("Clears Beam's old permission entries so macOS asks again")
                                    .clicked()
                                {
                                    beam_host::reset_permissions();
                                }
                            }
                        }
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(egui::Label::new(theme::dim(&hint.text)).wrap());
                    });
                });
            });
        }
        if !hints.is_empty() {
            // Permissions can be granted while Beam is open; keep checking.
            ui.ctx().request_repaint_after(Duration::from_secs(1));
        }
    });
}

/// Windows host without the virtual controller driver: offer a one-click install.
fn controller_driver_row(ui: &mut Ui, driver: &crate::driver::DriverInstaller) {
    use crate::driver::{DriverInstaller, State};
    let state = driver.state();
    ui.horizontal(|ui| {
        theme::status_dot(ui, theme::WARN);
        match &state {
            State::Downloading { done } => {
                let pct = DriverInstaller::progress(*done) * 100.0;
                ui.label(theme::dim(format!("Downloading the controller driver… {pct:.0}%")));
                ui.add(egui::Spinner::new().size(14.0).color(theme::ACCENT));
                ui.ctx().request_repaint_after(Duration::from_millis(100));
            }
            State::Installing => {
                ui.label(theme::dim("Installing the controller driver: approve the Windows prompt."));
                ui.add(egui::Spinner::new().size(14.0).color(theme::ACCENT));
            }
            _ => {
                ui.label(theme::dim("Controllers need a driver on this PC so games can see them."));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let label = if matches!(state, State::Failed(_)) { "Try again" } else { "Install controller driver" };
                    if theme::button(ui, ButtonKind::Secondary, label)
                        .on_hover_text("Installs ViGEmBus, the signed driver Sunshine also uses. Windows asks for permission.")
                        .clicked()
                    {
                        driver.start();
                    }
                });
            }
        }
    });
    if let State::Failed(e) = &state {
        ui.label(RichText::new(e).color(theme::BAD).size(13.0));
    }
}

/// Opens a System Settings page (macOS `x-apple.systempreferences:` URL).
fn open_system_settings(url: &str) {
    #[cfg(target_os = "macos")]
    if let Err(e) = std::process::Command::new("/usr/bin/open").arg(url).spawn() {
        log::warn!("couldn't open System Settings: {e}");
    }
    #[cfg(not(target_os = "macos"))]
    let _ = url;
}

fn note(ui: &mut Ui, color: Color32, text: &str) {
    ui.horizontal_wrapped(|ui| {
        theme::status_dot(ui, color);
        ui.label(theme::dim(text));
    });
}

struct HostEntry {
    target: Target,
    detail: String,
    status: (&'static str, Color32),
    this_computer: bool,
}

fn host_entries(beam: &Beam) -> Vec<HostEntry> {
    let mut entries = Vec::new();
    let discovered = beam.discovery.hosts();
    for h in &discovered {
        let this_computer = h.info.host_id == beam.settings.host_id;
        let status = match &h.info.busy_with {
            Some(_) if this_computer => ("Streaming", theme::GOOD),
            Some(_) => ("In use", theme::WARN),
            None => ("Available", theme::GOOD),
        };
        let ip = h.addr.ip().to_string();
        entries.push(HostEntry {
            target: Target {
                name: h.info.name.clone(),
                addr: h.addr.to_string(),
                host_id: Some(h.info.host_id),
                platform: Some(h.info.platform),
                pin: String::new(),
            },
            detail: format!("{} · {}", h.info.platform.label(), if this_computer { "this computer".into() } else { ip }),
            status,
            this_computer,
        });
    }
    // Computers used before that aren't answering discovery (other subnet, VPN…).
    for k in &beam.settings.known_hosts {
        let seen = discovered.iter().any(|d| Some(d.info.host_id) == k.host_id || d.addr.to_string() == k.addr);
        if !seen {
            entries.push(HostEntry {
                target: Target { name: k.name.clone(), addr: k.addr.clone(), host_id: k.host_id, platform: k.platform, pin: String::new() },
                detail: format!("{} · {}", k.platform.map_or("Saved", |p| p.label()), k.addr.trim_end_matches(":47900")),
                status: ("Not found", theme::TEXT_FAINT),
                this_computer: false,
            });
        }
    }
    entries
}

fn hosts_section(ui: &mut Ui, beam: &mut Beam) {
    let entries = host_entries(beam);
    ui.horizontal(|ui| {
        section_title(ui, "Computers on your network");
        ui.add_space(6.0);
        ui.add(egui::Spinner::new().size(14.0).color(theme::TEXT_FAINT));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::button(ui, ButtonKind::Ghost, "+  Add by address").clicked() {
                beam.dialog = Some(Dialog::AddHost { addr: String::new() });
            }
        });
    });
    ui.add_space(6.0);

    if entries.is_empty() {
        theme::card().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.vertical_centered(|ui| {
                ui.add_space(18.0);
                ui.label(RichText::new("📡").size(34.0).color(theme::TEXT_FAINT));
                ui.add_space(6.0);
                ui.label(theme::strong("Looking for computers…").size(16.0));
                ui.add_space(2.0);
                ui.label(theme::dim(
                    "Open Beam on the computer you want to play from and turn on \"Share this computer\".\nBoth computers need to be on the same network.",
                ));
                ui.add_space(18.0);
            });
        });
        return;
    }

    let gap = 14.0;
    let avail = ui.available_width();
    let cols = ((avail + gap) / (280.0 + gap)).floor().max(1.0);
    let card_w = (avail - gap * (cols - 1.0)) / cols;
    let mut clicked = None;
    for row in entries.chunks(cols as usize) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = gap;
            for entry in row {
                if host_card(ui, entry, card_w) {
                    clicked = Some(entry.target.clone());
                }
            }
        });
        ui.add_space(gap - 8.0);
    }
    if let Some(target) = clicked {
        beam.connect(target);
    }
}

fn host_card(ui: &mut Ui, entry: &HostEntry, width: f32) -> bool {
    let (rect, response) = ui.allocate_exact_size(vec2(width, 170.0), Sense::click());
    let hovered = response.hovered();
    let fill = if hovered { theme::SURFACE_HOVER } else { theme::SURFACE };
    let stroke = if hovered { theme::ACCENT.gamma_multiply(0.6) } else { theme::BORDER };
    ui.painter().rect(rect, CornerRadius::same(theme::RADIUS), fill, Stroke::new(1.0_f32, stroke), StrokeKind::Inside);
    let mut child = ui.new_child(UiBuilder::new().max_rect(rect.shrink(18.0)).layout(Layout::top_down(Align::Min)));
    child.horizontal(|ui| {
        theme::icon_tile(ui, platform_glyph(entry.target.platform), theme::ACCENT, 40.0);
        ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
            let (text, color) = entry.status;
            Frame::new()
                .fill(color.gamma_multiply(0.14))
                .corner_radius(CornerRadius::same(20))
                .inner_margin(Margin::symmetric(9, 3))
                .show(ui, |ui| {
                    ui.label(RichText::new(text).size(12.0).color(color));
                });
        });
    });
    child.add_space(10.0);
    child.label(theme::strong(&entry.target.name).size(16.0));
    child.label(theme::faint(&entry.detail));
    child.with_layout(Layout::bottom_up(Align::Min), |ui| {
        let label = if entry.this_computer { "Connect to yourself (test) →" } else { "Connect →" };
        let color = if hovered { theme::ACCENT_HOVER } else { theme::ACCENT };
        ui.label(RichText::new(label).family(theme::bold()).size(13.5).color(color));
    });
    theme::focus_ring(ui, &response, theme::RADIUS);
    response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn controllers_section(ui: &mut Ui, beam: &Beam) {
    section_title(ui, "Controllers");
    ui.add_space(4.0);
    let pads = beam.gamepads.connected();
    let busy = beam.gamepads.busy();
    if pads.is_empty() && !busy.is_empty() {
        // Plugged in, but another app (usually Steam) holds it.
        note(
            ui,
            theme::WARN,
            &format!("{} is plugged in, but another app such as Steam is using it. Quit that app and Beam picks it up.", busy.join(", ")),
        );
        ui.add_space(4.0);
    }
    ui.horizontal_wrapped(|ui| {
        if pads.is_empty() && busy.is_empty() {
            ui.label(theme::dim("No controllers connected. Plug one in or pair it over Bluetooth to use it while streaming."));
        }
        for (i, name) in pads.iter().enumerate() {
            Frame::new()
                .fill(theme::SURFACE)
                .stroke(Stroke::new(1.0_f32, theme::BORDER))
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(12, 8))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("🎮").size(16.0).color(theme::ACCENT));
                        ui.label(theme::strong(name));
                        ui.label(theme::faint(format!("Player {}", i + 1)));
                    });
                });
        }
    });
    ui.add_space(26.0);
    ui.label(theme::faint(format!(
        "While streaming: click to control · {} + M for the menu · {} + F full screen",
        hotkey_label(),
        hotkey_label()
    )));
    ui.label(theme::faint(format!("Beam {}", crate::updater::CURRENT_VERSION)));
}

/// "A new version is available" card, with download progress once started.
fn update_card(ui: &mut Ui, beam: &mut Beam) {
    use crate::updater::State;
    let state = beam.updater.state();
    let (release, error) = match &state {
        State::Available(r) | State::Installing(r) => (r.clone(), None),
        State::Downloading { release, .. } => (release.clone(), None),
        State::Failed { message, release: Some(r) } => (r.clone(), Some(message.clone())),
        _ => return,
    };
    let mut install = false;
    Frame::new()
        .fill(theme::SURFACE)
        .stroke(Stroke::new(1.0_f32, theme::ACCENT.gamma_multiply(0.55)))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(Margin::same(18))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                theme::icon_tile(ui, "⬇", theme::ACCENT, 42.0);
                ui.add_space(4.0);
                ui.vertical(|ui| {
                    ui.add_space(2.0);
                    ui.label(theme::strong(format!("Beam {} is available", release.version)).size(16.0));
                    ui.label(theme::dim(format!("You have {}. Beam restarts to finish updating.", crate::updater::CURRENT_VERSION)));
                });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| match &state {
                    State::Downloading { done, total, .. } => {
                        let frac = if *total > 0 { *done as f32 / *total as f32 } else { 0.0 };
                        ui.add(egui::ProgressBar::new(frac).desired_width(200.0).text(format!("Downloading {:.0}%", frac * 100.0)));
                        ui.ctx().request_repaint_after(Duration::from_millis(100));
                    }
                    State::Installing(_) => {
                        ui.label(theme::dim("Installing…"));
                        ui.add(egui::Spinner::new().size(16.0).color(theme::ACCENT));
                    }
                    _ if release.installable() => {
                        let label = if error.is_some() { "Try again" } else { "Update now" };
                        if theme::button(ui, ButtonKind::Primary, label).clicked() {
                            install = true;
                        }
                    }
                    _ => {
                        ui.hyperlink_to("Download from GitHub", &release.page);
                    }
                });
            });
            if let Some(e) = &error {
                ui.add_space(8.0);
                ui.label(RichText::new(format!("Update failed: {e}")).color(theme::BAD).size(13.0));
            }
            if !release.notes.is_empty() {
                ui.add_space(4.0);
                egui::CollapsingHeader::new(theme::dim("What's new")).id_salt("update-notes").show(ui, |ui| {
                    ui.label(RichText::new(&release.notes).color(theme::TEXT_DIM).size(13.5));
                    ui.hyperlink_to("Release page", &release.page);
                });
            }
        });
    ui.add_space(14.0);
    if install {
        beam.install_update(release);
    }
}

// ---------------------------------------------------------------------------
// Connecting & streaming
// ---------------------------------------------------------------------------

fn connecting(ctx: &egui::Context, beam: &mut Beam) {
    let Screen::Connecting { target, since } = &beam.screen else { return };
    let name = target.name.clone();
    let slow = since.elapsed() > Duration::from_secs(4);
    let mut cancel = false;
    egui::CentralPanel::default().frame(Frame::new().fill(theme::BG)).show(ctx, |ui| {
        center_card(ui, 380.0, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(8.0);
                ui.add(egui::Spinner::new().size(34.0).color(theme::ACCENT));
                ui.add_space(14.0);
                ui.label(theme::strong(format!("Connecting to {name}")).size(17.0));
                ui.add_space(2.0);
                ui.label(theme::dim(if slow { "Still trying… check that sharing is on over there." } else { "Starting the stream" }));
                ui.add_space(16.0);
                if theme::button(ui, ButtonKind::Secondary, "Cancel").clicked() {
                    cancel = true;
                }
            });
        });
    });
    ctx.request_repaint_after(Duration::from_millis(250));
    if cancel {
        beam.cancel_connect();
    }
}

fn center_card(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
    let rect = ui.max_rect();
    let card_rect = egui::Rect::from_center_size(rect.center(), vec2(width, 10.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(egui::Rect::from_min_size(
        pos2(card_rect.left(), rect.center().y - 110.0),
        vec2(width, 400.0),
    )));
    theme::card().inner_margin(Margin::same(26)).show(&mut child, |ui| {
        ui.set_width(width - 52.0);
        add(ui);
    });
}

fn overlay_frame() -> Frame {
    Frame::new()
        .fill(Color32::from_rgba_unmultiplied(14, 16, 21, 225))
        .stroke(Stroke::new(1.0_f32, Color32::from_white_alpha(18)))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(14, 9))
}

fn streaming(ctx: &egui::Context, beam: &mut Beam) {
    let show_stats = beam.settings.show_stats;
    let fullscreen = beam.fullscreen;
    let Screen::Streaming(stream) = &mut beam.screen else { return };
    let stats = stream.session.stats();

    // On a Mac, spot AirDrop's steady Wi-Fi stutter and point at the fix.
    if cfg!(target_os = "macos") && stream.first_frame {
        let now = Instant::now();
        let h = stats.hitches;
        if stream.stutter.update(now, h.network + h.lost)
            && beam.airdrop.state() == Pause::Off
            && stream.host_ip.is_some_and(crate::wifi::awdl_risk)
        {
            log::info!("steady Wi-Fi stutter with AirDrop on: suggesting the fix");
            stream.stutter_tip_until = Some(now + Duration::from_secs(15));
        }
    }
    // A controller was connected here, but the host can't receive controllers.
    let pads = beam.gamepads.connected().len();
    if pads > stream.pads_seen && !stream.view_only && !stream.session.welcome.gamepads_supported {
        stream.pad_tip_until = Some(Instant::now() + Duration::from_secs(12));
    }
    stream.pads_seen = pads;

    let mut tips = Vec::new();
    if stream.pad_tip_until.is_some_and(|t| Instant::now() < t) {
        tips.push(format!(
            "{} can't receive controllers yet: on {}, click Install controller driver under This computer",
            stream.target.name, stream.target.name
        ));
    }
    if stream.stutter_tip_until.is_some_and(|t| Instant::now() < t) && beam.airdrop.state() == Pause::Off {
        tips.push(format!("AirDrop is making this Mac's Wi-Fi stutter  ·  {} + M to fix it", hotkey_label()));
    }
    if !tips.is_empty() && !stream.menu {
        egui::Area::new(Id::new("tips")).anchor(Align2::CENTER_TOP, vec2(0.0, 14.0)).interactable(false).show(ctx, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            for text in tips {
                overlay_frame().corner_radius(CornerRadius::same(20)).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        theme::status_dot(ui, theme::WARN);
                        ui.label(RichText::new(text).color(theme::TEXT).size(13.5));
                    });
                });
            }
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    if !stream.first_frame {
        egui::Area::new(Id::new("starting")).anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0)).show(ctx, |ui| {
            overlay_frame().inner_margin(Margin::symmetric(22, 16)).show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.add(egui::Spinner::new().size(18.0).color(theme::ACCENT));
                    ui.label(theme::strong(format!("Waiting for {}…", stream.target.name)));
                });
            });
        });
        ctx.request_repaint_after(Duration::from_millis(100));
    }

    if show_stats && !stream.menu {
        egui::Area::new(Id::new("stats")).anchor(Align2::LEFT_TOP, vec2(12.0, 12.0)).interactable(false).show(ctx, |ui| {
            overlay_frame().show(ui, |ui| {
                stats_lines(ui, &stats);
            });
        });
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    let recent = stream.started.elapsed() < Duration::from_secs(6);
    if stream.first_frame && !stream.menu && (!stream.captured || recent || stream.view_only) {
        let text = if stream.view_only {
            format!("Viewing this computer · input is off to avoid a loop  ·  {} + M for menu", hotkey_label())
        } else if stream.captured {
            format!("{} + M opens the menu", hotkey_label())
        } else {
            format!("Click to control  ·  {} + M for menu", hotkey_label())
        };
        // Bottom centre: the stats panel lives top left.
        egui::Area::new(Id::new("hint")).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -18.0)).interactable(false).show(ctx, |ui| {
            overlay_frame().corner_radius(CornerRadius::same(20)).show(ui, |ui| {
                ui.label(RichText::new(text).color(theme::TEXT).size(13.5));
            });
        });
        if recent {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    if stream.menu {
        stream_menu(ctx, beam, &stats, fullscreen);
    }
}

fn stats_lines(ui: &mut Ui, s: &beam_client::Stats) {
    let line = format!(
        "{}×{}  ·  {:.0} fps  ·  {:.1} Mbps\nnetwork {:.1} ms (peak {:.0})  ·  decode {:.1} ms ({})\nlongest frame gap {:.0} ms  ·  repaired {}  ·  lost {}  ·  skipped {}",
        s.width,
        s.height,
        s.fps,
        s.bitrate_kbps / 1000.0,
        s.rtt_ms,
        s.rtt_peak_ms,
        s.decode_ms,
        s.decoder,
        s.max_frame_gap_ms,
        s.repaired_packets,
        s.lost_frames,
        s.skipped_frames
    );
    ui.add(egui::Label::new(RichText::new(line).monospace().size(12.5).color(theme::TEXT)).extend());
    let h = s.hitches;
    let hitches = format!(
        "hitches: network {}  ·  lost {}  ·  host {}  ·  this computer {}",
        h.network, h.lost, h.host, h.client
    );
    ui.add(egui::Label::new(RichText::new(hitches).monospace().size(12.5).color(theme::TEXT)).extend());
    ui.add_space(2.0);
    frame_graph(ui, &s.frames);
}

fn cause_color(cause: beam_client::Cause) -> Color32 {
    use beam_client::Cause;
    match cause {
        Cause::None => Color32::from_white_alpha(70),
        Cause::Network => theme::WARN,
        Cause::Lost => theme::BAD,
        Cause::Host => Color32::from_rgb(178, 128, 255),
        Cause::Client => theme::ACCENT_HOVER,
    }
}

/// Time between pictures for the last few seconds, one bar per frame, coloured
/// by what caused any hitch. Spikes at a steady rhythm point at Wi-Fi (on a Mac,
/// often AWDL); scattered ones at the host or the network.
fn frame_graph(ui: &mut Ui, samples: &[beam_client::FrameSample]) {
    use beam_client::{Cause, FRAME_HISTORY};
    let width = FRAME_HISTORY as f32 * 1.25;
    let (rect, _) = ui.allocate_exact_size(vec2(width, 44.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(4), Color32::from_black_alpha(90));
    let max_ms = 100.0;
    let y_of = |ms: f32| rect.bottom() - ms.clamp(0.0, max_ms) / max_ms * rect.height();
    // One frame at 60 fps.
    p.line_segment([pos2(rect.left(), y_of(16.7)), pos2(rect.right(), y_of(16.7))], Stroke::new(1.0_f32, Color32::from_white_alpha(40)));
    let bar = rect.width() / FRAME_HISTORY as f32;
    let start = FRAME_HISTORY.saturating_sub(samples.len());
    for (i, s) in samples.iter().enumerate() {
        let x = rect.left() + (start + i) as f32 * bar;
        let r = egui::Rect::from_min_max(pos2(x, y_of(s.interval_ms)), pos2(x + bar.max(1.0), rect.bottom()));
        p.rect_filled(r, CornerRadius::ZERO, cause_color(s.cause));
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        for (cause, label) in
            [(Cause::Network, "network"), (Cause::Lost, "lost"), (Cause::Host, "host"), (Cause::Client, "this computer")]
        {
            let (r, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
            ui.painter().rect_filled(r, CornerRadius::same(2), cause_color(cause));
            ui.label(RichText::new(label).size(11.5).color(theme::TEXT_DIM));
            ui.add_space(6.0);
        }
    });
}

fn stream_menu(ctx: &egui::Context, beam: &mut Beam, stats: &beam_client::Stats, fullscreen: bool) {
    let (name, quality, host_ip, stutter_seen, pads_unsupported) = match &beam.screen {
        Screen::Streaming(s) => {
            let w = &s.session.welcome;
            let q = format!("{}×{} · {} fps · {} Mbps", w.width, w.height, w.fps, w.bitrate_kbps / 1000);
            let pads_unsupported = !w.gamepads_supported && !s.view_only && !beam.gamepads.connected().is_empty();
            (s.target.name.clone(), q, s.host_ip, s.stutter.seen(), pads_unsupported)
        }
        _ => return,
    };
    let mut close = false;
    let mut disconnect = false;
    let mut toggle_full = false;
    let mut share = false;
    let (share_note, share_ready) = share_status(beam);
    let modal = egui::Modal::new(Id::new("stream-menu"))
        .backdrop_color(Color32::from_black_alpha(150))
        .frame(Frame::new().fill(theme::RAISED).stroke(Stroke::new(1.0_f32, theme::BORDER)).corner_radius(CornerRadius::same(18)).inner_margin(Margin::same(24)))
        .show(ctx, |ui| {
            ui.set_width(360.0);
            ui.horizontal(|ui| {
                logo(ui, 26.0);
                ui.vertical(|ui| {
                    ui.label(RichText::new(&name).text_style(theme::subheading()).size(18.0));
                    ui.label(theme::faint(format!("Streaming {quality}")));
                });
            });
            ui.add_space(10.0);
            Frame::new().fill(theme::BG).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(12)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                stats_lines(ui, stats);
            });
            ui.add_space(14.0);
            if pads_unsupported {
                note(
                    ui,
                    theme::WARN,
                    &format!("{name} can't receive controllers yet. On {name}, click Install controller driver under This computer; controllers start working within a few seconds."),
                );
                ui.add_space(14.0);
            }
            if cfg!(target_os = "macos") && (beam.airdrop.state() != Pause::Off || host_ip.is_some_and(crate::wifi::awdl_risk)) {
                let why = if stutter_seen {
                    "AirDrop and Handoff keep pausing this Mac's Wi-Fi for a moment. That's the stutter you see."
                } else {
                    "If the stream stutters about once a second, AirDrop and Handoff are briefly pausing this Mac's Wi-Fi."
                };
                Frame::new().fill(theme::BG).corner_radius(CornerRadius::same(10)).inner_margin(Margin::same(12)).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    airdrop_fix(ui, beam, why);
                });
                ui.add_space(14.0);
            }
            let full = ui.available_width();
            ui.spacing_mut().item_spacing.y = 8.0;
            if wide_button(ui, ButtonKind::Primary, "Resume", full).clicked() {
                close = true;
            }
            if wide_button(ui, ButtonKind::Secondary, if fullscreen { "Exit full screen" } else { "Full screen" }, full).clicked() {
                toggle_full = true;
            }
            ui.horizontal(|ui| {
                ui.label(theme::dim("Show performance stats"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::toggle(ui, &mut beam.settings.show_stats).changed() {
                        beam.settings.save();
                    }
                });
            });
            ui.add_enabled_ui(share_ready, |ui| {
                if wide_button(ui, ButtonKind::Secondary, "Share logs with developer", full)
                    .on_hover_text(format!("Sends this computer's log and {name}'s, to look into a problem"))
                    .clicked()
                {
                    share = true;
                }
            });
            if let Some(note) = &share_note {
                ui.label(theme::faint(note));
            }
            if wide_button(ui, ButtonKind::Danger, "Disconnect", full).clicked() {
                disconnect = true;
            }
            ui.add_space(10.0);
            let k = hotkey_label();
            ui.label(theme::faint(format!("{k} + M  menu\n{k} + Z  release / capture mouse\n{k} + F  full screen\n{k} + S  stats\n{k} + Q  disconnect")));
        });
    if (modal.should_close() || close)
        && let Some(s) = beam.stream_mut() {
            s.menu = false;
        }
    if toggle_full {
        beam.actions.push(Action::Fullscreen(!fullscreen));
    }
    if share {
        beam.share_logs();
    }
    if disconnect {
        beam.disconnect();
    }
}

/// Offers to pause AirDrop when its Wi-Fi link (AWDL) is likely making the
/// stream stutter, and shows how that's going. macOS only.
fn airdrop_fix(ui: &mut Ui, beam: &Beam, why: &str) {
    match beam.airdrop.state() {
        Pause::Off => {
            note(ui, theme::WARN, why);
            ui.add_space(6.0);
            if theme::button(ui, ButtonKind::Secondary, "Pause AirDrop while streaming")
                .on_hover_text("macOS asks for your password. AirDrop turns back on when the stream ends.")
                .clicked()
            {
                beam.pause_airdrop();
            }
            ui.add_space(4.0);
            ui.label(theme::faint("Other fixes: use Ethernet, or set your router's 5 GHz Wi-Fi to channel 149 (or 44)."));
        }
        Pause::Asking => {
            ui.horizontal(|ui| {
                ui.add(egui::Spinner::new().size(14.0).color(theme::ACCENT));
                ui.label(theme::dim("Waiting for your password…"));
            });
        }
        Pause::On => {
            ui.horizontal(|ui| {
                theme::status_dot(ui, theme::GOOD);
                ui.label(theme::dim("AirDrop is paused until the stream ends."));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if theme::button(ui, ButtonKind::Ghost, "Turn back on").clicked() {
                        beam.airdrop.resume();
                    }
                });
            });
        }
        Pause::Failed(err) => {
            note(ui, theme::BAD, &format!("Couldn't pause AirDrop: {err}"));
            ui.add_space(6.0);
            if theme::button(ui, ButtonKind::Secondary, "Try again").clicked() {
                beam.pause_airdrop();
            }
        }
    }
}

fn wide_button(ui: &mut Ui, kind: ButtonKind, label: &str, width: f32) -> egui::Response {
    theme::button_sized(ui, kind, label, width)
}

// ---------------------------------------------------------------------------
// Dialogs & banner
// ---------------------------------------------------------------------------

fn dialog_frame() -> Frame {
    Frame::new()
        .fill(theme::RAISED)
        .stroke(Stroke::new(1.0_f32, theme::BORDER))
        .corner_radius(CornerRadius::same(18))
        .inner_margin(Margin::same(26))
}

fn dialogs(ctx: &egui::Context, beam: &mut Beam) {
    let Some(dialog) = beam.dialog.take() else { return };
    let mut keep = true;
    let mut next: Option<Dialog> = None;
    let mut connect_to: Option<Target> = None;
    match dialog {
        Dialog::Pin { target, mut pin, error } => {
            let modal = egui::Modal::new(Id::new("pin")).frame(dialog_frame()).show(ctx, |ui| {
                ui.set_width(380.0);
                ui.label(RichText::new("Enter PIN").text_style(egui::TextStyle::Heading));
                ui.add_space(2.0);
                ui.label(theme::dim(format!("Type the PIN shown on {} under \"This computer\".", target.name)));
                ui.add_space(14.0);
                let edit = ui.add(
                    TextEdit::singleline(&mut pin)
                        .hint_text("123456")
                        .font(egui::FontId::new(28.0, theme::bold()))
                        .horizontal_align(Align::Center)
                        .char_limit(6)
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(12, 10)),
                );
                pin.retain(|c| c.is_ascii_digit());
                if !edit.has_focus() && !edit.lost_focus() {
                    edit.request_focus();
                }
                if let Some(e) = &error {
                    ui.add_space(6.0);
                    ui.label(RichText::new(e).color(theme::BAD).size(13.0));
                }
                ui.add_space(16.0);
                let submit = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let ready = pin.len() == 6;
                        let connect = ui.add_enabled_ui(ready, |ui| theme::button(ui, ButtonKind::Primary, "Connect")).inner;
                        if (connect.clicked() || submit) && ready {
                            connect_to = Some(Target { pin: pin.clone(), ..target.clone() });
                        }
                        if theme::button(ui, ButtonKind::Ghost, "Cancel").clicked() {
                            keep = false;
                        }
                    });
                });
            });
            if modal.should_close() {
                keep = false;
            }
            if keep && connect_to.is_none() {
                next = Some(Dialog::Pin { target, pin, error });
            }
        }
        Dialog::AddHost { mut addr } => {
            let modal = egui::Modal::new(Id::new("add-host")).frame(dialog_frame()).show(ctx, |ui| {
                ui.set_width(400.0);
                ui.label(RichText::new("Add a computer").text_style(egui::TextStyle::Heading));
                ui.add_space(2.0);
                ui.label(theme::dim("If a computer doesn't show up automatically, enter its IP address or name."));
                ui.add_space(14.0);
                let edit = ui.add(
                    TextEdit::singleline(&mut addr)
                        .hint_text("192.168.1.20")
                        .font(egui::FontId::proportional(17.0))
                        .desired_width(f32::INFINITY)
                        .margin(Margin::symmetric(12, 9)),
                );
                if !edit.has_focus() && !edit.lost_focus() {
                    edit.request_focus();
                }
                ui.add_space(6.0);
                ui.label(theme::faint("On the other computer, Beam shows its address while sharing is on — or look it up in network settings."));
                ui.add_space(16.0);
                let submit = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let ready = !addr.trim().is_empty();
                    let go = ui.add_enabled_ui(ready, |ui| theme::button(ui, ButtonKind::Primary, "Continue")).inner;
                    if (go.clicked() || submit) && ready {
                        let a = addr.trim().to_string();
                        connect_to = Some(Target { name: a.clone(), addr: a, host_id: None, platform: None, pin: String::new() });
                    }
                    if theme::button(ui, ButtonKind::Ghost, "Cancel").clicked() {
                        keep = false;
                    }
                });
            });
            if modal.should_close() {
                keep = false;
            }
            if keep && connect_to.is_none() {
                next = Some(Dialog::AddHost { addr });
            }
        }
        Dialog::Settings => {
            let max_h = (ctx.content_rect().height() - 90.0).max(200.0);
            let modal = egui::Modal::new(Id::new("settings")).frame(dialog_frame()).show(ctx, |ui| {
                ScrollArea::vertical().max_height(max_h).min_scrolled_height(max_h).show(ui, |ui| settings_body(ui, beam, &mut keep));
            });
            if modal.should_close() {
                keep = false;
            }
            if keep {
                next = Some(Dialog::Settings);
            } else {
                beam.settings.save();
                beam.push_host_config();
            }
        }
    }
    beam.dialog = next;
    if let Some(target) = connect_to {
        beam.connect(target);
    }
}

fn setting_row(ui: &mut Ui, label: &str, hint: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(theme::strong(label));
            if !hint.is_empty() {
                ui.label(theme::faint(hint));
            }
        });
        ui.with_layout(Layout::right_to_left(Align::Center), add);
    });
    ui.add_space(10.0);
}

fn settings_body(ui: &mut Ui, beam: &mut Beam, keep: &mut bool) {
    ui.set_width(520.0);
    ui.horizontal(|ui| {
        ui.label(RichText::new("Settings").text_style(egui::TextStyle::Heading));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if theme::button(ui, ButtonKind::Primary, "Done").clicked() {
                *keep = false;
            }
        });
    });
    ui.add_space(14.0);

    ui.label(theme::faint("THIS COMPUTER"));
    ui.add_space(4.0);
    setting_row(ui, "Name", "Shown to other computers", |ui| {
        ui.add(TextEdit::singleline(&mut beam.settings.device_name).desired_width(220.0).margin(Margin::symmetric(10, 7)));
    });
    let mut share = beam.settings.share_on_start;
    setting_row(ui, "Share when Beam opens", "", |ui| {
        if theme::toggle(ui, &mut share).changed() {
            beam.settings.share_on_start = share;
        }
    });
    if cfg!(windows) {
        frame_generation_row(ui, beam);
    }

    ui.separator();
    ui.add_space(8.0);
    ui.label(theme::faint("STREAM QUALITY  ·  used for your next connection"));
    ui.add_space(4.0);
    let s = &mut beam.settings;
    setting_row(ui, "Resolution", "Largest picture size", |ui| {
        let opts: Vec<(Resolution, &str)> = Resolution::ALL.iter().map(|r| (*r, r.label())).collect();
        theme::segmented(ui, &mut s.resolution, &opts);
    });
    setting_row(ui, "Frame rate", "", |ui| {
        theme::segmented(ui, &mut s.fps, &[(30, "30"), (60, "60"), (120, "120")]);
    });
    setting_row(ui, "Bitrate", "Auto picks one for the resolution and frame rate", |ui| {
        theme::segmented(ui, &mut s.auto_bitrate, &[(true, "Auto"), (false, "Custom")]);
    });
    if !s.auto_bitrate {
        setting_row(ui, "", "Higher looks better and needs a faster network", |ui| {
            ui.allocate_ui_with_layout(vec2(250.0, 30.0), Layout::left_to_right(Align::Center), |ui| {
                ui.spacing_mut().slider_width = 160.0;
                ui.add(egui::Slider::new(&mut s.bitrate_mbps, 3..=100).suffix(" Mbps"));
            });
        });
    }

    ui.separator();
    ui.add_space(8.0);
    ui.label(theme::faint("WHILE STREAMING"));
    ui.add_space(4.0);
    setting_row(ui, "Play sound", "Hear the other computer's audio here", |ui| {
        theme::toggle(ui, &mut s.audio);
    });
    let mut low = s.low_latency;
    let effect = if cfg!(target_os = "macos") {
        "Shows only the newest frame; less smooth over Wi-Fi"
    } else {
        "Shows frames immediately; may cause tearing"
    };
    setting_row(ui, "Lowest latency", effect, |ui| {
        theme::toggle(ui, &mut low);
    });
    if low != s.low_latency {
        s.low_latency = low;
        beam.actions.push(Action::PresentMode);
    }
    let s = &mut beam.settings;
    setting_row(ui, "Performance stats", "Overlay with frame rate, bitrate and latency", |ui| {
        theme::toggle(ui, &mut s.show_stats);
    });

    ui.separator();
    ui.add_space(8.0);
    ui.label(theme::faint("UPDATES"));
    ui.add_space(4.0);
    use crate::updater::State;
    let status = match beam.updater.state() {
        State::Idle => format!("Beam {}", crate::updater::CURRENT_VERSION),
        State::Checking => "Checking…".to_string(),
        State::UpToDate => format!("Beam {} is up to date", crate::updater::CURRENT_VERSION),
        State::Available(r) => format!("Beam {} is available: see the home screen", r.version),
        State::Downloading { .. } | State::Installing(_) | State::Installed { .. } => "Updating…".to_string(),
        State::Failed { message, .. } => message,
    };
    let mut check = false;
    setting_row(ui, "Version", &status, |ui| {
        if theme::button(ui, ButtonKind::Secondary, "Check now").clicked() {
            check = true;
        }
    });
    if check {
        beam.check_for_updates();
    }
    let s = &mut beam.settings;
    setting_row(ui, "Check automatically", "When Beam starts", |ui| {
        theme::toggle(ui, &mut s.check_updates);
    });
    setting_row(ui, "GitHub access token", "Only needed while Beam's repository is private", |ui| {
        ui.add(
            TextEdit::singleline(&mut s.github_token)
                .password(true)
                .hint_text("github_pat_…")
                .desired_width(220.0)
                .margin(Margin::symmetric(10, 7)),
        );
    });

    ui.add_space(8.0);
    ui.label(theme::faint("TROUBLESHOOTING"));
    ui.add_space(4.0);
    setting_row(ui, "Log", "What Beam did, for reporting a problem", |ui| {
        if theme::button(ui, ButtonKind::Secondary, "Show log").clicked() {
            crate::logfile::reveal();
        }
    });
    let (hint, ready) = share_status(beam);
    let hint = hint.unwrap_or_else(|| "Sends Beam's log to its developer. It names your computers and controllers".into());
    let mut share = false;
    setting_row(ui, "Share logs with developer", &hint, |ui| {
        share = ui.add_enabled_ui(ready, |ui| theme::button(ui, ButtonKind::Secondary, "Share logs")).inner.clicked();
    });
    if share {
        beam.share_logs();
    }
}

/// "Capture frame generation" (Windows): turns Windows' multiplane overlays
/// off so a game's generated frames reach the stream (see overlays.rs).
fn frame_generation_row(ui: &mut Ui, beam: &mut Beam) {
    use crate::overlays::{OverlayPlanes, State};
    let on = OverlayPlanes::turned_off();
    let state = beam.overlays.state();
    let hint = match &state {
        State::Working => "Approve the Windows prompt…".to_string(),
        State::RestartNeeded => "Restart this PC to apply the change".to_string(),
        State::Failed(e) => e.clone(),
        State::Idle if on => "On: generated frames reach the stream".to_string(),
        State::Idle => "Streams show only a game's own frames. Changes a Windows setting; needs admin and a restart".to_string(),
    };
    let mut set = None;
    setting_row(ui, "Capture frame generation", &hint, |ui| {
        ui.add_enabled_ui(state != State::Working, |ui| {
            if theme::button(ui, ButtonKind::Secondary, if on { "Turn off" } else { "Turn on" })
                .on_hover_text(
                    "Turns Windows' multiplane overlays off (or back on), so full-screen games, \
                     generated frames included, go through the compositor that screen capture reads",
                )
                .clicked()
            {
                set = Some(!on);
            }
        });
    });
    if let Some(off) = set {
        beam.overlays.set(off);
    }
}

/// What "Share logs" is doing (None when idle), and whether it can be pressed.
fn share_status(beam: &Beam) -> (Option<String>, bool) {
    use crate::logshare::{LogShare, State};
    if !LogShare::available() {
        return (Some("This copy of Beam can't share logs".into()), false);
    }
    match beam.logshare.state() {
        State::Idle => (None, true),
        State::Sending => (Some("Sending…".into()), false),
        State::Sent { reference } => (Some(format!("Sent, reference {reference}")), true),
        State::Failed(message) => (Some(format!("Couldn't send it: {message}")), true),
    }
}

fn banner(ctx: &egui::Context, beam: &mut Beam) {
    let Some(b) = &beam.banner else { return };
    if Instant::now() > b.until {
        beam.banner = None;
        return;
    }
    let (color, glyph) = match b.kind {
        BannerKind::Info => (theme::ACCENT, "ℹ"),
        BannerKind::Error => (theme::BAD, "⚠"),
    };
    let text = b.text.clone();
    let mut dismiss = false;
    egui::Area::new(Id::new("banner")).anchor(Align2::CENTER_BOTTOM, vec2(0.0, -22.0)).order(egui::Order::Foreground).show(ctx, |ui| {
        overlay_frame().inner_margin(Margin::symmetric(16, 11)).show(ui, |ui| {
            ui.set_max_width(560.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new(glyph).color(color).size(16.0));
                ui.label(RichText::new(text).color(theme::TEXT));
                ui.add_space(8.0);
                if theme::close_button(ui).on_hover_text("Dismiss").clicked() {
                    dismiss = true;
                }
            });
        });
    });
    ctx.request_repaint_after(Duration::from_millis(500));
    if dismiss {
        beam.banner = None;
    }
}
