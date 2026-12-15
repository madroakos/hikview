//! Playout buffer: holds media on the camera's own timestamps and releases it on a steady
//! local schedule, so uneven arrival stops stuttering the picture.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// How long after its camera timestamp a frame or audio payload is shown.
pub const DELAY: Duration = Duration::from_millis(200);

/// A FIFO of items stamped with RTP timestamps, released `DELAY` behind the camera's own
/// schedule. Uneven arrival is absorbed; anything that arrives after its due time is
/// released at once, never dropped.
pub struct Pacer<T> {
    rate: u32,              // clock ticks per second
    epoch: Option<Instant>, // local reference; times are signed microseconds from it
    last: u32,              // raw timestamp of the last push
    media: i64,             // unwrapped tick count at the last push
    base: i64,              // local time at which media tick 0 would arrive (least delay seen)
    queue: VecDeque<(i64, T)>,
    /// Pushes that arrived after their due time.
    pub late: u64,
    /// Total pushes.
    pub pushed: u64,
}

impl<T> Pacer<T> {
    pub fn new(clock_rate: u32) -> Self {
        Pacer {
            rate: clock_rate.max(1),
            epoch: None,
            last: 0,
            media: 0,
            base: 0,
            queue: VecDeque::new(),
            late: 0,
            pushed: 0,
        }
    }

    fn media_us(&self, m: i64) -> i64 {
        m * 1_000_000 / self.rate as i64
    }

    /// Local microseconds at which media time `m` is due. Computed here rather than
    /// stored, so a base change moves every queued item together.
    fn due_us(&self, m: i64) -> i64 {
        self.base + self.media_us(m) + DELAY.as_micros() as i64
    }

    /// Schedules `item` at the arrival time its timestamp implies.
    pub fn push(&mut self, ts: u32, now: Instant, item: T) {
        let (m, delta) = match self.epoch {
            None => (0, 0),
            Some(_) => {
                let d = ts.wrapping_sub(self.last) as i32 as i64;
                (self.media + d, d)
            }
        };
        self.last = ts;
        self.media = m;
        self.pushed += 1;
        let now_us = now
            .saturating_duration_since(*self.epoch.get_or_insert(now))
            .as_micros() as i64;
        let media_us = self.media_us(m);
        let predicted = self.base + media_us;
        if now_us > predicted + DELAY.as_micros() as i64 {
            self.late += 1;
        }
        if now_us < predicted {
            // ahead of the least-delay schedule: tighten it to this packet
            self.base = now_us - media_us;
        } else if now_us - predicted > 1_000_000 {
            // over a second behind: the timestamps jumped, start over from this packet.
            // After a jump back, queued items would be due far in the future: cap them.
            self.base = now_us - media_us;
            for (queued, _) in &mut self.queue {
                *queued = (*queued).min(m);
            }
        } else {
            // behind the schedule: creep toward this packet's arrival, at most 1 ms per
            // second of media, never past it (the cap also absorbs clock drift)
            let cap = now_us - media_us;
            self.base = (self.base + delta * 1000 / self.rate as i64).min(cap);
        }
        self.queue.push_back((m, item));
    }

    /// Oldest item whose due time has passed (strict FIFO order).
    pub fn pop_due(&mut self, now: Instant) -> Option<T> {
        let epoch = self.epoch?;
        let now_us = now.saturating_duration_since(epoch).as_micros() as i64;
        if self.due_us(self.queue.front()?.0) > now_us {
            return None;
        }
        self.queue.pop_front().map(|(_, item)| item)
    }

