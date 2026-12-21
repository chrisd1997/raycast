//! Look and feel: palette, typography and a few custom widgets.

use egui::{
    Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame, Margin, Response, RichText,
    Sense, Shadow, Stroke, StrokeKind, TextStyle, Ui, Vec2, pos2, vec2,
};
use std::sync::Arc;

pub const BG: Color32 = Color32::from_rgb(13, 15, 19);
pub const SURFACE: Color32 = Color32::from_rgb(22, 26, 33);
pub const SURFACE_HOVER: Color32 = Color32::from_rgb(28, 33, 42);
pub const RAISED: Color32 = Color32::from_rgb(27, 31, 39);
pub const BORDER: Color32 = Color32::from_rgb(38, 44, 55);
pub const TEXT: Color32 = Color32::from_rgb(232, 236, 242);
pub const TEXT_DIM: Color32 = Color32::from_rgb(154, 163, 178);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(107, 115, 133);
pub const ACCENT: Color32 = Color32::from_rgb(91, 140, 255);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(122, 162, 255);
pub const GOOD: Color32 = Color32::from_rgb(61, 214, 140);
pub const WARN: Color32 = Color32::from_rgb(245, 181, 68);
pub const BAD: Color32 = Color32::from_rgb(242, 85, 90);

pub const RADIUS: u8 = 14;

pub fn bold() -> FontFamily {
    FontFamily::Name("bold".into())
}

pub fn title() -> TextStyle {
    TextStyle::Name("title".into())
}

pub fn subheading() -> TextStyle {
    TextStyle::Name("subheading".into())
}

pub fn install(ctx: &egui::Context) {
    install_fonts(ctx);
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        use FontFamily::{Monospace, Proportional};
        style.text_styles = [
            (TextStyle::Small, FontId::new(12.5, Proportional)),
            (TextStyle::Body, FontId::new(14.5, Proportional)),
            (TextStyle::Button, FontId::new(14.5, Proportional)),
            (TextStyle::Monospace, FontId::new(13.5, Monospace)),
            (TextStyle::Heading, FontId::new(22.0, bold())),
            (subheading(), FontId::new(16.0, bold())),
            (title(), FontId::new(30.0, bold())),
        ]
        .into();
        // App-style UI: text isn't selectable, so labels never swallow clicks
        // meant for the card or row underneath them.
        style.interaction.selectable_labels = false;
        let s = &mut style.spacing;
        s.item_spacing = vec2(8.0, 8.0);
        s.button_padding = vec2(14.0, 7.0);
        s.interact_size.y = 30.0;
        s.slider_width = 220.0;

        let v = &mut style.visuals;
        v.dark_mode = true;
        v.panel_fill = BG;
        v.window_fill = RAISED;
        v.window_stroke = Stroke::new(1.0_f32, BORDER);
        v.window_corner_radius = CornerRadius::same(RADIUS);
        v.window_shadow = Shadow { offset: [0, 12], blur: 40, spread: 0, color: Color32::from_black_alpha(140) };
        v.popup_shadow = Shadow { offset: [0, 6], blur: 18, spread: 0, color: Color32::from_black_alpha(120) };
        v.extreme_bg_color = Color32::from_rgb(10, 12, 16);
        v.faint_bg_color = SURFACE;
        v.hyperlink_color = ACCENT_HOVER;
        v.selection.bg_fill = ACCENT.gamma_multiply(0.55);
        v.selection.stroke = Stroke::new(1.0_f32, ACCENT_HOVER);
        v.text_cursor.stroke = Stroke::new(2.0_f32, ACCENT_HOVER);
        let r = CornerRadius::same(9);
        let w = &mut v.widgets;
        w.noninteractive.bg_fill = SURFACE;
        w.noninteractive.weak_bg_fill = SURFACE;
        w.noninteractive.bg_stroke = Stroke::new(1.0_f32, BORDER);
        w.noninteractive.fg_stroke = Stroke::new(1.0_f32, TEXT);
        w.noninteractive.corner_radius = r;
        w.inactive.bg_fill = Color32::from_rgb(36, 42, 54);
        w.inactive.weak_bg_fill = Color32::from_rgb(36, 42, 54);
        w.inactive.bg_stroke = Stroke::NONE;
        w.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
        w.inactive.corner_radius = r;
        w.hovered.bg_fill = Color32::from_rgb(46, 54, 69);
        w.hovered.weak_bg_fill = Color32::from_rgb(46, 54, 69);
        w.hovered.bg_stroke = Stroke::NONE;
        w.hovered.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
        w.hovered.corner_radius = r;
        w.hovered.expansion = 0.0;
        w.active.bg_fill = Color32::from_rgb(56, 65, 83);
        w.active.weak_bg_fill = Color32::from_rgb(56, 65, 83);
        w.active.bg_stroke = Stroke::NONE;
        w.active.fg_stroke = Stroke::new(1.5_f32, Color32::WHITE);
        w.active.corner_radius = r;
        w.active.expansion = 0.0;
        w.open = w.active;
    });
}

