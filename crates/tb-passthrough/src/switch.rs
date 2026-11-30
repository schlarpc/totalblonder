//! Switch plans: what the server does when a program goes from its encoder to passthrough and
//! back, in the terms of its existing mid-stream stream change (SPEC §12.1).
//!
//! **Video: a splice with no shared buffer.** The old stream ends cleanly (MPEG-2
//! `sequence_end_code`, H.264 end of sequence) and the new one starts at a random access point
//! with its own multiplexer parameters (`tb_mux::VideoReconfig`). No byte of the new stream is
//! delivered before the old stream's last decoding time (`not_before`, the multiplexer's hold):
//! the old stream has then left the decoder's buffers, so the two never share one, whatever
//! their levels and rates (H.222.0 Annex K.3.3 asks only that the spliced stream put no more in
//! the T-STD than the streams alone do; this puts each alone). The new stream's first
//! decoding time comes a *start delay* after `not_before`, and its buffer model is made to
//! count on delivery from `not_before`: an encoder starts with a buffer filled for that delay
//! (x264's `vbv_buffer_init`), a passed stream is verified with its delivery starting there
//! ([`crate::delivery`]). The start delay is what the new stream's first picture needs, not
//! its whole buffer delay D, so the gap is short: a picture's worth or a few, not D.
//!
//! - Into passthrough: the gate finds the latest `not_before` from which the first group still
//!   fits the program's ceiling, and gives the last presentation time the encoder may still
//!   code (`encoder_last_pts`, at most `not_before`: no picture is decoded after it is
//!   presented). The server may let an encoder whose decoding times lie R pictures before its
//!   presentation times code up to R pictures more, so its last DTS is still at or before
//!   `not_before`. For H.264 the encoder's last picture is an IDR picture, so the random access
//!   interval across the switch is the gap itself ([`max_rap_interval`]).
//! - Out of passthrough: the gate has released the last access unit with the end of sequence
//!   appended (`ReleasedAu::ends_stream`) and says where it ended ([`SwitchPlan::ToEncoder`]).
//!   The server starts the encoder with [`encoder_start`]: its first picture right after the
//!   passed stream's last, unless its first picture needs a longer start delay or (H.264) the
//!   interval from the passed stream's last random access point would be too long.
//!
//! **Audio.** AC-3 and E-AC-3 syncframes are each decodable alone, and both paths stamp
//! frames on the same 32 ms grid, so a track switches at a frame boundary with no gap
//! ([`AudioSwitch`]).

use tb_timeline::Ticks27;

use crate::config::HZ;

use crate::delivery::MuxParams;

/// A video switch, as plain data the server executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPlan {
    /// From the encoder to the input's access units.
    ToPassthrough {
        /// The last presentation time the encoder may code (at most `not_before`); it ends
        /// its stream after that picture (sequence_end_code or end of sequence).
        encoder_last_pts: Ticks27,
        /// The encoder's last decoding time must be at or before this; the passed stream is
        /// delivered from it on (`params.not_before`).
        not_before: Ticks27,
        /// Decoding time of the first passed-through access unit.
        first_dts: Ticks27,
        /// Presentation time of the first passed-through picture (in display order).
        first_pts: Ticks27,
        /// The multiplexer parameters of the passed-through stream (also on its first
        /// released access unit).
        params: MuxParams,
    },
    /// From the input's access units back to the encoder.
    ToEncoder {
        /// Decoding time of the last passed-through access unit.
        passthrough_last_dts: Ticks27,
        /// When the last passed-through picture stops being shown (its PTS plus its
        /// duration).
        passthrough_end: Ticks27,
        /// Decoding time of the passed stream's last random access point (the first access
        /// unit of its last released group).
        passthrough_last_rap: Ticks27,
        /// The latest presentation time the encoder's first picture may have (on the frame
        /// grid): the passed stream's last DTS plus the encoder's D and three frame periods,
        /// or the encoder lead from now. The server starts it earlier when it can
        /// ([`encoder_start`]).
        encoder_first_pts: Ticks27,
    },
}

/// An audio switch at a frame boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioSwitch {
    /// From the encoder to passthrough: the encoder's frames up to (not including) this PTS,
    /// the input's from it.
    ToPassthrough {
        /// The first passed-through frame's PTS.
        at: Ticks27,
    },
    /// From passthrough to the encoder: the input's frames up to (not including) this PTS,
    /// the encoder's from it.
    ToEncoder {
        /// The first encoded frame's PTS.
        at: Ticks27,
    },
}

