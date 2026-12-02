//! What a gate checks against (the program's or track's target) and how it behaves
//! ([`GateConfig`]).

use tb_timeline::Ticks27;

/// 27 MHz ticks per second.
pub const HZ: i64 = 27_000_000;

/// The video codecs a program can pass through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// MPEG-2 video (H.262).
    Mpeg2,
    /// H.264 / AVC.
    H264,
}

/// Progressive or interlaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scan {
    /// Progressive.
    Progressive,
    /// Interlaced.
    Interlaced,
}

/// The display aspect of a 480-line frame: 4:3 or 16:9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DisplayAspect {
    /// 4:3.
    FourByThree,
    /// 16:9.
    SixteenByNine,
}

impl DisplayAspect {
    /// `4:3` or `16:9`.
    pub fn name(self) -> &'static str {
        match self {
            DisplayAspect::FourByThree => "4:3",
            DisplayAspect::SixteenByNine => "16:9",
        }
    }

    /// The nearer of the two to a picture of `w` × `h` samples of sample aspect `sar`: 16:9
    /// when the picture is wider than the geometric mean of 4:3 and 16:9 (the frame it fills
    /// more of).
    pub fn nearest(w: u32, h: u32, sar: (u32, u32)) -> DisplayAspect {
        let a = u128::from(w) * u128::from(sar.0);
        let b = u128::from(h) * u128::from(sar.1);
        // (a / b)² > (4/3)·(16/9)
        if 27 * a * a > 64 * b * b {
            DisplayAspect::SixteenByNine
        } else {
            DisplayAspect::FourByThree
        }
    }

    /// Of an MPEG-2 sequence of `w` × `h` with this aspect_ratio_information (H.262 Table
    /// 6-3: 1 square samples, 2 4:3, 3 16:9, 4 2.21:1), if the code is one of those.
    pub fn of_mpeg2(w: u32, h: u32, aspect_ratio_information: u8) -> Option<DisplayAspect> {
        match aspect_ratio_information {
            1 => Some(DisplayAspect::nearest(w, h, (1, 1))),
            2 => Some(DisplayAspect::FourByThree),
            3 | 4 => Some(DisplayAspect::SixteenByNine),
            _ => None,
        }
    }

    /// Of an H.264 sequence of `w` × `h` (cropped) with this aspect_ratio_idc (H.264 Table
    /// E-1) and, for idc 255, this sample aspect, if they say one.
    pub fn of_h264(w: u32, h: u32, idc: u8, extended: Option<(u16, u16)>) -> Option<DisplayAspect> {
        const TABLE: [(u32, u32); 16] = [
            (1, 1),
            (12, 11),
            (10, 11),
            (16, 11),
            (40, 33),
            (24, 11),
            (20, 11),
            (32, 11),
            (80, 33),
            (18, 11),
            (15, 11),
            (64, 33),
            (160, 99),
            (4, 3),
            (3, 2),
            (2, 1),
        ];
        let sar = match idc {
            1..=16 => TABLE[usize::from(idc) - 1],
            255 => match extended {
                Some((n, d)) if n > 0 && d > 0 => (u32::from(n), u32::from(d)),
                _ => return None,
            },
            _ => return None,
        };
        Some(DisplayAspect::nearest(w, h, sar))
    }
}