/// Uses the platform's UI font (Segoe UI on Windows, San Francisco on macOS),
/// keeping egui's bundled fonts as fallbacks for symbols and emoji.
fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let candidates: &[(&str, &[&str], &[&str])] = &[
        // (path, preferred subfamilies for regular, preferred subfamilies for bold)
        ("C:\\Windows\\Fonts\\segoeui.ttf", &["Regular"], &[]),
        ("C:\\Windows\\Fonts\\seguisb.ttf", &[], &["Semibold", "SemiBold", "Regular"]),
        ("/System/Library/Fonts/SFNS.ttf", &["Regular"], &[]),
        ("/System/Library/Fonts/HelveticaNeue.ttc", &[], &["Medium", "Bold"]),
    ];
    let mut regular = None;
    let mut heavy = None;
    for (path, reg, bold_names) in candidates {
        let Ok(bytes) = std::fs::read(path) else { continue };
        if regular.is_none() && !reg.is_empty() {
            regular = find_face(&bytes, reg).map(|i| (bytes.clone(), i));
        }
        if heavy.is_none() && !bold_names.is_empty() {
            heavy = find_face(&bytes, bold_names).map(|i| (bytes, i));
        }
    }
    fn add(fonts: &mut FontDefinitions, name: &str, data: Option<(Vec<u8>, u32)>, family: FontFamily) -> bool {
        let Some((bytes, index)) = data else { return false };
        let mut fd = FontData::from_owned(bytes);
        fd.index = index;
        fonts.font_data.insert(name.into(), Arc::new(fd));
        fonts.families.entry(family).or_default().insert(0, name.into());
        true
    }
    let have_regular = add(&mut fonts, "ui-regular", regular, FontFamily::Proportional);
    // Bold falls back to the regular UI font, then egui's bundled fonts.
    let bold_family = fonts.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();
    fonts.families.insert(bold(), bold_family);
    if !add(&mut fonts, "ui-bold", heavy, bold()) && have_regular {
        log::debug!("no bold system font found; headings use the regular face");
    }
    ctx.set_fonts(fonts);
}

