//! Where each live input's video is decoded: the card's video decoder or the host's CPU. An
//! input is never refused: one the decoder has no room for is decoded in software.
//!
//! Every decoder thread holds a [`Seat`] from the one [`Admission`] of the server. A seat is
//! taken when an input's streams are announced, from what the demuxer knows of the video (an
//! MPEG-TS or HLS input knows only the codec, so the size and rate are assumed to be
//! [`ASSUMED`]'s until a picture says otherwise); the decoder thread then corrects it from the
//! first decoded picture ([`SourcePicture`]), and again whenever the picture changes kind. A
//! correction that moves the input (to the host, or out) makes the thread announce its streams
//! again with the new placement. A seat gives its share back when it is dropped.
//!
//! - **NVDEC** (CUDA): [`tb_timeline::admission::DecoderBudget::place`], the decoder's
//!   capacity measured on the reference card. Over the share, inputs go to software, whatever
//!   they cost there.
//! - **VA-API** (HIP, AMD): no capacity has been measured, so every input goes to the device.
//! - **Host** (`decode = "host"`, or the reference device): every input in software, without
//!   a budget, as before admission control.
//!
//! Whatever the placement, libav decodes on the host when the device does not take a stream
//! (its profile, or no decoder session left); the worker says so in every picture, and the
//! decoder thread counts those pictures as fallbacks.

use std::sync::{Arc, Mutex};

use tb_decoder_client::proto::wire::HwDecode;
use tb_media::{CodecId, DecodeOn, Rational, SourcePicture, StreamInfo};
use tb_timeline::admission::{Codec, DecoderBudget, Grant, InputKind, Route};

use crate::config::DecodePlan;
use crate::metrics::Gauge;

/// What an input whose size or rate nobody announced is assumed to be until its first picture:
/// 1080p at 59.94, the most an input of this server usually is, so that the estimate does not
/// let more in than the decoder holds.
pub const ASSUMED: (u32, u32, f64) = (1920, 1080, 60000.0 / 1001.0);

/// Where an input's video goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Placement {
    /// The card's video decoder.
    Device,
    /// Software in the worker.
    Host,
}

impl Placement {
    /// What the worker is asked.
    pub fn decode_on(self) -> DecodeOn {
        match self {
            Self::Device => DecodeOn::Device,
            Self::Host => DecodeOn::Host,
        }
    }

    /// For logs and wide events.
    pub fn name(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Host => "host",
        }
    }
}

/// What the admitted inputs take, for the metrics.
#[derive(Debug, Clone, Default)]
pub struct AdmissionGauges {
    /// Millionths of the decoder's planned capacity admitted (NVDEC only).
    pub device_ppm: Gauge,
    /// Thousandths of a core the inputs the decoder had no room for take in software (NVDEC
    /// only; an estimate from the measured table).
    pub host_millicores: Gauge,
}

enum Policy {
    Host,
    Unmeasured,
    Budget(DecoderBudget),
}

/// The server's admission to the video decoder.
pub struct Admission {
    policy: Mutex<Policy>,
    hw: HwDecode,
    gauges: AdmissionGauges,
}

impl std::fmt::Debug for Admission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Admission").field("hw", &self.hw).finish()
    }
}

impl Admission {
    /// From the configuration.
    pub fn new(plan: DecodePlan, gauges: AdmissionGauges) -> Arc<Self> {
        let (policy, hw) = match plan {
            DecodePlan::Host => (Policy::Host, HwDecode::Off),
            DecodePlan::Device {
                hw: HwDecode::Cuda,
                share,
            } => (
                // no CPU budget: `place` never consults it
                Policy::Budget(DecoderBudget::new(share, 0.0)),
                HwDecode::Cuda,
            ),
            DecodePlan::Device { hw, .. } => (
                if hw == HwDecode::Off {
                    Policy::Host
                } else {
                    Policy::Unmeasured
                },
                hw,
            ),
        };
        Arc::new(Self {
            policy: Mutex::new(policy),
            hw,
            gauges,
        })
    }

    /// The hardware decoder the workers open.
    pub fn hw(&self) -> HwDecode {
        self.hw
    }