/// What a program's video must be to be passed through, and the program's timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoTarget {
    /// The program's configured codec.
    pub codec: VideoCodec,
    /// Width in pixels (after cropping, for H.264). An MPEG-2 stream may have any width of
    /// the program's format class: the widths the compression format table of
    /// [`VideoTarget::m2v_profile`] allows at this height, scan and frame rate (SCTE 43 Table
    /// 3: 720, 704, 640, 544, 528 or 352 at 480i29.97; 1920 or 1440 at 1080 lines).
    pub width: u32,
    /// H.264: the other widths at [`VideoTarget::height`] the program's encoder may code, and
    /// so the passed stream may have (a program that follows its input's raster codes any
    /// row of SCTE 128-1 Tables 9A-9C of its class; empty: [`VideoTarget::width`] alone).
    pub h264_widths: Vec<u32>,
    /// Height in pixels (after cropping, for H.264).
    pub height: u32,
    /// The display aspect the stream must signal, for a program whose frames have a fixed
    /// one where the format allows two (480 lines); `None`: either, the program's encoder
    /// follows its input's (or the format has one aspect, which the format tables check).
    pub display_aspect: Option<DisplayAspect>,
    /// Scan.
    pub scan: Scan,
    /// Frame rate: frames per second as numerator and denominator (30000/1001 for 29.97).
    pub frame_rate: (u32, u32),
    /// The program's ceiling: the most elementary bit rate it may use, bit/s (`max_kbps`).
    pub max_bps: u64,
    /// The most buffer delay D a passed-through stream may have, ticks.
    pub max_buffer_delay: Ticks27,
    /// H.264: the profile_idc the program's PMT declares (AVC video descriptor).
    pub h264_profile_idc: u8,
    /// H.264: the highest level_idc the program's PMT declares.
    pub h264_level_idc: u8,
    /// The MPEG-2 rule set: the verifier's profile and the format table of the program's
    /// class (SCTE 43 on cable, `Scte43Qam256` in the server).
    pub m2v_profile: tb_m2v_verify::Profile,
    /// The longest group of pictures a passed-through stream may have.
    pub max_group: Ticks27,
    /// The program inserts its own captions from a sidecar file: no passthrough.
    pub sidecar_captions: bool,
    /// The program's frame grid starts here: frame `k` is presented at `origin + k · period`.
    pub origin: Ticks27,
    /// The buffer delay D of the program's own encoder, ticks (for switch plans).
    pub encoder_buffer_delay: Ticks27,
    /// H.264: how long before a switch's `not_before` the encoder's last random access point
    /// may be decoded at most (its last picture is an IDR picture, whose decoding time lies
    /// up to its reordering depth of its longest pictures before its presentation time, which
    /// is up to a picture before the encoder's last one may be: `longest + R · (longest −
    /// shortest)` past the frame period). `None`: no random access interval rule (MPEG-2).
    pub encoder_rap_slack: Option<Ticks27>,
    /// The transport buffer's drain rate Rx for this format, bit/s. Used only for an MPEG-2
    /// stream whose profile_and_level_indication is not one of H.262 (the verifier refuses
    /// it): a passed MPEG-2 stream's Rx is 1.2 × Rmax of its own profile and level, an
    /// H.264 stream's 1.2 × its CPB rate.
    pub rx_bps: u64,
    /// The PCR interval of the program, ms (for the transport rate of a delivery rate).
    pub pcr_ms: u64,
    /// What an MPEG-2 stream's coded vbv_delay means here ([`VbvDelay`]).
    pub m2v_vbv_delay: VbvDelay,
}

/// Whether an MPEG-2 stream whose pictures carry a coded `vbv_delay` (not 0xFFFF) may pass.
///
/// vbv_delay is a statement about the elementary stream in the VBV, H.262's hypothetical
/// decoder fed at the stream's bit_rate (Annex C.3.1). In a transport stream the decoder's
/// buffers are the T-STD's (H.222.0 §2.4.2), timed by PCR and DTS; no rule asks the
/// multiplexer to deliver bytes on the VBV's schedule. The one place vbv_delay reaches the
/// T-STD is the transfer from MBn to EBn: H.222.0 §2.4.2.3 has two methods, the leak method and
/// the vbv_delay method, and an STD_descriptor with leak_valid_flag 1 (H.222.0 §2.6.32) says
/// the leak method applies to the stream. So a program that may pass MPEG-2 sends that
/// descriptor (`tb_psip::lineup::Video::leak_valid`), and then:
///
/// - **Checked** for a coded vbv_delay ([`crate::Rule::M2vVbvDelay`]): the values agree with
///   the picture sizes and bit_rate, picture by picture (Annex C.3.1: the bits from one picture
///   start code to the next enter at R(n), 0 < R(n) ≤ bit_rate), all or none 0xFFFF in a
///   sequence (§6.3.9), and at most 45000 (A/53-4 §6.1.5, `tb-m2v-verify`'s `BC-VBV-DELAY`).
/// - **Guaranteed** by the delivery the gate models and the multiplexer makes, whatever
///   vbv_delay says: EBn (vbv_buffer_size) never overflows, since everything in it was
///   delivered within the last D at a rate of at most bit_rate ([`crate::delivery`]), and it
///   never underflows, since every access unit is complete by its DTS.
/// - **Not checked**: the Annex C.3.1 buffer occupancy over the sequence (overflow and
///   underflow of the VBV on the encoder's own schedule): a live sequence has no end, and
///   `tb_m2v_verify::StreamVerifier` does not run the buffer model. It is the encoder's claim,
///   and the T-STD above does not depend on it.
/// - **Not guaranteed**: bytes arriving at the times the vbv_delay values give. A receiver that
///   ignores the STD_descriptor and moves data by the vbv_delay method may hold more in MBn
///   than the leak model says, by up to `D − vbv_delay` of data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VbvDelay {
    /// Checked and accepted, as above (the default).
    #[default]
    Accept,
    /// Refused ([`crate::Rule::M2vVbvStrict`]): only vbv_delay 0xFFFF passes, for a plant whose
    /// receivers are not trusted to honor the STD_descriptor.
    Strict,
}

