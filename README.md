<p align="center">
  <img src="docs/images/banner.svg" alt="BLK AirServer: your phone's screen, on your computer" width="100%">
</p>

<p align="center">
  <img src="assets/icon.png" alt="BLK AirServer icon" width="96">
</p>

<p align="center">
  <a href="https://github.com/BLKKKBVSIK/BLK-AirServer/releases/latest"><b>Download</b></a> ·
  <a href="#quick-start">Quick start</a> ·
  <a href="#features">Features</a> ·
  <a href="#how-it-works">How it works</a> ·
  <a href="#roadmap">Roadmap</a>
</p>

---

## The goal

**BLK AirServer turns any Mac or Linux computer into a screen for your phone.**

Open Control Center on an iPhone, tap **Screen Mirroring**, and the phone appears in a window on your computer, with sound. Android phones work too, over a USB cable or Wi-Fi. It's for showing an app in a meeting, demoing a prototype, presenting from your phone in class, or watching something on a bigger screen.

Commercial receivers do this well but cost money and are closed. BLK AirServer aims to cover the same everyday needs as a free, open project anyone can read, build and improve. It runs entirely on your local network: no account, no cloud, no tracking.

<p align="center">
  <img src="docs/images/waiting.png" alt="BLK AirServer waiting for a device, with instructions for iPhone and Android" width="85%">
</p>

## Quick start

### macOS (Apple silicon)

