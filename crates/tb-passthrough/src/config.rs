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

/// What a program's video must be to be passed through, and the program's timeline.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoTarget {
    /// The program's configured codec.
    pub codec: VideoCodec,
    /// Width in pixels (after cropping, for H.264).
    pub width: u32,
    /// Height in pixels (after cropping, for H.264).
    pub height: u32,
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
    /// The MPEG-2 rule set (A/53 Part 4 by default).
    pub m2v_profile: tb_m2v_verify::Profile,
    /// The longest group of pictures a passed-through stream may have.
    pub max_group: Ticks27,
    /// The program inserts its own captions from a sidecar file: no passthrough.
    pub sidecar_captions: bool,
    /// The program's frame grid starts here: frame `k` is presented at `origin + k · period`.
    pub origin: Ticks27,
    /// The buffer delay D of the program's own encoder, ticks (for switch plans).
    pub encoder_buffer_delay: Ticks27,
    /// The transport buffer's drain rate Rx for this format, bit/s (1.2 × Rmax of the profile
    /// and level for MPEG-2; 1.2 × the CPB rate for H.264 is computed from the stream).
    pub rx_bps: u64,
    /// The PCR interval of the program, ms (for the transport rate of a delivery rate).
    pub pcr_ms: u64,
    /// What an MPEG-2 stream's coded vbv_delay means here ([`VbvDelay`]).
    pub m2v_vbv_delay: VbvDelay,
}

/// Whether an MPEG-2 stream whose pictures carry a coded `vbv_delay` (not 0xFFFF) may pass.
///
/// A coded vbv_delay says when each picture's first bit entered the decoder's buffer in the
/// encoder's constant-rate schedule (H.262 Annex C.3.1). The multiplexer does not follow
/// that schedule: it delivers each access unit from `DTS − D` (D = vbv_buffer_size ÷ the
/// rate, at most 1 s) at the rate the delivery model needs, at most the stream's bit_rate and
/// the program's ceiling, and every access unit is complete by its DTS. What that guarantees
/// and what it does not:
///
/// - Guaranteed, whatever vbv_delay says: the elementary stream buffer of the T-STD (H.222.0
///   §2.4.2.3; EBn = vbv_buffer_size) never overflows, since everything in it was delivered
///   within the last D at a rate of at most bit_rate ([`crate::delivery`]); it never
///   underflows, since every access unit is complete by its DTS (the model is run for every
///   group before it is released); and the stream's own Annex C buffer is checked as coded
///   (`tb-m2v-verify`: C.3.1 with its vbv_delay values, `VBV-DELAY-RATE`, and A/53's 45000
///   limit, `BC-VBV-DELAY`).
/// - Not guaranteed: that the bytes arrive at the times the vbv_delay values give. A
///   receiver that moves data from its multiplex buffer into its decoder buffer by vbv_delay
///   (H.222.0 §2.4.2.3's "vbv_delay method") instead of by the leak method may find its
///   multiplex buffer fuller than the T-STD's leak-method model says, by up to `D − vbv_delay`
///   of data. The PMT of a program that accepts coded vbv_delay therefore carries an
///   STD_descriptor with leak_valid_flag 1 (H.222.0 §2.6.32), which tells the receiver to use
///   the leak method for this stream; the server's own MPEG-2 encoder codes 0xFFFF, for which
///   the leak method is what H.222.0 prescribes anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum VbvDelay {
    /// Refused ([`crate::Rule::M2vVbvDelay`]): only vbv_delay 0xFFFF passes (the default).
    #[default]
    Strict,
    /// Accepted, with the guarantees above.
    Accept,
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
    /// Any coding mode except 1+1 (the descriptor says "at most 6 channels").
    Auto,
}

impl Layout {
    /// Whether this coding mode is allowed.
    pub fn allows(self, acmod: u8, lfeon: bool) -> bool {
        match self {
            Layout::Mono => acmod == 1 && !lfeon,
            Layout::Stereo => acmod == 2 && !lfeon,
            Layout::Surround51 => acmod == 7 && lfeon,
            Layout::Auto => (1..=7).contains(&acmod),
        }
    }
}

/// The dialnorm a passed-through track must carry.
///
/// ATSC A/85 §5 requires dialnorm to match the content's measured loudness. The gate does not
/// decode, so it cannot measure loudness; the configuration says which dialnorm values the
/// operator trusts for this input instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DialnormPolicy {
    /// Exactly this value (24: the −24 LKFS of A/85, which the server's own tracks carry).
    Exactly(u8),
    /// Within this range, inclusive.
    Range(u8, u8),
}

impl DialnormPolicy {
    /// Whether `dialnorm` meets the policy.
    pub fn allows(self, dialnorm: u8) -> bool {
        match self {
            DialnormPolicy::Exactly(v) => dialnorm == v,
            DialnormPolicy::Range(lo, hi) => (lo..=hi).contains(&dialnorm),
        }
    }
}

impl std::fmt::Display for DialnormPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DialnormPolicy::Exactly(v) => write!(f, "{v}"),
            DialnormPolicy::Range(lo, hi) => write!(f, "{lo} to {hi}"),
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
    /// in 2/0, its dsurmod (A/53-3 §5.8.1.3).
    Eac3(u8),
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
    /// The ceiling is zero.
    #[error("the ceiling bit rate is zero")]
    ZeroRate,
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
        Ok(())
    }
}