impl VideoTarget {
    /// Ticks of one frame period, if the frame rate gives a whole number of 27 MHz ticks
    /// (every ATSC rate does).
    pub fn period(&self) -> Option<i64> {
        let (n, d) = self.frame_rate;
        if n == 0 || d == 0 {
            return None;
        }
        let t = i128::from(HZ) * i128::from(d);
        (t % i128::from(n) == 0)
            .then(|| i64::try_from(t / i128::from(n)).ok())
            .flatten()
    }

    /// Ticks of one field period (half a frame period).
    pub fn field_ticks(&self) -> Option<i64> {
        self.period().filter(|p| p % 2 == 0).map(|p| p / 2)
    }
}

/// The audio codecs a track can pass through.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioCodec {
    /// AC-3.
    Ac3,
    /// E-AC-3.
    Eac3,
}

/// The channel layouts a track allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layout {
    /// 1/0, no LFE.
    Mono,
    /// 2/0 (any dsurmod), no LFE.
    Stereo,
    /// 3/2 with LFE.
    Surround51,
    /// 7.1: independent substream 0 in 3/2 with LFE and a dependent substream, eight channels
    /// in all (A/53-6 §7.2.8.4).
    Surround71,
    /// Any coding mode except 1+1 (the descriptor says "at most 6 channels", or follows the
    /// mode; up to 7.1 where the service type allows it).
    Auto,
}

impl Layout {
    /// Whether an access unit is allowed whose independent substream 0 has `acmod` and
    /// `lfeon`, and whose program (with its dependent substreams) has `channels`, LFE counted.
    pub fn allows(self, acmod: u8, lfeon: bool, channels: usize) -> bool {
        let five_one = acmod == 7 && lfeon;
        match self {
            Layout::Mono => acmod == 1 && !lfeon && channels == 1,
            Layout::Stereo => acmod == 2 && !lfeon && channels == 2,
            Layout::Surround51 => five_one && channels == 6,
            Layout::Surround71 => five_one && channels == 8,
            Layout::Auto => (1..=7).contains(&acmod),
        }
    }
}

/// How a passed-through track's dialnorm is verified.
///
/// A/53 Part 5 §5.5 requires dialnorm to state the loudness of the coded content; any value
/// from 1 to 31 is legal if it is true. By default the gate measures it
/// ([`DialnormPolicy::Measured`], [`crate::loudness`]): the server gives the gate the track's
/// decoded sound ([`crate::AudioGate::measure`]). A fixed value or range is the operator's
/// word for the input instead (A/85 §7.3.5: content delivered at a loudness agreed with its
/// originator).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialnormPolicy {
    /// Exactly this value (24: the −24 LKFS of A/85, which the server's own tracks carry).
    Exactly(u8),
    /// Within this range, inclusive.
    Range(u8, u8),
    /// Any value that the measured loudness agrees with ([`crate::loudness`]).
    Measured(crate::loudness::Measure),
}

impl Default for DialnormPolicy {
    fn default() -> Self {
        DialnormPolicy::Measured(crate::loudness::Measure::default())
    }
}

impl DialnormPolicy {
    /// Whether `dialnorm` meets the policy frame by frame (a measured policy takes any value:
    /// the measure judges it).
    pub fn allows(self, dialnorm: u8) -> bool {
        match self {
            DialnormPolicy::Exactly(v) => dialnorm == v,
            DialnormPolicy::Range(lo, hi) => (lo..=hi).contains(&dialnorm),
            DialnormPolicy::Measured(_) => true,
        }
    }
}

