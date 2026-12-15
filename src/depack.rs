//! RTP payload -> Annex-B NAL units, with Hikvision stream decryption that calibrates itself.

use aes::Aes128;
use aes::cipher::{BlockCipherDecrypt, KeyInit};
use md5::{Digest, Md5};
use std::ops::Range;
use std::time::{Duration, Instant};

/// Bytes of each NAL that are encrypted (cap).
const ENC_MAX: usize = 4096;

pub const ERR_NEED_CODE: &str = "This stream is encrypted: click Connect and enter the verification code (6 capital letters on the device label).";
pub const ERR_WRONG_CODE: &str = "Could not decrypt the video: check the verification code.";

/// Hikvision turns the verification code into an AES-128 key; MD5 is the usual form,
/// the zero-padded raw code is the other one seen in the wild.
pub fn key_candidates(code: &str) -> Vec<Aes128> {
    if code.is_empty() {
        return vec![];
    }
    let mut pad = [0u8; 16];
    let n = code.len().min(16);
    pad[..n].copy_from_slice(&code.as_bytes()[..n]);
    let md5: [u8; 16] = Md5::digest(code.as_bytes()).into();
    vec![
        Aes128::new_from_slice(&md5).unwrap(),
        Aes128::new_from_slice(&pad).unwrap(),
    ]
}

/// AES-128-ECB in place over the first ENC_MAX bytes from `start` (whole blocks only).
pub fn decrypt(k: &Aes128, data: &mut [u8], start: usize) {
    if start >= data.len() {
        return;
    }
    let end = data.len().min(start + ENC_MAX);
    for chunk in data[start..end].chunks_exact_mut(16) {
        k.decrypt_block(chunk.try_into().unwrap());
    }
}

/// Whether `n` is a well-formed HEVC VPS or H.264 SPS: their fixed bits tell a correct
/// decryption from a wrong one.
pub fn valid_param_set(n: &[u8], h265: bool) -> bool {
    if h265 {
        return n.len() >= 6
            && (n[0] >> 1) & 0x3F == 32
            && n[2] & 0x0C == 0x0C
            && n[4] == 0xFF
            && n[5] == 0xFF;
    }
    if n.len() < 4 || n[0] & 0x1F != 7 {
        return false;
    }
    matches!(
        n[1],
        66 | 77 | 88 | 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) && n[2] & 0x03 == 0
}

/// Where an RTP packet belongs in its stream. Windows' decoder finds the pictures without it.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Clone, Copy, Debug)]
pub struct Packet {
    pub seq: u16,
    pub ts: u32,
    pub marker: bool,
}

pub struct Rtp {
    pub payload: Range<usize>,
    /// The header-extension bit: Hikvision flags encrypted packets with it.
    pub ext: bool,
    pub at: Packet,
}

pub fn parse_rtp(p: &[u8]) -> Option<Rtp> {
    if p.len() < 12 {
        return None;
    }
    let mut end = p.len();
    if p[0] & 0x20 != 0 {
        // padding
        end = end.saturating_sub(p[end - 1] as usize).max(12);
    }
    let mut off = 12 + (p[0] & 0x0F) as usize * 4;
    let ext = p[0] & 0x10 != 0;
    if ext {
        if off + 4 > end {
            return None;
        }
        off += 4 + u16::from_be_bytes([p[off + 2], p[off + 3]]) as usize * 4;
    }
    (off <= end).then_some(Rtp {
        payload: off..end,
        ext,
        at: Packet {
            seq: u16::from_be_bytes([p[2], p[3]]),
            ts: u32::from_be_bytes([p[4], p[5], p[6], p[7]]),
            marker: p[1] & 0x80 != 0,
        },
    })
}

/// Splits an Annex-B byte stream into NAL units, each keeping its start code.
pub fn split_annexb(d: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = (0..d.len().saturating_sub(2))
        .filter(|&i| d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1)
        .map(|i| if i > 0 && d[i - 1] == 0 { i - 1 } else { i })
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(k, &s)| &d[s..starts.get(k + 1).copied().unwrap_or(d.len())])
        .collect()
}

