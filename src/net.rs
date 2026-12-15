//! LAN discovery (Hikvision SADP), Digest auth, RTSP over TCP, SDP, and ISAPI over HTTP.

use md5::{Digest as _, Md5};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::time::{Duration, Instant};

pub type Result<T> = std::result::Result<T, String>;

pub const ERR_BAD_LOGIN: &str = "Wrong username or password.";

#[derive(Clone, Default)]
pub struct Login {
    pub user: String,
    pub pass: String,
    pub code: String,
}

// ───────────────────────────── tiny XML helpers (SADP / ISAPI are flat) ─────────────────────────────

/// Text of the first `<name>…</name>` in `s`.
pub fn tag<'a>(s: &'a str, name: &str) -> Option<&'a str> {
    let open = format!("<{name}>");
    let i = s.find(&open)? + open.len();
    let j = s[i..].find(&format!("</{name}>"))?;
    Some(s[i..i + j].trim())
}

/// Every `<name …>…</name>` block in `s`.
pub fn blocks<'a>(s: &'a str, name: &str) -> Vec<&'a str> {
    let (open, close) = (format!("<{name}"), format!("</{name}>"));
    let mut out = vec![];
    let mut rest = s;
    while let Some(i) = rest.find(&open) {
        let after = &rest[i + open.len()..];
        if !after.starts_with(['>', ' ']) {
            rest = after; // e.g. <StreamingChannelList> when looking for <StreamingChannel>
            continue;
        }
        let Some(j) = after.find(&close) else { break };
        out.push(&after[..j]);
        rest = &after[j + close.len()..];
    }
    out
}

fn num(s: Option<&str>) -> u32 {
    s.and_then(|v| v.parse().ok()).unwrap_or(0)
}

// ───────────────────────────── discovery ─────────────────────────────

#[derive(Clone, Default)]
pub struct Device {
    pub ip: String,
    pub model: String,
    pub serial: String,
    pub http_port: u16,
    pub channels: u32,
}

const SADP: Ipv4Addr = Ipv4Addr::new(239, 255, 255, 250);
const SADP_PORT: u16 = 37020;

pub fn parse_probe_match(s: &str) -> Option<Device> {
    if !s.contains("<ProbeMatch") {
        return None; // e.g. our own probe echoed back
    }
    let ip = tag(s, "IPv4Address")?.to_string();
    Some(Device {
        ip,
        model: tag(s, "DeviceDescription").unwrap_or("").into(),
        serial: tag(s, "DeviceSN").unwrap_or("").into(),
        http_port: match num(tag(s, "HttpPort")) {
            0 => 80,
            p => p as u16,
        },
        channels: (num(tag(s, "AnalogChannelNum")) + num(tag(s, "DigitalChannelNum"))).max(1),
    })
}

fn rand_hex(n: usize) -> String {
    // shortcut: time+address mixing, not cryptographic; only used for probe ids and Digest cnonce.
    let mut x = Instant::now().elapsed().as_nanos() as u64
        ^ std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos() as u64
        ^ (&n as *const usize as u64);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            format!("{:02x}", x as u8)
        })
        .collect()
}

/// The LAN address Windows would use for outside traffic (no packet is sent).
fn primary_ip() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("8.8.8.8:80").ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V4(a) => Some(*a.ip()),
        _ => None,
    }
}

