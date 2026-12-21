//! Draws Beam's icon in code and writes every format the app needs.
//!
//! cargo run -p beam-app --example make_icons
//!
//! A rounded square in Beam blue; a glowing light source on the left sends a
//! beam across to a slim screen on the right: one computer streaming to another.
//!
//! Writes:
//!   packaging/icons/beam-1024.png          preview (macOS style)
//!   packaging/macos/AppIcon.icns           macOS app bundle icon
//!   packaging/windows/beam.ico             Windows executable icon
//!   crates/beam-app/assets/icon-64.rgba    window icon (raw RGBA)
//!   crates/beam-app/assets/logo-128.rgba   logo shown inside the app (raw RGBA)

use std::path::Path as FsPath;
use tiny_skia::*;

struct Style {
    /// Space around the rounded square, as a fraction of the canvas.
    margin: f32,
    shadow: bool,
}

/// Apple's icon grid: an 824/1024 body with a soft drop shadow.
const MAC: Style = Style { margin: 100.0 / 1024.0, shadow: true };
/// Windows icons fill more of their square.
const WINDOWS: Style = Style { margin: 28.0 / 1024.0, shadow: false };
/// In-app logo: edge to edge.
const FLAT: Style = Style { margin: 0.0, shadow: false };

/// Superellipse (n = 5): the smooth "continuous corner" squircle.
fn squircle(x: f32, y: f32, size: f32) -> Path {
    let (cx, cy, r) = (x + size / 2.0, y + size / 2.0, size / 2.0);
    let n = 5.0f32;
    let mut pb = PathBuilder::new();
    let steps = 360;
    for i in 0..steps {
        let t = i as f32 / steps as f32 * std::f32::consts::TAU;
        let (c, s) = (t.cos(), t.sin());
        let px = cx + r * c.signum() * c.abs().powf(2.0 / n);
        let py = cy + r * s.signum() * s.abs().powf(2.0 / n);
        if i == 0 {
            pb.move_to(px, py);
        } else {
            pb.line_to(px, py);
        }
    }
    pb.close();
    pb.finish().unwrap()
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Path {
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    pb.finish().unwrap()
}

fn white(a: f32) -> Color {
    Color::from_rgba(1.0, 1.0, 1.0, a).unwrap()
}

fn shader_paint(shader: Shader<'static>) -> Paint<'static> {
    Paint { shader, anti_alias: true, ..Paint::default() }
}

/// Separable box blur, three passes ≈ Gaussian. Operates on an alpha buffer.
fn blur(alpha: &mut [f32], w: usize, h: usize, radius: usize) {
    let mut tmp = vec![0f32; alpha.len()];
    for _ in 0..3 {
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (x.saturating_sub(radius), (x + radius).min(w - 1));
                tmp[y * w + x] = (a..=b).map(|i| alpha[y * w + i]).sum::<f32>() / (b - a + 1) as f32;
            }
        }
        for y in 0..h {
            for x in 0..w {
                let (a, b) = (y.saturating_sub(radius), (y + radius).min(h - 1));
                alpha[y * w + x] = (a..=b).map(|i| tmp[i * w + x]).sum::<f32>() / (b - a + 1) as f32;
            }
        }
    }
}

fn render(size: u32, style: &Style) -> Pixmap {
    let s = size as f32;
    let bw = s * (1.0 - 2.0 * style.margin);
    let (bx, by) = (s * style.margin, s * style.margin * if style.shadow { 0.9 } else { 1.0 });
    let body = squircle(bx, by, bw);
    let mut pm = Pixmap::new(size, size).unwrap();
    let id = Transform::identity();

    if style.shadow {
        let mut m = Mask::new(size, size).unwrap();
        m.fill_path(&body, FillRule::Winding, true, Transform::from_translate(0.0, bw * 0.02));
        let mut alpha: Vec<f32> = m.data().iter().map(|&a| a as f32 / 255.0).collect();
        blur(&mut alpha, size as usize, size as usize, ((bw * 0.025) as usize).max(1));
        for (px, a) in pm.data_mut().as_chunks_mut::<4>().0.iter_mut().zip(alpha) {
            px[3] = (a * 0.35 * 255.0) as u8; // black, premultiplied: rgb stays 0
        }
    }

    // Body: diagonal Beam-blue gradient.
    let grad = LinearGradient::new(
        Point::from_xy(bx, by),
        Point::from_xy(bx + bw, by + bw),
        vec![
            GradientStop::new(0.0, Color::from_rgba8(128, 166, 255, 255)),
            GradientStop::new(1.0, Color::from_rgba8(44, 80, 222, 255)),
        ],
        SpreadMode::Pad,
        id,
    )
    .unwrap();
    pm.fill_path(&body, &shader_paint(grad), FillRule::Winding, id, None);

    let mut clip = Mask::new(size, size).unwrap();
    clip.fill_path(&body, FillRule::Winding, true, id);

    // Soft sheen across the top half.
    let sheen = LinearGradient::new(
        Point::from_xy(0.0, by),
        Point::from_xy(0.0, by + bw * 0.55),
        vec![GradientStop::new(0.0, white(0.18)), GradientStop::new(1.0, white(0.0))],
        SpreadMode::Pad,
        id,
    )
    .unwrap();
    let full = PathBuilder::from_rect(Rect::from_xywh(0.0, 0.0, s, s).unwrap());
    pm.fill_path(&full, &shader_paint(sheen), FillRule::Winding, id, Some(&clip));

    // Small sizes get bolder shapes so they stay readable.
    let small = size <= 32;
    let bold = if small { 1.3 } else { 1.0 };
    let (cx, cy) = (bx + bw * 0.27, by + bw * 0.5);
    let r = bw * 0.085 * bold;
    let screen_x = bx + bw * 0.68;
    let screen_w = bw * 0.13;
    let (screen_top, screen_bot) = (by + bw * 0.25, by + bw * 0.75);

    // Glow around the light source.
    let glow = RadialGradient::new(
        Point::from_xy(cx, cy),
        Point::from_xy(cx, cy),
        bw * 0.3,
        vec![GradientStop::new(0.0, white(if small { 0.2 } else { 0.5 })), GradientStop::new(1.0, white(0.0))],
        SpreadMode::Pad,
        id,
    )
    .unwrap();
    pm.fill_path(&full, &shader_paint(glow), FillRule::Winding, id, Some(&clip));

    // The beam: widens from the light to the screen, fading slightly.
    let mut pb = PathBuilder::new();
    pb.move_to(cx, cy - r * 0.7);
    pb.line_to(screen_x, screen_top + bw * 0.03);
    pb.line_to(screen_x, screen_bot - bw * 0.03);
    pb.line_to(cx, cy + r * 0.7);
    pb.close();
    let beam = pb.finish().unwrap();
    let beam_grad = LinearGradient::new(
        Point::from_xy(cx, 0.0),
        Point::from_xy(screen_x, 0.0),
        vec![GradientStop::new(0.0, white(0.85)), GradientStop::new(1.0, white(0.32))],
        SpreadMode::Pad,
        id,
    )
    .unwrap();
    pm.fill_path(&beam, &shader_paint(beam_grad), FillRule::Winding, id, Some(&clip));

    // The light source and the screen.
    let solid = Paint { shader: Shader::SolidColor(white(1.0)), anti_alias: true, ..Paint::default() };
    let light = PathBuilder::from_circle(cx, cy, r).unwrap();
    pm.fill_path(&light, &solid, FillRule::Winding, id, None);
    let screen = rounded_rect(screen_x, screen_top, screen_w, screen_bot - screen_top, bw * 0.04);
    pm.fill_path(&screen, &solid, FillRule::Winding, id, None);
    pm
}