/// Index of the first face in a font file (or collection) whose subfamily matches.
fn find_face(bytes: &[u8], subfamilies: &[&str]) -> Option<u32> {
    let count = ttf_parser::fonts_in_collection(bytes).unwrap_or(1);
    for want in subfamilies {
        for i in 0..count {
            let Ok(face) = ttf_parser::Face::parse(bytes, i) else { continue };
            let sub = face
                .names()
                .into_iter()
                .filter(|n| n.name_id == ttf_parser::name_id::SUBFAMILY)
                .find_map(|n| n.to_string());
            if sub.as_deref() == Some(*want) {
                return Some(i);
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Widgets
// ---------------------------------------------------------------------------

/// Outline for the control that has keyboard focus (Tab / Shift+Tab, then Enter or Space).
pub fn focus_ring(ui: &Ui, response: &Response, radius: u8) {
    if response.has_focus() {
        ui.painter().rect_stroke(
            response.rect.expand(2.5),
            CornerRadius::same(radius.saturating_add(3)),
            Stroke::new(2.0_f32, ACCENT_HOVER),
            StrokeKind::Outside,
        );
    }
}

pub fn card() -> Frame {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(RADIUS))
        .inner_margin(Margin::same(20))
}

/// iOS-style switch.
pub fn toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let size = vec2(46.0, 26.0);
    let (rect, mut response) = ui.allocate_exact_size(size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    let t = ui.ctx().animate_bool_responsive(response.id, *on);
    let track = lerp_color(Color32::from_rgb(52, 60, 76), ACCENT, t);
    let track = if response.hovered() { track.gamma_multiply(1.12) } else { track };
    let painter = ui.painter();
    painter.rect_filled(rect, CornerRadius::same(13), track);
    let r = 10.0;
    let x = egui::lerp((rect.left() + 3.0 + r)..=(rect.right() - 3.0 - r), t);
    painter.circle_filled(pos2(x, rect.center().y), r, Color32::WHITE);
    focus_ring(ui, &response, 13);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

pub enum ButtonKind {
    Primary,
    Secondary,
    Danger,
    Ghost,
}

/// A rounded pill button with its own colours.
pub fn button(ui: &mut Ui, kind: ButtonKind, label: &str) -> Response {
    button_sized(ui, kind, label, 0.0)
}

/// Like [`button`], at least `min_width` wide.
pub fn button_sized(ui: &mut Ui, kind: ButtonKind, label: &str, min_width: f32) -> Response {
    let font = FontId::new(14.5, bold());
    let galley = ui.painter().layout_no_wrap(label.to_string(), font, Color32::WHITE);
    let size = vec2((galley.size().x + 32.0).max(min_width), 36.0);
    let (rect, response) = ui.allocate_exact_size(size, Sense::click());
    let hovered = response.hovered();
    let pressed = response.is_pointer_button_down_on();
    let (fill, text, stroke) = match kind {
        ButtonKind::Primary => (if hovered { ACCENT_HOVER } else { ACCENT }, Color32::WHITE, Stroke::NONE),
        ButtonKind::Secondary => (
            if hovered { Color32::from_rgb(46, 54, 69) } else { Color32::from_rgb(36, 42, 54) },
            TEXT,
            Stroke::NONE,
        ),
        ButtonKind::Danger => (
            if hovered { BAD.gamma_multiply(0.30) } else { BAD.gamma_multiply(0.18) },
            Color32::from_rgb(255, 140, 143),
            Stroke::NONE,
        ),
        ButtonKind::Ghost => (
            if hovered { Color32::from_white_alpha(14) } else { Color32::TRANSPARENT },
            if hovered { TEXT } else { TEXT_DIM },
            Stroke::new(1.0_f32, BORDER),
        ),
    };
    let fill = if pressed { fill.gamma_multiply(0.85) } else { fill };
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(10), fill, stroke, StrokeKind::Inside);
    painter.galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, text);
    focus_ring(ui, &response, 10);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// A pill-shaped single-choice picker.
pub fn segmented<T: PartialEq + Copy>(ui: &mut Ui, value: &mut T, options: &[(T, &str)]) -> bool {
    let mut changed = false;
    Frame::new()
        .fill(Color32::from_rgb(14, 17, 22))
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(3))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.horizontal(|ui| {
                // Inside a right-to-left row, add in reverse so it still reads left to right.
                let rtl = ui.layout().prefer_right_to_left();
                let ordered: Vec<&(T, &str)> = if rtl { options.iter().rev().collect() } else { options.iter().collect() };
                for (opt, label) in ordered {
                    let selected = *value == *opt;
                    let galley =
                        ui.painter().layout_no_wrap(label.to_string(), FontId::new(13.5, bold()), Color32::WHITE);
                    let size = vec2(galley.size().x + 24.0, 28.0);
                    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                    let fill = if selected {
                        Color32::from_rgb(46, 54, 69)
                    } else if resp.hovered() {
                        Color32::from_white_alpha(8)
                    } else {
                        Color32::TRANSPARENT
                    };
                    ui.painter().rect_filled(rect, CornerRadius::same(8), fill);
                    let color = if selected { Color32::WHITE } else { TEXT_DIM };
                    ui.painter().galley_with_override_text_color(rect.center() - galley.size() / 2.0, galley, color);
                    focus_ring(ui, &resp, 8);
                    if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !selected {
                        *value = *opt;
                        changed = true;
                    }
                }
            });
        });
    changed
}

/// A rounded square with a glyph, used as an icon for computers and controllers.
pub fn icon_tile(ui: &mut Ui, glyph: &str, tint: Color32, size: f32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    ui.painter().rect_filled(rect, CornerRadius::same((size * 0.28) as u8), tint.gamma_multiply(0.16));
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(size * 0.5), tint);
}

/// A small round "×" button, drawn as lines so it never depends on a font glyph.
pub fn close_button(ui: &mut Ui) -> Response {
    let (rect, response) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::click());
    let hovered = response.hovered();
    if hovered {
        ui.painter().circle_filled(rect.center(), 11.0, Color32::from_white_alpha(18));
    }
    let color = if hovered { TEXT } else { TEXT_DIM };
    let r = 4.0;
    let c = rect.center();
    let stroke = Stroke::new(1.6_f32, color);
    ui.painter().line_segment([c + vec2(-r, -r), c + vec2(r, r)], stroke);
    ui.painter().line_segment([c + vec2(-r, r), c + vec2(r, -r)], stroke);
    focus_ring(ui, &response, 11);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

pub fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(vec2(8.0, 8.0), Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.0, color);
}

pub fn dim(text: impl Into<String>) -> RichText {
    RichText::new(text).color(TEXT_DIM)
}

pub fn faint(text: impl Into<String>) -> RichText {
    RichText::new(text).color(TEXT_FAINT).size(12.5)
}

pub fn strong(text: impl Into<String>) -> RichText {
    RichText::new(text).family(bold()).color(TEXT)
}

/// Formats a 6-digit PIN as "123 456".
pub fn spaced_pin(pin: &str) -> String {
    if pin.len() == 6 { format!("{} {}", &pin[..3], &pin[3..]) } else { pin.to_string() }
}
