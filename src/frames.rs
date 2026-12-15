//! NAL units -> whole pictures, parameter sets, and keyframe recovery.

use crate::depack::{self, Packet};
use std::rc::Rc;

/// The active parameter sets, as NAL units without start codes.
#[derive(Default)]
pub struct Params {
    pub vps: Vec<Vec<u8>>,
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
}

/// One whole picture: each of its slices as a 4-byte big-endian length and the NAL unit.
pub struct Frame {
    pub data: Vec<u8>,
    pub key: bool,
    pub params: Rc<Params>,
}

enum State {
    NeedKey,
    /// A packet is missing: drop everything with this RTP timestamp, then wait for a keyframe.
    Lost(u32),
    Running,
}

struct Picture {
    ts: u32,
    key: bool,
    data: Vec<u8>,
}

enum Nal {
    Set(SetKind),
    /// `first`: this slice starts a picture.
    Slice {
        key: bool,
        first: bool,
    },
    Other,
}

enum SetKind {
    Vps,
    Sps,
    Pps,
}

pub struct Assembler {
    h265: bool,
    state: State,
    last_seq: Option<u16>,
    open: Option<Picture>,
    pending: Params,
    params: Rc<Params>,
}

impl Assembler {
    pub fn new(h265: bool) -> Self {
        Assembler {
            h265,
            state: State::NeedKey,
            last_seq: None,
            open: None,
            pending: Params::default(),
            params: Rc::new(Params::default()),
        }
    }

    /// A new stream starts: its sequence numbers are unrelated to the last ones, which is not packet loss.
    pub fn begin(&mut self) {
        self.state = State::NeedKey;
        self.last_seq = None;
        self.open = None;
        self.pending = Params::default();
    }

    /// Holds back everything until the next keyframe, e.g. after the decoder was reset.
    pub fn need_key(&mut self) {
        self.state = State::NeedKey;
        self.open = None;
    }

    /// Takes the NAL units of one RTP packet (maybe none) and returns the pictures it completed.
    pub fn push(&mut self, annexb: &[u8], at: Packet) -> Vec<Frame> {
        let mut out = Vec::new();
        let gap = self.last_seq.is_some_and(|s| at.seq != s.wrapping_add(1));
        self.last_seq = Some(at.seq);
        if gap {
            self.open = None;
            self.pending = Params::default();
            self.state = State::Lost(at.ts);
        }
        match self.state {
            State::Lost(ts) => {
                if at.ts == ts {
                    return out;
                }
                self.state = State::NeedKey;
            }
            State::NeedKey | State::Running => {}
        }
        if self.open.as_ref().is_some_and(|p| p.ts != at.ts) {
            self.flush(&mut out);
        }
        for slice in depack::split_annexb(annexb) {
            let nal = strip_start_code(slice);
            match classify(nal, self.h265) {
                Nal::Set(kind) => self.add_set(kind, nal, &mut out),
                Nal::Slice { key, first } => {
                    if first {
                        self.start_picture(at.ts, nal, key, &mut out);
                    } else if let Some(p) = self.open.as_mut() {
                        push_nal(&mut p.data, nal);
                    }
                }
                Nal::Other => {}
            }
        }
        if at.marker {
            self.flush(&mut out);
        }
        out
    }

    fn add_set(&mut self, kind: SetKind, nal: &[u8], out: &mut Vec<Frame>) {
        if self.open.is_some() {
            self.flush(out);
        }
        let list = match kind {
            SetKind::Vps => &mut self.pending.vps,
            SetKind::Sps => &mut self.pending.sps,
            SetKind::Pps => &mut self.pending.pps,
        };
        if !list.iter().any(|x| x.as_slice() == nal) {
            list.push(nal.to_vec());
        }
    }

    fn start_picture(&mut self, ts: u32, nal: &[u8], key: bool, out: &mut Vec<Frame>) {
        self.flush(out);
        self.apply_pending();
        if matches!(self.state, State::NeedKey) {
            if !key || !self.complete() {
                return;
            }
            self.state = State::Running;
        }
        let mut data = Vec::with_capacity(4 + nal.len());
        push_nal(&mut data, nal);
        self.open = Some(Picture { ts, key, data });
    }