impl std::fmt::Display for DialnormPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialnormPolicy::Exactly(v) => write!(f, "{v}"),
            DialnormPolicy::Range(lo, hi) => write!(f, "{lo} to {hi}"),
            DialnormPolicy::Measured(m) => write!(
                f,
                "the measured loudness within ±{:.1} dB",
                f64::from(m.tolerance) / 10.0
            ),
        }
    }
}

/// What a track's audio must be to be passed through, and the program's audio grid.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioTarget {
    /// The track's configured codec.
    pub codec: AudioCodec,
    /// The track's configured rate, bit/s: the most a passed-through stream may use.
    pub max_bps: u32,
    /// The layouts the track allows.
    pub layout: Layout,
    /// The dialnorm policy (A/85, see [`DialnormPolicy`]).
    pub dialnorm: DialnormPolicy,
    /// The service_type of the program's virtual channel: it decides the substreams an E-AC-3
    /// access unit may have (A/53-6 §7.1, §7.2; `tb_ac3::broadcast::check_access_unit`).
    pub service: tb_ac3::broadcast::ServiceType,
    /// The program's audio grid starts here: frame `j` is presented at `origin + j · 32 ms`.
    pub origin: Ticks27,
    /// How long before its PTS the multiplexer may start a frame (SPEC §6.3: 40 ms).
    pub lead: Ticks27,
    /// What the track's PMT descriptor says of its stream: a frame it does not describe is
    /// not passed ([`crate::Rule::AudioDescriptor`]).
    pub described: Described,
}

/// What a track's AC-3 or E-AC-3 audio descriptor in the PMT says of the stream (A/52
/// §A4.3 and Table G.1; A/53-3 §5.8.1). The PMT never changes at a switch, so a passed
/// frame must be one the descriptor already describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Described {
    /// The rate: AC-3's bit_rate_code, exact or an upper limit (A/52 Table A4.3); E-AC-3's
    /// descriptor has none, so the track's rate as an upper limit.
    pub rate: DescribedRate,
    /// bsmod (AC-3) or audio_service_type (E-AC-3, which equals the bsmod of independent
    /// substream 0, A/53-3 §5.8.1.3). A frame that does not send bsmod (E-AC-3 without
    /// informational metadata) is taken as 0, complete main, the value a decoder assumes.
    pub bsmod: u8,
    /// The channels.
    pub channels: DescribedChannels,
}

/// The rate a descriptor says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescribedRate {
    /// Exactly this, bit/s.
    Exactly(u32),
    /// At most this, bit/s.
    AtMost(u32),
}

/// The channels a descriptor says.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescribedChannels {
    /// AC-3 num_channels with its high bit 0: exactly this acmod (A/52 Table A4.5; the LFE
    /// is not part of it).
    Acmod(u8),
    /// AC-3 num_channels with its high bit 1: at most this many channels, the LFE counted.
    AtMost(u8),
    /// E-AC-3 number_of_channels (A/52 Table G.3), which must match the frame's acmod and,
    /// in 2/0, its dsurmod (A/53-3 §5.8.1.3), and `101` an access unit of more than 5.1
    /// (independent substream 0 with its dependent substream; §G3.5).
    Eac3(u8),
    /// E-AC-3 whose descriptor switches with the stream's mode at the frame (a track that
    /// follows its source's channels): any of these number_of_channels values, one per mode
    /// (mono, stereo, 5.1 and, on a parameterized service, 7.1; a track without 7.1 repeats
    /// its 5.1 value); the server sends the PMT that says the access unit's with it.
    Eac3Any([u8; 4]),
}

/// What the decoder is given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DecoderFeed {
    /// Every access unit, as it arrives, whatever the mode: the encoder path stays warm, at
    /// the cost of decoding what is passed through.
    Always,
    /// Only what is not passed through: while passing, nothing; at a fall back to the encoder,
    /// the held group that failed and everything after it.
    WhenTranscoding,
}

