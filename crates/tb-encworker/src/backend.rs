//! What the worker needs of an encoder: the per-session code behind a small trait, so that a
//! hardware encoder is another implementation and not a new worker.

use tb_encoder_proto::params::{PicStruct, RateCap, SessionParams, Signaled};
use tb_encoder_proto::wire::{PicType, Sei};

use crate::pool::Picture;

/// Why an encoder failed. The worker ends the session with `EXIT_ENCODER` and the text on its
/// standard error.
#[derive(Debug)]
pub struct EncodeError(pub String);

/// What an open encoder reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    /// Pictures it holds back at most.
    pub latency_frames: u16,
    /// Reordering depth R (0, 1 or 2).
    pub reorder: u8,
    /// `profile_idc` of its SPS.
    pub profile_idc: u8,
    /// `level_idc` of its SPS.
    pub level_idc: u8,
}

/// A picture to code: where it is, and what to do with it.
#[derive(Debug)]
pub struct Input<'a> {
    /// The picture in the frame pool.
    pub picture: Picture,
    /// Its number in the session (the access unit names it).
    pub seq: u64,
    /// Code it as an IDR picture.
    pub idr: bool,
    /// How it is shown (`pic_struct`); one the session allows.
    pub pic_struct: PicStruct,
    /// SEI messages to put in its access unit.
    pub sei: &'a [Sei],
}

/// A coded picture.
#[derive(Debug)]
pub struct Coded<'a> {
    /// Annex B bytes, access unit delimiter first.
    pub bytes: &'a [u8],
    /// The picture's number.
    pub seq: u64,
    /// An IDR picture.
    pub idr: bool,
    /// Its type.
    pub pic_type: PicType,
    /// The `pic_struct` written in its picture timing SEI.
    pub pic_struct: PicStruct,
    /// Its quantizer.
    pub qp: f32,
}

/// One session's encoder.
pub trait SessionEncoder {
    /// What it reported at open.
    fn opened(&self) -> Opened;

    /// Codes a picture (`None`: no more pictures, give back one held back), and hands each
    /// access unit that comes out to `emit`. The input is read before this returns: the slot
    /// is free again afterwards.
    fn encode(
        &mut self,
        input: Option<Input<'_>>,
        emit: &mut dyn FnMut(Coded<'_>) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError>;

    /// A new cap from the next picture coded on, without an IDR picture.
    fn set_rate(&mut self, cap: &RateCap) -> Result<(), EncodeError>;

    /// Pictures held back now.
    fn delayed(&self) -> usize;

    /// Counters of the encoder's log: (warnings, errors).
    fn log_counts(&self) -> (u64, u64);
}

/// Opens the session's encoder of the backend it names.
pub fn open(
    params: &SessionParams,
    signaled: &Signaled,
    vbv_init: f32,
) -> Result<Box<dyn SessionEncoder>, EncodeError> {
    match params.backend {
        tb_encoder_proto::params::Backend::X264 => Ok(Box::new(crate::x264::X264::open(
            params, signaled, vbv_init,
        )?)),
    }
}