#[derive(Default)]
pub struct Depack {
    pub h265: bool,
    keys: Vec<Aes128>,
    key: Option<usize>, // chosen by calibrate; None = plaintext
    start: usize,       // where the encrypted region begins in a NAL
    all: bool,          // decrypt every NAL, not only RTP-extension-flagged ones
    strip: bool, // the encrypted block holds the whole original NAL, header included (seen on H.264)
    ready: bool,
    deadline: Option<Instant>,
    pub err: Option<&'static str>,
    /// What calibration saw (for the log when it fails).
    pub trace: Vec<String>,
    fu: Vec<u8>,
    in_fu: bool,
    fu_enc: bool,
}

impl Depack {
    pub fn new(h265: bool, code: &str) -> Self {
        Depack {
            h265,
            keys: key_candidates(code),
            ..Default::default()
        }
    }

    pub fn key_info(&self) -> String {
        match self.key {
            None => "none".into(),
            Some(k) => format!(
                "{} start={} strip={} all={}",
                ["md5", "pad"][k],
                self.start,
                self.strip,
                self.all
            ),
        }
    }

    pub fn calibrated(&self) -> bool {
        self.ready
    }

    fn hdr(&self) -> usize {
        if self.h265 { 2 } else { 1 }
    }

    /// Drops NALs until a parameter set arrives, then picks the key form and encrypted-region
    /// start that make it valid (these differ between Hikvision firmwares).
    fn calibrate(&mut self, nal: &[u8], enc: bool) -> bool {
        if self.trace.len() < 40 {
            let t = if self.h265 {
                (nal[0] >> 1) & 0x3F
            } else {
                nal[0] & 0x1F
            };
            self.trace.push(format!(
                "type={t} len={} enc={enc} {:02x?}",
                nal.len(),
                &nal[..nal.len().min(12)]
            ));
        }
        if valid_param_set(nal, self.h265) {
            // plaintext stream, or parameter sets left in the clear
            self.ready = true;
            if !self.keys.is_empty() {
                // shortcut: can't calibrate on a clear VPS/SPS; md5/after-header assumed for flagged NALs
                self.key = Some(0);
                self.start = self.hdr();
            }
            return true;
        }
        let (h, mut t) = (self.hdr(), vec![0u8; nal.len()]);
        for k in 0..self.keys.len() {
            for (start, strip) in [(h, false), (0, false), (h, true)] {
                t.copy_from_slice(nal);
                decrypt(&self.keys[k], &mut t, start);
                if valid_param_set(if strip { &t[h..] } else { &t }, self.h265) {
                    (self.key, self.start, self.strip, self.all, self.ready) =
                        (Some(k), start, strip, !enc, true);
                    return true;
                }
            }
        }
        // a few GOPs: every keyframe repeats the parameter sets
        let deadline = *self
            .deadline
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(12));
        if Instant::now() > deadline {
            self.err = Some(if self.keys.is_empty() {
                ERR_NEED_CODE
            } else {
                ERR_WRONG_CODE
            });
        }
        false
    }

    fn emit(&mut self, out: &mut Vec<u8>, nal: &mut [u8], enc: bool) {
        if !self.ready && !self.calibrate(nal, enc) {
            return;
        }
        let mut skip = 0;
        if let Some(k) = self.key {
            if enc || self.all {
                decrypt(&self.keys[k], nal, self.start);
                if self.strip && nal.len() >= self.start + 16 {
                    skip = self.hdr(); // drop the outer header; the decrypted inner one follows
                }
            }
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&nal[skip..]);
    }

    fn agg(&mut self, out: &mut Vec<u8>, mut p: &mut [u8], enc: bool) {
        // STAP-A / AP
        while p.len() >= 2 {
            let n = u16::from_be_bytes([p[0], p[1]]) as usize;
            let rest = &mut std::mem::take(&mut p)[2..];
            if n > rest.len() {
                break;
            }
            let (nal, tail) = rest.split_at_mut(n);
            self.emit(out, nal, enc);
            p = tail;
        }
    }

    fn fu_part(&mut self, out: &mut Vec<u8>, hdr: &[u8], fu: u8, data: &[u8], enc: bool) {
        if fu & 0x80 != 0 {
            self.fu.clear();
            self.fu.extend_from_slice(hdr);
            self.fu.extend_from_slice(data);
            (self.in_fu, self.fu_enc) = (true, enc);
        } else if self.in_fu {
            self.fu.extend_from_slice(data);
        } else {
            return;
        }
        if fu & 0x40 != 0 {
            self.in_fu = false;
            let mut nal = std::mem::take(&mut self.fu);
            let e = self.fu_enc;
            self.emit(out, &mut nal, e);
            self.fu = nal;
        }
    }

    /// Appends the Annex-B NALs carried by one RTP payload to `out`.
    pub fn feed(&mut self, out: &mut Vec<u8>, p: &mut [u8], enc: bool) {
        if p.is_empty() {
            return;
        }
        if !self.h265 {
            match p[0] & 0x1F {
                1..=23 => self.emit(out, p, enc),
                24 => self.agg(out, &mut p[1..], enc),
                28 if p.len() >= 2 => {
                    let hdr = [p[0] & 0xE0 | p[1] & 0x1F];
                    self.fu_part(out, &hdr, p[1], &p[2..], enc)
                }
                _ => {}
            }
            return;
        }
        if p.len() < 2 {
            return;
        }
        match (p[0] >> 1) & 0x3F {
            0..=47 => self.emit(out, p, enc),
            48 => self.agg(out, &mut p[2..], enc),
            49 if p.len() >= 3 => {
                let hdr = [p[0] & 0x81 | (p[2] & 0x3F) << 1, p[1]];
                self.fu_part(out, &hdr, p[2], &p[3..], enc)
            }
            _ => {}
        }
    }
}