pub fn discover(wait: Duration) -> Vec<Device> {
    let h = rand_hex(16).to_uppercase();
    let probe = format!(
        r#"<?xml version="1.0" encoding="utf-8"?><Probe><Uuid>{}-{}-{}-{}-{}</Uuid><Types>inquiry</Types></Probe>"#,
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    );
    let lan = primary_ip().unwrap_or(Ipv4Addr::UNSPECIFIED);
    let mut socks = vec![];
    // Replies go to the multicast group; also listen on the sending socket for unicast replies.
    if let Ok(m) = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, SADP_PORT)) {
        if m.join_multicast_v4(&SADP, &lan).is_ok() {
            socks.push(m);
        }
    }
    if let Ok(s) = UdpSocket::bind((lan, 0)) {
        for _ in 0..2 {
            let _ = s.send_to(probe.as_bytes(), (SADP, SADP_PORT)); // UDP: send twice
        }
        socks.push(s);
    }
    let mut found: HashMap<String, Device> = HashMap::new();
    let deadline = Instant::now() + wait;
    let mut buf = [0u8; 8192];
    for s in &socks {
        let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
    }
    while Instant::now() < deadline {
        for s in &socks {
            if let Ok((n, _)) = s.recv_from(&mut buf) {
                if let Some(d) = parse_probe_match(&String::from_utf8_lossy(&buf[..n])) {
                    found.insert(d.ip.clone(), d);
                }
            }
        }
    }
    let mut v: Vec<Device> = found.into_values().collect();
    v.sort_by_key(|d| d.ip.parse::<Ipv4Addr>().map(u32::from).unwrap_or(0));
    v
}

// ───────────────────────────── Digest auth ─────────────────────────────