    /// A seat for an input's video of this kind (`None`: a codec the decoder was not measured
    /// with, which decodes on the device unbudgeted where there is one).
    pub fn seat(self: &Arc<Self>, kind: Option<InputKind>) -> Seat {
        self.seat_with(kind, true)
    }

    /// [`Admission::seat`] for an input that may (`card`) or may not use the card's decoder
    /// at all: one the card has no memory for (`surface::card_plan`) is decoded in software
    /// whatever the decoder's own capacity says.
    pub fn seat_with(self: &Arc<Self>, kind: Option<InputKind>, card: bool) -> Seat {
        let mut p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        let (placement, grant) = match (&mut *p, kind) {
            _ if !card => (Placement::Host, None),
            (Policy::Host, _) => (Placement::Host, None),
            (Policy::Unmeasured, _) | (Policy::Budget(_), None) => (Placement::Device, None),
            (Policy::Budget(b), Some(k)) => {
                let g = b.place(&k);
                let p = match g.route() {
                    Route::Hardware => Placement::Device,
                    Route::Software => Placement::Host,
                };
                (p, Some(g))
            }
        };
        self.publish(&p);
        Seat {
            admission: self.clone(),
            kind,
            placement,
            grant,
            card,
        }
    }

    fn release(&self, grant: Grant) {
        let mut p = self.policy.lock().unwrap_or_else(|e| e.into_inner());
        if let Policy::Budget(b) = &mut *p {
            b.release(grant);
        }
        self.publish(&p);
    }

    fn publish(&self, p: &Policy) {
        if let Policy::Budget(b) = p {
            self.gauges
                .device_ppm
                .set((b.hardware_used() * 1e6).round() as u64);
            self.gauges
                .host_millicores
                .set((b.software_used() * 1e3).round() as u64);
        }
    }
}

/// One input's place: given back when dropped.
#[derive(Debug)]
pub struct Seat {
    admission: Arc<Admission>,
    kind: Option<InputKind>,
    placement: Placement,
    grant: Option<Grant>,
    /// The input may use the card's decoder.
    card: bool,
}

impl Seat {
    /// Where the input's video goes.
    pub fn placement(&self) -> Placement {
        self.placement
    }

    /// The kind it was admitted as.
    pub fn kind(&self) -> Option<InputKind> {
        self.kind
    }

    /// Admitted again as `kind` (its own share given back first, so that an input does not
    /// compete with itself). The new seat replaces this one.
    pub fn readmit(&mut self, kind: Option<InputKind>) {
        if let Some(g) = self.grant.take() {
            self.admission.release(g);
        }
        let new = self.admission.seat_with(kind, self.card);
        *self = new;
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        if let Some(g) = self.grant.take() {
            self.admission.release(g);
        }
    }
}

/// The admission table's codec for a video codec.
fn codec(c: CodecId) -> Option<Codec> {
    Some(match c {
        CodecId::H264 => Codec::H264,
        CodecId::Hevc => Codec::Hevc,
        CodecId::Mpeg2Video => Codec::Mpeg2,
        CodecId::Av1 => Codec::Av1,
        CodecId::Vp9 => Codec::Vp9,
        _ => return None,
    })
}

fn fps(r: Rational) -> f64 {
    f64::from(r.num()) / f64::from(r.den())
}

/// The kind of an input's video stream from what the demuxer announced, the rest assumed
/// ([`ASSUMED`]).
pub fn announced(info: &StreamInfo) -> Option<InputKind> {
    let v = &info.video;
    let (w, h) = match (v.width, v.height) {
        (Some(w), Some(h)) => (w, h),
        _ => (ASSUMED.0, ASSUMED.1),
    };
    let r = v.frame_rate.map_or(ASSUMED.2, fps);
    Some(InputKind::new(codec(info.codec)?, w, h, r))
}

