# Beam

[![Latest release](https://img.shields.io/github/v/release/chrisd1997/raycast?label=release)](https://github.com/chrisd1997/raycast/releases/latest)
[![Release build](https://github.com/chrisd1997/raycast/actions/workflows/release.yml/badge.svg)](https://github.com/chrisd1997/raycast/actions/workflows/release.yml)
[![Downloads](https://img.shields.io/github/downloads/chrisd1997/raycast/total)](https://github.com/chrisd1997/raycast/releases)
[![Platforms](https://img.shields.io/badge/platforms-Windows%20%7C%20macOS-blue)](#setting-up-each-computer)
[![Rust](https://img.shields.io/badge/rust-1.90%2B-orange?logo=rust)](https://www.rust-lang.org)
[![License: MIT](https://img.shields.io/github/license/chrisd1997/raycast)](LICENSE)

Stream games from one computer to another on your network, with keyboard,
mouse, controllers and sound. Written in Rust, runs on Windows and macOS.

One app does both jobs: turn on **Share this computer** on the gaming PC, then
click it in **Computers on your network** on the other machine and enter the PIN.

## Build and run

Needs Rust 1.90+ (`rustup update`). On Windows you also need the Visual Studio
C++ build tools; on macOS, the Xcode command-line tools (`xcode-select --install`).

```sh
cargo run --release -p beam-app        # the app (binary: target/release/beam)
cargo run --release -p beam-app --example loopback   # headless self-test
```

Command-line options, handy for shortcuts: `beam --share`, `beam --connect 192.168.1.20 --pin 123456`, `beam --update`.

### NASM (for whoever builds Beam on x86)

People who *use* Beam never need NASM: the encoder's assembly is compiled into
the app. Building on an x86 PC or Intel Mac does need **NASM 2.16** for fast
encoding (1080p: ~3.4 ms/frame with it, ~15.7 ms without):

* Windows: `winget install NASM.NASM --version 2.16.03` (installs to `%LOCALAPPDATA%\bin\NASM`; add that to PATH)
* Intel Mac: `brew install nasm`. Apple Silicon doesn't need it.

Avoid NASM 3.00–3.02: they crash on OpenH264's assembly. Without a working
NASM the build still succeeds but prints a warning and uses slower C code. After
installing or changing NASM, run `cargo clean -p openh264-sys2`, since OpenH264
doesn't notice on its own.

Measure encoder speed: `cargo test --release -p beam-host encode_speed -- --ignored --nocapture`

### Release builds

These refuse to build without working NASM, so a release is never silently slow:

```sh
powershell -ExecutionPolicy Bypass -File scripts\build-release.ps1   # Windows → dist\Beam-Windows-x64.zip
./scripts/build-release.sh                                            # macOS   → dist/Beam-macOS.zip (universal)
```

### Updates

Beam checks this repository's latest GitHub release when it starts and shows an
**Update now** card when there's a newer version. One click downloads it, swaps
it in (`Beam.app` on macOS, `beam.exe` on Windows) and restarts Beam. Settings →
Updates has **Check now** and an option to turn automatic checks off. From a
terminal: `beam --update`.

No setup is needed while the repository is public. If it's ever made private,
GitHub only shows its releases to signed-in users, so each computer needs a
read-only access token: create a
[fine-grained token](https://github.com/settings/personal-access-tokens/new)
with access to only this repository and **Contents: Read-only**, then paste it
under Settings → Updates (or set `BEAM_GITHUB_TOKEN`). A public repository
needs no token.

## Setting up each computer

| | Windows | macOS |
|---|---|---|
| Share (host) | Allow Beam through Windows Firewall when asked (Private networks). | Allow **Accessibility** (mouse and keyboard) and **Screen Recording** when macOS asks; Beam's home screen has **Open Settings** buttons for anything missing. Releases are signed with a fixed certificate, so these stay allowed across updates. Sound needs macOS 14.2+. |
| Controllers on the host | Click **Install controller driver** on Beam's home screen (Windows asks for permission once). It installs [ViGEmBus](https://github.com/nefarius/ViGEmBus), the signed driver Sunshine also uses; Beam downloads the official installer and checks it against a pinned SHA-256. Controllers then appear to games as Xbox 360 pads, with rumble, even mid-session. | Not possible: macOS only lets apps create virtual controllers with an entitlement Apple must grant. |
| Connect (client) | Nothing extra. | Nothing extra. |

Controllers on the client are read with gilrs: Xbox, PlayStation, Switch Pro
and most others, wired or Bluetooth. macOS has no driver for most wired Xbox
controllers (Xbox One, Series and 360 style, including third-party ones), so a
Mac would leave them dark: Beam drives those over USB itself, with the same
startup handshake as Windows and Steam (Microsoft's MS-GIPUSB spec: Hello,
metadata, START, "security passed", then the Xbox button light). Some controllers start switched
off; hold the Xbox button to wake them. Only one app can drive a controller at
a time, so quit Steam (or turn off its controller support) to use such a
controller with Beam. The log records each controller's startup messages.

## While streaming

Click the picture to control the other computer. Shortcuts (on a Mac, use Ctrl+Option+Shift):

| Keys | Action |
|---|---|
| Ctrl+Alt+Shift+M | Menu (stats, full screen, disconnect) |
| Ctrl+Alt+Shift+Z | Release / capture the mouse |
| Ctrl+Alt+Shift+F | Full screen |
| Ctrl+Alt+Shift+S | Performance stats |
| Ctrl+Alt+Shift+Q | Disconnect |

Ctrl+, (Cmd+, on Mac) opens Settings: resolution, frame rate, bitrate, sound, lowest-latency mode.

**Picture quality.** By default Beam streams at your screen's resolution (never
more than the host's own screen, up to 4K) and the host picks the bitrate for
that size and frame rate: about 25 Mbps for 1080p60, 40 Mbps for 1440p60, up to
80 Mbps for 4K. When the picture has been still for 50 ms, the host re-sends it
for a few more frames so detail lost during motion sharpens back up. You can pick
a fixed resolution or bitrate in Settings, e.g. on a slow Wi-Fi network.

**Smoothness.** The host sends frames on a fixed clock at exactly the chosen
frame rate (a stream even slightly faster than the viewer's screen forces it to
drop frames). Wi-Fi delivers frames in bursts, so the Mac keeps a short queue
and shows them in order, one per screen refresh, rather than only the newest
(which threw away 10–20 frames a second at 120 fps). A frame that has waited
more than one and a half frame times is skipped, which bounds the added delay;
if the stream is faster than the screen, the Mac shows the newest frame only.
"Lowest latency" in Settings turns the queue off. The Mac's log gives frames
shown and skipped, the screen's refresh rate and the time from decoded to drawn;
the stats overlay counts skipped frames.

**Encoding.** A Windows host encodes on the GPU that shows the desktop, through
Media Foundation: NVENC on NVIDIA, AMF on AMD, Quick Sync on Intel. The desktop
image never leaves the GPU. Direct3D's video processor converts it to NV12
(BT.709, limited range, scaled to the stream size) and the encoder reads that,
with constant bitrate, no B-frames and low-latency mode. On an RTX 4090, 1440p
at 120 fps takes about 4.5 ms per frame (7 ms at the 99th percentile) at 70 Mbps
on content that can't be compressed. The CPU encoder needs about 10 ms per
1440p frame. If there's no hardware encoder, or it fails, Beam encodes on the
CPU with OpenH264. `BEAM_SOFTWARE_ENCODE=1` forces the CPU, for comparison.
Measure: `cargo test --release -p beam-host gpu_encode_speed -- --ignored --nocapture`.

The hardware encoder's rate control gives each frame `bitrate / fps`, so a
game running below the stream's frame rate (35 fps in a 120 fps stream) got
a third of the bitrate. The host follows the median of the last 8 frame
intervals and raises the encoder's bitrate to match, up to 4x and 240 Mbps
(H.264 High at level 5.1). It drops back within a few frames once frames
speed up. The host log's 5-second line shows the rate in use.
`cargo test --release -p beam-host gpu_bitrate_change -- --ignored --nocapture`
checks that the GPU's encoder takes the change mid-stream (NVENC: yes).
The encoder's quality-versus-speed setting stays at its default: on an RTX 4090
at 1440p, its best setting doubles the encode time (3.7 to 7.0 ms) for 0.1 to
0.3 dB of PSNR (`gpu_encode_speed` sweeps it).

**Frame generation.** Desktop Duplication only sees frames that Windows'
compositor puts together. A full-screen game can flip straight to the display
instead, and frame generation's extra frames (DLSS, FSR) often do, so a stream
showed only the game's own frames. While streaming, a Windows host keeps a
1x1, almost transparent, click-through window over the captured display's
corner, which makes Windows compose the screen (`BEAM_NO_COMPOSE=1` turns it
off). With multiplane overlays a GPU can still give the game a plane of its
own, so *Settings → Capture frame generation* turns those off the way NVIDIA
documents (`HKLM\SOFTWARE\Microsoft\Windows\Dwm`, `OverlayTestMode` = 5;
admin rights, applies after a restart) and back on. Both cost the host's own
screen a frame of delay and can pause variable refresh there; the stream is
unaffected. Exclusive full screen bypasses the compositor entirely, so use
borderless or windowed full screen in games.

**Decoding.** A Mac decodes the stream in hardware with VideoToolbox (Apple's
media engine, a millisecond or two per frame). Windows decodes with Media
Foundation's H.264 decoder on the GPU's video engine (NVDEC, VCN or Quick Sync;
about 7 ms per 100 Mbps 1440p frame on an RTX 4090, copy to the CPU included,
against 43 ms for OpenH264, which manages about 24 fps of such a stream). Where
the GPU can't, that decoder runs on the CPU; on Windows N without the Media
Feature Pack, Beam uses OpenH264. If hardware decoding fails, Beam switches to
software for the rest of the session; `BEAM_SOFTWARE_DECODE=1` forces software,
for comparison. The stats overlay shows which is in use. To compare both on
real GPU-encoded streams: `BEAM_SAVE_STREAMS=<dir> cargo test --release -p
beam-host software_decode_speed -- --ignored`, then `BEAM_STREAMS=<dir> cargo
test --release -p beam-client decode_speed -- --ignored --nocapture` (it also
checks that the pictures are identical). The picture is rarely shown pixel for pixel (a
window, or a screen of another size), so brightness, where the detail is, is
scaled with Catmull-Rom, a sharp bicubic filter, instead of bilinear; colour
(half size) stays bilinear. `cargo test -p beam-app gfx` renders through the
shader off screen and checks both. On a Mac the picture is tagged sRGB, so
macOS converts it for wide-gamut (P3) screens rather than showing sRGB colours
oversaturated. The host sends frames from their own thread, so
pacing one frame out doesn't delay encoding the next, and its log gives the
time per frame spent reading the screen and encoding.

Measure the encoder: `cargo test --release -p beam-host quality_sweep -- --ignored --nocapture`
prints speed and picture quality (PSNR) on game-like content.

**Sound.** Both ends follow the default output device: when a device stops
working mid-stream (a headset turned off, a monitor's speakers asleep) or
another becomes the default, capture and playback reopen on the current one
within a second. Glitches (WASAPI loopback reports one after every silence) are
not failures. The host keeps the sample rate the stream started with,
resampling a device with another rate, and mixes 5.1 and 7.1 down to stereo so
the centre channel (dialogue) isn't lost.

**App icon.** Drawn in code: `cargo run -p beam-app --example make_icons` regenerates
`packaging/macos/AppIcon.icns`, `packaging/windows/beam.ico` (embedded in `beam.exe`)
and the in-app logo.

Connecting a computer to itself works as a test. Input is turned off in that
case (it would loop back), and so is sound (endless echo).

## How it works

```
 host                                                        client
 ─────────────────────────────────────────                   ───────────────────────────────────────
 DXGI Desktop Duplication / ScreenCaptureKit                 UDP receive → reassemble → decode (VideoToolbox / Media Foundation / OpenH264)
   → BGRA→I420 (+scaling, parallel)                            → wgpu (YUV→RGB shader) + egui UI
   → OpenH264 (multi-slice, multi-thread)  ── UDP 47900 ──▶
 WASAPI / Core Audio loopback → PCM        ── UDP 47900 ──▶  jitter buffer → resample → cpal
 SendInput / CGEvent  ◀── TCP 47900 (keys, buttons, wheel, keyframe requests, ping)
 ViGEmBus pads        ◀── UDP 47900 (mouse motion, controller snapshots)
 discovery            ◀── UDP 47901 broadcast
```

* `crates/beam-proto`: wire formats (postcard control messages, hand-packed UDP packets).
* `crates/beam-host`: capture, conversion, encoding, audio capture, input injection, server.
* `crates/beam-client`: session, frame reassembly and loss recovery, decoding, audio playback, controllers, discovery.
* `crates/beam-app`: the `beam` desktop app (winit + wgpu + egui).

Each frame is sent with about 20% Reed-Solomon repair data, so packets lost on
Wi-Fi are rebuilt without a hitch, and frames are paced onto the network rather
than sent in one burst. If a frame still can't be rebuilt, the client skips to
the next keyframe instead of showing corrupted video. To see how it copes, set
`BEAM_SIMULATE_LOSS=<percent>` on the client to drop packets on purpose. The
repair data grows (up to 60%) whenever a frame is still lost and shrinks again
after a clean stretch.

While the screen is still, the host resends the picture about ten times a
second. An unchanged picture is only a few bytes, and it keeps the stream from
going silent; a silent stream made input seem to stop (for example with Beam
minimized on the host).

The stats overlay (Ctrl+Alt+Shift+S) explains hitches: frames carry the host's
capture time, so each long gap between pictures is attributed to the network,
an unrepairable loss, the host, or this computer, and a graph shows recent
frame timing coloured by cause.

**Stutter on a Mac on Wi-Fi.** About once a second a Mac's Wi-Fi briefly
leaves its channel for AirDrop and Handoff (AWDL), and the stream stutters at
that rhythm. Marking Beam's traffic as real-time doesn't prevent it. When Beam
sees that rhythm and AWDL is on, it offers **Pause AirDrop while streaming**:
macOS asks for your password once, Beam runs `ifconfig awdl0 down`, and it
keeps AWDL down until the stream ends or Beam quits, then turns it back on.
Other fixes: use Ethernet, or set the router's 5 GHz Wi-Fi to channel 149 (or
44), where AWDL doesn't need to switch channels.

**Log.** Beam logs to `~/Library/Logs/Beam/beam.log` (Mac) or
`%LOCALAPPDATA%\Beam\logs\beam.log` (Windows); *Settings → Show log* opens it.
While streaming, both computers add a line every 5 seconds counting the input
sent and received and the frames sent and shown. Comparing the two logs shows
where input goes missing.

**Sharing logs.** *Share logs with developer* (Settings → Troubleshooting, or
the stream menu) uploads the newest 6 MB of the log, gzipped, to
`https://cwdekker.com/beam/logs` and shows a six-digit reference. Pressed in the
stream menu, it also asks the host to send its log under the same reference
(protocol 5), so both sides of a problem are filed together. The server (in the
private `cwdekker-server` repo, stack `beam-logs`) only accepts uploads; logs
are read over SSH. Uploads carry a key compiled into release builds from the
`BEAM_LOG_KEY` Actions secret (it only keeps junk out), so local builds can't
share logs unless built with `BEAM_LOG_KEY` set; `BEAM_LOG_URL` points a build
at another server. The logs name your computers and controllers and give local
network addresses.

To type-check the macOS code from Windows: `rustup target add aarch64-apple-darwin`
then `cargo check --target aarch64-apple-darwin -p beam-app --no-default-features`.

## Not done yet

* **Hardware encoding on a Mac host** (VideoToolbox). Windows hosts encode on the GPU, and both Windows and Mac clients decode in hardware.
* **Encryption.** Traffic is not encrypted and the PIN is sent in clear, so use Beam only on networks you trust. Pairing keys + encrypted transport (e.g. QUIC/TLS) are planned.
* Multi-monitor selection, HDR, absolute mouse mode, "⌘ as Ctrl" for Mac→PC, signed installers/app bundle.