    /// When the oldest queued item becomes due (None when nothing is queued).
    pub fn next_due(&self) -> Option<Instant> {
        let epoch = self.epoch.as_ref()?;
        let us = self.due_us(self.queue.front()?.0);
        Some(if us <= 0 {
            *epoch
        } else {
            epoch
                .checked_add(Duration::from_micros(us as u64))
                .unwrap_or(*epoch)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, us: i64) -> Instant {
        t0 + Duration::from_micros(us.max(0) as u64)
    }

    fn us_since(t0: Instant, t: Instant) -> i64 {
        t.saturating_duration_since(t0).as_micros() as i64
    }

    /// Feeds arrivals in arrival order and pops at exact event times; returns each item's
    /// pop time, in FIFO order.
    fn playout(p: &mut Pacer<usize>, t0: Instant, arrivals: &[i64], tss: &[u32]) -> Vec<i64> {
        let (mut next, mut now, mut guard) = (0usize, 0i64, 0u32);
        let mut pops = vec![];
        while pops.len() < tss.len() {
            guard += 1;
            assert!(guard < 10_000_000, "simulation stalled");
            while next < arrivals.len() && arrivals[next] <= now {
                p.push(tss[next], at(t0, arrivals[next]), next);
                next += 1;
            }
            if let Some(item) = p.pop_due(at(t0, now)) {
                assert_eq!(item, pops.len(), "FIFO order");
                pops.push(now);
            }
            if pops.len() == tss.len() {
                break;
            }
            assert!(
                next < arrivals.len() || p.next_due().is_some(),
                "items were lost"
            );
            let arrival = if next < arrivals.len() {
                arrivals[next]
            } else {
                i64::MAX
            };
            let due = p.next_due().map_or(i64::MAX, |d| us_since(t0, d));
            let step = arrival.min(due);
            if step > now {
                now = step;
            }
        }
        pops
    }

    #[test]
    fn uneven_arrival_plays_out_evenly() {
        let t0 = Instant::now();
        let mut p = Pacer::<usize>::new(90_000);
        let n = 500;
        // scheduled every 40 ms, arriving 0 to 120 ms late (0 recurs, so the least delay
        // keeps being seen; steps of 20 ms keep the arrival order intact)
        const JITTER_MS: [i64; 12] = [0, 20, 40, 60, 80, 100, 120, 100, 80, 60, 40, 20];
        let arrivals: Vec<i64> = (0..n)
            .map(|i| i as i64 * 40_000 + JITTER_MS[(i % 12) as usize] * 1_000)
            .collect();
        let tss: Vec<u32> = (0..n).map(|i| 3600 * i as u32).collect();
        let pops = playout(&mut p, t0, &arrivals, &tss);
        assert_eq!(p.late, 0, "no packet arrives after its due time");
        for w in pops.windows(2) {
            assert!(
                (w[1] - w[0] - 40_000).abs() <= 1_500,
                "spacing {} us, want 40 ms",
                w[1] - w[0]
            );
        }
    }

    #[test]
    fn late_frame_shown_at_once_in_order() {
        let t0 = Instant::now();
        let mut p = Pacer::<usize>::new(90_000);
        p.push(3600, at(t0, 40_000), 0);
        p.push(7200, at(t0, 80_000), 1);
        // frame 2 is due at 320 ms but arrives at 600 ms
        p.push(10_800, at(t0, 600_000), 2);
        assert_eq!(p.late, 1);
        let now = at(t0, 600_000);
        assert_eq!(p.pop_due(now), Some(0), "strict FIFO, nothing dropped");
        assert_eq!(p.pop_due(now), Some(1));
        assert_eq!(p.pop_due(now), Some(2), "the late frame comes out at once");
        assert_eq!(p.pop_due(now), None);
    }

    #[test]
    fn timestamp_wrap_keeps_spacing() {
        let t0 = Instant::now();
        let mut p = Pacer::<usize>::new(90_000);
        let n = 400;
        // starts 5 s before the u32 wrap; the stream runs across it
        let start = u32::MAX - 450_000;
        let arrivals: Vec<i64> = (0..n).map(|i| i as i64 * 40_000).collect();
        let tss: Vec<u32> = (0..n)
            .map(|i| start.wrapping_add(3600 * i as u32))
            .collect();
        let pops = playout(&mut p, t0, &arrivals, &tss);
        for w in pops.windows(2) {
            assert_eq!(w[1] - w[0], 40_000, "exact 40 ms spacing across the wrap");
        }
    }

    #[test]
    fn timestamp_jump_reanchors() {
        let t0 = Instant::now();
        let mut p = Pacer::<usize>::new(90_000);
        for i in 0..10 {
            p.push(3600 * i as u32, at(t0, 40_000 * i as i64), i);
        }
        // the timestamps jump an hour while arrival keeps the cadence
        p.push(3600 * 10 + 3600 * 90_000, at(t0, 400_000), 10);
        assert_eq!(p.late, 0);
        for i in 0..10 {
            assert_eq!(
                p.pop_due(at(t0, 400_000)),
                Some(i),
                "old frames due at once"
            );
        }
        assert_eq!(
            p.next_due().map(|d| us_since(t0, d)),
            Some(600_000),
            "re-anchored: due DELAY after arrival"
        );
        assert_eq!(p.pop_due(at(t0, 600_000)), Some(10));
    }

    #[test]
    fn backward_timestamp_jump_does_not_freeze_queued_frames() {
        let t0 = Instant::now();
        let mut p = Pacer::<usize>::new(90_000);
        for i in 0..10 {
            p.push(400_000_000 + 3600 * i as u32, at(t0, 40_000 * i as i64), i);
        }
        p.push(1000, at(t0, 400_000), 10);
        let end = at(t0, 400_000) + DELAY;
        let shown: Vec<usize> = std::iter::from_fn(|| p.pop_due(end)).collect();
        assert_eq!(shown, (0..=10).collect::<Vec<_>>());
    }

    #[test]
    fn camera_clock_drift_stays_bounded() {
        for ppm in [-100, 100] {
            let t0 = Instant::now();
            let mut p = Pacer::<usize>::new(90_000);
            let n = 2 * 3600 * 25; // two simulated hours at 25 fps
            let arrivals: Vec<i64> = (0..n).map(|i| i as i64 * 40_000).collect();
            // the camera's timestamps run `ppm` parts per million off
            let tss: Vec<u32> = (0..n)
                .map(|i| (i as i64 * 3600 * (1_000_000 + ppm as i64) / 1_000_000) as u32)
                .collect();
            let pops = playout(&mut p, t0, &arrivals, &tss);
            assert_eq!(p.late, 0, "ppm {ppm}: nothing arrives late");
            for (i, pop) in pops.iter().enumerate() {
                assert!(
                    *pop - arrivals[i] <= 200_000 + 1_000,
                    "ppm {ppm}: frame {i} waited {} us",
                    pop - arrivals[i]
                );
            }
        }
    }
}
