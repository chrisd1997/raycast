Stream games from one computer to another on your network, with keyboard, mouse, controllers and sound.

## What's new in 0.3

* **Far fewer hitches on Wi-Fi.** Every frame now carries about 20% repair data (forward error correction). When a few packets go missing, the frame is rebuilt on the spot instead of freezing the picture until a fresh keyframe arrives. In a test that threw away 5% of all packets, not a single frame was lost.
* Frames are spread over a few milliseconds instead of sent as one burst, which Wi-Fi handles better, and Beam asks for larger network buffers (macOS's defaults are tiny).
* The stats overlay (Ctrl+Alt+Shift+S, Mac: Ctrl+Option+Shift+S) shows how many packets were repaired.
* **Update both computers:** 0.3 can't connect to 0.2. Each one updates itself with *Update now*.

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
