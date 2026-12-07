//! H.264 for the browser's own decoder (WebCodecs `VideoDecoder`): the program's video
//! elementary stream in, access units out in the form every browser's decoder takes, with
//! what the page needs to show them.
//!
//! - **Framing.** Each access unit goes out as its NAL units with 4-byte length prefixes
//!   (ISO/IEC 14496-15 §5.3.2), without its access unit delimiter and parameter sets; the
//!   parameter sets go in an `AVCDecoderConfigurationRecord` (§5.3.3.1, the decoder's
//!   `description`). Chrome, Firefox and Safari all take this form (Annex B, the stream's own
//!   framing, only some of them). A change of the parameter sets is a new configuration,
//!   numbered ([`AuInfo::Config`]): the worker configures its decoder again at the next key
//!   access unit.
//! - **Time.** H.222.0 §2.4.3.7: a PES packet's PTS belongs to the first access unit that
//!   starts in it. Access units with none follow on by their display duration.
//! - **Key.** An IDR picture (H.264 §3.69), or an I picture with a recovery point SEI whose
//!   `recovery_frame_cnt` is 0 (§D.2.8: exact from it). The worker starts its decoder there.
//! - **Field pairs.** Two coded fields (§3.155) are one decoded frame: their access units go
//!   out as one, with the first field's time.
//! - **Display.** The picture timing SEI's `pic_struct` (Table D-1) in the terms the page
//!   already shows MPEG-2 by (H.262 §6.3.10): top field first, repeat first field,
//!   progressive frame. Without it, a frame of a stream with `frame_mbs_only_flag` 1 is
//!   progressive; otherwise it is interlaced, its first field the one with the smaller order
//!   count (§8.2.1).
//! - **Captions.** The `cc_data()` of each access unit's user_data_registered_itu_t_t35 SEI
//!   messages (SCTE 128-1 §8.1-8.2.2, A/72 Part 1 §6.4.2: country 0xB5, provider 0x0031,
//!   'GA94', type 0x03), those with `process_cc_data_flag` 0 left out (CTA-708-E §4.3), go
//!   out in decoding order with the access unit's time and the DTS of its PES packet
//!   ([`Picture`], [`Stream::captions`]): the caption decoder puts them in display order
//!   (CTA-708-E §4.3.3 NOTE) whether or not the picture is ever decoded.

use std::collections::VecDeque;

use tb_h264::au::{AccessUnit, Assembler};
use tb_h264::nal::{Nal, NalType};

/// Fields of an access unit's description (`tb_au_info`), as f64.
#[derive(Debug, Clone, Copy)]
#[repr(usize)]
pub enum AuInfo {
    /// PTS in 90 kHz ticks (unwrapped), or -1.
    Pts = 0,
    /// 1: a key access unit (the decoder may start here).
    Key,
    /// top_field_first (the first field shown is the top one).
    TopFieldFirst,
    /// repeat_first_field (`pic_struct` 5 to 8).
    RepeatFirstField,
    /// progressive_frame.
    ProgressiveFrame,
    /// progressive_sequence (`frame_mbs_only_flag`, or frame doubling and tripling).
    ProgressiveSequence,
    /// Frame rate numerator (from the SPS's timing: time_scale).
    RateNum,
    /// Frame rate denominator (2 × num_units_in_tick).
    RateDen,
    /// Displayed width (cropped).
    Width,
    /// Displayed height (cropped).
    Height,
    /// The configuration this access unit needs (`tb_au_config`'s number).
    Config,
    /// matrix_coefficients, or 0 when the SPS has no colour description.
    Matrix,
    /// 1: two coded fields.
    FieldPair,
}

/// The most bytes of the elementary stream held while a NAL unit is not complete: beyond it
/// the buffer is dropped and the next start code taken (a broken stream, not a picture: the
/// largest CPB of level 4.2 is about 11 MiB).
const MAX_PENDING: usize = 16 << 20;

/// Access units waiting to be taken: a player that falls behind drops the oldest (and the
/// decoder then waits for a key one).
const MAX_QUEUED: usize = 64;

/// One access unit ready for the decoder.
#[derive(Debug, Clone)]
pub struct Unit {
    /// Its NAL units, each with a 4-byte length.
    pub data: Vec<u8>,
    /// Its description ([`AuInfo`]).
    pub info: [f64; 16],
    /// The caption constructs of its SEI messages, three bytes each (CTA-708-E §4.3 Table 2);
    /// a field pair's, the first field's then the second's.
    pub cc: Vec<u8>,
    /// The DTS of the PES packet it starts in (90 kHz, unwrapped), if that packet's time
    /// was not taken by an earlier access unit.
    pub dts: Option<i64>,
}

