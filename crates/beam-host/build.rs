//! Makes sure the H.264 encoder gets its fast assembly code paths.
//!
//! OpenH264's build quietly falls back to plain C (about 4–5× slower) when NASM
//! is missing or broken. End users never need NASM (the assembly is compiled
//! into the app), but whoever builds a release does. This check turns the silent
//! fallback into a warning, or into an error when `BEAM_REQUIRE_NASM=1` (set by
//! the release scripts).

use std::env;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=BEAM_REQUIRE_NASM");
    println!("cargo:rerun-if-env-changed=NASM");

    if env::var_os("CARGO_FEATURE_OPENH264").is_none() {
        return;
    }
    // ARM builds assemble OpenH264's NEON code with the C compiler; NASM is x86-only.
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_default();
    if arch != "x86_64" && arch != "x86" {
        return;
    }

    let problem = match nasm_version() {
        None => Some("NASM was not found".to_string()),
        // These releases crash (segfault) on OpenH264's assembly.
        Some((3, minor, _)) if minor <= 2 => Some(format!("NASM 3.0{minor} crashes on OpenH264's assembly")),
        Some(_) => None,
    };
    let Some(problem) = problem else { return };

    let advice = "install NASM 2.16 (Windows: `winget install NASM.NASM --version 2.16.03`, macOS: `brew install nasm`), \
                  then run `cargo clean -p openh264-sys2` and build again";
    if env::var("BEAM_REQUIRE_NASM").is_ok_and(|v| v != "0") {
        eprintln!("error: {problem}; release builds need it for fast video encoding. Please {advice}.");
        std::process::exit(1);
    }
    println!("cargo:warning={problem}: video encoding will use slower C code (about 4-5x slower). To fix, {advice}.");
}

fn nasm_version() -> Option<(u32, u32, u32)> {
    let nasm = env::var("NASM").unwrap_or_else(|_| "nasm".into());
    let out = Command::new(nasm).arg("-v").output().ok()?;
    if !out.status.success() {
        return None;
    }
    // "NASM version 2.16.03 compiled on Apr 17 2024"
    let text = String::from_utf8_lossy(&out.stdout);
    let version = text.split_whitespace().nth(2)?;
    let mut parts = version.split(|c: char| !c.is_ascii_digit()).filter(|p| !p.is_empty()).map(|p| p.parse().unwrap_or(0));
    Some((parts.next()?, parts.next().unwrap_or(0), parts.next().unwrap_or(0)))
}
