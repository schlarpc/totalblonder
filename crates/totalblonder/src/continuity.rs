//! An input's time stamps, made to run on across a jump.
//!
//! An input's stamps jump when its content is spliced: a file played again from its start, a
//! program change at the source, an encoder that starts anew, a wrap. The pictures and the
//! sound on the two sides of the jump follow each other all the same, and they are shown that
//! way: the stamps after the jump are moved so that the first picture follows the last one
//! before it by one picture's time, and everything else of the input moves with it. The
//! decoders, the time line and the sample clock then see one input that never stopped.
//!
//! A jump is a decoding time that goes back by more than [`BACK`], or forward by more than
//! [`FORWARD`] beyond what the wall clock explains (an input that was away for ten seconds and
//! comes back ten seconds on has not jumped: it has lost ten seconds, and its stamps are left
//! alone).
//!
//! The video decides where the input goes on (its pictures must be evenly spaced; the sound
//! of the two sides may overlap or leave a gap by what the splice was off, which the sample
//! clock fills or cuts). When another stream's packet is the first after a jump, the input
//! moves by that stream's reckoning until the first picture comes.
//!
//! Each stretch between jumps is a *run* (as is each time the input announces its streams):
//! the input's own time within the run is what subtitles and the like are timed by
//! ([`Continuity::media`]).

use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use tb_media::{Packet, Rational, StreamIndex};

/// A decoding time this far before the last one is a jump: 0.5 s, 27 MHz ticks.
pub const BACK: i64 = 27_000_000 / 2;
/// A decoding time this far beyond where the wall clock puts it is a jump: 1 s.
pub const FORWARD: i64 = 27_000_000;
/// The step of a stream that has not shown one: 1/30 s.
const STEP: i64 = 900_000;
/// The longest step taken from a stream's own stamps: 0.2 s.
const STEP_MAX: i64 = 27_000_000 / 5;
/// Runs remembered for [`Continuity::media`]: pictures of older ones have left the decoder.
const RUNS: usize = 8;

#[derive(Debug, Clone, Copy)]
struct Last {
    /// The stream's last decoding time as sent on, 27 MHz ticks.
    at: i64,
    /// What separates its packets.
    step: i64,
    /// When that packet came.
    arrival: Instant,
}

/// The stamps of one input ([module documentation](self)).
#[derive(Debug, Default)]
pub struct Continuity {
    /// Added to every stamp, 27 MHz ticks.
    offset: i64,
    streams: HashMap<StreamIndex, Last>,
    /// A stream other than the video was first across a jump: the next picture decides.
    video_due: bool,
    /// The next picture (or packet, without video) starts a run.
    run_due: bool,
    /// The runs: where each starts (a presentation time as sent on) and its number.
    runs: VecDeque<(i64, u32)>,
    count: u32,
    /// Jumps carried over.
    pub jumps: u64,
}

impl Continuity {
    #[cfg(test)]
    fn clone_for_test(&self) -> Self {
        Self {
            offset: self.offset,
            streams: self.streams.clone(),
            video_due: self.video_due,
            run_due: self.run_due,
            runs: self.runs.clone(),
            count: self.count,
            jumps: self.jumps,
        }
    }

    /// No packet seen.
    pub fn new() -> Self {
        Self::default()
    }

    /// The input announced its streams (a connection, a file from its start): its next
    /// picture starts a run.
    pub fn announced(&mut self) {
        self.run_due = true;
    }

    /// Moves packet `p` (of a stream with time base `tb`) as the input goes on now, without
    /// letting it decide anything: for a sparse stream such as subtitles, whose packets come
    /// seconds apart, so that a decoder thread that was held up for a second does not read
    /// their spacing as a jump.
    pub fn follow(&self, p: &mut Packet, tb: Rational) {
        let moved = Rational::MPEG_27M.rescale(self.offset, tb);
        p.pts = p.pts.map(|t| t.saturating_add(moved));
        p.dts = p.dts.map(|t| t.saturating_add(moved));
    }