pub fn md5hex(s: &str) -> String {
    Md5::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[derive(Default)]
pub struct DigestAuth {
    realm: String,
    nonce: String,
    qop: bool,
    opaque: String,
    nc: u32,
}

impl DigestAuth {
    pub fn parse<'a>(headers: impl IntoIterator<Item = &'a str>) -> Option<DigestAuth> {
        let v = headers
            .into_iter()
            .find(|v| v.trim_start().starts_with("Digest"))?;
        let mut d = DigestAuth::default();
        for part in split_params(&v.trim_start()[6..]) {
            let Some((k, val)) = part.split_once('=') else {
                continue;
            };
            let val = val.trim().trim_matches('"').to_string();
            match k.trim().to_ascii_lowercase().as_str() {
                "realm" => d.realm = val,
                "nonce" => d.nonce = val,
                "opaque" => d.opaque = val,
                "qop" => d.qop = val.contains("auth"),
                _ => {}
            }
        }
        Some(d)
    }

    pub fn header(&mut self, user: &str, pw: &str, method: &str, uri: &str) -> String {
        let ha1 = md5hex(&format!("{user}:{}:{pw}", self.realm));
        let ha2 = md5hex(&format!("{method}:{uri}"));
        let mut s = format!(
            r#"Digest username="{user}", realm="{}", nonce="{}", uri="{uri}""#,
            self.realm, self.nonce
        );
        if self.qop {
            self.nc += 1;
            let (nc, cnonce) = (format!("{:08x}", self.nc), rand_hex(8));
            let resp = md5hex(&format!("{ha1}:{}:{nc}:{cnonce}:auth:{ha2}", self.nonce));
            s += &format!(r#", qop=auth, nc={nc}, cnonce="{cnonce}", response="{resp}""#);
        } else {
            s += &format!(
                r#", response="{}""#,
                md5hex(&format!("{ha1}:{}:{ha2}", self.nonce))
            );
        }
        if !self.opaque.is_empty() {
            s += &format!(r#", opaque="{}""#, self.opaque);
        }
        s
    }
}

/// Splits `a="x, y", b=z` on commas outside quotes.
fn split_params(s: &str) -> Vec<&str> {
    let (mut out, mut start, mut q) = (vec![], 0, false);
    for (i, c) in s.char_indices() {
        match c {
            '"' => q = !q,
            ',' if !q => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}

// ───────────────────────────── response parsing (RTSP and HTTP share the format) ─────────────────────────────

pub struct Response {
    pub code: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Parses a status line + headers from `head` (without the blank line).
fn parse_head(head: &str) -> Result<(u16, Vec<(String, String)>)> {
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap_or("");
    let code = status
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or(format!("bad response: {status}"))?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok((code, headers))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

// ───────────────────────────── RTSP ─────────────────────────────

pub struct Rtsp {
    pub sock: TcpStream,
    /// Bytes read past the last response: after PLAY this holds the first interleaved packets.
    pub buf: Vec<u8>,
    pub base: String,
    user: String,
    pass: String,
    cseq: u32,
    auth: Option<DigestAuth>,
    pub session: String,
}

fn connect(host: &str, port: u16) -> Result<TcpStream> {
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| e.to_string())?
        .next()
        .ok_or("bad address")?;
    let s = TcpStream::connect_timeout(&addr, Duration::from_secs(5))
        .map_err(|e| format!("{host}: {e}"))?;
    s.set_read_timeout(Some(Duration::from_secs(10))).ok();
    s.set_nodelay(true).ok();
    Ok(s)
}

impl Rtsp {
    pub fn connect(ip: &str, path: &str, l: &Login) -> Result<Rtsp> {
        Ok(Rtsp {
            sock: connect(ip, 554)?,
            buf: vec![],
            base: format!("rtsp://{ip}:554{path}"),
            user: l.user.clone(),
            pass: l.pass.clone(),
            cseq: 0,
            auth: None,
            session: String::new(),
        })
    }

    fn read_response(&mut self) -> Result<Response> {
        let mut chunk = [0u8; 4096];
        loop {
            if let Some(i) = find(&self.buf, b"\r\n\r\n") {
                let (code, headers) = parse_head(&String::from_utf8_lossy(&self.buf[..i]))?;
                let mut r = Response {
                    code,
                    headers,
                    body: vec![],
                };
                let len: usize = r
                    .get("Content-Length")
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(0);
                while self.buf.len() < i + 4 + len {
                    let n = self.sock.read(&mut chunk).map_err(|e| e.to_string())?;
                    if n == 0 {
                        return Err("connection closed".into());
                    }
                    self.buf.extend_from_slice(&chunk[..n]);
                }
                r.body = self.buf[i + 4..i + 4 + len].to_vec();
                self.buf.drain(..i + 4 + len);
                return Ok(r);
            }
            let n = self.sock.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("connection closed".into());
            }
            self.buf.extend_from_slice(&chunk[..n]);
        }
    }

    /// Sends a request without waiting for the reply (keepalive/teardown while streaming;
    /// the reply then arrives among the media packets and is skipped).
    pub fn send(&mut self, method: &str, uri: &str, extra: &[&str]) -> Result<()> {
        self.cseq += 1;
        let mut req = format!(
            "{method} {uri} RTSP/1.0\r\nCSeq: {}\r\nUser-Agent: hikview\r\n",
            self.cseq
        );
        if let Some(a) = self.auth.as_mut() {
            req += &format!(
                "Authorization: {}\r\n",
                a.header(&self.user, &self.pass, method, uri)
            );
        }
        if !self.session.is_empty() {
            req += &format!("Session: {}\r\n", self.session);
        }
        for e in extra {
            req += &format!("{e}\r\n");
        }
        req += "\r\n";
        self.sock
            .write_all(req.as_bytes())
            .map_err(|e| e.to_string())
    }

    pub fn request(&mut self, method: &str, uri: &str, extra: &[&str]) -> Result<Response> {
        for attempt in 0..2 {
            self.send(method, uri, extra)?;
            let r = self.read_response()?;
            if r.code == 401 && attempt == 0 {
                if let Some(a) = DigestAuth::parse(r.all("WWW-Authenticate")) {
                    self.auth = Some(a);
                    continue; // retry authenticated
                }
            }
            return match r.code {
                200 => Ok(r),
                401 => Err(ERR_BAD_LOGIN.into()),
                404 => Err("this channel has no stream".into()),
                c => Err(format!("{method} failed: RTSP {c}")),
            };
        }
        unreachable!()
    }
}

#[derive(Clone, Default, Debug)]
pub struct Track {
    pub control: String,
    pub codec: String,
    pub pt: u32,
    pub rate: u32,
    pub chans: u32,
    pub fmtp: String, // the a=fmtp parameters, e.g. AAC "config=1408;sizelength=13"
}

impl Track {
    /// One `a=fmtp` parameter, case-insensitive name.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.fmtp
            .split(';')
            .filter_map(|kv| kv.trim().split_once('='))
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.trim())
    }
}

pub fn parse_sdp(sdp: &str, base: &str) -> (Option<Track>, Option<Track>) {
    let (mut video, mut audio): (Option<Track>, Option<Track>) = (None, None);
    let mut cur: Option<&mut Track> = None;
    for line in sdp.lines().map(str::trim) {
        if let Some(m) = line.strip_prefix("m=") {
            let f: Vec<&str> = m.split_whitespace().collect();
            let pt: u32 = f.get(3).and_then(|p| p.parse().ok()).unwrap_or(0);
            let mut t = Track {
                pt,
                chans: 1,
                ..Default::default()
            };
            match pt {
                // static payload types need no rtpmap
                0 => (t.codec, t.rate) = ("PCMU".into(), 8000),
                8 => (t.codec, t.rate) = ("PCMA".into(), 8000),
                _ => {}
            }
            cur = match f.first() {
                Some(&"video") if video.is_none() => Some(video.insert(t)),
                Some(&"audio") if audio.is_none() => Some(audio.insert(t)),
                _ => None,
            };
            continue;
        }
        let Some(t) = cur.as_deref_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix(&format!("a=rtpmap:{} ", t.pt)) {
            let p: Vec<&str> = rest.split('/').collect();
            t.codec = p[0].to_uppercase();
            t.rate = p.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            t.chans = p.get(2).and_then(|v| v.parse().ok()).unwrap_or(1);
        } else if let Some(f) = line.strip_prefix(&format!("a=fmtp:{} ", t.pt)) {
            t.fmtp = f.into();
        } else if let Some(c) = line.strip_prefix("a=control:") {
            t.control = if c.starts_with("rtsp://") {
                c.into()
            } else {
                format!("{}/{c}", base.trim_end_matches('/'))
            };
        }
    }
    if let Some(v) = video.as_mut() {
        if v.codec == "HEVC" {
            v.codec = "H265".into();
        }
    }
    (video, audio)
}

// ───────────────────────────── ISAPI (HTTP) ─────────────────────────────

fn http_once(
    ip: &str,
    port: u16,
    method: &str,
    path: &str,
    body: &str,
    auth: Option<&str>,
) -> Result<Response> {
    let mut s = connect(ip, port)?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {ip}\r\nConnection: close\r\nUser-Agent: hikview\r\n"
    );
    if let Some(a) = auth {
        req += &format!("Authorization: {a}\r\n");
    }
    if !body.is_empty() {
        req += &format!(
            "Content-Type: application/xml\r\nContent-Length: {}\r\n",
            body.len()
        );
    }
    req += "\r\n";
    req += body;
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = vec![];
    s.take(1 << 20)
        .read_to_end(&mut raw)
        .map_err(|e| e.to_string())?;
    let i = find(&raw, b"\r\n\r\n").ok_or("bad HTTP response")?;
    let (code, headers) = parse_head(&String::from_utf8_lossy(&raw[..i]))?;
    let mut r = Response {
        code,
        headers,
        body: raw[i + 4..].to_vec(),
    };
    if r.get("Transfer-Encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        r.body = dechunk(&r.body);
    }
    Ok(r)
}

fn dechunk(mut b: &[u8]) -> Vec<u8> {
    let mut out = vec![];
    while let Some(i) = find(b, b"\r\n") {
        let n = usize::from_str_radix(
            String::from_utf8_lossy(&b[..i])
                .split(';')
                .next()
                .unwrap()
                .trim(),
            16,
        )
        .unwrap_or(0);
        if n == 0 || i + 2 + n > b.len() {
            break;
        }
        out.extend_from_slice(&b[i + 2..i + 2 + n]);
        b = &b[(i + 4 + n).min(b.len())..];
    }
    out
}

pub fn isapi_get(ip: &str, port: u16, l: &Login, path: &str) -> Result<String> {
    isapi(ip, port, l, "GET", path, "")
}

fn isapi(ip: &str, port: u16, l: &Login, method: &str, path: &str, body: &str) -> Result<String> {
    let mut r = http_once(ip, port, method, path, body, None)?;
    if r.code == 401 {
        let mut d = DigestAuth::parse(r.all("WWW-Authenticate")).ok_or(ERR_BAD_LOGIN)?;
        r = http_once(
            ip,
            port,
            method,
            path,
            body,
            Some(&d.header(&l.user, &l.pass, method, path)),
        )?;
    }
    match r.code {
        200 => Ok(String::from_utf8_lossy(&r.body).into_owned()),
        401 => Err(ERR_BAD_LOGIN.into()),
        c => Err(format!("{path}: HTTP {c}")),
    }
}

/// The channel XML with its video set to plain H.264 (H.265+ / smart codec off), or None if it has no codec field.
#[cfg(any(windows, test))]
pub fn to_h264(xml: &str) -> Option<String> {
    let (a, b) = (
        xml.find("<videoCodecType>")? + "<videoCodecType>".len(),
        xml.find("</videoCodecType>")?,
    );
    let mut x = format!("{}H.264{}", &xml[..a], &xml[b..]);
    if let Some(sc) = x.find("<SmartCodec>") {
        if let Some(e) = x[sc..]
            .find("<enabled>true</enabled>")
            .filter(|&e| e < x[sc..].find("</SmartCodec>").unwrap_or(0))
        {
            x.replace_range(
                sc + e..sc + e + "<enabled>true</enabled>".len(),
                "<enabled>false</enabled>",
            );
        }
    }
    Some(x)
}

/// Switches one stream (101, 102, …) to H.264 on the device. Ok(true) if the device wants a reboot.
#[cfg(windows)]
pub fn set_h264(ip: &str, port: u16, l: &Login, stream: u32) -> Result<bool> {
    let path = format!("/ISAPI/Streaming/channels/{stream}");
    let xml = isapi_get(ip, port, l, &path)?;
    let body = to_h264(&xml).ok_or("this device does not let HikView change its codec")?;
    let r = isapi(ip, port, l, "PUT", &path, &body)?;
    match tag(&r, "statusCode") {
        Some("1") | None => Ok(false),
        Some("7") => Ok(true),
        _ => Err(format!(
            "the device refused: {}",
            tag(&r, "subStatusCode")
                .or(tag(&r, "statusString"))
                .unwrap_or("unknown error")
        )),
    }
}

#[derive(Clone)]
pub struct Camera {
    pub ch: u32,
    pub name: String,
    pub status: String,
}

/// Checks the login and returns one row per main stream (101, 201, …).
pub fn list_cameras(ip: &str, port: u16, l: &Login) -> Result<Vec<Camera>> {
    let sc = isapi_get(ip, port, l, "/ISAPI/Streaming/channels")?;
    // Best effort: signal state of analog inputs and online state of IP cameras.
    let mut status: HashMap<u32, &str> = HashMap::new();
    let inputs = isapi_get(ip, port, l, "/ISAPI/System/Video/inputs/channels").unwrap_or_default();
    for b in blocks(&inputs, "VideoInputChannel") {
        let s = if tag(b, "resDesc") == Some("NO VIDEO") {
            "No signal"
        } else {
            "OK"
        };
        status.insert(num(tag(b, "id")), s);
    }
    let proxy =
        isapi_get(ip, port, l, "/ISAPI/ContentMgmt/InputProxy/channels/status").unwrap_or_default();
    for b in blocks(&proxy, "InputProxyChannelStatus") {
        status.insert(
            num(tag(b, "id")),
            if tag(b, "online") == Some("true") {
                "Online"
            } else {
                "Offline"
            },
        );
    }
    Ok(blocks(&sc, "StreamingChannel")
        .into_iter()
        .filter_map(|b| {
            let id = num(tag(b, "id"));
            (id % 100 == 1).then(|| Camera {
                ch: id / 100,
                name: tag(b, "channelName").unwrap_or("").to_string(),
                status: if tag(b, "enabled") == Some("false") {
                    "Disabled".into()
                } else {
                    status.get(&(id / 100)).copied().unwrap_or("").into()
                },
            })
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_match() {
        let d = parse_probe_match(
            r#"<?xml version="1.0" encoding="UTF-8"?><ProbeMatch><Uuid>X</Uuid><DeviceDescription>DS-7608NI</DeviceDescription><IPv4Address>192.168.1.64</IPv4Address><AnalogChannelNum>0</AnalogChannelNum><DigitalChannelNum>8</DigitalChannelNum></ProbeMatch>"#,
        )
        .unwrap();
        assert_eq!(
            (d.ip.as_str(), d.channels, d.http_port, d.model.as_str()),
            ("192.168.1.64", 8, 80, "DS-7608NI")
        );
        assert!(parse_probe_match("<Probe><Uuid>X</Uuid></Probe>").is_none());
    }

    #[test]
    fn sdp() {
        let sdp = "v=0\r\nm=video 0 RTP/AVP 96\r\na=rtpmap:96 H265/90000\r\na=control:trackID=1\r\nm=audio 0 RTP/AVP 0\r\na=control:trackID=2\r\n";
        let (v, a) = parse_sdp(sdp, "rtsp://1.2.3.4:554/Streaming/Channels/101/");
        let (v, a) = (v.unwrap(), a.unwrap());
        assert_eq!(v.codec, "H265");
        assert_eq!(
            v.control,
            "rtsp://1.2.3.4:554/Streaming/Channels/101/trackID=1"
        );
        assert_eq!((a.codec.as_str(), a.rate), ("PCMU", 8000));
        let aac = "m=audio 0 RTP/AVP 104\r\na=rtpmap:104 mpeg4-generic/16000/1\r\na=fmtp:104 profile-level-id=15; streamtype=5; mode=AAC-hbr; config=1408;SizeLength=13\r\n";
        let a = parse_sdp(aac, "rtsp://x/").1.unwrap();
        assert_eq!(
            (
                a.codec.as_str(),
                a.rate,
                a.param("config"),
                a.param("sizelength")
            ),
            ("MPEG4-GENERIC", 16000, Some("1408"), Some("13"))
        );
    }

    #[test]
    fn digest_qop() {
        let mut d = DigestAuth::parse([
            r#"Basic realm="x""#,
            r#"Digest qop="auth", realm="DS-1", nonce="abc", stale="FALSE""#,
        ])
        .unwrap();
        let h = d.header("admin", "pw", "GET", "/ISAPI/Streaming/channels");
        assert!(
            d.realm == "DS-1" && d.nonce == "abc" && h.contains("qop=auth, nc=00000001"),
            "{h}"
        );
    }

    #[test]
    fn xml_blocks_skip_list_wrapper() {
        let x = "<StreamingChannelList><StreamingChannel><id>101</id><channelName>Gate</channelName></StreamingChannel><StreamingChannel version=\"2\"><id>102</id></StreamingChannel></StreamingChannelList>";
        let b = blocks(x, "StreamingChannel");
        assert_eq!(b.len(), 2);
        assert_eq!(tag(b[0], "channelName"), Some("Gate"));
    }

    #[test]
    fn switch_to_h264() {
        let x = "<Video><videoCodecType>H.265</videoCodecType><SmartCodec>\n<enabled>true</enabled>\n</SmartCodec></Video><Audio><enabled>true</enabled></Audio>";
        assert_eq!(
            to_h264(x).unwrap(),
            "<Video><videoCodecType>H.264</videoCodecType><SmartCodec>\n<enabled>false</enabled>\n</SmartCodec></Video><Audio><enabled>true</enabled></Audio>"
        );
        assert!(to_h264("<Video></Video>").is_none());
    }

    #[test]
    fn chunked() {
        assert_eq!(
            dechunk(b"4\r\nWiki\r\n5\r\npedia\r\n0\r\n\r\n"),
            b"Wikipedia"
        );
    }
}
