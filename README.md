# HikView

A tiny viewer for Hikvision DVRs, NVRs and IP cameras on your local network, for
Windows and macOS.
It finds the devices, lists their cameras and plays any of them live, with or without
audio. It's built to stay out of the way. On Windows it is a ~450 KB exe with video
decoded and scaled on the GPU: a 1080p stream costs about 2% of one CPU core, so it can
run next to a game. (Those numbers are Windows measurements. macOS has not been measured
yet.)

> Not affiliated with or endorsed by Hikvision. "Hikvision" is a trademark of its owner
> and is used here only to say which devices this tool works with.

## Screenshots

| Find devices and cameras | Live view (title shows codec and stream) |
|---|---|
| ![HikView main window](docs/main-window.png) | ![HikView video window](docs/video-window.png) |

<sub>Windows screenshots. Addresses, serial number and the camera picture are blurred for privacy.</sub>

## Features

- **Finds devices** with Hikvision's SADP discovery (multicast, same subnet). You can also type an IP.
- **Lists cameras** through ISAPI, with signal / online status.
- **Plays live** over RTSP (TCP): one window per camera, main or sub stream, optional always-on-top.
  Double-click toggles maximize, and Esc closes the window.
- **Audio** in G.711 µ-law / A-law or AAC, decoded by Windows or macOS itself.
- **Reconnects on its own** if the network or the device drops: the window stays open, shows
  "reconnecting…" and picks the stream back up (retrying after 2 s, then up to every 30 s).
- **Remembers** the last device (it reconnects at start if its login is saved), your HD /
  always-on-top choices and each camera window's position and size
  (`%APPDATA%\HikView\settings.txt` on Windows, `~/Library/Application Support/HikView/settings.txt` on macOS).
- **Encrypted streams** ("stream encryption" with the device verification code) are decrypted.
  The key format is detected automatically.
- **Saved logins** stay private: Windows encrypts them with DPAPI, macOS keeps them in the
  login Keychain under "HikView". On either platform, only your account on this computer can read them.

## How video is played

**Windows**

1. **Windows' own decoder** (Media Foundation, DXVA on the GPU) → D3D11 video processor → window.
   No extra files needed.
   - **H.264**: works on every Windows 10/11 PC.
   - **H.265/HEVC**: needs Microsoft's **HEVC Video Extensions** from the Microsoft Store.
2. **Fallback: `ffplay.exe`.** If Windows can't decode a stream, because there's no HEVC
   extension or no GPU video support, HikView pipes that stream to `ffplay.exe`. It looks
   next to `hikview.exe` first, then on `PATH`. Get it from an FFmpeg build such as
   https://www.gyan.dev/ffmpeg/builds/ (FFmpeg is LGPL/GPL and is not bundled here).
3. With neither, HikView offers to **switch that camera's stream to H.264 on the device**
   (one click, through ISAPI; it then plays natively everywhere), or opens the Store page for
   HEVC Video Extensions.

**Tip** (Windows): set your cameras to **H.264** in the device's web page or the iVMS app for the
lightest, extension-free playback.

**macOS**

Apple's own decoder plays both **H.264** and **H.265/HEVC**, and HikView renders its output
straight into the window. No extension, no fallback player, and no need to change the
camera's codec.

## Using it

1. Run HikView (`hikview.exe`, or HikView.app on macOS). It scans automatically; click **Scan** to scan again.
2. Select a device and click **Connect…** (or double-click it). Enter the username and password,
   plus the **verification code** if stream encryption is on. The code is the 6 capital letters
   on the device label.
3. Select a camera and click **Play** or **Play with audio** (double-click plays without audio).

When something fails, details are written to `%APPDATA%\HikView\hikview.log` on Windows and
`~/Library/Application Support/HikView/hikview.log` on macOS.

## Installing on a Mac