    /// The next picture starts a run: a time stamped now belongs to that run, which
    /// [`Continuity::media`] does not know yet.
    pub fn run_due(&self) -> bool {
        self.run_due
    }

    /// Stamps packet `p` of a stream with time base `tb`, which came at `arrival`: its
    /// times as the input goes on. `video`: it is of the input's video stream; `has_video`:
    /// the input has one.
    pub fn stamp(
        &mut self,
        p: &mut Packet,
        tb: Rational,
        video: bool,
        has_video: bool,
        arrival: Instant,
    ) {
        let Some(own) = p.dts.or(p.pts) else { return };
        let own = tb.rescale(own, Rational::MPEG_27M);
        let mut at = own.saturating_add(self.offset);
        let decides = video || !has_video;
        let last = self.streams.get(&p.stream).copied();
        if let Some(l) = last {
            let ahead = at - l.at;
            let wall = (arrival.saturating_duration_since(l.arrival).as_nanos() * 27 / 1000)
                .min(i64::MAX as u128) as i64;
            let jumped = ahead < -BACK || (ahead > FORWARD && ahead - wall > FORWARD);
            if jumped || (decides && self.video_due) {
                // the stream goes on one step after its last packet
                self.offset = self.offset.saturating_add(l.at + l.step - at);
                at = l.at + l.step;
                if jumped {
                    self.jumps += 1;
                }
                self.video_due = !decides;
                self.run_due |= decides;
            }
        }
        let step = match last {
            Some(l) if (1..=STEP_MAX).contains(&(at - l.at)) => at - l.at,
            Some(l) => l.step,
            None => p
                .duration
                .map(|d| tb.rescale(d, Rational::MPEG_27M))
                .filter(|d| (1..=STEP_MAX).contains(d))
                .unwrap_or(STEP),
        };
        self.streams.insert(p.stream, Last { at, step, arrival });
        let moved = Rational::MPEG_27M.rescale(self.offset, tb);
        p.pts = p.pts.map(|t| t.saturating_add(moved));
        p.dts = p.dts.map(|t| t.saturating_add(moved));
        if decides && self.run_due {
            self.run_due = false;
            self.count += 1;
            let start = p.pts.map_or(at, |t| tb.rescale(t, Rational::MPEG_27M));
            self.runs.push_back((start, self.count));
            while self.runs.len() > RUNS {
                self.runs.pop_front();
            }
        }
    }

