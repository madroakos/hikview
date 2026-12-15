# HikView

A tiny Windows viewer for Hikvision DVRs, NVRs and IP cameras on your local network.
It finds the devices, lists their cameras and plays any of them live, with or without
audio. It's built to stay out of the way: a ~450 KB exe with video decoded and scaled on the GPU: a
1080p stream costs about 2% of one CPU core, so it can run next to a game.

> Not affiliated with or endorsed by Hikvision. "Hikvision" is a trademark of its owner
> and is used here only to say which devices this tool works with.

## Screenshots

| Find devices and cameras | Live view (title shows codec and stream) |
|---|---|
| ![HikView main window](docs/main-window.png) | ![HikView video window](docs/video-window.png) |

<sub>Addresses, serial number and the camera picture are blurred for privacy.</sub>

## Features

- **Finds devices** with Hikvision's SADP discovery (multicast, same subnet). You can also type an IP.
- **Lists cameras** through ISAPI, with signal / online status.
- **Plays live** over RTSP (TCP): one window per camera, main or sub stream, optional always-on-top.
  Double-click toggles maximize, and Esc closes the window.
- **Audio** in G.711 µ-law / A-law or AAC, decoded by Windows itself.
- **Reconnects on its own** if the network or the device drops: the window stays open, shows
  "reconnecting…" and picks the stream back up (retrying after 2 s, then up to every 30 s).
- **Remembers** the last device (it reconnects at start if its login is saved), your HD /
  always-on-top choices and each camera window's position and size (`%APPDATA%\HikView\settings.txt`).
- **Encrypted streams** ("stream encryption" with the device verification code) are decrypted.
  The key format is detected automatically.
- **Saved logins** are encrypted with Windows DPAPI, so only your Windows account on this PC can read them.

## How video is played

1. **Windows' own decoder** (Media Foundation, DXVA on the GPU) → D3D11 video processor → window.
   No extra files needed.
   - **H.264**: works on every Windows 10/11 PC.
   - **H.265/HEVC**: needs Microsoft's **HEVC Video Extensions** from the Microsoft Store.
2. **H.265 fallback: LAV Video Decoder.** If the Media Foundation path fails, HikView
   tries the installed 64-bit DirectShow decoder from K-Lite or LAV Filters. This also
   works in a CrossOver bottle with the 64-bit filter registered. The playback log
   identifies the LAV path.
3. **Fallback: `ffplay.exe`.** If neither decoder path can play the stream, HikView
   pipes it to `ffplay.exe`. It looks
   next to `hikview.exe` first, then on `PATH`. Get it from an FFmpeg build such as
   https://www.gyan.dev/ffmpeg/builds/ (FFmpeg is LGPL/GPL and is not bundled here).
4. With no available decoder, HikView offers to **switch that camera's stream to H.264 on the device**
   (one click, through ISAPI; it then plays natively everywhere), or opens the Store page for
   HEVC Video Extensions.

Frames are shown on the camera's own timestamps, held in a 200 ms buffer, so uneven
network delivery doesn't stutter the picture.

**Tip:** set your cameras to **H.264** in the device's web page or the iVMS app for the
lightest, extension-free playback.

## Using it

1. Run `hikview.exe`. It scans automatically; click **Scan** to scan again.
2. Select a device and click **Connect…** (or double-click it). Enter the username and password,
   plus the **verification code** if stream encryption is on. The code is the 6 capital letters
   on the device label.
3. Select a camera and click **Play** or **Play with audio** (double-click plays without audio).

When something fails, details are written to `%APPDATA%\HikView\hikview.log`.

## Building

The AAC test needs a sample: set `HIKVIEW_AAC_TEST` to an ADTS `.aac` file (e.g. made with
`ffmpeg -f lavfi -i sine -t 2 -c:a aac -f adts t.aac`), otherwise it is skipped.

Requires Rust (stable, edition 2024) and the MSVC toolchain on Windows.

```
cargo build --release
```

The exe is `target\release\hikview.exe`; the icon and manifest are embedded at build time
(`res/`). Run the tests with `cargo test`.

Developer check without a camera: `hikview.exe --play-file testdata/320x240.h265` or
`hikview.exe --play-file clip.h264` plays a raw Annex-B file through the same output
path. The result goes to the log.

## Layout

| File | What it does |
|---|---|
| `src/net.rs` | SADP discovery, RTSP + digest auth, SDP, ISAPI camera list |
| `src/depack.rs` | RTP → H.264/H.265 NAL units, stream decryption, G.711 |
| `src/video.rs` | Media Foundation decoder + D3D11 rendering |
| `src/lav.rs` | H.265 fallback using the installed LAV DirectShow decoder |
| `src/audio.rs` | WASAPI output |
| `src/aac.rs` | AAC over RTP (RFC 3640) through Windows' AAC decoder |
| `src/settings.rs` | Remembered options and window positions |
| `src/player.rs` | One camera session; ffplay fallback |
| `src/pacer.rs` | Playout buffer: frames and audio on the camera's timestamps |
| `src/store.rs` | DPAPI-protected saved logins |
| `src/gui.rs` | The window (native-windows-gui) |

## License

MIT, see [LICENSE](LICENSE).