    fn apply_pending(&mut self) {
        let p = std::mem::take(&mut self.pending);
        let cur = Rc::clone(&self.params);
        let vps = (!p.vps.is_empty() && p.vps != cur.vps).then_some(p.vps);
        let sps = (!p.sps.is_empty() && p.sps != cur.sps).then_some(p.sps);
        let pps = (!p.pps.is_empty() && p.pps != cur.pps).then_some(p.pps);
        if vps.is_some() || sps.is_some() || pps.is_some() {
            self.params = Rc::new(Params {
                vps: vps.unwrap_or_else(|| cur.vps.clone()),
                sps: sps.unwrap_or_else(|| cur.sps.clone()),
                pps: pps.unwrap_or_else(|| cur.pps.clone()),
            });
        }
    }

    fn complete(&self) -> bool {
        !self.params.sps.is_empty()
            && !self.params.pps.is_empty()
            && (!self.h265 || !self.params.vps.is_empty())
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        if let Some(p) = self.open.take() {
            out.push(Frame {
                data: p.data,
                key: p.key,
                params: Rc::clone(&self.params),
            });
        }
    }
}

fn push_nal(data: &mut Vec<u8>, nal: &[u8]) {
    data.extend_from_slice(&(nal.len() as u32).to_be_bytes());
    data.extend_from_slice(nal);
}

fn strip_start_code(n: &[u8]) -> &[u8] {
    if n.starts_with(&[0, 0, 0, 1]) {
        &n[4..]
    } else if n.starts_with(&[0, 0, 1]) {
        &n[3..]
    } else {
        n
    }
}