    /// The run a picture presented at `ticks` (27 MHz, as sent on) belongs to, and the
    /// input's time within the run, ms. `None` before the first run.
    pub fn media(&self, ticks: i64) -> Option<(u32, i64)> {
        self.runs
            .iter()
            .rev()
            .find(|(start, _)| *start <= ticks)
            .or(self.runs.front())
            .map(|&(start, run)| (run, (ticks - start).max(0) / 27_000))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const V: StreamIndex = StreamIndex(0);
    const A: StreamIndex = StreamIndex(1);

    fn pkt(stream: StreamIndex, t90k: i64) -> Packet {
        Packet {
            stream,
            pts: Some(t90k),
            dts: Some(t90k),
            duration: None,
            keyframe: false,
            data: vec![],
        }
    }

    /// Sends a packet and returns its decoding time as sent on, 90 kHz.
    fn send(c: &mut Continuity, stream: StreamIndex, t: i64, at: Instant) -> i64 {
        let mut p = pkt(stream, t);
        c.stamp(&mut p, Rational::MPEG_90K, stream == V, true, at);
        p.dts.unwrap()
    }

    /// Subtitles are sparse: a decoder thread held up for a second takes two cues 4 s apart
    /// in the input as 3 s apart, which `stamp` reads as a jump, and a run starts for
    /// nothing (seen on bagel with three programs: a new run every 4 s, the ASS track's
    /// spacing, and the captions of every run cut). `follow` moves them with the input and
    /// decides nothing.
    #[test]
    fn sparse_packets_follow_and_do_not_jump() {
        const T: StreamIndex = StreamIndex(2);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut c = Continuity::new();
        c.announced();
        for k in 0..300i64 {
            let mut p = pkt(V, k * 3003);
            c.stamp(&mut p, Rational::MPEG_90K, true, true, at(k as u64 * 33));
        }
        let runs = c.media(0).map(|r| r.0);
        // with `stamp`, the late arrival is a jump
        let mut s = c.clone_for_test();
        let mut a = pkt(T, 90_000);
        s.stamp(&mut a, Rational::MPEG_90K, false, true, at(1_000));
        let mut b = pkt(T, 450_000);
        s.stamp(&mut b, Rational::MPEG_90K, false, true, at(1_000 + 2_900));
        assert_eq!(s.jumps, 1);
        // with `follow`, nothing moves but the stamps, by the input's offset
        let mut b = pkt(T, 450_000);
        c.follow(&mut b, Rational::MPEG_90K);
        assert_eq!((b.pts, c.jumps), (Some(450_000), 0));
        assert_eq!(c.media(0).map(|r| r.0), runs);
    }

    #[test]
    fn a_file_played_again_goes_on_where_it_stopped() {
        let t0 = Instant::now();
        let mut c = Continuity::new();
        c.announced();
        let mut out = Vec::new();
        // three passes of a file of one second at 30 Hz, its sound beside it
        for pass in 0..3u64 {
            for k in 0..30i64 {
                let at = t0 + Duration::from_millis(pass * 1000 + k as u64 * 33);
                out.push(send(&mut c, V, 1000 + k * 3000, at));
                send(&mut c, A, 1000 + k * 3000, at);
            }
        }
        // every picture one step after the one before, across both jumps
        assert!(out.windows(2).all(|w| w[1] - w[0] == 3000), "{out:?}");
        assert_eq!(c.jumps, 2);
        // each pass is a run, timed from its own start
        assert_eq!(c.media(1000 * 300), Some((1, 0)));
        assert_eq!(c.media((1000 + 32 * 3000) * 300), Some((2, 66)));
        assert_eq!(c.media((1000 + 89 * 3000) * 300), Some((3, 966)));
    }

    #[test]
    fn the_sound_moves_with_the_pictures() {
        let t0 = Instant::now();
        let mut c = Continuity::new();
        for k in 0..5i64 {
            send(&mut c, V, k * 3000, t0);
            send(&mut c, A, k * 3000 + 500, t0);
        }
        // the jump: the picture first, then the sound of the same moment
        let v = send(&mut c, V, 900_000, t0);
        let a = send(&mut c, A, 900_500, t0);
        assert_eq!((v, a - v), (5 * 3000, 500));
    }

    #[test]
    fn sound_first_across_a_jump_is_set_right_by_the_first_picture() {
        let t0 = Instant::now();
        let mut c = Continuity::new();
        for k in 0..5i64 {
            send(&mut c, V, k * 3000, t0);
            send(&mut c, A, k * 3000, t0);
        }
        // sound first, 700 ticks before the picture it belongs to would say
        send(&mut c, A, 500_000, t0);
        let v = send(&mut c, V, 500_700, t0);
        assert_eq!(v, 5 * 3000);
        // and from there both run on together
        assert_eq!(send(&mut c, A, 503_700, t0), 6 * 3000);
        assert_eq!(c.jumps, 1);
    }

    #[test]
    fn time_lost_is_not_a_jump() {
        let t0 = Instant::now();
        let mut c = Continuity::new();
        send(&mut c, V, 0, t0);
        send(&mut c, V, 3000, t0);
        // ten seconds on, ten seconds later: the input was away
        let v = send(&mut c, V, 903_000, t0 + Duration::from_secs(10));
        assert_eq!((v, c.jumps), (903_000, 0));
        // ten seconds on at once: spliced
        let v = send(&mut c, V, 1_806_000, t0 + Duration::from_secs(10));
        assert_eq!((v, c.jumps), (906_000, 1));
        // reordering and small steps back are not jumps
        let v = send(&mut c, V, 1_806_000 - 9000, t0 + Duration::from_secs(10));
        assert_eq!((v, c.jumps), (906_000 - 9000, 1));
    }
}