/// A picture's captions as they go to the caption decoder, in decoding order.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    /// Its presentation time (90 kHz, as [`AuInfo::Pts`]: carried on when its PES packet had
    /// none), or -1.
    pub pts: f64,
    /// Its decoding time, when its PES packet gave one.
    pub dts: Option<i64>,
    /// Its caption constructs (empty: none).
    pub cc: Vec<u8>,
}

/// The elementary stream, split and assembled.
#[derive(Debug, Default)]
pub struct Stream {
    /// Bytes not yet split, from absolute offset `base`.
    es: Vec<u8>,
    base: u64,
    /// Where in `es` to look for the next start code.
    scan: usize,
    /// The start of the NAL unit being read (absolute offset of its start code), if any.
    open: Option<u64>,
    /// PES packets: the absolute offset of their first byte, their PTS and DTS; each is
    /// taken once.
    marks: VecDeque<(u64, Option<i64>, Option<i64>)>,
    asm: Assembler,
    /// The start offset of each NAL unit given to the assembler and not yet in an access unit.
    tags: VecDeque<u64>,
    /// The parameter sets, as sent (by id), and the configuration's number.
    sps: Vec<(u8, Vec<u8>)>,
    pps: Vec<(u8, Vec<u8>)>,
    config: u32,
    record: Vec<u8>,
    /// A first field waiting for its second.
    first_field: Option<Unit>,
    /// The PTS the next access unit without one gets.
    next_pts: Option<f64>,
    /// Ready for the decoder.
    pub out: VecDeque<Unit>,
    /// Every access unit made, for the captions, in decoding order (taken by the session).
    pub captions: VecDeque<Picture>,
    /// Access units dropped (the queue was full, or after a loss before a key one).
    pub dropped: u64,
    /// Access units made.
    pub units: u64,
}

impl Stream {
    /// A new stream.
    pub fn new() -> Self {
        Self::default()
    }

    /// Forgets everything but the parameter sets (a loss or a jump in the stream).
    pub fn reset(&mut self) {
        self.base += self.es.len() as u64;
        self.es.clear();
        self.scan = 0;
        self.open = None;
        self.marks.clear();
        self.asm = Assembler::new();
        self.tags.clear();
        self.first_field = None;
        self.next_pts = None;
        // (the parameter sets come again with the next key access unit; the assembler needs
        // them to parse it, the record keeps the decoder's)
    }

    /// The configuration record (`AVCDecoderConfigurationRecord`) and its number.
    pub fn record(&self) -> (&[u8], u32) {
        (&self.record, self.config)
    }

    /// One PES packet's payload, with its PTS and DTS.
    pub fn push(&mut self, data: &[u8], pts: Option<i64>, dts: Option<i64>) {
        if self.es.len() + data.len() > MAX_PENDING {
            self.reset();
        }
        self.marks
            .push_back((self.base + self.es.len() as u64, pts, dts));
        self.es.extend_from_slice(data);
        self.split();
    }

    /// Takes the complete NAL units out of `es` and gives them to the assembler.
    fn split(&mut self) {
        let mut i = self.scan;
        while i + 2 < self.es.len() {
            if self.es[i] == 0 && self.es[i + 1] == 0 && self.es[i + 2] == 1 {
                let at = self.base + i as u64;
                if let Some(start) = self.open {
                    let from = (start - self.base) as usize + 3;
                    let mut end = i;
                    // (a zero_byte of the next start code, trailing_zero_8bits)
                    while end > from && self.es[end - 1] == 0 {
                        end -= 1;
                    }
                    let bytes = self.es[from..end].to_vec();
                    self.nal(start, bytes);
                }
                self.open = Some(at);
                i += 3;
            } else {
                i += 1;
            }
        }
        // drop what is before the open NAL unit
        let keep_from = match self.open {
            Some(s) => (s - self.base) as usize,
            None => i,
        };
        self.es.drain(..keep_from);
        self.base += keep_from as u64;
        self.scan = i - keep_from;
    }

