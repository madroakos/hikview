//! One camera: RTSP session -> depacketize/decrypt -> GPU window (or ffplay fallback) + audio.

use crate::aac::Aac;
use crate::audio::Audio;
use crate::depack::{self, Depack};
use crate::lav::LavVideo;
use crate::net::{self, Login, Rtsp};
use crate::pacer::{self, Pacer};
use crate::settings;
use crate::video::{self, Video};
use std::io::{ErrorKind, Read, Write};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::GetCurrentProcess;
use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};

/// H.265 with no usable playback backend: the GUI offers fixes.
pub const ERR_NO_HEVC: &str = "This camera sends H.265, which this PC can't decode.";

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

/// Appends to %APPDATA%\HikView\hikview.log (or the file HIKVIEW_LOG names).
pub fn log(msg: &str) {
    let path = std::env::var_os("HIKVIEW_LOG")
        .map(PathBuf::from)
        .or_else(|| {
            let dir = PathBuf::from(std::env::var_os("APPDATA")?).join("HikView");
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

/// Puts this process in a job that kills child processes (ffplay fallbacks) when HikView exits.
pub fn init_job() {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else {
            return;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as _,
            size_of_val(&info) as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        // the handle stays open for the life of the process on purpose
    }
}

fn com_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

// ───────────────────────────── output: native window or ffplay ─────────────────────────────

enum Sink {
    Native(HWND, WindowDecoder),
    Ffplay(Child),
}

enum WindowDecoder {
    MediaFoundation(Video),
    Lav(LavVideo),
}

impl Sink {
    fn alive(&mut self) -> bool {
        match self {
            Sink::Native(h, WindowDecoder::Lav(v)) => {
                let alive = video::pump(*h);
                if alive {
                    v.resize(*h);
                }
                alive
            }
            Sink::Native(h, _) => video::pump(*h),
            Sink::Ffplay(c) => matches!(c.try_wait(), Ok(None)),
        }
    }

    fn video(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Sink::Native(_, WindowDecoder::MediaFoundation(v)) => v.decode(data),
            Sink::Native(_, WindowDecoder::Lav(v)) => v.decode(data),
            Sink::Ffplay(c) => c
                .stdin
                .as_mut()
                .unwrap()
                .write_all(data)
                .map_err(|_| "player closed".into()),
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        match self {
            Sink::Native(h, _) => video::close_window(*h),
            Sink::Ffplay(c) => {
                let _ = c.kill();
            }
        }
    }
}

/// ffplay.exe next to hikview.exe, else on PATH.
pub fn ffplay_path() -> Option<PathBuf> {
    let local = std::env::current_exe().ok()?.with_file_name("ffplay.exe");
    if local.exists() {
        return Some(local);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("ffplay.exe"))
        .find(|p| p.exists())
}

fn fallback(
    h265: bool,
    title: &str,
    on_top: bool,
    size: (i32, i32),
    pos: Option<RECT>,
    why: &str,
) -> Result<Sink, String> {
    let Some(exe) = ffplay_path() else {
        if h265 {
            return Err(ERR_NO_HEVC.into());
        }
        return Err(format!(
            "Windows can't play this H.264 stream ({why}). Put ffplay.exe next to hikview.exe to play it with FFmpeg instead."
        ));
    };
    log(&format!("{title}: falling back to ffplay ({why})"));
    // same window size/place as the native window; otherwise ffplay opens at the video's own size,
    // which for HD can be larger than the screen (title bar off-screen). ffplay's frame adds
    // 16 px of width and 39 px of height over the video size.
    let outer = pos.unwrap_or_else(|| {
        let (w, h) = (size.0 + 16, size.1 + 39);
        let (left, top) = unsafe {
            (
                (GetSystemMetrics(SM_CXSCREEN) - w) / 2,
                (GetSystemMetrics(SM_CYSCREEN) - h) / 2,
            )
        };
        RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    });
    let outer = video::free_spot(outer, None);
    let geo: Vec<String> = [
        ("-x", (outer.right - outer.left - 16).max(160)),
        ("-y", (outer.bottom - outer.top - 39).max(120)),
        ("-left", outer.left + 8),
        ("-top", outer.top + 31),
    ]
    .into_iter()
    .flat_map(|(k, v)| [k.to_string(), v.to_string()])
    .collect();
    let ff_title = format!("{title} (ffplay)");
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "quiet",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-framedrop",
        "-autoexit",
        "-window_title",
        &ff_title,
    ];
    args.extend(geo.iter().map(String::as_str));
    if on_top {
        args.push("-alwaysontop");
    }
    // -framerate 60: raw streams carry no timestamps; a high nominal rate shows each frame on arrival
    args.extend([
        "-f",
        if h265 { "hevc" } else { "h264" },
        "-framerate",
        "60",
        "-i",
        "pipe:0",
    ]);
    Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000 | 0x0000_4000) // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        .spawn()
        .map(Sink::Ffplay)
        .map_err(|e| format!("could not start ffplay: {e}"))
}

fn open_sink(
    h265: bool,
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<RECT>,
) -> Result<Sink, String> {
    let why = if video::find_decoder(h265).is_none() {
        "no Media Foundation decoder available".to_string()
    } else {
        let hwnd = video::create_window(title, size.0, size.1, on_top, pos)?;
        match Video::new(hwnd, h265) {
            Ok(v) => return Ok(Sink::Native(hwnd, WindowDecoder::MediaFoundation(v))),
            Err(e) => {
                video::close_window(hwnd);
                e
            }
        }
    };
    fallback_from_media_foundation(h265, title, size, on_top, pos, &why)
}

fn fallback_from_media_foundation(
    h265: bool,
    title: &str,
    size: (i32, i32),
    on_top: bool,
    pos: Option<RECT>,
    why: &str,
) -> Result<Sink, String> {
    if h265 {
        match video::create_window(title, size.0, size.1, on_top, pos) {
            Ok(hwnd) => match LavVideo::new(hwnd) {
                Ok(v) => {
                    log(&format!(
                        "{title}: using LAV Video Decoder (DirectShow, {why})"
                    ));
                    return Ok(Sink::Native(hwnd, WindowDecoder::Lav(v)));
                }
                Err(e) => {
                    video::close_window(hwnd);
                    log(&format!("{title}: LAV Video Decoder unavailable ({e})"));
                }
            },
            Err(e) => {
                log(&format!(
                    "{title}: could not open the DirectShow window ({e})"
                ));
            }
        }
    }
    fallback(h265, title, on_top, size, pos, why)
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
    com_init();
    video::mf_startup();
    let mut out: Option<(Sink, bool)> = None; // the window (or ffplay) and its codec, kept across reconnects
    let mut rect = settings::get(&win_key(r)).and_then(|v| {
        let n: Vec<i32> = v.split(' ').filter_map(|x| x.parse().ok()).collect();
        (n.len() == 4).then(|| RECT {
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
        if let Sink::Native(h, _) = sink {
            video::set_title(*h, &format!("{} - reconnecting…", r.title));
        }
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
    rect: &mut Option<RECT>,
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
                    Aac::new(a).map(AudioIn::Aac)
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
    if let Some((Sink::Native(_, WindowDecoder::Lav(v)), _)) = out {
        v.reset_stream();
    }
    if out.is_none() {
        let size = if r.sub { (800, 450) } else { (1280, 720) };
        *out = Some((
            open_sink(h265, &shown, size, r.on_top, *rect).map_err(fatal)?,
            h265,
        ));
    }
    let (sink, _) = out.as_mut().unwrap();
    if let Sink::Native(h, _) = sink {
        video::set_title(*h, &shown);
    }

    // frames and audio wait out a fixed buffer, then go out on the camera's own timestamps
    let mut video_q = Pacer::<Vec<u8>>::new(90_000);
    let mut audio_q = Pacer::<Vec<u8>>::new(a.as_ref().map_or(8000, |a| a.rate.max(8000)));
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
    let mut worst_video = Duration::ZERO;

    let result = loop {
        if !sink.alive() {
            break Ok(()); // window closed
        }
        if last_rect.elapsed() > Duration::from_secs(1) {
            if let Sink::Native(h, _) = sink {
                *rect = video::normal_rect(*h).or(*rect);
            }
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
            let Some((range, ts, enc)) = depack::parse_rtp(pkt) else {
                continue;
            };
            let payload = &mut pkt[range];
            let now = Instant::now();
            match ch {
                0 => {
                    vbuf.clear();
                    dp.feed(&mut vbuf, payload, enc);
                    if dp.err.is_some() {
                        break;
                    }
                    if !vbuf.is_empty() {
                        video_q.push(ts, now, std::mem::take(&mut vbuf));
                    }
                }
                2 => {
                    if ain.is_some() {
                        audio_q.push(ts, now, payload.to_vec());
                    }
                }
                _ => {}
            }
        }
        acc.drain(..i);
        if let Some(e) = dp.err {
            break Err(fatal(e));
        }
        // show and play everything that has come due
        let now = Instant::now();
        while let Some(f) = video_q.pop_due(now) {
            let t0 = Instant::now();
            let res = sink.video(&f);
            worst_video = worst_video.max(t0.elapsed());
            if let Err(e) = res {
                if !sink.alive() {
                    break; // the user closed ffplay between checks
                }
                // the new window takes this one's place, so free the place first
                if let Sink::Native(h, _) = sink {
                    video::close_window(*h);
                }
                let size = if r.sub { (800, 450) } else { (1280, 720) };
                *sink = match sink {
                    Sink::Native(_, WindowDecoder::MediaFoundation(_)) => {
                        fallback_from_media_foundation(h265, &shown, size, r.on_top, *rect, &e)
                    }
                    Sink::Native(_, WindowDecoder::Lav(_)) => {
                        fallback(h265, &shown, r.on_top, size, *rect, &e)
                    }
                    Sink::Ffplay(_) => return Err(fatal(e)),
                }
                .map_err(fatal)?;
            }
        }
        while let Some(ap) = audio_q.pop_due(now) {
            pcm.clear();
            let rate = match ain.as_mut() {
                Some(AudioIn::G711 { alaw, rate }) => {
                    pcm.extend(ap.iter().map(|&b| {
                        if *alaw {
                            depack::alaw(b)
                        } else {
                            depack::ulaw(b)
                        }
                    }));
                    *rate
                }
                Some(AudioIn::Aac(dec)) => {
                    dec.feed(&ap, &mut pcm);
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
        if last_ping.elapsed() > Duration::from_secs(25) {
            let _ = s.send("GET_PARAMETER", &base, &[]); // keeps the RTSP session from timing out
            last_ping = Instant::now();
        }
        // With nothing queued, keep the blocking read (its 30 ms timeout keeps the window
        // responsive). With something queued, poll without blocking and sleep until the
        // next due item, so items go out on time.
        let next = video_q
            .next_due()
            .into_iter()
            .chain(audio_q.next_due())
            .min();
        if next.is_some() {
            s.sock.set_nonblocking(true).ok();
        }
        let got = s.sock.read(&mut tmp);
        if next.is_some() {
            s.sock.set_nonblocking(false).ok(); // writes stay blocking
        }
        match got {
            Ok(0) => break Err(retry("the camera closed the stream")),
            Ok(n) => {
                acc.extend_from_slice(&tmp[..n]);
                last_data = Instant::now();
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if last_data.elapsed() > Duration::from_secs(10) {
                    break Err(retry("no data for 10 s"));
                }
                if let Some(due) = next {
                    let wait = due.saturating_duration_since(Instant::now());
                    std::thread::sleep(wait.min(Duration::from_millis(10)));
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
    if let Sink::Native(_, WindowDecoder::MediaFoundation(v)) = sink {
        log(&format!(
            "{}: {} frames shown on the GPU so far",
            r.title, v.frames
        ));
    }
    log(&format!(
        "{}: {}/{} video packets arrived more than {} ms late; slowest decode and draw {} ms",
        r.title,
        video_q.late,
        video_q.pushed,
        pacer::DELAY.as_millis(),
        worst_video.as_millis()
    ));
    result
}

/// Developer check: plays a raw .h264/.h265 file through the same output path.
pub fn play_file(path: &str) -> Result<String, String> {
    com_init();
    video::mf_startup();
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let h265 = path.ends_with(".h265") || path.ends_with(".hevc");
    let mut sink = open_sink(h265, "HikView test", (800, 450), false, None)?;
    let mut nals = 0;
    for nal in depack::annex_b_units(&data) {
        if !sink.alive() {
            break;
        }
        sink.video(nal)?;
        nals += 1;
        std::thread::sleep(Duration::from_millis(8));
    }
    if let Sink::Native(_, WindowDecoder::Lav(v)) = &sink {
        v.finish()?;
    }
    std::thread::sleep(Duration::from_millis(500));
    sink.alive();
    Ok(match &sink {
        Sink::Native(_, WindowDecoder::MediaFoundation(v)) => format!(
            "native GPU path: {nals} NAL units fed, {} frames shown",
            v.frames
        ),
        Sink::Native(_, WindowDecoder::Lav(_)) => {
            format!("LAV Video Decoder (DirectShow): {nals} NAL units fed")
        }
        Sink::Ffplay(_) => format!("ffplay fallback: {nals} NAL units fed"),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn split_annexb_keeps_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        let n: Vec<_> = crate::depack::annex_b_units(&d).collect();
        assert_eq!(n, vec![&d[0..6], &d[6..11], &d[11..]]);
    }
}
