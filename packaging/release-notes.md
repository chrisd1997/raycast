Stream games from one computer to another on your network, with keyboard, mouse, controllers and sound.

## What's new in 0.4.14

* **Hardware video decoding on Windows.** A PC you stream to decoded the stream on its processor. Since 0.4.12 streams carry frame generation's frames, about twice as many at a higher bitrate, and that was more than the processor could keep up with: even a fast desktop manages only about 24 frames a second of a 100 Mbps 1440p stream, so the picture fell further and further behind and lagged. The PC now decodes on its graphics card (NVIDIA, AMD or Intel) through Windows' own decoder: about 7 ms a frame at 100 Mbps, with exactly the same picture. The stats overlay shows "hardware" next to the decode time.
* **Sound comes back by itself.** If a sound device stopped working during a stream (a headset turned off, a monitor's speakers going to sleep) or Windows switched to another default device, the sound stayed off until you reconnected. Both computers now move to the current default device within a second.
* **Surround sound is mixed to stereo.** When the computer you stream from outputs 5.1 or 7.1, Beam sent only the front left and right channels, so dialogue in the centre channel was missing. All channels are now mixed into stereo.
* Update **both** computers: the PC you stream to for the decoding, the computer you stream from for the sound. They still connect to 0.4.11 and newer.

## What's new in 0.4.13

* **Sharper picture when it's resized.** A stream is rarely shown pixel for pixel: in a window it's shrunk, and on a larger screen it's enlarged, which used to soften fine detail. Beam now scales the picture's brightness, where the detail is, with a sharp bicubic filter (Catmull-Rom) instead of a plain blend of neighbouring pixels. At exactly the stream's size every pixel shows as sent.
* **Accurate colours on a Mac.** Beam didn't tell macOS which colours the picture uses, so on a MacBook's wide-gamut screen games looked more saturated than on the PC. Colours are now matched to the display. Beam's own screens look slightly calmer for the same reason.
* Measured, not changed: the graphics card encoder's quality presets. On an RTX 4090 the best one doubles the encode time for a difference too small to see, so Beam keeps the default. The next big step for picture quality is H.265 (HEVC).
* Update the computer you stream **to** (the Mac). Updating both is fine too.

## What's new in 0.4.12

* **Sharper picture when a game runs below the stream's frame rate.** The graphics card's encoder splits the bitrate evenly across the stream's frame rate. A game running at 35 fps in a 120 fps stream used only about a third of the bitrate you set, and looked blurry. The computer you stream from now raises the encoder's bitrate to match the frames that actually arrive (up to 4× and 240 Mbps), and lowers it again as soon as they speed up.
* **Frame generation in streams (Windows).** Frame generation (DLSS, FSR) shows its extra frames without going through Windows' compositor, where Beam reads the screen, so streams showed only the game's own frames. While streaming, Beam now keeps a 1×1, invisible window over the game so Windows composes it. If that's not enough, turn on **Settings → Capture frame generation** on the computer you stream from. It turns off Windows' multiplane overlays, needs admin rights, and applies after a restart. Run games in borderless or windowed full screen; exclusive full screen can't be captured this way.
* Update the computer you stream **from**.

## What's new in 0.4.11

* **Share logs with developer.** A new button in Settings (under Troubleshooting) and in the stream menu sends Beam's log to its developer and shows a short reference. Pressed in the stream menu, it also has the computer you stream from send its log, so both sides of a problem arrive together. Logs mention your computers' names, local network addresses and controllers; nothing is sent unless you press the button.
* The Mac's log now also records the network round trip and bitrate every few seconds.
* Update **both** computers: this version can't connect to older ones.

## What's new in 0.4.10

* **Smoother picture on a Mac.** Wi-Fi often delivers two frames at once. The Mac used to show only the newest at each screen refresh and throw the other away: at 120 fps that was 10–20 dropped frames a second, each a small stutter. It now shows them in order, one per refresh, and only skips a frame that is more than a frame and a half late. The stats overlay counts skipped frames. "Lowest latency" in Settings goes back to showing only the newest frame.
* **The computer you stream from keeps exact time.** A 120 fps stream ran at about 123 fps, a little faster than a 120 Hz screen can show, so the Mac had to drop a few frames every second. Frames now go out on a fixed clock at exactly the chosen rate. It also stops sending repeat frames while the picture is moving (they arrived just before the next new frame and held it back).
* The Mac's log now notes the screen's refresh rate, frames shown and skipped, and how long frames wait to be drawn.
* Update **both** computers.

## What's new in 0.4.9

* **Encoding on the graphics card (Windows).** The computer you stream from now encodes video on its graphics card: NVENC on NVIDIA, AMF on AMD, Quick Sync on Intel. The screen image never leaves the graphics card, and the processor stays free for the game. On an RTX 4090, 1440p at 120 fps takes about 4.5 ms per frame, so streams can hold 120 fps during gameplay; before, they dropped to about 80–90.
* If a computer has no usable hardware encoder, Beam encodes on the processor as before. The log names the encoder in use.
* Update the computer you stream **from**. (The Mac already decodes in hardware since 0.4.8.)

## What's new in 0.4.8

* **Hardware video decoding on a Mac.** The Mac now decodes the stream with Apple's media engine instead of the processor. It takes a millisecond or two per frame, so a Mac can show every frame of a 1440p, 120 fps stream; before, it fell 20–25% behind. The stats overlay (Ctrl+Option+Shift+S) shows "hardware" next to the decode time.
* **The computer you stream from sends frames on their own thread,** so sending one frame no longer delays encoding the next. At high bitrates this frees a few milliseconds per frame.
* Both logs now show where the time goes: the Mac logs frames decoded and decode time, and the computer you stream from logs time spent reading the screen and encoding.
* The computer you stream from still encodes on the processor. During gameplay at 1440p and 120 fps that remains the limit (about 80–90 fps). Graphics-card encoding is next.

## What's new in 0.4.7

* **Fix for PDP and Turtle Beach controllers on a Mac** (such as the Rematch), and other licensed Xbox controllers. After switching a controller on, Windows tells it that its security check passed, and these controllers wait for that before they light up and send input. Beam now does the same for every wired Xbox controller.
* The log also records when a controller's buttons start reaching Beam.
* Update the computer you stream **to** (the one the controller is plugged into).

## What's new in 0.4.6

* **Wired Xbox controllers on a Mac now switch on properly.** Beam now starts them up the way Windows and Steam do, following Microsoft's published protocol: it asks the controller to describe itself and then switches it on. The Xbox button lights up a moment later. If a controller starts switched off, hold its Xbox button to wake it.
* The log now records how each controller starts up, in case one stays dark.
* Update the computer you stream **to** (the one the controller is plugged into).

## What's new in 0.4.5

* **Wired Xbox controllers work on a Mac.** macOS has no driver for most wired Xbox One, Series and Xbox 360-style controllers, including third-party ones, so they stayed dark and Beam never saw them. Beam now switches them on over USB itself, as Steam does, with rumble. Only one app can drive such a controller at a time: if Steam has it, Beam's home screen says so. Quit Steam and Beam picks it up within a few seconds.
* The computer you stream **to** needs this update; the computer you stream **from** still needs its controller driver (on Windows: *Install controller driver* under *This computer*).

## What's new in 0.4.4

* **Input no longer stops when Beam is minimized on the computer you're streaming.** While Beam's window was visible, its live stats kept changing the screen, so pictures kept flowing. Minimized, a still screen sent nothing, and input from the other computer seemed to stop until that computer's own mouse moved. Now a still screen is resent about ten times a second. An unchanged picture is only a few bytes.
* **Clear notice when controllers can't be used.** If you connect a controller during a stream and the computer you're streaming doesn't have the controller driver yet, Beam says so at the top of the stream and in the menu. On that computer, click *Install controller driver* under *This computer*. Controllers start working within a few seconds, without reconnecting.
* Beam keeps a log, for tracking down problems: *Settings → Show log* (new in 0.4.3).
* Works with 0.4.0 and later. Update the computer you stream **from** to get the minimize fix.

## What's new in 0.4.2

* **Fix for Wi-Fi stutter on a Mac.** About once a second a Mac's Wi-Fi briefly pauses for AirDrop and Handoff (AWDL), and the stream stutters at that rhythm. Beam now notices that rhythm. When AirDrop is on and the stream goes over Wi-Fi, it suggests the fix, and **Pause AirDrop while streaming** applies it. You'll find the button in the stream menu (Ctrl+Option+Shift+M), or under *This computer* while the Mac is sharing. macOS asks for your password, and AirDrop turns back on when the stream ends or Beam quits.

## What's new in 0.4

* **Repair data adapts to your Wi-Fi.** Each frame carries 20% repair data; whenever a frame is still lost, the host adds more (up to 60%, and at least 40% for keyframes), then eases back after 10 clean seconds. In a test that dropped 15% of all packets, the stream held 61 fps instead of falling to 8.
* **Hitches are measured and explained.** The host stamps each frame with when it was captured, so the stats overlay (Ctrl+Alt+Shift+S, Mac: Ctrl+Option+Shift+S) can say what caused each hitch: **network** (frame arrived late), **lost** (couldn't be repaired), **host** (no new picture although you were using it) or **this computer** (slow to decode or show). A graph shows the time between frames over the last few seconds, coloured by cause.
* The "click to control" hint moved to the bottom so it doesn't cover the stats.
* **Update both computers:** 0.4 can't connect to 0.3.

## Download

| | File |
|---|---|
| **Mac** (Apple Silicon and Intel, macOS 11+) | `Beam-macOS.zip` |
| **Windows** (64-bit, Windows 10/11) | `Beam-Windows-x64.zip` |

**Mac:** unzip and drag **Beam** to Applications. This build isn't notarized by Apple yet, so macOS will block the first launch. Either go to **System Settings → Privacy & Security** and click **Open Anyway**, or run once in Terminal:

```sh
xattr -dr com.apple.quarantine /Applications/Beam.app
```

**Windows:** unzip and run `beam.exe`. SmartScreen may warn about an unknown publisher: click **More info → Run anyway**. Allow Beam through the firewall on private networks when asked.

## Getting started

1. On the computer with the games, open Beam and turn on **Share this computer**. Note the PIN.
2. On the other computer, open Beam, click the first computer under **Computers on your network**, and enter the PIN.
3. Click the picture to control it. **Ctrl+Alt+Shift+M** (Mac: Ctrl+Option+Shift+M) opens the menu.

Controllers on a Windows host need a driver: click **Install controller driver** in Beam. Sharing a Mac needs macOS 12.3+ (sound: 14.2+), plus Screen Recording and Accessibility permission. A Mac can't receive controller input.

Traffic isn't encrypted yet, so use Beam on networks you trust.