/// The one place that knows how H.264 and HEVC headers differ.
fn classify(nal: &[u8], h265: bool) -> Nal {
    let Some(&head) = nal.first() else {
        return Nal::Other;
    };
    // a picture's first slice starts with a 1 bit right after the NAL header: first_mb_in_slice == 0 in
    // H.264 (Exp-Golomb), first_slice_segment_in_pic_flag in HEVC
    let first = |header: usize| nal.get(header).map(|b| b & 0x80 != 0);
    if h265 {
        match (head >> 1 & 0x3F, first(2)) {
            (t @ 0..=31, Some(first)) => Nal::Slice {
                key: (16..=21).contains(&t),
                first,
            },
            (32, _) => Nal::Set(SetKind::Vps),
            (33, _) => Nal::Set(SetKind::Sps),
            (34, _) => Nal::Set(SetKind::Pps),
            _ => Nal::Other,
        }
    } else {
        match (head & 0x1F, first(1)) {
            (t @ 1..=5, Some(first)) => Nal::Slice { key: t == 5, first },
            (7, _) => Nal::Set(SetKind::Sps),
            (8, _) => Nal::Set(SetKind::Pps),
            _ => Nal::Other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Copy)]
    enum Codec {
        H264,
        H265,
    }

    const CODECS: [Codec; 2] = [Codec::H264, Codec::H265];

    impl Codec {
        fn h265(self) -> bool {
            matches!(self, Codec::H265)
        }

        fn header(self, ty: u8) -> Vec<u8> {
            if self.h265() {
                vec![ty << 1, 1]
            } else {
                vec![0x60 | ty]
            }
        }

        fn nal(self, ty: u8, body: &[u8]) -> Vec<u8> {
            let mut n = self.header(ty);
            n.extend_from_slice(body);
            n
        }

        fn slice(self, key: bool, first: bool, tag: u8) -> Vec<u8> {
            let ty = if key {
                if self.h265() { 20 } else { 5 }
            } else {
                1
            };
            let mut n = self.header(ty);
            n.push(if first { 0x80 } else { 0 });
            n.push(tag);
            n
        }

        fn vps(self, tag: u8) -> Vec<u8> {
            self.nal(32, &[0x30, tag])
        }

        fn sps(self, tag: u8) -> Vec<u8> {
            self.nal(if self.h265() { 33 } else { 7 }, &[0x10, tag])
        }

        fn pps(self, tag: u8) -> Vec<u8> {
            self.nal(if self.h265() { 34 } else { 8 }, &[0x20, tag])
        }

        fn sets(self, sps: u8, pps: u8) -> Vec<Vec<u8>> {
            let mut v = Vec::new();
            if self.h265() {
                v.push(self.vps(0));
            }
            v.push(self.sps(sps));
            v.push(self.pps(pps));
            v
        }

        fn ignored(self) -> Vec<Vec<u8>> {
            if self.h265() {
                vec![self.nal(35, &[1]), self.nal(39, &[2]), self.nal(38, &[3])]
            } else {
                vec![self.nal(9, &[1]), self.nal(6, &[2]), self.nal(12, &[3])]
            }
        }
    }

    fn packet(seq: u16, ts: u32, marker: bool) -> Packet {
        Packet { seq, ts, marker }
    }

    fn annexb(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out
    }

    fn send(asm: &mut Assembler, seq: u16, ts: u32, marker: bool, nals: &[Vec<u8>]) -> Vec<Frame> {
        asm.push(&annexb(nals), packet(seq, ts, marker))
    }

    fn length_prefixed(nals: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for nal in nals {
            out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            out.extend_from_slice(nal);
        }
        out
    }

    fn key_packet(c: Codec, tag: u8) -> Vec<Vec<u8>> {
        let mut nals = c.sets(1, 1);
        nals.push(c.slice(true, true, tag));
        nals
    }

    #[test]
    fn marker_ends_picture() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let first = c.slice(true, true, 0);
            let cont = c.slice(true, false, 1);
            let mut nals = c.sets(1, 1);
            nals.push(first.clone());
            assert!(send(&mut a, 1, 10, false, &nals).is_empty());
            let f = send(&mut a, 2, 10, true, &[cont.clone()]);
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
            assert_eq!(f[0].data, length_prefixed(&[first, cont]));
        }
    }

    #[test]
    fn timestamp_change_ends_picture_without_marker() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let key = c.slice(true, true, 0);
            let p = c.slice(false, true, 1);
            let mut nals = c.sets(1, 1);
            nals.push(key.clone());
            assert!(send(&mut a, 1, 10, false, &nals).is_empty());
            let f = send(&mut a, 2, 20, true, &[p.clone()]);
            assert_eq!(f.len(), 2);
            assert!(f[0].key);
            assert_eq!(f[0].data, length_prefixed(&[key]));
            assert!(!f[1].key);
            assert_eq!(f[1].data, length_prefixed(&[p]));
        }
    }

    #[test]
    fn several_slices_in_one_picture() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let (s0, s1, s2) = (
                c.slice(true, true, 0),
                c.slice(true, false, 1),
                c.slice(false, false, 2),
            );
            let mut nals = c.sets(1, 1);
            nals.extend([s0.clone(), s1.clone(), s2.clone()]);
            let f = send(&mut a, 1, 10, true, &nals);
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].data, length_prefixed(&[s0, s1, s2]));

            let (p0, p1, p2) = (
                c.slice(false, true, 3),
                c.slice(false, false, 4),
                c.slice(false, false, 5),
            );
            assert!(send(&mut a, 2, 20, false, &[p0.clone()]).is_empty());
            let f = send(&mut a, 3, 20, true, &[p1.clone(), p2.clone()]);
            assert_eq!(f.len(), 1);
            assert!(!f[0].key);
            assert_eq!(f[0].data, length_prefixed(&[p0, p1, p2]));
        }
    }

    #[test]
    fn parameter_sets_go_to_params_and_other_nals_vanish() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let (s0, s1) = (c.slice(true, true, 0), c.slice(true, false, 1));
            let ignored = c.ignored();
            let mut nals = c.sets(2, 3);
            nals.extend(ignored.iter().cloned());
            nals.push(s0.clone());
            nals.extend(ignored.iter().cloned());
            nals.push(s1.clone());
            let f = send(&mut a, 1, 10, true, &nals);
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].data, length_prefixed(&[s0, s1]));
            assert_eq!(f[0].params.sps, vec![c.sps(2)]);
            assert_eq!(f[0].params.pps, vec![c.pps(3)]);
            assert_eq!(
                f[0].params.vps,
                if c.h265() { vec![c.vps(0)] } else { vec![] }
            );
        }
    }

    #[test]
    fn waits_for_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let p = c.slice(false, true, 0);
            assert!(send(&mut a, 1, 10, true, &[p.clone()]).is_empty());
            assert!(send(&mut a, 2, 20, false, &c.sets(1, 1)).is_empty());
            assert!(send(&mut a, 3, 30, true, &[p]).is_empty());
            let f = send(&mut a, 4, 40, true, &key_packet(c, 1));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
            let p = c.slice(false, true, 2);
            let f = send(&mut a, 5, 50, true, &[p.clone()]);
            assert_eq!(f.len(), 1);
            assert!(!f[0].key);
        }
    }

    #[test]
    fn withholds_keyframe_with_incomplete_sets() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let k = c.slice(true, true, 0);
            assert!(send(&mut a, 1, 10, true, &[k.clone()]).is_empty());
            let mut partial = Vec::new();
            if c.h265() {
                partial.push(c.vps(0));
            }
            partial.push(c.sps(1));
            assert!(send(&mut a, 2, 20, false, &partial).is_empty());
            assert!(send(&mut a, 3, 30, true, &[k.clone()]).is_empty());
            assert!(send(&mut a, 4, 40, false, &[c.pps(1)]).is_empty());
            let f = send(&mut a, 5, 50, true, &[k]);
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
        }

        let c = Codec::H265;
        let mut a = Assembler::new(true);
        a.begin();
        let k = c.slice(true, true, 0);
        let mut no_vps = vec![c.sps(1), c.pps(1)];
        assert!(send(&mut a, 1, 10, false, &no_vps).is_empty());
        assert!(send(&mut a, 2, 20, true, &[k.clone()]).is_empty());
        no_vps.clear();
        no_vps.push(c.vps(0));
        assert!(send(&mut a, 3, 30, false, &no_vps).is_empty());
        let f = send(&mut a, 4, 40, true, &[k]);
        assert_eq!(f.len(), 1);
        assert!(f[0].key);
    }

    #[test]
    fn params_change_at_next_picture_and_reuse_rc() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f1 = send(&mut a, 1, 10, true, &key_packet(c, 0));
            assert_eq!(f1.len(), 1);
            let p0 = Rc::clone(&f1[0].params);
            assert_eq!(p0.sps, vec![c.sps(1)]);
            assert_eq!(p0.pps, vec![c.pps(1)]);

            let p = c.slice(false, true, 1);
            let f2 = send(&mut a, 2, 20, true, &[p.clone()]);
            assert_eq!(f2.len(), 1);
            assert!(Rc::ptr_eq(&p0, &f2[0].params));

            assert!(send(&mut a, 3, 30, false, &[p.clone()]).is_empty());
            let f3 = send(&mut a, 4, 30, false, &[c.sps(2)]);
            assert_eq!(f3.len(), 1);
            assert!(!f3[0].key);
            assert!(Rc::ptr_eq(&p0, &f3[0].params));

            let k = c.slice(true, true, 2);
            let f4 = send(&mut a, 5, 40, true, &[k.clone()]);
            assert_eq!(f4.len(), 1);
            let p1 = Rc::clone(&f4[0].params);
            assert!(!Rc::ptr_eq(&p0, &p1));
            assert_eq!(p1.sps, vec![c.sps(2)]);
            assert_eq!(p1.pps, vec![c.pps(1)]);

            assert!(send(&mut a, 6, 50, false, &[c.sps(2)]).is_empty());
            let f5 = send(&mut a, 7, 60, true, &[k.clone()]);
            assert_eq!(f5.len(), 1);
            assert!(Rc::ptr_eq(&p1, &f5[0].params));

            assert!(send(&mut a, 8, 70, false, &[c.pps(2)]).is_empty());
            let f6 = send(&mut a, 9, 80, true, &[k]);
            assert_eq!(f6.len(), 1);
            let p2 = Rc::clone(&f6[0].params);
            assert!(!Rc::ptr_eq(&p1, &p2));
            assert_eq!(p2.sps, vec![c.sps(2)]);
            assert_eq!(p2.pps, vec![c.pps(2)]);
        }
    }

    #[test]
    fn keeps_several_sets_and_dedupes_them() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f = send(&mut a, 1, 10, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
            let p = c.slice(false, true, 1);
            assert!(send(&mut a, 2, 20, false, &[c.sps(2), c.sps(2)]).is_empty());
            assert!(send(&mut a, 3, 30, false, &[c.sps(3), c.sps(2)]).is_empty());
            let f = send(&mut a, 4, 40, true, &[p]);
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].params.sps, vec![c.sps(2), c.sps(3)]);
        }
    }

    #[test]
    fn loss_in_p_picture_recovers_at_next_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f = send(&mut a, 1, 100, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
            let p = c.slice(false, true, 1);
            assert!(send(&mut a, 2, 200, false, &[p.clone()]).is_empty());
            assert!(send(&mut a, 4, 200, true, &[p.clone()]).is_empty());
            assert!(send(&mut a, 5, 300, true, &[p]).is_empty());
            let f = send(&mut a, 6, 400, true, &key_packet(c, 2));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
        }
    }

    #[test]
    fn loss_in_keyframe_middle_recovers_at_next_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f = send(&mut a, 1, 100, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
            let k0 = c.slice(true, true, 1);
            let k1 = c.slice(true, false, 2);
            assert!(send(&mut a, 2, 200, false, &[k0]).is_empty());
            assert!(send(&mut a, 4, 200, true, &[k1]).is_empty());
            assert!(send(&mut a, 5, 300, true, &[c.slice(false, true, 3)]).is_empty());
            let f = send(&mut a, 6, 400, true, &key_packet(c, 4));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
        }
    }

    #[test]
    fn loss_at_keyframe_start_recovers_at_next_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f = send(&mut a, 1, 100, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
            let k1 = c.slice(true, false, 1);
            assert!(send(&mut a, 3, 200, false, &[k1.clone()]).is_empty());
            assert!(send(&mut a, 4, 200, true, &[k1]).is_empty());
            assert!(send(&mut a, 5, 300, true, &[c.slice(false, true, 2)]).is_empty());
            let f = send(&mut a, 6, 400, true, &key_packet(c, 3));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
        }
    }

    #[test]
    fn sequence_wrap_is_not_loss() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let f = send(&mut a, 65535, 100, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
            let p = c.slice(false, true, 1);
            let f = send(&mut a, 0, 200, true, &[p.clone()]);
            assert_eq!(f.len(), 1);
            assert!(!f[0].key);
            assert_eq!(f[0].data, length_prefixed(&[p]));
        }
    }

    #[test]
    fn begin_after_jump_accepts_next_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            assert_eq!(send(&mut a, 1, 100, true, &key_packet(c, 0)).len(), 1);
            let p = c.slice(false, true, 1);
            assert!(send(&mut a, 2, 200, false, &[p]).is_empty());
            a.begin();
            let f = send(&mut a, 500, 5000, true, &key_packet(c, 2));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
            assert_eq!(f[0].params.sps, vec![c.sps(1)]);
        }
    }

    #[test]
    fn need_key_drops_pictures_until_keyframe() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            assert_eq!(send(&mut a, 1, 100, true, &key_packet(c, 0)).len(), 1);
            let p0 = c.slice(false, true, 1);
            let p1 = c.slice(false, false, 2);
            let p2 = c.slice(false, true, 3);
            assert!(send(&mut a, 2, 200, false, &[p0]).is_empty());
            a.need_key();
            assert!(send(&mut a, 3, 200, true, &[p1]).is_empty());
            assert!(send(&mut a, 4, 300, true, &[p2]).is_empty());
            let f = send(&mut a, 5, 400, true, &key_packet(c, 4));
            assert_eq!(f.len(), 1);
            assert!(f[0].key);
            let p = c.slice(false, true, 5);
            let f = send(&mut a, 6, 500, true, &[p]);
            assert_eq!(f.len(), 1);
            assert!(!f[0].key);
        }
    }

    #[test]
    fn continuation_slice_without_open_picture_is_dropped() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            assert_eq!(send(&mut a, 1, 100, true, &key_packet(c, 0)).len(), 1);
            let cont = c.slice(false, false, 1);
            assert!(send(&mut a, 2, 200, true, &[cont]).is_empty());
            let p = c.slice(false, true, 2);
            let f = send(&mut a, 3, 300, true, &[p.clone()]);
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].data, length_prefixed(&[p]));
        }
    }

    #[test]
    fn empty_and_short_nals_do_not_panic() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            assert!(a.push(&[], packet(1, 10, true)).is_empty());
            let short = if c.h265() {
                vec![vec![0x20u8], vec![0x28, 1]]
            } else {
                vec![vec![0x65u8], vec![0x61u8]]
            };
            let mut nals = vec![vec![]];
            nals.extend(short);
            assert!(send(&mut a, 2, 20, true, &nals).is_empty());
            let f = send(&mut a, 3, 30, true, &key_packet(c, 0));
            assert_eq!(f.len(), 1);
        }
    }

    #[test]
    fn start_code_lengths_and_trailing_zero_bytes() {
        for c in CODECS {
            let mut a = Assembler::new(c.h265());
            a.begin();
            let mut k = c.slice(true, true, 0);
            k.push(0);
            let mut bytes = Vec::new();
            let mut put = |code: &[u8], n: &[u8]| {
                bytes.extend_from_slice(code);
                bytes.extend_from_slice(n);
            };
            if c.h265() {
                put(&[0, 0, 1], &c.vps(0));
            }
            put(&[0, 0, 0, 1], &c.sps(1));
            put(&[0, 0, 1], &c.pps(1));
            put(&[0, 0, 0, 1], &k);
            let f = a.push(&bytes, packet(1, 10, true));
            assert_eq!(f.len(), 1);
            assert_eq!(f[0].data, length_prefixed(&[k]));
            assert_eq!(f[0].params.sps, vec![c.sps(1)]);
            assert_eq!(f[0].params.pps, vec![c.pps(1)]);
        }
    }
}
