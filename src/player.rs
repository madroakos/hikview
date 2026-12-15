//! One camera: RTSP session -> depacketize/decrypt -> GPU window (or ffplay fallback) + audio.

use crate::aac::Config;
use crate::depack::{self, Depack};
use crate::net::{self, Login, Rtsp};
use crate::platform::{self, Aac, Audio, Sink};
use crate::settings;
use std::io::{ErrorKind, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// An outer window rect in the platform's own screen coordinates.
#[derive(Clone, Copy)]
pub struct Rect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

#[derive(Clone)]
pub struct Req {
    pub ip: String,
    pub ch: u32,
    pub sub: bool,
    pub audio: bool,
    pub on_top: bool,
    pub login: Login,
    pub title: String,
}

/// Appends to hikview.log in the HikView data folder (or the file HIKVIEW_LOG names).
pub fn log(msg: &str) {
    let path = std::env::var_os("HIKVIEW_LOG")
        .map(PathBuf::from)
        .or_else(|| {
            let dir = settings::dir()?;
            std::fs::create_dir_all(&dir).ok()?;
            Some(dir.join("hikview.log"))
        });
    let Some(path) = path else { return };
    if std::fs::metadata(&path).map_or(false, |m| m.len() > 1 << 20) {
        let _ = std::fs::remove_file(&path); // keep it small
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{msg}");
    }
}

// ───────────────────────────── a camera session ─────────────────────────────

/// Why a session ended: `retry` for network trouble worth reconnecting after.
struct Fail {
    msg: String,
    retry: bool,
}

fn retry(msg: impl Into<String>) -> Fail {
    let msg = msg.into();
    // a refused login won't fix itself; anything else on the wire might
    let retry = msg != net::ERR_BAD_LOGIN;
    Fail { msg, retry }
}

fn fatal(msg: impl Into<String>) -> Fail {
    Fail {
        msg: msg.into(),
        retry: false,
    }
}

enum AudioIn {
    G711 { alaw: bool, rate: u32 },
    Aac(Aac),
}

fn win_key(r: &Req) -> String {
    format!("win.{}.{}.{}", r.ip, r.ch, if r.sub { "sub" } else { "hd" })
}

/// Plays one camera until its window is closed. Reconnects on its own when the network or
/// device drops; `note` reports non-fatal problems (e.g. no audio).
pub fn play(r: &Req, note: &dyn Fn(String)) -> Result<(), String> {
    platform::session_init();
    let mut out: Option<(Sink, bool)> = None; // the window (or ffplay) and its codec, kept across reconnects
    let mut rect = settings::get(&win_key(r)).and_then(|v| {
        let n: Vec<i32> = v.split(' ').filter_map(|x| x.parse().ok()).collect();
        (n.len() == 4).then(|| Rect {
            left: n[0],
            top: n[1],
            right: n[2],
            bottom: n[3],
        })
    });
    let (mut wait, mut first) = (2, true);
    let result = loop {
        let started = Instant::now();
        let res = session(r, &mut out, &mut rect, first, note);
        first = false;
        let f = match res {
            Ok(()) => break Ok(()),
            Err(f) => f,
        };
        let Some((sink, _)) = out.as_mut() else {
            break Err(f.msg);
        }; // never got going: just report
        if !f.retry {
            break Err(f.msg);
        }
        if started.elapsed() > Duration::from_secs(60) {
            wait = 2; // it had been running fine: start the backoff over
        }
        log(&format!("{}: {}; reconnecting in {wait} s", r.title, f.msg));
        sink.set_title(&format!("{} - reconnecting…", r.title));
        let until = Instant::now() + Duration::from_secs(wait);
        let mut closed = false;
        while Instant::now() < until {
            if !sink.alive() {
                closed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if closed {
            break Ok(());
        }
        wait = (wait * 2).min(30);
    };
    if let Some(p) = rect {
        settings::set(
            &win_key(r),
            &format!("{} {} {} {}", p.left, p.top, p.right, p.bottom),
        );
    }
    result
}

fn session(
    r: &Req,
    out: &mut Option<(Sink, bool)>,
    rect: &mut Option<Rect>,
    first: bool,
    note: &dyn Fn(String),
) -> Result<(), Fail> {
    let path = format!(
        "/Streaming/Channels/{}",
        r.ch * 100 + if r.sub { 2 } else { 1 }
    );
    let mut s = Rtsp::connect(&r.ip, &path, &r.login).map_err(retry)?;
    let base = s.base.clone();
    s.request("OPTIONS", &base, &[]).map_err(retry)?;
    let d = s
        .request("DESCRIBE", &base, &["Accept: application/sdp"])
        .map_err(retry)?;
    let (v, a) = net::parse_sdp(&String::from_utf8_lossy(&d.body), &base);
    let v = v
        .filter(|v| !v.control.is_empty())
        .ok_or_else(|| fatal("no video on this channel"))?;
    let h265 = match v.codec.as_str() {
        "H264" => false,
        "H265" => true,
        c => return Err(fatal(format!("video codec {c} is not supported"))),
    };
    let setup = s
        .request(
            "SETUP",
            &v.control,
            &["Transport: RTP/AVP/TCP;unicast;interleaved=0-1"],
        )
        .map_err(retry)?;
    s.session = setup
        .get("Session")
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();

    let mut ain = None;
    if r.audio {
        let say = |m: String| {
            if first {
                note(format!("{}: {m}", r.title))
            }
        };
        match &a {
            Some(a)
                if !a.control.is_empty()
                    && matches!(a.codec.as_str(), "PCMU" | "PCMA" | "MPEG4-GENERIC") =>
            {
                let dec = if a.codec == "MPEG4-GENERIC" {
                    Config::from_track(a).and_then(Aac::new).map(AudioIn::Aac)
                } else {
                    Ok(AudioIn::G711 {
                        alaw: a.codec == "PCMA",
                        rate: a.rate.max(8000),
                    })
                };
                match dec.and_then(|d| {
                    s.request(
                        "SETUP",
                        &a.control,
                        &["Transport: RTP/AVP/TCP;unicast;interleaved=2-3"],
                    )
                    .map(|_| d)
                }) {
                    Ok(d) => ain = Some(d),
                    Err(e) => say(format!("no audio ({e})")),
                }
            }
            Some(a) if !a.control.is_empty() => say(format!(
                "audio codec {} is not supported; set the camera's audio to G.711 or AAC.",
                a.codec
            )),
            _ => {
                say("this channel has no audio (enable it in the camera's video settings).".into())
            }
        }
    }
    s.request("PLAY", &base, &[]).map_err(retry)?;

    // e.g. "101 - 192.168.1.64 · H.264 · HD"
    let shown = format!(
        "{} · {} · {}",
        r.title,
        if h265 { "H.265" } else { "H.264" },
        if r.sub { "SD" } else { "HD" }
    );
    if out.as_ref().is_some_and(|(_, c)| *c != h265) {
        *out = None; // codec changed on the device: new decoder/window
    }
    if out.is_none() {
        let size = if r.sub { (800, 450) } else { (1280, 720) };
        *out = Some((
            Sink::open(h265, &shown, size, r.on_top, *rect).map_err(fatal)?,
            h265,
        ));
    }
    let (sink, _) = out.as_mut().unwrap();
    sink.begin(&shown);

    let mut dp = Depack::new(h265, &r.login.code);
    let mut acc = std::mem::take(&mut s.buf);
    let mut tmp = vec![0u8; 64 * 1024];
    let (mut vbuf, mut pcm) = (Vec::new(), Vec::<i16>::new());
    let mut speaker: Option<Audio> = None; // opened on the first samples, when the real rate is known
    s.sock
        .set_read_timeout(Some(Duration::from_millis(30)))
        .ok(); // short, so the window stays responsive
    let (mut last_data, mut last_ping, mut last_rect) =
        (Instant::now(), Instant::now(), Instant::now());

    let result = loop {
        if !sink.alive() {
            break Ok(()); // window closed
        }
        if last_rect.elapsed() > Duration::from_secs(1) {
            *rect = sink.rect().or(*rect);
            last_rect = Instant::now();
        }
        // interleaved frames: '$' channel len16 payload
        let mut i = 0;
        while i + 4 <= acc.len() {
            if acc[i] != b'$' {
                i += 1; // resync (also skips keepalive replies)
                continue;
            }
            let len = u16::from_be_bytes([acc[i + 2], acc[i + 3]]) as usize;
            if i + 4 + len > acc.len() {
                break;
            }
            let ch = acc[i + 1];
            let pkt = &mut acc[i + 4..i + 4 + len];
            i += 4 + len;
            let Some(depack::Rtp {
                payload: range,
                ext,
                at,
            }) = depack::parse_rtp(pkt)
            else {
                continue;
            };
            let payload = &mut pkt[range];
            match ch {
                0 => {
                    vbuf.clear();
                    dp.feed(&mut vbuf, payload, ext);
                    if dp.err.is_some() {
                        break;
                    }
                    sink.video(&vbuf, at).map_err(fatal)?;
                }
                2 => {
                    pcm.clear();
                    let rate = match ain.as_mut() {
                        Some(AudioIn::G711 { alaw, rate }) => {
                            pcm.extend(payload.iter().map(|&b| {
                                if *alaw {
                                    depack::alaw(b)
                                } else {
                                    depack::ulaw(b)
                                }
                            }));
                            *rate
                        }
                        Some(AudioIn::Aac(dec)) => {
                            dec.feed(payload, &mut pcm);
                            dec.rate
                        }
                        None => continue,
                    };
                    if pcm.is_empty() {
                        continue;
                    }
                    if speaker.is_none() {
                        match Audio::new(rate) {
                            Ok(a) => speaker = Some(a),
                            Err(e) => {
                                note(format!("{}: no audio ({e})", r.title));
                                ain = None;
                                continue;
                            }
                        }
                    }
                    speaker.as_ref().unwrap().play(&pcm);
                }
                _ => {}
            }
        }
        acc.drain(..i);
        if let Some(e) = dp.err {
            break Err(fatal(e));
        }
        if last_ping.elapsed() > Duration::from_secs(25) {
            let _ = s.send("GET_PARAMETER", &base, &[]); // keeps the RTSP session from timing out
            last_ping = Instant::now();
        }
        match s.sock.read(&mut tmp) {
            Ok(0) => break Err(retry("the camera closed the stream")),
            Ok(n) => {
                acc.extend_from_slice(&tmp[..n]);
                last_data = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if last_data.elapsed() > Duration::from_secs(10) {
                    break Err(retry("no data for 10 s"));
                }
            }
            Err(e) => break Err(retry(format!("connection lost: {e}"))),
        }
    };
    let _ = s.send("TEARDOWN", &base, &[]);
    log(&format!(
        "{}: {path} {} calibrated={} key={}",
        r.title,
        v.codec,
        dp.calibrated(),
        dp.key_info()
    ));
    if !dp.calibrated() {
        log(&format!("  first NALs:\n  {}", dp.trace.join("\n  ")));
    }
    if let Some(frames) = sink.frames() {
        log(&format!(
            "{}: {} frames shown on the GPU so far",
            r.title, frames
        ));
    }
    result
}

/// Developer check: plays a raw .h264/.h265 file through the same output path.
pub fn play_file(path: &str) -> Result<String, String> {
    platform::session_init();
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let h265 = path.ends_with(".h265") || path.ends_with(".hevc");
    let mut sink = Sink::open(h265, "HikView test", (800, 450), false, None)?;
    let units = depack::split_annexb(&data);
    let last = units.len().saturating_sub(1);
    let mut nals = 0;
    for (seq, nal) in units.iter().enumerate() {
        if !sink.alive() {
            break;
        }
        // raw files carry no RTP header: number the units, keep one timestamp, and mark only the end
        let at = depack::Packet {
            seq: seq as u16,
            ts: 0,
            marker: seq == last,
        };
        sink.video(nal, at)?;
        nals += 1;
        std::thread::sleep(Duration::from_millis(8));
    }
    std::thread::sleep(Duration::from_millis(500));
    sink.alive();
    Ok(match sink.frames() {
        Some(frames) => format!("native GPU path: {nals} NAL units fed, {frames} frames shown"),
        None => format!("ffplay fallback: {nals} NAL units fed"),
    })
}