The build produces `target/HikView-macOS.zip` with the app inside (see
[Building](#building)). To install it:

1. Unzip it and drag **HikView.app** into your Applications folder.
2. Open it. If macOS says it could not verify the app, because it was built on another
   machine and is not notarized, click Done and approve it once under System Settings >
   Privacy & Security > **Open Anyway**.
3. Allow **Local Network** access when macOS asks. Without it macOS blocks HikView from
   finding and reaching your devices. You can change it later under System Settings >
   Privacy & Security > Local Network.

The signature is ad hoc, so to macOS every new build is a different app: after an update it
can ask for Local Network access again, and for permission to read a login that the previous
build saved in the Keychain.

## Building

The AAC test needs a sample: set `HIKVIEW_AAC_TEST` to an ADTS `.aac` file (e.g. made with
`ffmpeg -f lavfi -i sine -t 2 -c:a aac -f adts t.aac`), otherwise it is skipped.

### Windows

Requires Rust (stable, edition 2024) and the MSVC toolchain.

```
cargo build --release
```

The exe is `target\release\hikview.exe`; the icon and manifest are embedded at build time
(`res/`).

### macOS

Requires Rust and the Xcode command line tools (`xcode-select --install`) on a Mac.

```
rustup target add aarch64-apple-darwin x86_64-apple-darwin
scripts/bundle-macos.sh
```

The script builds both architectures with macOS 14 as the minimum, joins them with `lipo`,
builds the app icon from `logo/hikview-256.png`, signs the bundle ad hoc, verifies the
signature and the Info.plist, and writes `target/HikView.app` and
`target/HikView-macOS.zip`. It can be run again after a change; it rebuilds the bundle from
scratch. `scripts/bundle-macos.sh --native` builds only this Mac's architecture and skips
`lipo`.

### Tests

The shared protocol code is tested on Linux (and macOS) with:

```
cargo test --locked
```

Two optional test groups need an environment variable:

- `HIKVIEW_AAC_TEST`, set to an ADTS `.aac` file, enables the AAC tests.
- `HIKVIEW_KEYCHAIN_TEST=1` (macOS only) lets the store test touch the real login Keychain;
  it cleans up after itself.

### Developer check without a camera

`hikview.exe --play-file clip.h264` (on macOS: `HikView.app/Contents/MacOS/hikview
--play-file clip.h264`) plays a raw Annex-B file through the same output path. The result
goes to the log.

## Layout

| File | What it does |
|---|---|
| `src/net.rs` | SADP discovery, RTSP + digest auth, SDP, ISAPI camera list |
| `src/depack.rs` | RTP → H.264/H.265 NAL units, stream decryption, G.711 |
| `src/frames.rs` | NAL units → whole pictures, parameter sets, loss recovery |
| `src/aac.rs` | AAC over RTP (RFC 3640) splitting and config |
| `src/settings.rs` | Remembered options and window positions |
| `src/player.rs` | One camera session |
| `src/windows/video.rs` | Media Foundation decoder + D3D11 rendering |
| `src/windows/audio.rs` | WASAPI output |
| `src/windows/aac.rs` | AAC through Windows' AAC decoder |
| `src/windows/sink.rs` | Camera output window; ffplay fallback |
| `src/windows/store.rs` | DPAPI-protected saved logins |
| `src/windows/gui.rs` | The main window (native-windows-gui) |
| `src/macos/video.rs` | Sample buffers into AVSampleBufferDisplayLayer |
| `src/macos/audio.rs` | AudioQueue output |
| `src/macos/aac.rs` | AAC through macOS' AAC decoder |
| `src/macos/window.rs` | Camera windows and the main-thread registry |
| `src/macos/sink.rs` | Camera output window |
| `src/macos/store.rs` | Saved logins in the login Keychain |
| `src/macos/gui.rs` | The main window (AppKit) |
| `res/` | Windows icon + manifest (`hikview.rc`), macOS `Info.plist` |
| `scripts/bundle-macos.sh` | Builds `HikView.app` and the install zip |

## License

MIT, see [LICENSE](LICENSE).
