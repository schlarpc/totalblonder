//! A program's video encoder as the hub drives it ([`crate::video`]).
//!
//! The hub decides, for every program and frame period, what the frame shows (the slate, a
//! picture of a live input converted on the card, the frame before again, or black) and with
//! which captions, on the program's frame grid. How that becomes coded pictures is the
//! encoder's: one [`ProgramEncoder`] per program and stream. The kinds:
//!
//! | Kind | Codec | Where | Module |
//! |---|---|---|---|
//! | A session of the hub's own encoder | MPEG-2 | the card (or the reference kernels) | [`mpeg2`] |
//! | libx264 in a sandboxed worker | H.264 | a process of its own | [`x264`] |
//! | The live input's own access units, verified (not an encoder) | either | the decoder thread's gates | [`pass`] |
//!
//! Every kind gives the same things back: access units on the program's 90 kHz clock
//! ([`Coded`]), the ticket of a rate change, counters for the metrics and the overload
//! governor ([`Counters`]), and a clean end (the last access unit ends its sequence).
//!
//! A frame of one tick goes through the calls in this order: [`ProgramEncoder::slate`],
//! [`ProgramEncoder::black`] or [`ProgramEncoder::convert`] (or none, for a repeat), then
//! [`ProgramEncoder::submit`]; after the device's tick [`ProgramEncoder::after_tick`]; then
//! [`ProgramEncoder::take`] until it has nothing.

pub mod mpeg2;
pub mod pass;
pub mod x264;

use tb_engine::Engine;
use tb_m2v_encoder::Shown;

use crate::devconv::{DevConv, Part};
use crate::surface::SurfaceDevice;
use crate::video::FrameProvider;

/// The codec of a program's video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Codec {
    /// MPEG-2 video (H.262), stream_type 0x02.
    Mpeg2,
    /// H.264 (AVC), stream_type 0x1B.
    H264,
}

impl Codec {
    /// The name in metrics, logs and the configuration.
    pub fn name(self) -> &'static str {
        match self {
            Codec::Mpeg2 => "mpeg2",
            Codec::H264 => "h264",
        }
    }

    /// The codec as the mux knows it.
    pub fn mux(self) -> tb_mux::VideoCodec {
        match self {
            Codec::Mpeg2 => tb_mux::VideoCodec::Mpeg2,
            Codec::H264 => tb_mux::VideoCodec::H264,
        }
    }
}

/// Where the picture of the next frame is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// The frame before, again.
    Again,
    /// Written on the host by [`ProgramEncoder::slate`] or [`ProgramEncoder::black`]: a
    /// picture of one instant (both fields, of an interlaced program).
    Written,
    /// Queued on the card by [`ProgramEncoder::convert`].
    Converted {
        /// Both fields are of one instant.
        progressive: bool,
    },
}

/// One coded picture.
#[derive(Debug, Clone, PartialEq)]
pub struct Coded {
    /// The access unit's bytes. The last of a stream ends it (MPEG-2 `sequence_end_code`).
    pub data: Vec<u8>,
    /// Presentation time, 90 kHz, on the program's clock (process time / 300).
    pub pts: i64,
    /// Decoding time, 90 kHz.
    pub dts: i64,
    /// A random access point.
    pub keyframe: bool,
    /// Its size, bits.
    pub bits: u64,
    /// Its mean quantizer on the scale of MPEG-2's quantiser_scale (the statmux's complexity,
    /// SPEC §8.4).
    pub q: f32,
    /// Display units it is shown for: fields of an interlaced program, frames of a
    /// progressive one.
    pub units: u32,
    /// The ticket of the rate change it is the first to be coded under, else one that matches
    /// no change in progress (`tb_statmux::Controller::access_unit`).
    pub ticket: u32,
    /// The transport rate its delivery was planned at, bit/s (a passed-through stream's,
    /// `tb_passthrough::ReleasedAu::max_bps`): the mux sends it no faster
    /// (`tb_mux::VideoAu::max_bps`). `None` for an encoder's.
    pub max_bps: Option<u64>,
}

/// A program's encoder counters, over the life of one encoder (SPEC §11.3 "Program").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counters {
    /// Pictures coded.
    pub pictures: u64,
    /// Repeats of the frame before made without coding a picture.
    pub repeats: u64,
    /// Pictures given up because the encoder was behind (the overload signal).
    pub shed: u64,
    /// Of `shed`, those given up in ticks that began late and would have fitted had they
    /// begun on time (SPEC §12.1, "Work that did not fit"): no work that did not fit.
    pub late_start: u64,
    /// Pictures coded at reduced effort because the encoder was behind (MPEG-2: without the
    /// second motion pass, in a tick that would not have fitted with it).
    pub reduced: u64,
    /// Pictures lost to a failure.
    pub failed: u64,
    /// Key frame positions that carried a repeat.
    pub keys_missed: u64,
    /// Bits of all access units.
    pub bits: u64,
    /// The delivery rate in force, bit/s.
    pub rate: u64,
}