/// The kind of an input's video stream as its decoded pictures show it; the rate from the
/// bitstream, else the demuxer's, else [`ASSUMED`]'s.
pub fn decoded(info: &StreamInfo, src: &SourcePicture) -> Option<InputKind> {
    let r = src
        .frame_rate
        .or(info.video.frame_rate)
        .map_or(ASSUMED.2, fps);
    let mut k = InputKind::new(codec(info.codec)?, src.width, src.height, r);
    if src.interlaced {
        k = k.interlaced();
    }
    if src.ten_bit {
        k = k.ten_bit();
    }
    Some(k)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_media::{AudioHint, StreamIndex, VideoHint};

    fn info(codec: CodecId, video: VideoHint) -> StreamInfo {
        StreamInfo {
            index: StreamIndex(0),
            codec,
            time_base: Rational::MPEG_90K,
            extradata: vec![],
            video,
            audio: AudioHint::default(),
            language: None,
        }
    }

    fn cuda(share: f64) -> Arc<Admission> {
        Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Cuda,
                share,
            },
            AdmissionGauges::default(),
        )
    }

    #[test]
    fn an_unannounced_size_is_assumed_large_until_a_picture_shows_it() {
        let i = info(CodecId::H264, VideoHint::default());
        let k = announced(&i).unwrap();
        assert_eq!((k.w, k.h), (1920, 1080));
        assert!((k.fps - 60000.0 / 1001.0).abs() < 1e-9);
        let src = SourcePicture {
            width: 704,
            height: 480,
            interlaced: true,
            ten_bit: false,
            frame_rate: Some(Rational::new(30000, 1001).unwrap()),
            decoded_on: DecodeOn::Device,
        };
        let k = decoded(&i, &src).unwrap();
        assert_eq!((k.w, k.h, k.interlaced), (704, 480, true));
        assert!(tb_timeline::admission::hardware_cost(&k).unwrap() < 0.01);
    }

    #[test]
    fn seats_hold_the_budget_until_dropped_and_readmission_does_not_count_twice() {
        let a = cuda(0.10);
        let k = InputKind::new(Codec::H264, 1920, 1080, 60000.0 / 1001.0); // 6.4 %
        let mut s1 = a.seat(Some(k));
        assert_eq!(s1.placement(), Placement::Device);
        // a second one does not fit in 10 %: it is decoded in software
        let s2 = a.seat(Some(k));
        assert_eq!(s2.placement(), Placement::Host);
        drop(s2);
        // the same input again: its own share is not in the way
        s1.readmit(Some(k));
        assert_eq!(s1.placement(), Placement::Device);
        drop(s1);
        assert_eq!(a.seat(Some(k)).placement(), Placement::Device);
        assert_eq!(a.gauges.device_ppm.get(), 0);
    }

    #[test]
    fn a_full_decoder_sends_everything_else_to_the_cpu() {
        let a = cuda(0.05);
        let sd = InputKind::new(Codec::Mpeg2, 704, 480, 30000.0 / 1001.0).interlaced();
        let big = InputKind::new(Codec::Hevc, 3840, 2160, 30000.0 / 1001.0);
        // 0.9 % each: five fit in 5 %
        let on: Vec<Seat> = (0..5).map(|_| a.seat(Some(sd))).collect();
        assert!(on.iter().all(|s| s.placement() == Placement::Device));
        assert_eq!(a.seat(Some(sd)).placement(), Placement::Host);
        // even 2160p HEVC, a core of software decode: never refused
        let host = a.seat(Some(big));
        assert_eq!(host.placement(), Placement::Host);
        assert!(a.gauges.host_millicores.get() > 1000);
    }

    #[test]
    fn amd_and_host_plans_have_no_budget() {
        let k = InputKind::new(Codec::Hevc, 3840, 2160, 60.0);
        let amd = Admission::new(
            DecodePlan::Device {
                hw: HwDecode::Vaapi,
                share: 0.01,
            },
            AdmissionGauges::default(),
        );
        assert_eq!(amd.hw(), HwDecode::Vaapi);
        let seats: Vec<Seat> = (0..50).map(|_| amd.seat(Some(k))).collect();
        assert!(seats.iter().all(|s| s.placement() == Placement::Device));
        let host = Admission::new(DecodePlan::Host, AdmissionGauges::default());
        assert_eq!(host.hw(), HwDecode::Off);
        assert_eq!(host.seat(Some(k)).placement(), Placement::Host);
    }
}