/// The longest interval SCTE 128-2 §6.4.2.3 allows between the decoding times of successive
/// random access points of an H.264 stream with frame period `period`: 1 s "with appropriate
/// adjustment (less than two pictures)", less one 90 kHz tick (the resolution of the time
/// stamps that carry it).
pub fn max_rap_interval(period: Ticks27) -> Ticks27 {
    Ticks27(HZ + 2 * period.0 - 300)
}

/// A new encoder's stream after an old stream that has ended (out of passthrough, a step to
/// another format): what [`encoder_start`] needs. Times are 27 MHz ticks on the program's
/// clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderSplice {
    /// The old stream's last decoding time, or a time at or after it.
    pub old_last_dts: Ticks27,
    /// When the old stream's last picture stops being shown, or a time at or after it.
    pub old_end: Ticks27,
    /// H.264: the decoding time of the old stream's last random access point (or a time at
    /// or before it), for SCTE 128-2 §6.4.2.3. `None`: no interval rule (MPEG-2).
    pub old_last_rap: Option<Ticks27>,
    /// The earliest presentation time the new encoder can be given.
    pub earliest: Ticks27,
    /// The new stream's frame grid: its pictures are presented at `origin + k · period`.
    pub origin: Ticks27,
    /// Its frame period.
    pub period: Ticks27,
    /// Its first decoding time lies `reorder` pictures before its first presentation time
    /// (the encoder's reordering depth), each between `shortest` and `longest` long.
    pub reorder: u32,
    /// The shortest picture (a frame period: no format of the server has shorter ones).
    pub shortest: Ticks27,
    /// The longest picture (three fields or three frame periods in film mode).
    pub longest: Ticks27,
    /// The new stream's buffer delay D.
    pub buffer_delay: Ticks27,
    /// The start delay its first picture should have, at least one frame period and at most
    /// D: room for an IDR picture of any content at its rate.
    pub want: Ticks27,
    /// The latest its first DTS may be for another rule (the old stream's last PES and the
    /// new one's first within TR 101 290's 700 ms), if any; kept as the random access
    /// interval is.
    pub latest_first_dts: Option<Ticks27>,
}

/// Where a new encoder's stream starts after an old one ([`encoder_start`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderStart {
    /// No byte of the new stream is delivered before this (the old stream's last DTS).
    pub not_before: Ticks27,
    /// The new stream's first presentation time (on its grid).
    pub first_pts: Ticks27,
    /// The least time from `not_before` to the new stream's first decoding time (at least a
    /// frame period, at most D): what its encoder's buffer may count on before its first
    /// picture is removed.
    pub start_delay: Ticks27,
    /// The longest the interval between the old stream's last random access point and the
    /// new stream's first can be, when a rule applies.
    pub rap_interval: Option<Ticks27>,
    /// The interval is longer than SCTE 128-2 allows, or the first DTS later than
    /// `latest_first_dts`: no start keeps it (the old stream's last random access point was
    /// too far before its end, or it was delivered too early).
    pub rap_late: bool,
}