    fn nal(&mut self, start: u64, bytes: Vec<u8>) {
        let Ok(nal) = Nal::new(bytes) else {
            return;
        };
        self.tags.push_back(start);
        if let Some(au) = self.asm.push(nal) {
            self.unit(au);
        }
    }

    /// The PTS and DTS of the PES packet an access unit starting at `start` starts in, if
    /// that PES packet's times were not taken by an earlier one.
    fn times_at(&mut self, start: u64) -> (Option<i64>, Option<i64>) {
        // marks before the PES packet of `start` are spent
        while self.marks.len() > 1 && self.marks[1].0 <= start {
            self.marks.pop_front();
        }
        match self.marks.front_mut() {
            Some((at, pts, dts)) if *at <= start => (pts.take(), dts.take()),
            _ => (None, None),
        }
    }

    /// Keeps the parameter sets of `au`; true when they changed.
    fn params(&mut self, au: &AccessUnit) -> bool {
        let mut changed = false;
        let sent = au
            .sps_sent
            .iter()
            .map(|u| (true, u))
            .chain(au.pps_sent.iter().map(|u| (false, u)));
        for (is_sps, u) in sent {
            let Some(n) = au.nals.get(u.nal_index) else {
                continue;
            };
            let (list, id) = (if is_sps { &mut self.sps } else { &mut self.pps }, u.id);
            match list.iter_mut().find(|(k, _)| *k == id) {
                Some((_, b)) if *b == n.bytes => {}
                Some((_, b)) => {
                    *b = n.bytes.clone();
                    changed = true;
                }
                None => {
                    list.push((id, n.bytes.clone()));
                    changed = true;
                }
            }
        }
        if changed {
            self.config = self.config.wrapping_add(1);
            self.record = record(&self.sps, &self.pps);
        }
        changed
    }

    fn unit(&mut self, au: AccessUnit) {
        let n = au.nals.len().min(self.tags.len());
        let start = self.tags.front().copied();
        self.tags.drain(..n);
        self.params(&au);
        let Some(pic) = &au.picture else {
            return;
        };
        let (pts, dts) = start.map_or((None, None), |s| self.times_at(s));
        let mut cc = Vec::new();
        for c in au.sei.captions().filter(|c| c.process_cc_data) {
            for k in &c.constructs {
                cc.extend([
                    0xF8 | (u8::from(k.valid) << 2) | k.cc_type,
                    k.data[0],
                    k.data[1],
                ]);
            }
        }
        let mut data = Vec::with_capacity(au.annex_b_size() as usize);
        for nal in &au.nals {
            if matches!(nal.nal_type(), NalType::AUD | NalType::SPS | NalType::PPS) {
                continue;
            }
            data.extend_from_slice(&(nal.bytes.len() as u32).to_be_bytes());
            data.extend_from_slice(&nal.bytes);
        }
        let sps = au.sps.as_deref();
        let frame_mbs_only = sps.is_none_or(|s| s.frame_mbs_only);
        let pic_struct = au.sei.pic_timing.and_then(|t| t.pic_struct);
        let (num, den) = sps
            .and_then(|s| s.timing())
            .filter(|&(units, scale)| units > 0 && scale > 0)
            .map_or((30_000.0, 1_001.0), |(units, scale)| {
                (f64::from(scale), 2.0 * f64::from(units))
            });
        let poc_tff = match (pic.poc.top, pic.poc.bottom) {
            (Some(t), Some(b)) => t <= b,
            _ => !matches!(pic.structure, tb_h264::au::PictureStructure::BottomField),
        };
        // (Table D-1)
        let (tff, rff, progressive_frame) = match pic_struct {
            Some(0) => (true, false, true),
            Some(3) => (true, false, false),
            Some(4) => (false, false, false),
            Some(5) => (true, true, false),
            Some(6) => (false, true, false),
            // frame doubling and tripling: the page's progressive repeat (two or three frame
            // periods by top_field_first, as H.262 says it)
            Some(7) => (false, true, true),
            Some(8) => (true, true, true),
            _ => (poc_tff, false, frame_mbs_only && !pic.structure.is_field()),
        };
        let progressive_sequence = frame_mbs_only || matches!(pic_struct, Some(7 | 8));
        let (w, h) = sps.map_or((0, 0), |s| s.cropped_size());
        let matrix = sps
            .and_then(|s| s.vui.as_ref())
            .and_then(|v| v.colour)
            .map_or(0.0, |c| f64::from(c.2));
        let key = pic.idr
            || (pic.slice_types.intra_only()
                && !pic.second_field
                && au
                    .sei
                    .recovery_point
                    .is_some_and(|r| r.recovery_frame_cnt == 0));
        let field = pic.structure.is_field();
        let mut info = [0.0; 16];
        info[AuInfo::Pts as usize] = pts.map_or(-1.0, |p| p as f64);
        info[AuInfo::Key as usize] = f64::from(u8::from(key));
        info[AuInfo::TopFieldFirst as usize] = f64::from(u8::from(tff));
        info[AuInfo::RepeatFirstField as usize] = f64::from(u8::from(rff));
        info[AuInfo::ProgressiveFrame as usize] = f64::from(u8::from(progressive_frame));
        info[AuInfo::ProgressiveSequence as usize] = f64::from(u8::from(progressive_sequence));
        info[AuInfo::RateNum as usize] = num;
        info[AuInfo::RateDen as usize] = den;
        info[AuInfo::Width as usize] = f64::from(w);
        info[AuInfo::Height as usize] = f64::from(h);
        info[AuInfo::Config as usize] = f64::from(self.config);
        info[AuInfo::Matrix as usize] = matrix;
        let unit = Unit {
            data,
            info,
            cc,
            dts,
        };
        if field && pic.second_field {
            if let Some(mut first) = self.first_field.take() {
                first.data.extend_from_slice(&unit.data);
                first.cc.extend_from_slice(&unit.cc);
                first.info[AuInfo::FieldPair as usize] = 1.0;
                self.emit(first);
                return;
            }
            // (a second field without its first: not a frame)
            self.dropped += 1;
            return;
        }
        if let Some(lone) = self.first_field.take() {
            self.emit(lone);
        }
        if field {
            self.first_field = Some(unit);
        } else {
            self.emit(unit);
        }
    }

