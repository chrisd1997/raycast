Stream games from one computer to another on your network, with keyboard, mouse, controllers and sound.

## What's new in 0.2.2

* **Connecting to a Mac after an update.** macOS ties firewall and privacy decisions to an app's signature, so after the switch to Beam's own certificate in 0.2.1 a Mac could quietly block Beam even though Settings showed it as allowed. The Mac now detects this and offers fixes on its home screen: **Allow Beam** adds Beam to the firewall's allowed apps (macOS asks for your password), and **Reset** clears stale Accessibility and Screen Recording entries so macOS asks again. Both stay allowed across future updates.
* A Mac now tries to share its screen even when macOS's permission pre-check is out of date, and only reports a problem if capturing really fails.
* Error messages stay until you close them, and their close button shows up properly again.

## What's new in 0.2.1

* **Smoother mouse from a Mac.** Drawing no longer waits for the display to refresh. That wait also held up mouse movement, so the pointer hitched on the other computer. Mouse movement is now sent the instant it happens.
* The performance stats (Ctrl+Alt+Shift+S, on a Mac Ctrl+Option+Shift+S) now show the peak network delay and the longest gap between frames, which tells Wi-Fi hiccups apart from other stutters.
* **Controlling a Mac works.** macOS ignores remote mouse and keyboard input until Beam is allowed under *Privacy & Security → Accessibility*. A Mac that shares now asks for this, adds Beam to that list, and shows an **Open Settings** button for each missing permission.
* **Mac permissions survive updates.** The Mac app is now signed with a fixed Beam certificate, so Accessibility and Screen Recording stay allowed after updating. (Coming from 0.2.0, allow them once more.)
* 0.2.1 works with 0.2.0, so you can update the two computers in any order.

## What's new in 0.2

* **Sharper picture.** Streams at your screen's resolution by default (was 1080p), with a bitrate the host picks for that resolution and frame rate (was a fixed 20 Mbps). Existing installs switch to the new defaults automatically.
* **Still pictures sharpen up** after motion stops, so text is crisp again right after scrolling.
* The stream menu shows the resolution, frame rate and bitrate being sent.
* **Updates from inside the app.** Beam checks for new versions when it starts; click **Update now** and it downloads, installs and restarts itself. (This version has to be installed by hand one last time.)
* **New app icon.**
* **Controllers in one click.** A Windows PC that shares its screen now offers *Install controller driver* right in the app, with no separate download.
* Keyboard focus is now visible, and clicking the text on a computer's card works.
* Update **both** computers: 0.2 can't connect to 0.1.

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
