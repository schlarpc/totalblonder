//! The decoding clock of one session (H.262 Annex C.9 to C.12): the time at which each coded
//! picture is decoded, in display units (fields of an interlaced sequence, frames of a
//! progressive one) from the first picture's decoding time.
//!
//! The encoder codes pictures in coding order, each shown for 1, 2 or 3 display units
//! (repeat_first_field, H.262 6.3.10), as I, P or B pictures. The buffer model
//! ([`crate::vbv`]) takes a picture's decoding time from here, and so does its DTS.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

use vstd::prelude::*;

verus! {

/// The decoding clock of a session that codes B pictures (low_delay = 0).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeClock {
    /// Display units from the first coded picture's decoding time to the next coded
    /// picture's.
    pub units: u64,
    /// Display units of the I or P picture coded last; before the first picture, one frame
    /// period.
    pub anchor: u8,
}

impl DecodeClock {
    /// The clock of a session with `upf` display units per frame period (2: an interlaced
    /// sequence; 1: a progressive one), before its first picture.
    pub fn new(upf: u8) -> (r: Self) {
        DecodeClock { units: 0, anchor: upf }
    }

    /// A picture shown for `dur` display units (0 is taken as 1) has been coded, as a B
    /// picture when `b`: the clock advances to the next picture's decoding time. Saturates
    /// at `u64::MAX`.
    pub fn coded(&mut self, dur: u8, b: bool) {
        let dur = if dur == 0 { 1u8 } else { dur };
        let step: u64 = if b { dur as u64 } else { self.anchor as u64 };
        self.units = if self.units > u64::MAX - step { u64::MAX } else { self.units + step };
        if !b {
            self.anchor = dur;
        }
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::DecodeClock;

    /// The clock as it was in the encoder's session (`Session::coded`, until the move here),
    /// for the comparison below.
    struct Old {
        dec_units: u64,
        prev_anchor: u8,
    }

    impl Old {
        fn coded(&mut self, dur: u8, b: bool) {
            let dur = dur.max(1);
            if b {
                self.dec_units += u64::from(dur);
            } else {
                self.dec_units += u64::from(self.prev_anchor);
                self.prev_anchor = dur;
            }
        }
    }

    /// The move is a refactor (CLAUDE.md rule 15): on random runs of pictures of 0 to 3
    /// units, B or not, from either sequence type, the new clock is the old one after every
    /// picture, its whole state.
    #[test]
    fn the_clock_is_the_session_s_clock_as_it_was() {
        let mut z: u64 = 0x2545_F491_4F6C_DD1D;
        let mut next = || {
            z ^= z << 13;
            z ^= z >> 7;
            z ^= z << 17;
            z
        };
        for run in 0..2000 {
            let upf = if run % 2 == 0 { 2 } else { 1 };
            let mut old = Old {
                dec_units: 0,
                prev_anchor: upf,
            };
            let mut new = DecodeClock::new(upf);
            for _ in 0..(next() % 200) {
                let r = next();
                let dur = (r % 4) as u8;
                let b = (r >> 8) % 3 == 0;
                old.coded(dur, b);
                new.coded(dur, b);
                assert_eq!((new.units, new.anchor), (old.dec_units, old.prev_anchor));
            }
        }
    }
}