    fn emit(&mut self, mut u: Unit) {
        // a frame period, or by pic_struct (in fields of the frame rate)
        let (num, den) = (
            u.info[AuInfo::RateNum as usize],
            u.info[AuInfo::RateDen as usize],
        );
        let period = 90_000.0 * den / num;
        let fields = match (
            u.info[AuInfo::RepeatFirstField as usize] > 0.0,
            u.info[AuInfo::ProgressiveFrame as usize] > 0.0,
            u.info[AuInfo::TopFieldFirst as usize] > 0.0,
        ) {
            (false, _, _) => 2.0,
            (true, false, _) => 3.0,
            (true, true, false) => 4.0,
            (true, true, true) => 6.0,
        };
        let pts = &mut u.info[AuInfo::Pts as usize];
        if *pts < 0.0
            && let Some(p) = self.next_pts
        {
            *pts = p;
        }
        if *pts >= 0.0 {
            self.next_pts = Some(*pts + period * fields / 2.0);
        }
        self.units += 1;
        self.captions.push_back(Picture {
            pts: *pts,
            dts: u.dts,
            cc: u.cc.clone(),
        });
        while self.captions.len() > MAX_QUEUED {
            self.captions.pop_front();
        }
        self.out.push_back(u);
        while self.out.len() > MAX_QUEUED {
            self.out.pop_front();
            self.dropped += 1;
        }
    }
}

