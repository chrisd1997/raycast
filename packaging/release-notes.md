Stream games from one computer to another on your network, with keyboard, mouse, controllers and sound.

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