/// What the hub lends an encoder for a call: its device's engine and the conversion path of
/// pictures on the card.
pub struct Cx<'a, D: SurfaceDevice> {
    /// The engine (the device, its arenas, the MPEG-2 sessions).
    pub eng: &'a mut Engine<D>,
    /// The conversion path, if there is one.
    pub dc: Option<&'a mut DevConv>,
}

/// A program's video encoder (see the module's documentation).
pub trait ProgramEncoder<D: SurfaceDevice> {
    /// The codec of its stream.
    fn codec(&self) -> Codec;

    /// How an ordinary frame (one frame period) is shown, for its captions' count; `None`:
    /// not known now.
    fn shown(&self, cx: &Cx<'_, D>) -> Option<Shown>;

    /// Writes the slate of process time `t` into the next frame, with the Active Format
    /// Description of a full picture. `whole`: the frame held something else. Returns false
    /// when the slate is what was written last (a repeat will do).
    fn slate(
        &mut self,
        cx: &mut Cx<'_, D>,
        provider: &mut dyn FrameProvider,
        t: u64,
        whole: bool,
    ) -> Result<bool, String>;

    /// Writes black into the next frame (a first frame, which cannot be a repeat).
    fn black(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String>;

    /// Queues the conversion of pictures on the card into the next frame, with the Active
    /// Format Description of where the picture lies. False: they cannot be converted, and
    /// nothing was queued.
    fn convert(&mut self, cx: &mut Cx<'_, D>, parts: &[Part]) -> bool;

    /// Submits the next frame, presented at `pts` (90 kHz), with its `cc_data()` constructs
    /// and, in film mode, how it is shown.
    fn submit(
        &mut self,
        cx: &mut Cx<'_, D>,
        frame: Frame,
        pts: i64,
        cc: &[u8],
        shown: Option<Shown>,
    ) -> Result<(), String>;

    /// After the device's tick and the conversions it ran.
    fn after_tick(&mut self, _cx: &mut Cx<'_, D>) {}

    /// The next coded picture, if one is ready.
    fn take(&mut self, cx: &mut Cx<'_, D>) -> Option<Coded>;

    /// A new delivery rate, bit/s. Returns the ticket of the change.
    fn set_rate(&mut self, cx: &mut Cx<'_, D>, bps: u64) -> Result<u32, String>;

    /// The hub is making up frame periods it missed (`crate::video::MAX_BEHIND`): every frame
    /// is a repeat until it is not.
    fn hold(&mut self, _cx: &mut Cx<'_, D>, _on: bool) {}

    /// No more frames: what is queued is coded, and the last access unit ends the stream.
    fn close(&mut self, cx: &mut Cx<'_, D>) -> Result<(), String>;

    /// Whether every access unit of a closed encoder has been taken.
    fn closed(&self, cx: &Cx<'_, D>) -> bool;

    /// Gives the encoder's resources back (after [`ProgramEncoder::closed`]).
    fn release(self: Box<Self>, cx: &mut Cx<'_, D>);

    /// Its counters now.
    fn counters(&self, cx: &Cx<'_, D>) -> Option<Counters>;

    /// The tick just coded began late, and its pictures would have fitted had it begun on
    /// time (`overload::Ticks::count`): a picture of this encoder that the hub's deadline
    /// policy gave up in it is counted in [`Counters::late_start`] as well.
    fn given_up_late(&mut self, _cx: &Cx<'_, D>) {}

    /// Waits, until `until` at most, for work in flight outside the hub's thread: until an
    /// encoder in another process is open and has given out the access units it owes for the
    /// pictures it was sent (all of them once closed). The hub's own encoder owes nothing
    /// between ticks. Used where time waits for the work (`--offline`, the end of a run).
    fn wait(&mut self, _cx: &mut Cx<'_, D>, _until: std::time::Instant) {}

    /// The passed stream, if this is one ([`pass::Passthrough`]): the hub gives it what it
    /// releases, the time and the grant.
    fn as_pass(&mut self) -> Option<&mut pass::Passthrough> {
        None
    }

    /// The pictures by which its last access unit's decoding time lies before the
    /// presentation time of the last picture submitted, at least (H.264: x264's reordering
    /// depth R, each picture at least a frame period long; 0 where nothing better is known:
    /// no picture is decoded after it is presented). For a switch (SPEC §12.1).
    fn reorder(&self) -> u32 {
        0
    }

    /// The next picture submitted is a random access point (H.264: an IDR picture), so the
    /// stream's last random access point is late enough before a switch (SCTE 128-2
    /// §6.4.2.3). Encoders without the rule ignore it.
    fn force_key(&mut self) {}

    /// The presentation time (90 kHz) of the last random access point submitted, if known.
    fn last_key_pts(&self) -> Option<i64> {
        None
    }

    /// MPEG-2: the GOP time codes count from `frames` frame periods (a session that continues
    /// the program's time line, the experiment's `switch_gop_timecode`). Others ignore it.
    fn set_time_code_start(&mut self, _cx: &mut Cx<'_, D>, _frames: u64) {}

    /// MPEG-2: the session's priority for the deadline policy (the program's importance,
    /// changed by a reload). Others have no such policy and ignore it.
    fn set_priority(&mut self, _cx: &mut Cx<'_, D>, _priority: i32) {}
}