/// How a gate behaves. The defaults are the ones the crate documentation explains.
#[derive(Debug, Clone, PartialEq)]
pub struct GateConfig {
    /// The hold: from the arrival of a run's first access unit to its decoding time on air.
    /// The server delays the program's encoder path by the same amount, so switching does
    /// not move the timeline (default 4 s).
    pub latency: Ticks27,
    /// How long a stream must have been compliant before it is passed through (default
    /// 10 s).
    pub hysteresis: Ticks27,
    /// The same after a slip, when the stream itself was fine (default 3 s).
    pub resume_after_slip: Ticks27,
    /// How long before an access unit may enter the multiplexer its rate is claimed
    /// (default 500 ms, the statmux tick).
    pub claim_notice: Ticks27,
    /// A slip is asked for when a group completes less than this before its release
    /// deadline (default 250 ms).
    pub min_slack: Ticks27,
    /// A slip is asked for when the hold has grown this much deeper than at its run's start
    /// (default 500 ms).
    pub max_drift: Ticks27,
    /// … for this many groups running (default 3), so that one fast group is not a drift.
    pub deep_groups: u32,
    /// How far ahead of presentation the program's encoder path is given pictures (SPEC §5.2
    /// Δ, default 1.1 s): a switch plan never asks the encoder to stop before that.
    pub encoder_lead: Ticks27,
    /// The most bytes a group may hold (default 32 MiB).
    pub max_group_bytes: usize,
    /// The most access units a group may hold (default 600).
    pub max_group_aus: usize,
    /// What the decoder is given (default [`DecoderFeed::WhenTranscoding`]).
    pub decoder_feed: DecoderFeed,
    /// The most reasons kept per group (default 16).
    pub max_reasons: usize,
    /// How far a passed audio frame may be before its place on the program's map (the sound
    /// ahead of its pictures) before the track anchors again (default 15 ms, ATSC IS-191).
    pub max_sound_lead: Ticks27,
    /// How far it may be after its place (the sound behind its pictures; default 45 ms,
    /// ATSC IS-191).
    pub max_sound_lag: Ticks27,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            latency: Ticks27::from_secs(4),
            hysteresis: Ticks27::from_secs(10),
            resume_after_slip: Ticks27::from_secs(3),
            claim_notice: Ticks27::from_ms(500),
            min_slack: Ticks27::from_ms(250),
            max_drift: Ticks27::from_ms(500),
            deep_groups: 3,
            encoder_lead: Ticks27::from_ms(1100),
            max_group_bytes: 32 << 20,
            max_group_aus: 600,
            decoder_feed: DecoderFeed::WhenTranscoding,
            max_reasons: 16,
            max_sound_lead: Ticks27::from_ms(15),
            max_sound_lag: Ticks27::from_ms(45),
        }
    }
}

/// A target or configuration the gate cannot work with.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ConfigError {
    /// The frame rate is zero or not a whole number of 27 MHz half-periods.
    #[error("frame rate {0}/{1} does not give a whole number of 27 MHz ticks per field")]
    FrameRate(u32, u32),
    /// A duration that must be positive is not.
    #[error("{0} must be positive")]
    NotPositive(&'static str),
    /// The lip-sync window is narrower than an audio frame.
    #[error("max_sound_lead and max_sound_lag must not be negative and together at least 32 ms")]
    SyncWindow,
    /// The ceiling is zero.
    #[error("the ceiling bit rate is zero")]
    ZeroRate,
    /// A measured dialnorm policy's settings cannot be worked with.
    #[error(
        "dialnorm measure: entry, window and gate span must be positive, each at most the next \
         and a day; the tolerance at most 10 dB"
    )]
    Measure,
}

impl GateConfig {
    pub(crate) fn check(&self) -> Result<(), ConfigError> {
        for (v, what) in [
            (self.latency, "latency"),
            (self.claim_notice, "claim_notice"),
            (self.max_drift, "max_drift"),
        ] {
            if v.0 <= 0 {
                return Err(ConfigError::NotPositive(what));
            }
        }
        if self.max_group_bytes == 0 || self.max_group_aus == 0 {
            return Err(ConfigError::NotPositive(
                "max_group_bytes and max_group_aus",
            ));
        }
        // an anchor on the 32 ms grid must be able to fall inside the window
        if self.max_sound_lead.0 < 0
            || self.max_sound_lag.0 < 0
            || self.max_sound_lead.0.saturating_add(self.max_sound_lag.0) < crate::FRAME_TICKS
        {
            return Err(ConfigError::SyncWindow);
        }
        Ok(())
    }
}