/// An `AVCDecoderConfigurationRecord` (ISO/IEC 14496-15 §5.3.3.1.2) of these parameter sets:
/// profile, compatibility and level from the first SPS, 4-byte lengths.
fn record(sps: &[(u8, Vec<u8>)], pps: &[(u8, Vec<u8>)]) -> Vec<u8> {
    let Some((_, first)) = sps.first() else {
        return Vec::new();
    };
    let b = |i: usize| first.get(i).copied().unwrap_or(0);
    let mut r = vec![
        1,
        b(1),
        b(2),
        b(3),
        0xFC | 3,
        0xE0 | (sps.len().min(31) as u8),
    ];
    for (_, s) in sps.iter().take(31) {
        r.extend_from_slice(&(s.len().min(0xFFFF) as u16).to_be_bytes());
        r.extend_from_slice(&s[..s.len().min(0xFFFF)]);
    }
    r.push(pps.len().min(255) as u8);
    for (_, p) in pps.iter().take(255) {
        r.extend_from_slice(&(p.len().min(0xFFFF) as u16).to_be_bytes());
        r.extend_from_slice(&p[..p.len().min(0xFFFF)]);
    }
    r
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    // (copies of tb-h264's fixtures: a crate is built from its own source in the flake check)
    const MBAFF: &[u8] = include_bytes!("testdata/hd1080i_mbaff.264");
    const P720: &[u8] = include_bytes!("testdata/hd720p_baseline.264");

    /// The stream's access units at their delimiters (00 00 00 01 09).
    fn at_delimiters(es: &[u8]) -> Vec<&[u8]> {
        let starts: Vec<usize> = (0..es.len().saturating_sub(4))
            .filter(|&i| es[i..i + 5] == [0, 0, 0, 1, 9])
            .collect();
        starts
            .iter()
            .enumerate()
            .map(|(k, &s)| &es[s..starts.get(k + 1).copied().unwrap_or(es.len())])
            .collect()
    }

    fn info(u: &Unit, f: AuInfo) -> f64 {
        u.info[f as usize]
    }

    /// The NAL unit types of a unit's data, read by their lengths.
    fn types(u: &Unit) -> Vec<u8> {
        let mut out = Vec::new();
        let mut d = u.data.as_slice();
        while d.len() >= 4 {
            let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) as usize;
            out.push(d[4] & 0x1F);
            d = &d[4 + n..];
        }
        assert!(d.is_empty(), "lengths cover the data");
        out
    }

    /// 1080i MBAFF with pic_struct, one access unit per PES packet: each unit has its PES
    /// packet's PTS, the first is key, the fields are shown top first, the rate is the SPS's;
    /// the data is length-prefixed NAL units without delimiter or parameter sets, which are
    /// in the configuration record.
    #[test]
    fn mbaff_units_by_pes_packet() {
        let aus = at_delimiters(MBAFF);
        assert_eq!(aus.len(), 8);
        let mut s = Stream::new();
        for (k, au) in aus.iter().enumerate() {
            s.push(au, Some(1_000 + 3_003 * k as i64), None);
        }
        // (the last one is complete when the next one starts)
        let units: Vec<Unit> = s.out.drain(..).collect();
        assert_eq!(units.len(), 7);
        for (k, u) in units.iter().enumerate() {
            assert_eq!(info(u, AuInfo::Pts), (1_000 + 3_003 * k) as f64, "unit {k}");
            assert_eq!(info(u, AuInfo::TopFieldFirst), 1.0);
            assert_eq!(info(u, AuInfo::ProgressiveFrame), 0.0);
            assert_eq!(info(u, AuInfo::ProgressiveSequence), 0.0);
            assert_eq!(info(u, AuInfo::RepeatFirstField), 0.0);
            assert_eq!(
                info(u, AuInfo::RateNum) / info(u, AuInfo::RateDen),
                30_000.0 / 1_001.0
            );
            assert_eq!(
                (info(u, AuInfo::Width), info(u, AuInfo::Height)),
                (1920.0, 1080.0)
            );
            assert_eq!(info(u, AuInfo::Matrix), 1.0);
            assert_eq!(info(u, AuInfo::Config), 1.0);
            let t = types(u);
            assert!(
                !t.contains(&9) && !t.contains(&7) && !t.contains(&8),
                "{t:?}"
            );
            assert!(t.contains(&1) || t.contains(&5));
        }
        // keyint=4: IDR pictures at 0 and 4, in decoding order
        let keys: Vec<bool> = units.iter().map(|u| info(u, AuInfo::Key) > 0.0).collect();
        assert_eq!(keys, [true, false, false, false, true, false, false]);
        let (rec, n) = s.record();
        assert_eq!(
            n, 1,
            "the same parameter sets again are no new configuration"
        );
        let sps = &MBAFF[MBAFF.windows(4).position(|w| w == [0, 0, 1, 0x67]).unwrap() + 3..];
        assert_eq!(rec[..4], [1, sps[1], sps[2], sps[3]]);
        assert_eq!(rec[4], 0xFF, "4-byte lengths");
        assert_eq!(rec[5], 0xE1, "one SPS");
    }

    /// Without delimiters, in pieces that cut NAL units, with a PTS on the first piece only:
    /// the same units as from whole access units, the later ones timed a frame period on
    /// (59.94 Hz: 1501.5 ticks).
    #[test]
    fn pieces_and_times_carried_on() {
        let mut s = Stream::new();
        for (k, piece) in P720.chunks(1000).enumerate() {
            s.push(piece, (k == 0).then_some(0), None);
        }
        let units: Vec<Unit> = s.out.drain(..).collect();
        // (the last NAL unit is whole only when a start code follows it: the last picture
        // waits for its end, the one before for the next picture's start)
        assert_eq!(units.len(), 4, "six pictures, the last two held");
        for (k, u) in units.iter().enumerate() {
            assert_eq!(info(u, AuInfo::Pts), 1501.5 * k as f64);
            assert_eq!(info(u, AuInfo::ProgressiveFrame), 1.0);
            assert_eq!(info(u, AuInfo::ProgressiveSequence), 1.0);
            assert_eq!(
                (info(u, AuInfo::Width), info(u, AuInfo::Height)),
                (1280.0, 720.0)
            );
        }
        assert_eq!(info(&units[0], AuInfo::Key), 1.0);
        assert!(units[1..].iter().all(|u| info(u, AuInfo::Key) == 0.0));
    }

    /// `au` with an SEI NAL unit of one user_data_registered_itu_t_t35 message carrying
    /// `constructs` (SCTE 128-1 §8.1-8.2.2) before its first slice (H.264 §7.4.1.2.3: SEI
    /// before the primary coded picture).
    fn with_captions(au: &[u8], constructs: &[[u8; 3]], process: bool) -> Vec<u8> {
        use tb_h264::write::{sei_nal, t35_cc_data};
        let slice = (0..au.len() - 3)
            .find(|&i| au[i..i + 3] == [0, 0, 1] && matches!(au[i + 3] & 0x1F, 1 | 5))
            .unwrap();
        let payload = t35_cc_data(constructs, process).unwrap();
        let mut out = au[..slice].to_vec();
        out.extend([0, 0, 1]);
        out.extend(sei_nal(&[(4, &payload)]));
        out.extend([0, 0, 0]);
        out.extend_from_slice(&au[slice..]);
        out
    }

    /// Each access unit's caption constructs come out with it, and for the caption decoder
    /// in decoding order with its time and its PES packet's DTS; a cc_data() whose
    /// process_cc_data_flag is 0 is left out ("decoders shall discard", CTA-708-E §4.3).
    #[test]
    fn caption_constructs_by_access_unit() {
        let aus = at_delimiters(MBAFF);
        let mut s = Stream::new();
        for (k, au) in aus.iter().enumerate() {
            let c = [[0xFC, 0x80 | k as u8, 0x80], [0xFF, 0x41, 0x42]];
            let au = with_captions(au, &c, k != 2);
            let pts = 1_000 + 3_003 * k as i64;
            s.push(&au, Some(pts), Some(pts - 3_003));
        }
        let units: Vec<Unit> = s.out.drain(..).collect();
        let pics: Vec<Picture> = s.captions.drain(..).collect();
        assert_eq!((units.len(), pics.len()), (7, 7));
        for (k, (u, p)) in units.iter().zip(&pics).enumerate() {
            let want = if k == 2 {
                Vec::new()
            } else {
                vec![0xFC, 0x80 | k as u8, 0x80, 0xFF, 0x41, 0x42]
            };
            assert_eq!(u.cc, want, "unit {k}");
            assert_eq!(p.cc, want, "picture {k}");
            let pts = 1_000 + 3_003 * k as i64;
            assert_eq!((p.pts, p.dts), (pts as f64, Some(pts - 3_003)));
            // (the SEI goes to the browser's decoder as it came)
            assert!(types(u).contains(&6));
        }
    }

    /// After a reset (a loss) nothing of the access unit cut comes out, and the configuration
    /// stays.
    #[test]
    fn a_reset_forgets_the_pictures_not_the_configuration() {
        let aus = at_delimiters(MBAFF);
        let mut s = Stream::new();
        for au in &aus[..3] {
            s.push(au, None, None);
        }
        s.out.clear();
        s.push(&aus[3][..100], None, None);
        s.reset();
        // (the unit the delimiter of the fourth completed was whole: it stays)
        assert_eq!(s.out.drain(..).count(), 1);
        for (k, au) in aus[4..].iter().enumerate() {
            s.push(au, Some(k as i64 * 3_003), None);
        }
        let units: Vec<Unit> = s.out.drain(..).collect();
        assert_eq!(units.len(), 3);
        assert_eq!(info(&units[0], AuInfo::Pts), 0.0);
        assert_eq!(info(&units[0], AuInfo::Key), 1.0);
        assert_eq!(s.record().1, 1);
    }
}
