//! Switch plans: what the server does when a program goes from its encoder to passthrough and
//! back, in the terms of its existing mid-stream stream change (SPEC §12.1).
//!
//! **Video.** The old stream ends cleanly (MPEG-2 `sequence_end_code`, H.264 end of sequence),
//! a gap follows, and the new stream starts at a random access point with its own multiplexer
//! parameters (`tb_mux::VideoAu::reconfig`). The gap makes sure that nothing of the old
//! stream is in the decoder's buffer when the first access unit of the new one enters it: an
//! access unit enters no earlier than `DTS − D` (D of the new stream), so the old stream's
//! last decoding time must be before the new stream's first `DTS − D`.
//!
//! - Into passthrough: the gate gives the first decoding and presentation time of the
//!   passed-through stream and the last presentation time the encoder may still code
//!   (`encoder_last_pts`, at least a frame period before the passthrough's `DTS − D`; the
//!   encoder's last picture is decoded no later than it is presented). The encoder codes no
//!   picture after it and ends its stream there.
//! - Out of passthrough: the gate has released the last access unit with the end of sequence
//!   appended (`ReleasedAu::ends_stream`). The encoder's first picture is presented no earlier
//!   than `encoder_first_pts`: the passthrough's last decoding time plus the encoder's `D` and
//!   three frame periods (the server's rule for a format step), and no earlier than the
//!   encoder lead from now.
//!
//! **Audio.** AC-3 and E-AC-3 syncframes are each decodable alone, and both paths stamp
//! frames on the same 32 ms grid, so a track switches at a frame boundary with no gap
//! ([`AudioSwitch`]).

use tb_timeline::Ticks27;

use crate::delivery::MuxParams;

/// A video switch, as plain data the server executes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchPlan {
    /// From the encoder to the input's access units.
    ToPassthrough {
        /// The last presentation time the encoder may code; it ends its stream after that
        /// picture (sequence_end_code or end of sequence).
        encoder_last_pts: Ticks27,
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
        /// The earliest presentation time of the encoder's first picture (on the frame grid).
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