1. Download `BLK-AirServer-<version>-macos-arm64.dmg` from the [latest release](https://github.com/BLKKKBVSIK/BLK-AirServer/releases/latest).
2. Open it and drag **BLK AirServer** into **Applications**.
3. The first time, **right-click the app → Open**. The app isn't notarized by Apple yet, so macOS asks once.
4. When macOS asks to allow **incoming connections** and **local network** access, click **Allow**. Otherwise your phone can't find the computer.

### Linux (x86_64)

1. Download `BLK-AirServer-<version>-x86_64.AppImage` from the [latest release](https://github.com/BLKKKBVSIK/BLK-AirServer/releases/latest).
2. Make it runnable and start it:
   ```bash
   chmod +x BLK-AirServer-*.AppImage
   ./BLK-AirServer-*.AppImage
   ```
3. Phones find the computer through Avahi. Most desktop Linux systems already run it; if not, install `avahi-daemon`.
4. If your distribution has a firewall turned on (CachyOS, Fedora, openSUSE, or Ubuntu with UFW), the iPhone sees the computer but cannot connect. The app detects this and shows the command that lets your local network in, such as `sudo ufw allow from 192.168.1.0/24`.

### Mirror an iPhone, iPad or Mac

Join the same Wi-Fi as the computer, open **Control Center**, tap **Screen Mirroring** and pick the name shown in the app.

### Mirror an Android phone

1. Install the Android tools once:
   - macOS: `brew install android-platform-tools scrcpy`
   - Linux: `sudo apt install adb scrcpy`
2. On the phone, turn on **Developer options → USB debugging**.
3. Plug the phone in, open the **Android** panel in the app and click **Mirror**. To go wireless afterwards, click **Wi-Fi** next to the phone and follow the hint.

You can ask your coding agent to do any of these steps for you.

## Features

| | |
| --- | --- |
| 📱 **AirPlay screen mirroring** | iPhone, iPad and Mac, up to 4K/60, hardware-decoded on macOS |
| 🔊 **Sound** | mirrored sound plus AirPlay music, with title, artist, cover art and progress |
| 🤖 **Android mirroring** | over USB or Wi-Fi, with sound on Android 11+ |
| 🧩 **Several devices at once** | iPhone and Android phones side by side; click one to focus it |
| 🔒 **Security** | onscreen code, password, or a new code for every connection |
| ✋ **Connection control** | ask before a new device connects, with allow and deny lists |
| ⏺️ **Recording** | save a mirrored screen to MP4 |
| 📸 **Screenshots** | one click, saved as PNG |
| 🖥️ **Fullscreen** | Cmd+F or double-click; Esc to leave |
| 🎬 **AirPlay video from apps** | YouTube and others (experimental, off by default) |
| ⚙️ **Settings that stick** | name, quality, frame rate, volume and more |

## How it works

<p align="center">
  <img src="docs/images/how-it-works.svg" alt="Phones send their screen to the AirPlay receiver or the Android bridge, then decoders, then the BLK AirServer window" width="100%">
</p>

- **AirPlay:** the receiver announces itself on the network with Bonjour, like an Apple TV would. It handles pairing and the encrypted stream with the protocol core from [UxPlay](https://github.com/FDH2/UxPlay) (`vendor/uxplay`), connected to the app by a small C bridge (`csrc/airplay_bridge.c`).
- **Android:** the app uses `adb` to start [scrcpy](https://github.com/Genymobile/scrcpy)'s small screen server on the phone, then reads its video and sound directly.
- **Decoding:** video is decoded by the Mac's hardware (VideoToolbox), with OpenH264 as the fallback. On Linux it is decoded by FFmpeg's libavcodec (`csrc/h264_decoder.c`), which handles the long-term reference frames iPhones send. Audio is decoded with ALAC and fdk-aac and played through a low-latency mixer.
- **Interface:** written in Rust with [egui](https://github.com/emilk/egui).

| Folder | What's inside |
| --- | --- |
| `src/airplay.rs` | AirPlay sessions: devices, PIN, approval, now playing, AirPlay video |
| `src/video.rs`, `src/vt.rs` | Video pipeline, hardware and software decoders |
| `src/audio.rs` | Audio decoding and mixing |
| `src/android.rs` | Android bridge over ADB |
| `src/recorder.rs` | MP4 recording |
| `src/ui.rs` | The window |
| `csrc/`, `vendor/uxplay/` | AirPlay protocol core |
| `scripts/` | Packaging for macOS (`.dmg`) and Linux (`.AppImage`) |

## Build from source

**macOS**

```bash
brew install rust openssl@3 libplist ffmpeg librsvg
cargo run --release
./scripts/package-macos.sh
```

The last command creates the `.dmg` in `dist/`.

**Linux (Debian/Ubuntu)**

```bash
sudo apt install build-essential pkg-config libssl-dev libplist-dev \
  libavahi-compat-libdnssd-dev libasound2-dev libxkbcommon-dev libgl1-mesa-dev \
  libavcodec-dev libswscale-dev
cargo run --release
```

**Linux (Arch, CachyOS)**

```bash
sudo pacman -S base-devel pkgconf openssl libplist avahi alsa-lib libxkbcommon mesa ffmpeg
cargo run --release
```

Releases are built by GitHub Actions (`.github/workflows/release.yml`) when a version tag is pushed.

**Troubleshooting:** open the **Log** panel in the app. Set `AIRPLAY_DEBUG=1` for protocol-level logs. The raw video of the last session is saved in the app's data folder (`~/Library/Application Support/blk-airserver/` on macOS), so a freeze can be replayed and diagnosed: `BLK_H264_SAMPLE=<file> cargo test --release -- --ignored replays_saved_session`. On Linux that folder is `~/.local/share/blk-airserver/`.

## Roadmap

- [ ] Signed and notarized macOS build (no right-click → Open)
- [ ] Intel Mac and Linux ARM builds
- [ ] Recording with sound
- [ ] H.265 (HEVC) mirroring
- [ ] Control an Android phone from the computer (mouse and keyboard)
- [ ] Panel screenshots and a demo video in this README

**Not planned:** Google Cast needs a Google-signed device certificate, and Miracast needs Wi-Fi Direct, which macOS doesn't provide.

## Credits and license

BLK AirServer is released under the **GPL-3.0-or-later** licence, because it includes the GPL-3.0 AirPlay core from [UxPlay](https://github.com/FDH2/UxPlay) (see `vendor/uxplay/LICENSE` and `vendor/uxplay/UPSTREAM`). Android support uses the [scrcpy](https://github.com/Genymobile/scrcpy) server, installed separately (Apache-2.0).

BLK AirServer is an independent project. It is not affiliated with, endorsed by or connected to App Dynamic ehf (makers of AirServer®) or Apple Inc. AirPlay is a trademark of Apple Inc.