/// G.711 µ-law sample -> 16-bit PCM.
pub fn ulaw(b: u8) -> i16 {
    let b = !b;
    let t = (((b & 0x0F) as i16) << 3) + 0x84;
    let t = t << ((b & 0x70) >> 4);
    if b & 0x80 != 0 { 0x84 - t } else { t - 0x84 }
}

/// G.711 A-law sample -> 16-bit PCM.
pub fn alaw(b: u8) -> i16 {
    let a = b ^ 0x55;
    let seg = (a & 0x70) >> 4;
    let mut t = ((a & 0x0F) as i16) << 4;
    t = match seg {
        0 => t + 8,
        1 => t + 0x108,
        _ => (t + 0x108) << (seg - 1),
    };
    if a & 0x80 != 0 { t } else { -t }
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockCipherEncrypt;

    // a real HEVC VPS
    const VPS: [u8; 24] = [
        0x40, 0x01, 0x0c, 0x01, 0xff, 0xff, 0x01, 0x60, 0x00, 0x00, 0x03, 0x00, 0x90, 0x00, 0x00,
        0x03, 0x00, 0x00, 0x03, 0x00, 0x5d, 0x95, 0x98, 0x09,
    ];

    fn encrypt(k: &Aes128, d: &[u8], start: usize) -> Vec<u8> {
        let mut o = d.to_vec();
        let end = o.len().min(start + ENC_MAX);
        for c in o[start..end].chunks_exact_mut(16) {
            k.encrypt_block(c.try_into().unwrap());
        }
        o
    }

    #[test]
    fn calibrates_pad_key_after_header() {
        let mut pad = [0u8; 16];
        pad[..6].copy_from_slice(b"ABCDEF");
        let k = Aes128::new_from_slice(&pad).unwrap();
        let mut slice = vec![0x26, 0x01];
        slice.extend([9u8; 40]);
        let mut d = Depack::new(true, "ABCDEF");
        assert!(valid_param_set(&VPS, true));
        let mut out = vec![];
        d.feed(&mut out, &mut encrypt(&k, &VPS, 2), false); // not flagged -> decrypt everything
        d.feed(&mut out, &mut encrypt(&k, &slice, 2), false);
        let mut want = vec![0, 0, 0, 1];
        want.extend(VPS);
        want.extend([0, 0, 0, 1]);
        want.extend(&slice);
        assert_eq!(out, want);
        assert!(d.all && d.start == 2);
    }

    #[test]
    fn h264_encrypted_whole_nal_with_extra_header() {
        // Layout seen on an iDS-7104HQHI-M1/S in H.264: [hdr] + AES(original NAL incl. its header) + clear rest
        let sps = [
            0x67, 0x64, 0x00, 0x29, 0xac, 0x1b, 0x1a, 0x80, 0x78, 0x02, 0x26, 0x84, 0x00, 0x00,
            0x2e, 0xe0, 0x00, 0x05, 0x7e, 0x40, 0x10,
        ];
        let mut idr = vec![0x65, 0x88, 0x84];
        idr.extend([7u8; 40]);
        let mut pad = [0u8; 16];
        pad[..6].copy_from_slice(b"ABCDEF");
        let k = Aes128::new_from_slice(&pad).unwrap();
        let wire = |n: &[u8]| encrypt(&k, &[&[n[0]][..], n].concat(), 1);
        let mut d = Depack::new(false, "ABCDEF");
        let mut out = vec![];
        d.feed(&mut out, &mut wire(&sps), true);
        d.feed(&mut out, &mut [0x68, 0xee, 0x3c, 0xb0], false);
        d.feed(&mut out, &mut wire(&idr), true);
        let want = [
            &[0, 0, 0, 1][..],
            &sps,
            &[0, 0, 0, 1, 0x68, 0xee, 0x3c, 0xb0],
            &[0, 0, 0, 1],
            &idr,
        ]
        .concat();
        assert_eq!(out, want);
    }

    #[test]
    fn encrypted_without_code_reports_it() {
        let k = Aes128::new_from_slice(&[0u8; 16]).unwrap();
        let mut d = Depack::new(true, "");
        let mut out = vec![];
        d.feed(&mut out, &mut encrypt(&k, &VPS, 2), true);
        assert!(out.is_empty(), "undecodable NALs must be dropped");
        d.deadline = Some(Instant::now() - Duration::from_secs(1));
        d.feed(&mut out, &mut encrypt(&k, &VPS, 2), true);
        assert_eq!(d.err, Some(ERR_NEED_CODE));
    }

    #[test]
    fn plain_h264_fu_a() {
        let sps = [0x67u8, 0x64, 0x00, 0x1f, 0xac];
        let mut nal = vec![0x65u8];
        nal.extend([7u8; 40]);
        let ind = nal[0] & 0xE0 | 28;
        let mut d = Depack::new(false, "");
        let mut out = vec![];
        d.feed(&mut out, &mut sps.clone(), false);
        let mut p1 = vec![ind, 0x80 | nal[0] & 0x1F];
        p1.extend(&nal[1..20]);
        let mut p2 = vec![ind, 0x40 | nal[0] & 0x1F];
        p2.extend(&nal[20..]);
        d.feed(&mut out, &mut p1, false);
        d.feed(&mut out, &mut p2, false);
        let mut want = vec![0, 0, 0, 1];
        want.extend(sps);
        want.extend([0, 0, 0, 1]);
        want.extend(&nal);
        assert_eq!(out, want);
    }

    #[test]
    fn rtp_extension_and_padding() {
        let mut p = vec![
            0x90u8 | 0x20,
            0x80 | 96,
            0x12,
            0x34,
            0,
            0,
            0x30,
            0x39,
            0,
            0,
            0,
            0,
        ]; // V2, ext, padding, marker
        p.extend([0xAB, 0xAC, 0, 1, 1, 2, 3, 4]); // ext header: 1 word
        p.extend([0x65, 9, 9]);
        p.extend([0, 2]); // 2 bytes padding
        let r = parse_rtp(&p).unwrap();
        assert!(r.ext);
        assert_eq!((r.at.seq, r.at.ts, r.at.marker), (0x1234, 0x3039, true));
        assert_eq!(&p[r.payload], &[0x65, 9, 9]);
    }

    #[test]
    fn split_annexb_keeps_start_codes() {
        let d = [0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 2, 0, 0, 0, 1, 0x65, 3];
        let n = super::split_annexb(&d);
        assert_eq!(n, vec![&d[0..6], &d[6..11], &d[11..]]);
    }

    #[test]
    fn split_annexb_after_a_nal_ending_in_zero() {
        let d = [0, 0, 0, 1, 0x67, 0, 0, 0, 0, 1, 0x68, 2];
        assert_eq!(split_annexb(&d), vec![&d[..6], &d[6..]]);
    }

    #[test]
    fn g711_known_values() {
        assert_eq!(ulaw(0xFF), 0);
        assert_eq!(ulaw(0x00), -32124);
        assert_eq!(alaw(0xD5), 8);
        assert_eq!(alaw(0x55), -8);
    }
}
