//! AAC camera audio: RTP (RFC 3640, AAC-hbr) payload splitting and the SDP's AAC config.

use crate::net::Track;

/// A track's AAC decoder settings, read from its SDP `a=fmtp` line.
pub struct Config {
    pub asc: Vec<u8>,
    pub rate: u32,
    pub chans: u32,
    pub size_len: u32,
    pub index_len: u32,
}

impl Config {
    /// From an SDP MPEG4-GENERIC track; `asc` is the AudioSpecificConfig (SDP `config=`).
    pub fn from_track(t: &Track) -> Result<Config, String> {
        let asc = unhex(t.param("config").ok_or("AAC stream without config")?);
        let num = |n: &str, d: u32| t.param(n).and_then(|v| v.parse().ok()).unwrap_or(d);
        Ok(Config {
            asc,
            rate: t.rate,
            chans: t.chans.max(1),
            size_len: num("sizelength", 13),
            index_len: num("indexlength", 3),
        })
    }

    /// The access units carried by one RTP payload.
    pub fn aus<'a>(&self, payload: &'a [u8]) -> Vec<&'a [u8]> {
        split_aus(payload, self.size_len, self.index_len)
    }
}

/// Splits an RFC 3640 payload into AAC access units (AU-headers of `size_len` + `index_len` bits).
pub fn split_aus(p: &[u8], size_len: u32, index_len: u32) -> Vec<&[u8]> {
    let mut out = vec![];
    if p.len() < 2 {
        return out;
    }
    let hdr_bits = u16::from_be_bytes([p[0], p[1]]) as usize;
    let hdr_bytes = hdr_bits.div_ceil(8);
    let per = (size_len + index_len) as usize;
    if per == 0 || 2 + hdr_bytes > p.len() {
        return out;
    }
    let (hdrs, mut data) = (&p[2..2 + hdr_bytes], &p[2 + hdr_bytes..]);
    let bit = |i: usize| (hdrs[i / 8] >> (7 - i % 8)) & 1;
    for h in 0..hdr_bits / per {
        let size = (0..size_len as usize).fold(0usize, |v, b| v << 1 | bit(h * per + b) as usize);
        if size > data.len() {
            break;
        }
        out.push(&data[..size]);
        data = &data[size..];
    }
    out
}

fn unhex(s: &str) -> Vec<u8> {
    (0..s.len() / 2)
        .filter_map(|i| u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok())
        .collect()
}

/// Parses an ADTS clip into decoder settings and its access units (test fixtures only).
#[cfg(all(test, any(windows, target_os = "macos")))]
pub fn parse_adts(adts: &[u8]) -> (Config, Vec<&[u8]>) {
    let (prof, fi, ch) = (
        (adts[2] >> 6) + 1,
        (adts[2] >> 2) & 0xF,
        ((adts[2] & 1) << 2) | (adts[3] >> 6),
    );
    let asc = (((prof as u16) << 11) | ((fi as u16) << 7) | ((ch as u16) << 3)).to_be_bytes();
    let rate = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
    ][fi as usize];
    let cfg = Config {
        asc: asc.to_vec(),
        rate,
        chans: ch as u32,
        size_len: 13,
        index_len: 3,
    };
    let mut aus = Vec::new();
    let mut i = 0;
    while i + 7 <= adts.len() {
        let len = (((adts[i + 3] & 3) as usize) << 11)
            | ((adts[i + 4] as usize) << 3)
            | (adts[i + 5] as usize >> 5);
        let header = if adts[i + 1] & 1 == 1 { 7 } else { 9 };
        aus.push(&adts[i + header..i + len]);
        i += len;
    }
    (cfg, aus)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3640_two_aus() {
        // AU-headers-length 32 bits: (size 3, idx 0), (size 2, idx 0)
        let p = [0x00, 0x20, 0x00, 0x18, 0x00, 0x10, 1, 2, 3, 4, 5];
        assert_eq!(split_aus(&p, 13, 3), vec![&[1u8, 2, 3][..], &[4, 5]]);
    }
}
