//! Caption files that are already caption bytes: Scenarist SCC (CEA-608 byte pairs) and
//! MacCaption MCC (CEA-708 caption distribution packets with CEA-608 in them). They bypass
//! the layout: their bytes go to the [`crate::Captioner`] as they are
//! ([`crate::Captioner::add_608`], [`crate::Captioner::add_dtvcc`]), at the times their time
//! codes give, within the per-field budget of one CEA-608 pair and nine DTVCC pairs
//! (CTA-708-E §4.3.6).
//!
//! - [`scc`]: `Scenarist_SCC V1.0`, then lines of a time code and hex words, each word one
//!   byte pair of field 1 with its parity bits (CC1, CC2 and the text channels). A line's
//!   pairs go one per frame from its time code (the format's own rule: the time code is the
//!   frame of the first pair).
//! - [`mcc`]: `File Format=MacCaption_MCC V1.0` or `V2.0`, header lines (`Time Code Rate=`),
//!   then a line per frame: a time code and the SMPTE 291 ancillary packet (DID 0x61, SDID
//!   0x01: a caption distribution packet of SMPTE 334-2 / CTA-708-E §11), written in hex with
//!   the format's compression letters. The CDP's `cc_data` section gives the frame's CEA-608
//!   pairs of both fields and its DTVCC constructs; the DTVCC constructs are joined into
//!   caption channel packets (CTA-708-E §5), each placed at the frame where it begins.
//!
//! **Time codes** ([`Timecode`]) are `HH:MM:SS:FF` (non-drop-frame) or `HH:MM:SS;FF` (drop
//! frame, also `.` or `,` before the frames), counted at the file's rate ([`TimecodeRate`]):
//! at 29.97 Hz a non-drop-frame code counts 30 frames a second of 1001/30000 s each, a
//! drop-frame code drops frame numbers 0 and 1 of every minute but each tenth (SMPTE 12M),
//! so it reads as the clock; at 30 Hz a frame is 1/30 s. The result is milliseconds on the
//! same clock as a subtitle file's cue times (the live input's own time).
//!
//! Which file is which goes by the content ([`sniff`]), not the name.

pub mod mcc;
pub mod scc;

use tb_subtitles::Millis;

use crate::cea608::Pair;
use crate::cea708::packet::Packet;

/// The frame rate a file's time codes count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimecodeRate {
    /// 30000/1001 frames a second (NTSC; SCC's own, MCC `30DF` and `30` on NTSC video).
    Ntsc,
    /// Exactly 30 frames a second.
    Integer30,
    /// 60000/1001 frames a second (MCC `60DF`, `60`).
    Ntsc60,
    /// Exactly 60.
    Integer60,
    /// Exactly 24 (MCC `24`).
    Integer24,
    /// Exactly 25 (MCC `25`).
    Integer25,
    /// 24000/1001 (MCC `23.98`).
    Film,
}

impl TimecodeRate {
    /// Frames counted a second by the time code (the nominal rate).
    pub fn nominal(self) -> u32 {
        match self {
            Self::Ntsc | Self::Integer30 => 30,
            Self::Ntsc60 | Self::Integer60 => 60,
            Self::Integer24 | Self::Film => 24,
            Self::Integer25 => 25,
        }
    }

    /// The real length of a frame, as num/den seconds.
    fn period(self) -> (i64, i64) {
        match self {
            Self::Ntsc => (1001, 30000),
            Self::Integer30 => (1, 30),
            Self::Ntsc60 => (1001, 60000),
            Self::Integer60 => (1, 60),
            Self::Integer24 => (1, 24),
            Self::Integer25 => (1, 25),
            Self::Film => (1001, 24000),
        }
    }
}

/// A time code as written.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timecode {
    /// Hours.
    pub h: u32,
    /// Minutes.
    pub m: u32,
    /// Seconds.
    pub s: u32,
    /// Frames.
    pub f: u32,
    /// Drop-frame (`;`, `.` or `,` before the frames).
    pub drop: bool,
}

impl Timecode {
    /// `HH:MM:SS:FF` or `HH:MM:SS;FF` (also `.` and `,` for drop frame); an MCC field suffix
    /// (`.0`, `.1` after the frames) is not part of it.
    pub fn parse(s: &str) -> Option<Self> {
        let b = s.as_bytes();
        if b.len() != 11 {
            return None;
        }
        let num = |i: usize| -> Option<u32> {
            let (x, y) = (b[i], b[i + 1]);
            (x.is_ascii_digit() && y.is_ascii_digit())
                .then(|| u32::from(x - b'0') * 10 + u32::from(y - b'0'))
        };
        if b[2] != b':' || b[5] != b':' {
            return None;
        }
        let drop = match b[8] {
            b':' => false,
            b';' | b'.' | b',' => true,
            _ => return None,
        };
        let t = Self {
            h: num(0)?,
            m: num(3)?,
            s: num(6)?,
            f: num(9)?,
            drop,
        };
        (t.m < 60 && t.s < 60).then_some(t)
    }

    /// The frame count from 00:00:00:00 at `rate`; `None` for a frame number the rate does
    /// not have (a frame 30 at 30 Hz, a dropped number).
    pub fn frames(self, rate: TimecodeRate) -> Option<i64> {
        let n = i64::from(rate.nominal());
        if i64::from(self.f) >= n {
            return None;
        }
        let total_min = i64::from(self.h) * 60 + i64::from(self.m);
        let mut frames = (total_min * 60 + i64::from(self.s)) * n + i64::from(self.f);
        if self.drop {
            // SMPTE 12M: 2 (4 at 60 Hz) frame numbers dropped each minute but every tenth
            let d = match n {
                30 => 2,
                60 => 4,
                _ => return None,
            };
            if self.s == 0 && i64::from(self.f) < d && !self.m.is_multiple_of(10) {
                return None;
            }
            frames -= d * (total_min - total_min / 10);
        }
        Some(frames)
    }

