//! What the mux knows of a video stream's syntax to send a repeat of its last picture in
//! place of an access unit that did not come in time (SPEC §6.6): the stream's tail as it
//! was sent, read with `tb-m2v-syntax` (MPEG-2) or `tb-h264` (H.264), and the end codes
//! the mux may have to move.

use tb_h264::repeat::{RepeatMaker, RepeatTiming};
use tb_m2v_syntax::tail::Tail;
use tb_ts::STC_HZ;

use crate::tstd::VideoCodec;

/// MPEG-2 sequence_end_code (H.262 §6.2.2) and H.264 end of sequence (nal_unit_type 10,
/// §7.4.1.2.3) after a three-byte start code prefix.
pub(crate) fn end_code(codec: VideoCodec) -> [u8; 4] {
    match codec {
        VideoCodec::Mpeg2 => [0, 0, 1, 0xB7],
        VideoCodec::H264 => [0, 0, 1, 0x0A],
    }
}

/// The tail of one video stream as it was sent.
pub(crate) enum Tracker {
    Mpeg2(Tail),
    H264(Box<RepeatMaker>),
}

/// A repeat to send: bytes, PTS, DTS on the STC.
pub(crate) struct Made {
    pub data: Vec<u8>,
    pub pts: u64,
    pub dts: u64,
}

impl Tracker {
    pub(crate) fn new(codec: VideoCodec) -> Self {
        match codec {
            VideoCodec::Mpeg2 => Tracker::Mpeg2(Tail::new()),
            VideoCodec::H264 => Tracker::H264(Box::default()),
        }
    }

    pub(crate) fn codec(&self) -> VideoCodec {
        match self {
            Tracker::Mpeg2(_) => VideoCodec::Mpeg2,
            Tracker::H264(_) => VideoCodec::H264,
        }
    }

    /// The access unit that was sent (its bytes as they went).
    pub(crate) fn push(&mut self, data: &[u8], pts: u64, dts: u64) {
        match self {
            Tracker::Mpeg2(t) => t.push_at(data, pts as i64, dts as i64),
            Tracker::H264(m) => m.push(data),
        }
    }

    /// The frame period, 27 MHz ticks.
    pub(crate) fn period(&self) -> Option<u64> {
        let (n, d) = match self {
            Tracker::Mpeg2(t) => t.frame_period()?,
            Tracker::H264(m) => m.frame_period()?,
        };
        (d > 0).then(|| STC_HZ * n / d).filter(|p| *p > 0)
    }

    /// The repeat that follows the stream now. `sent_dts` and `sent_pts` are the last DTS
    /// and the greatest PTS sent; its DTS is the first frame period on the stream's own grid
    /// after them that is later than `now` by `ahead`: MPEG-2 decodes it when the last I or
    /// P picture is shown (that picture is output when the next one is decoded, H.262 Annex
    /// C), H.264 one frame period after the last DTS, shown after every picture sent.
    ///
    /// It is presented where the picture shown last ends (its PTS and the fields it is shown
    /// for: three for a film picture with repeat_first_field), later by the frame periods its
    /// DTS was put off, so the time stamps stay on the stream's field grid. It is shown for
    /// two fields, or for three where `next_top` (the first field of the access unit that
    /// is to follow the repeats, when known) is the other field than two would leave and
    /// the sequence allows it (H.262 Table 8-7; H.264 pic_struct): the field order then goes
    /// on into that access unit (H.262 §7.12, H.264 §D.2.3).
    pub(crate) fn make(
        &self,
        sent_dts: u64,
        sent_pts: u64,
        now: u64,
        ahead: u64,
        next_top: Option<bool>,
    ) -> Result<Made, String> {
        let p = self
            .period()
            .ok_or("the stream's frame period is not known")?;
        // a field (half a frame period) of the stream
        let field = p / 2;
        let three = |after: Option<bool>| next_top.is_some_and(|n| after.is_some_and(|a| a != n));
        match self {
            Tracker::Mpeg2(t) => {
                t.check_at().map_err(|e| e.to_string())?;
                let mut dts = sent_dts + p;
                if !t.low_delay() && sent_pts > dts {
                    dts = sent_pts;
                }
                while dts < now + ahead {
                    dts += p;
                }
                let three = three(t.next_top()) && t.three_fields_allowed();
                let data = t
                    .repeat_shaped(dts as i64, three)
                    .map_err(|e| e.to_string())?;
                let shown = u64::from(t.last_fields().unwrap_or(2)) * field;
                let pts = if t.low_delay() { dts } else { dts + shown };
                Ok(Made { data, pts, dts })
            }
            Tracker::H264(m) => {
                m.check().map_err(|e| e.to_string())?;
                let mut dts = sent_dts + p;
                while dts < now + ahead {
                    dts += p;
                }
                let shown = u64::from(m.last_shown_fields().unwrap_or(2)) * field;
                let pts = (sent_pts + shown).max(dts) + (dts - sent_dts - p);
                let data = m
                    .repeat(RepeatTiming {
                        dts_step: dts - sent_dts,
                        three: three(m.next_top()) && m.three_fields_allowed(),
                    })
                    .map_err(|e| e.to_string())?;
                Ok(Made { data, pts, dts })
            }
        }
    }
}

/// The first field of an access unit that may follow repeats (a key frame, which carries its
/// sequence header or SPS): top, bottom, or `None` (progressive, or not known).
pub(crate) fn first_field_top(codec: VideoCodec, data: &[u8]) -> Option<bool> {
    match codec {
        VideoCodec::Mpeg2 => tb_m2v_syntax::tail::first_field_top(data),
        VideoCodec::H264 => tb_h264::repeat::first_field_top(data),
    }
}

/// Whether an access unit may start the stream again after repeats: the first of a stream
/// in another format, or a key frame that resets what the repeats changed (MPEG-2: an I
/// picture after a GOP header, temporal_reference starts again, §6.3.8; H.264: an IDR
/// picture, frame_num and the order counts start again, §8.2.1).
pub(crate) fn resumable(codec: VideoCodec, keyframe: bool, reconfig: bool, data: &[u8]) -> bool {
    reconfig
        || (keyframe
            && match codec {
                VideoCodec::Mpeg2 => data.windows(4).any(|w| w == [0, 0, 1, 0xB8]),
                VideoCodec::H264 => tb_h264::repeat::has_idr(data),
            })
}