fn png(pm: &Pixmap) -> Vec<u8> {
    pm.encode_png().unwrap()
}

/// Straight (non-premultiplied) RGBA, as winit and egui expect.
fn rgba(pm: &Pixmap) -> Vec<u8> {
    pm.pixels()
        .iter()
        .flat_map(|p| {
            let c = p.demultiply();
            [c.red(), c.green(), c.blue(), c.alpha()]
        })
        .collect()
}

/// .ico holding PNG images (supported since Windows Vista).
fn ico(sizes: &[u32]) -> Vec<u8> {
    let images: Vec<(u32, Vec<u8>)> = sizes.iter().map(|&s| (s, png(&render(s, &WINDOWS)))).collect();
    let mut out = Vec::new();
    out.extend([0u16, 1, images.len() as u16].iter().flat_map(|v| v.to_le_bytes()));
    let mut offset = 6 + 16 * images.len() as u32;
    for (s, data) in &images {
        let dim = if *s >= 256 { 0 } else { *s as u8 };
        out.extend([dim, dim, 0, 0]);
        out.extend(1u16.to_le_bytes()); // planes
        out.extend(32u16.to_le_bytes()); // bits per pixel
        out.extend((data.len() as u32).to_le_bytes());
        out.extend(offset.to_le_bytes());
        offset += data.len() as u32;
    }
    for (_, data) in images {
        out.extend(data);
    }
    out
}

/// .icns holding PNG images.
fn icns() -> Vec<u8> {
    let entries: [(&[u8; 4], u32); 10] = [
        (b"icp4", 16),
        (b"icp5", 32),
        (b"ic11", 32),
        (b"icp6", 64),
        (b"ic12", 64),
        (b"ic07", 128),
        (b"ic08", 256),
        (b"ic13", 256),
        (b"ic09", 512),
        (b"ic14", 512),
    ];
    let mut body = Vec::new();
    for (kind, size) in entries.iter().chain([(b"ic10", 1024)].iter()) {
        let data = png(&render(*size, &MAC));
        body.extend(*kind);
        body.extend((data.len() as u32 + 8).to_be_bytes());
        body.extend(data);
    }
    let mut out = b"icns".to_vec();
    out.extend((body.len() as u32 + 8).to_be_bytes());
    out.extend(body);
    out
}

fn write(root: &FsPath, rel: &str, data: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, data).unwrap();
    println!("wrote {rel} ({} bytes)", data.len());
}

fn main() {
    let root = FsPath::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    write(&root, "packaging/icons/beam-1024.png", &png(&render(1024, &MAC)));
    write(&root, "packaging/macos/AppIcon.icns", &icns());
    write(&root, "packaging/windows/beam.ico", &ico(&[16, 20, 24, 32, 40, 48, 64, 128, 256]));
    write(&root, "crates/beam-app/assets/icon-64.rgba", &rgba(&render(64, &WINDOWS)));
    write(&root, "crates/beam-app/assets/logo-128.rgba", &rgba(&render(128, &FLAT)));
    // Previews of the small sizes, to check they stay legible.
    for s in [16, 32] {
        write(&root, &format!("packaging/icons/preview-{s}.png"), &png(&render(s, &WINDOWS)));
    }
}