/// Plans a new encoder's start after an old stream (SPEC §12.1): its first picture as soon as
/// the old stream's last has been shown and its buffer has the wanted start delay; for H.264
/// no later than the random access interval allows, the start delay shortened to fit (never
/// below a frame period). The gap is what the delay needs beyond the pictures' reordering.
pub fn encoder_start(s: &EncoderSplice) -> EncoderStart {
    let period = s.period.0.max(1);
    let r = i64::from(s.reorder);
    let grid_up = |t: i64| {
        let k = (i128::from(t) - i128::from(s.origin.0)).div_euclid(i128::from(period));
        let mut g = i128::from(s.origin.0) + k * i128::from(period);
        if g < i128::from(t) {
            g += i128::from(period);
        }
        i64::try_from(g).unwrap_or(i64::MAX)
    };
    let grid_down = |t: i64| {
        let k = (i128::from(t) - i128::from(s.origin.0)).div_euclid(i128::from(period));
        i64::try_from(i128::from(s.origin.0) + k * i128::from(period)).unwrap_or(i64::MIN)
    };
    let d = s.buffer_delay.0.max(period);
    let want = s.want.0.clamp(period, d);
    let n = s.old_last_dts.0;
    // never before the old stream's last picture has been shown, nor before it can be given
    let floor = s.old_end.0.max(s.earliest.0);
    // with this first PTS the first DTS is at least `n + delay`
    let pts_for = |delay: i64| grid_up(floor.max(n + delay + r * s.longest.0));
    let mut first = pts_for(want);
    let mut rap_late = false;
    let limit = s
        .old_last_rap
        .map(|rap| (rap.0, max_rap_interval(s.period).0));
    let cap = match (limit.map(|(rap, l)| rap + l), s.latest_first_dts) {
        (Some(a), Some(b)) => Some(a.min(b.0)),
        (a, b) => a.or(b.map(|t| t.0)),
    };
    if let Some(cap) = cap {
        // the first DTS is at most `first − r · shortest`
        let latest = grid_down(cap + r * s.shortest.0);
        if first > latest {
            let least = pts_for(period);
            if least <= latest {
                first = latest;
            } else {
                first = least;
                rap_late = true;
            }
        }
    }
    let start_delay = (first - r * s.longest.0 - n).clamp(0, d);
    EncoderStart {
        not_before: Ticks27(n),
        first_pts: Ticks27(first),
        start_delay: Ticks27(start_delay),
        rap_interval: limit.map(|(rap, _)| Ticks27(first - r * s.shortest.0 - rap)),
        rap_late,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: i64 = 900_900;

    fn splice() -> EncoderSplice {
        EncoderSplice {
            old_last_dts: Ticks27(100 * T),
            old_end: Ticks27(103 * T),
            old_last_rap: Some(Ticks27(90 * T)),
            earliest: Ticks27(50 * T),
            origin: Ticks27(0),
            period: Ticks27(T),
            reorder: 2,
            shortest: Ticks27(T),
            longest: Ticks27(T),
            buffer_delay: Ticks27(HZ / 2),
            want: Ticks27(T),
            latest_first_dts: None,
        }
    }

    /// With a start delay of one picture and the same reordering on both sides, the new
    /// stream's first picture follows the old one's last: no gap, its first DTS one frame
    /// period after the old one's last.
    #[test]
    fn seamless_when_one_picture_is_enough() {
        let e = encoder_start(&splice());
        assert_eq!(e.first_pts, Ticks27(103 * T));
        assert_eq!(e.start_delay, Ticks27(T));
        assert_eq!(e.not_before, Ticks27(100 * T));
        assert_eq!(e.rap_interval, Some(Ticks27(11 * T)));
        assert!(!e.rap_late);
    }

    /// A longer wanted delay moves the first picture later, by whole frame periods.
    #[test]
    fn the_wanted_delay_costs_its_pictures() {
        let e = encoder_start(&EncoderSplice {
            want: Ticks27(4 * T + 1),
            ..splice()
        });
        assert_eq!(e.first_pts, Ticks27(107 * T));
        assert!(e.start_delay.0 > 4 * T);
    }

    /// When the old stream's last random access point is long before its end, the start
    /// delay gives way to SCTE 128-2's interval, down to one frame period.
    #[test]
    fn the_random_access_interval_wins_over_the_wanted_delay() {
        let limit = max_rap_interval(Ticks27(T)).0;
        // the old stream's last RAP: a little less than the limit before its end
        let s = EncoderSplice {
            old_last_rap: Some(Ticks27(100 * T - limit + 4 * T)),
            want: Ticks27(HZ / 2),
            ..splice()
        };
        let e = encoder_start(&s);
        assert!(!e.rap_late);
        assert!(e.rap_interval.unwrap().0 <= limit);
        assert!(e.start_delay.0 >= T && e.start_delay.0 < HZ / 2);
        assert!(e.first_pts.0 >= s.old_end.0);
        // too far back for even one picture: said so, and the least start is used
        let late = EncoderSplice {
            old_last_rap: Some(Ticks27(100 * T - limit)),
            ..s
        };
        let e = encoder_start(&late);
        assert!(e.rap_late);
        assert_eq!(e.start_delay, Ticks27(T));
        // MPEG-2: no rule
        let e = encoder_start(&EncoderSplice {
            old_last_rap: None,
            ..late
        });
        assert!(!e.rap_late && e.rap_interval.is_none());
        // another latest first DTS shortens the delay the same way
        let e = encoder_start(&EncoderSplice {
            old_last_rap: None,
            latest_first_dts: Some(Ticks27(100 * T + 3 * T)),
            want: Ticks27(HZ / 2),
            ..splice()
        });
        assert!(!e.rap_late);
        assert!(e.first_pts.0 - 2 * T <= 103 * T && e.start_delay.0 >= T);
    }

    /// The first picture is never before the old stream's last has been shown, nor before
    /// it can be given, and is on the grid.
    #[test]
    fn not_before_the_old_end_or_now() {
        let e = encoder_start(&EncoderSplice {
            old_end: Ticks27(103 * T + 7),
            ..splice()
        });
        assert_eq!(e.first_pts, Ticks27(104 * T));
        let e = encoder_start(&EncoderSplice {
            earliest: Ticks27(120 * T),
            ..splice()
        });
        assert_eq!(e.first_pts, Ticks27(120 * T));
    }
}