    /// The time of this frame at `rate`, rounded to the millisecond.
    pub fn millis(self, rate: TimecodeRate) -> Option<Millis> {
        let fr = self.frames(rate)?;
        let (num, den) = rate.period();
        let ms = (i128::from(fr) * i128::from(num) * 1000 * 2 + i128::from(den))
            .div_euclid(2 * i128::from(den));
        i64::try_from(ms).ok().map(Millis)
    }
}

/// One timed item of a byte caption file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    /// CEA-608 pairs of a field (0: field 1, 1: field 2), one per frame from the item's time.
    Pairs {
        /// The field's index.
        field: u8,
        /// The pairs.
        pairs: Vec<Pair>,
    },
    /// A whole DTVCC caption channel packet (sequence number 0 in its header).
    Dtvcc(Packet),
}

/// What a byte caption file holds.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// The items and their times, in file order.
    pub items: Vec<(Millis, Item)>,
    /// What was skipped, by line.
    pub errors: Vec<LineError>,
    /// The file has CEA-708 (DTVCC) data.
    pub has_dtvcc: bool,
    /// The fields whose CEA-608 data the file has (index 0: field 1).
    pub has_608: [bool; 2],
}

impl Parsed {
    /// What the file sends ([`crate::switch::Sent`]): its CEA-608 fields and the data channels
    /// of their control codes, and the standard DTVCC services (1 to 6) of its packets'
    /// blocks.
    pub fn sent(&self) -> crate::switch::Sent {
        let mut s = crate::switch::Sent::default();
        for (_, item) in &self.items {
            match item {
                Item::Pairs { field, pairs } => {
                    let f = if *field == 0 {
                        crate::cea608::Field::One
                    } else {
                        crate::cea608::Field::Two
                    };
                    s.services = s.services.with_608(f);
                    for p in pairs.iter().filter(|p| p.is_control()) {
                        s.channels[f.index()] |= if p.values()[0] & 0x08 != 0 { 2 } else { 1 };
                    }
                }
                Item::Dtvcc(k) => {
                    for b in crate::cea708::packet::blocks(k.bytes()) {
                        s.services = s.services.with_dtvcc(b.service);
                    }
                }
            }
        }
        s
    }
}

/// A part of a file that was skipped.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("line {line}: {what}")]
pub struct LineError {
    /// 1-based line number.
    pub line: usize,
    /// What is wrong.
    pub what: String,
}

/// Which byte caption format a file is, by its first line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Scenarist SCC.
    Scc,
    /// MacCaption MCC.
    Mcc,
}

/// The format of a file that begins with `text`, if it is SCC or MCC.
pub fn sniff(text: &str) -> Option<Format> {
    let first = text
        .trim_start_matches('\u{feff}')
        .lines()
        .find(|l| !l.trim().is_empty())?
        .trim();
    if first.starts_with("Scenarist_SCC") {
        Some(Format::Scc)
    } else if first.starts_with("File Format=MacCaption_MCC") {
        Some(Format::Mcc)
    } else {
        None
    }
}

/// Parses a byte caption file of either format (by [`sniff`]); `None` when it is neither.
/// SCC is read at 29.97 Hz (its own rate); MCC at its `Time Code Rate`.
pub fn parse(text: &str) -> Option<Parsed> {
    match sniff(text)? {
        Format::Scc => Some(scc::parse(text, TimecodeRate::Ntsc)),
        Format::Mcc => Some(mcc::parse(text)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_codes() {
        let t = |s: &str| Timecode::parse(s).unwrap();
        // non-drop at 29.97: 30 counted frames take 1.001 s
        assert_eq!(
            t("00:00:01:00").millis(TimecodeRate::Ntsc),
            Some(Millis(1001))
        );
        assert_eq!(
            t("00:00:01:00").millis(TimecodeRate::Integer30),
            Some(Millis(1000))
        );
        // drop frame: 00:01:00;02 follows 00:00:59;29 and reads as the clock
        assert_eq!(t("00:00:59;29").frames(TimecodeRate::Ntsc), Some(1799));
        assert_eq!(t("00:01:00;02").frames(TimecodeRate::Ntsc), Some(1800));
        assert_eq!(t("00:01:00;00").frames(TimecodeRate::Ntsc), None);
        assert_eq!(t("00:10:00;00").frames(TimecodeRate::Ntsc), Some(17982));
        // an hour of drop-frame code is an hour of clock to within 3.6 ms
        let h = t("01:00:00;00").millis(TimecodeRate::Ntsc).unwrap().0;
        assert!((h - 3_600_000).abs() <= 4, "{h}");
        // the other separators of drop frame, and what is refused
        assert!(t("00:00:10.05").drop && t("00:00:10,05").drop);
        assert_eq!(Timecode::parse("00:00:10:5"), None);
        assert_eq!(Timecode::parse("00:61:10:05"), None);
        assert_eq!(t("00:00:00:30").frames(TimecodeRate::Ntsc), None);
        assert_eq!(t("00:00:01;04").frames(TimecodeRate::Integer25), None);
        assert_eq!(t("00:00:01:59").frames(TimecodeRate::Ntsc60), Some(119));
    }

    #[test]
    fn sniffing() {
        assert_eq!(sniff("\u{feff}Scenarist_SCC V1.0\n\n"), Some(Format::Scc));
        assert_eq!(
            sniff("File Format=MacCaption_MCC V2.0\n"),
            Some(Format::Mcc)
        );
        assert_eq!(sniff("1\n00:00:01,000 --> 00:00:02,000\n"), None);
        assert_eq!(sniff("WEBVTT\n"), None);
    }
}
