//! E-AC-3 (A/52:2012 Annex E): configuration and frame syntax.
//!
//! [`Eac3Config`] makes one independent substream (strmtyp 0, substreamid 0), 48 kHz, six blocks
//! per syncframe, bsid 16. That is the stream ATSC allows for a main or complete associated
//! service on service types 2 and 3 (A/53 Part 6:2013 §5.1 p.8, §7.1.5 p.11). A syncframe holds
//! 1536 samples per channel, as an AC-3 syncframe does, so an E-AC-3 track keeps the same
//! 32 ms frame grid as the AC-3 tracks.
//!
//! [`Eac3SevenOneConfig`] makes 7.1 the way A/53 Part 6 §10 and A/52 §E3.8.2 describe it:
//! independent substream 0 carries a 5.1 downmix of the program, so that a 5.1 decoder plays it
//! whole, and dependent substream 0 carries Ls, Rs, Lrs and Rrs, which replace and extend the
//! surrounds for a 7.1 decoder. Each access unit is one frame of each, frame-synchronous. ATSC
//! allows it only on service_type 7 (A/53 Part 6 §7.2; see [`crate::broadcast`]).
//!
//! The audio blocks are the AC-3 blocks of the main body with the E-AC-3 syntax around them: the
//! same MDCT, exponents, parametric bit allocation and mantissa quantization. None of the
//! optional E-AC-3 tools is used, and the bit stream says so: adaptive hybrid transform
//! (ahte 0), spectral extension (spxinu 0), coupling and enhanced coupling (cplinu 0), transient
//! pre-noise processing (transproce 0), spectral extension attenuation (spxattene 0). See
//! [`syntax`] for every field.
//!
//! The bit rate is free: the frame size field counts 16-bit words (A/52 §E2.3.1.3), so a rate is
//! any multiple of 0.5 kbit/s from 32 kbit/s (the ATSC floor, A/53 Part 6 §5.1) to 1024 kbit/s
//! (2048 words, the largest frame the 11-bit field can say).

pub mod parse;
pub mod syntax;

use crate::config::{
    AudioCodingMode, AudioProduction, Bandwidth, BandwidthCode, BitstreamMode, ConfigBuilder,
    ConfigError, Dialnorm, SampleRate, auto_bandwidth, check_bsmod,
};
use crate::inspect::Locations;

/// bsid of the E-AC-3 syntax (A/52 §E2.1, §E2.3.1.6; A/53 Part 6:2013 §5.1, p.8).
pub const EAC3_BSID: u8 = 16;

/// Syncframe length in 16-bit words, which sets the bit rate: one syncframe of six blocks is
/// 32 ms at 48 kHz, so `bit/s = words × 16 / 0.032 = words × 500`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Eac3BitRate(u16);

impl Eac3BitRate {
    /// 64 words: 32 kbit/s, the ATSC minimum (A/53 Part 6:2013 §5.1, p.8).
    pub const MIN_WORDS: u32 = 64;
    /// 2048 words: 1024 kbit/s, the largest frame frmsiz can say (A/52 §E2.3.1.3, p.161). The
    /// ATSC maximum, 3024 kbit/s (A/53 Part 6 §5.1), is for all substreams together and is
    /// higher.
    pub const MAX_WORDS: u32 = 2048;

    /// The rate of `words` words per syncframe, 64..=2048.
    pub fn from_frame_words(words: u32) -> Result<Self, ConfigError> {
        if (Self::MIN_WORDS..=Self::MAX_WORDS).contains(&words) {
            Ok(Self(words as u16))
        } else {
            Err(ConfigError::Eac3FrameSize { words })
        }
    }

    /// `kbps` kbit/s, 32..=1024: two words per kbit/s.
    pub fn from_kbps(kbps: u32) -> Result<Self, ConfigError> {
        Self::from_frame_words(kbps.saturating_mul(2))
    }

    /// Words per syncframe.
    pub fn frame_words(self) -> u32 {
        u32::from(self.0)
    }

    /// Bytes per syncframe.
    pub fn frame_bytes(self) -> usize {
        usize::from(self.0) * 2
    }

    /// frmsiz: words minus one (A/52 §E2.3.1.3, p.161).
    pub fn frmsiz(self) -> u32 {
        u32::from(self.0) - 1
    }

    /// Bits per second.
    pub fn bps(self) -> u32 {
        u32::from(self.0) * 500
    }

    /// Whole kbit/s, rounded down (a rate can be a half kbit/s).
    pub fn kbps(self) -> u32 {
        u32::from(self.0) / 2
    }
}

impl From<crate::config::BitRate> for Eac3BitRate {
    /// The AC-3 rate of the same size: every AC-3 rate (32–640 kbit/s) is in range.
    fn from(r: crate::config::BitRate) -> Self {
        Self(r.frame_words() as u16)
    }
}

/// Settings with defaults, turned into an [`Eac3Config`] by [`Eac3ConfigBuilder::build`]. The
/// fields mean what they mean in [`ConfigBuilder`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eac3ConfigBuilder {
    /// Sample rate.
    pub sample_rate: SampleRate,
    /// acmod and its mix levels. The levels are sent as the Lt/Rt and Lo/Ro levels of the mixing
    /// metadata, dsurmod in the informational metadata (A/52 §E2.2.2).
    pub coding_mode: AudioCodingMode,
    /// lfeon.
    pub lfe: bool,
    /// Bit rate.
    pub bit_rate: Eac3BitRate,
    /// dialnorm, default 24.
    pub dialnorm: Dialnorm,
    /// bsmod, default complete main.
    pub bitstream_mode: BitstreamMode,
    /// copyrightb, default false.
    pub copyright: bool,
    /// origbs, default true.
    pub original: bool,
    /// mixlevel and roomtyp, default absent.
    pub audio_production: Option<AudioProduction>,
    /// Full-bandwidth channel bandwidth, default automatic.
    pub bandwidth: Bandwidth,
    /// Short transforms on transients (A/52 §8.2.2), default on. Off also clears blkswe.
    pub block_switching: bool,
    /// Rematrixing in 2/0 (A/52 §7.5), default on.
    pub rematrixing: bool,
}

impl Eac3ConfigBuilder {
    /// Defaults for a layout and rate.
    pub fn new(coding_mode: AudioCodingMode, lfe: bool, bit_rate: Eac3BitRate) -> Self {
        let ac3 = ConfigBuilder::new(coding_mode, lfe, crate::config::BitRate::Kbps32);
        Self {
            bit_rate,
            ..Self::from(ac3)
        }
    }

    /// Validates the settings.
    pub fn build(self) -> Result<Eac3Config, ConfigError> {
        check_bsmod(self.bitstream_mode, self.coding_mode)?;
        let config = Eac3Config {
            b: self,
            role: Role::Independent,
        };
        crate::encoder::check_feasible(&crate::config::AnyConfig::Eac3(config))?;
        Ok(config)
    }
}

impl From<ConfigBuilder> for Eac3ConfigBuilder {
    /// The same settings as an AC-3 configuration, at the same bit rate.
    fn from(b: ConfigBuilder) -> Self {
        Self {
            sample_rate: b.sample_rate,
            coding_mode: b.coding_mode,
            lfe: b.lfe,
            bit_rate: b.bit_rate.into(),
            dialnorm: b.dialnorm,
            bitstream_mode: b.bitstream_mode,
            copyright: b.copyright,
            original: b.original,
            audio_production: b.audio_production,
            bandwidth: b.bandwidth,
            block_switching: b.block_switching,
            rematrixing: b.rematrixing,
        }
    }
}

/// Which substream a configuration's frames are (A/52 §E2.3.1.1–§E2.3.1.2, p.160).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub(crate) enum Role {
    /// Independent substream 0: strmtyp 0, substreamid 0.
    #[default]
    Independent,
    /// Dependent substream 0 (strmtyp 1, substreamid 0) with this chanmap, the last dependent
    /// substream of its program.
    Dependent {
        /// chanmap (A/52 Table E2.5).
        chanmap: u16,
    },
}

/// A validated E-AC-3 encoder configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eac3Config {
    b: Eac3ConfigBuilder,
    role: Role,
}

impl Eac3Config {
    /// Defaults for a layout and rate, validated.
    pub fn new(
        coding_mode: AudioCodingMode,
        lfe: bool,
        bit_rate: Eac3BitRate,
    ) -> Result<Self, ConfigError> {
        Eac3ConfigBuilder::new(coding_mode, lfe, bit_rate).build()
    }

    /// The settings this was built from.
    pub fn settings(&self) -> &Eac3ConfigBuilder {
        &self.b
    }

    /// The substream the frames are.
    pub(crate) fn role(&self) -> Role {
        self.role
    }

    /// chanmap, when the frames are a dependent substream (part of an
    /// [`Eac3SevenOneConfig`]); `None` for independent substream 0.
    pub fn chanmap(&self) -> Option<u16> {
        match self.role {
            Role::Independent => None,
            Role::Dependent { chanmap } => Some(chanmap),
        }
    }

    /// Sample rate.
    pub fn sample_rate(&self) -> SampleRate {
        self.b.sample_rate
    }

    /// acmod with its mix levels.
    pub fn coding_mode(&self) -> AudioCodingMode {
        self.b.coding_mode
    }

    /// lfeon.
    pub fn lfe(&self) -> bool {
        self.b.lfe
    }

    /// Bit rate.
    pub fn bit_rate(&self) -> Eac3BitRate {
        self.b.bit_rate
    }

    /// dialnorm.
    pub fn dialnorm(&self) -> Dialnorm {
        self.b.dialnorm
    }

    /// bsmod.
    pub fn bitstream_mode(&self) -> BitstreamMode {
        self.b.bitstream_mode
    }

    /// Full-bandwidth channels.
    pub fn nfchans(&self) -> usize {
        self.b.coding_mode.nfchans()
    }

    /// All channels including LFE: the number of input slices `encode_frame` takes.
    pub fn channels(&self) -> usize {
        self.nfchans() + usize::from(self.b.lfe)
    }

    /// Syncframe length in bytes.
    pub fn frame_bytes(&self) -> usize {
        self.b.bit_rate.frame_bytes()
    }

    /// The bandwidth code of the full-bandwidth channels, chosen as for AC-3
    /// ([`Config::bandwidth_code`](crate::Config::bandwidth_code)).
    pub fn bandwidth_code(&self) -> BandwidthCode {
        match self.b.bandwidth {
            Bandwidth::Fixed(code) => code,
            Bandwidth::Auto => auto_bandwidth(self.b.bit_rate.kbps(), self.nfchans()),
        }
    }
}

/// The chanmap of the dependent substream of 7.1: Ls, Rs and the Lrs/Rrs pair (A/52 Table
/// E2.5, p.162), coded in 2/2 (acmod 6) in that order. This is A/52's own example
/// (§E2.3.1.8, p.163) and the structure of A/53 Part 6 §10.2 (p.25): "the four original surround
/// channels" go to dependent substream 0. A decoder of the whole program takes Ls and Rs from
/// the dependent substream in place of the downmixed ones of independent substream 0, and adds
/// Lrs and Rrs (A/52 §E3.8.2, p.228; A/53 Part 6 §10.4.1).
pub const SEVEN_ONE_CHANMAP: u16 = Locations::LS | Locations::RS | Locations::LRS_RRS;

/// The gain of each surround of 7.1 in the surround of its side of the 5.1 downmix that
/// independent substream 0 carries: Ls' = g·(Ls + Lrs), Rs' = g·(Rs + Rrs), with g = 1/√2
/// (−3 dB), which keeps the power of uncorrelated surrounds. The other channels go to 5.1
/// unchanged. A/53 Part 6 §10.2 note 5 (p.25) leaves the downmix to the encoder; this is the
/// one `tb_audio::layout` uses for 7.1 into 5.1. A sum beyond full scale is clipped at the
/// encoder's input.
pub const SEVEN_ONE_SURROUND_GAIN: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The channels of a 7.1 program in the order [`Eac3SevenOneEncoder`] takes them: the A/52
/// order of 3/2 (Table 5.8, p.39), then the rear surrounds of chanmap (Table E2.5), then LFE.
///
/// [`Eac3SevenOneEncoder`]: crate::Eac3SevenOneEncoder
pub const SEVEN_ONE_CHANNELS: [&str; 8] = ["L", "C", "R", "Ls", "Rs", "Lrs", "Rrs", "LFE"];

/// Splits a 7.1 rate of `words` 16-bit words per access unit between the two substreams: the
/// independent substream gets 5/9 of it, rounded to the nearest word, and the dependent
/// substream the rest. The rule gives each full-bandwidth channel the same share: five in the
/// 5.1 downmix, four in the dependent substream (the LFE codes 7 bins and costs little). Each
/// share is kept within one frame's 64..=2048 words (A/52 §E2.3.1.3; A/53 Part 6 §5.1), so the
/// total is 128..=4096 words (64–2048 kbit/s).
pub fn split_seven_one_rate(words: u32) -> Result<(Eac3BitRate, Eac3BitRate), ConfigError> {
    let (min, max) = (Eac3BitRate::MIN_WORDS, Eac3BitRate::MAX_WORDS);
    if !(2 * min..=2 * max).contains(&words) {
        return Err(ConfigError::SevenOneRate { words });
    }
    let core =
        ((words * 10 + 9) / 18).clamp(min.max(words.saturating_sub(max)), max.min(words - min));
    Ok((
        Eac3BitRate::from_frame_words(core)?,
        Eac3BitRate::from_frame_words(words - core)?,
    ))
}

/// Settings of a 7.1 E-AC-3 program, turned into an [`Eac3SevenOneConfig`] by
/// [`Eac3SevenOneBuilder::build`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eac3SevenOneBuilder {
    /// The settings of independent substream 0, which carries the 5.1 downmix: 3/2 with LFE
    /// (A/53 Part 6 §7.2.8.4), its mix levels, dialnorm, bsmod (complete main only), bit rate.
    /// The dependent substream takes its dialnorm, bandwidth rule, block switching and sample
    /// rate.
    pub core: Eac3ConfigBuilder,
    /// The bit rate of dependent substream 0.
    pub extension_rate: Eac3BitRate,
}

impl Eac3SevenOneBuilder {
    /// Defaults for `kbps` kbit/s in all, split by [`split_seven_one_rate`].
    pub fn new(kbps: u32) -> Result<Self, ConfigError> {
        Self::from_total_words(kbps.saturating_mul(2))
    }

    /// Defaults for `words` 16-bit words per access unit in all, split by
    /// [`split_seven_one_rate`].
    pub fn from_total_words(words: u32) -> Result<Self, ConfigError> {
        let (core, extension_rate) = split_seven_one_rate(words)?;
        Ok(Self {
            core: Eac3ConfigBuilder::new(AudioCodingMode::THREE_TWO, true, core),
            extension_rate,
        })
    }

    /// Validates the settings: the core is 3/2 with LFE (A/53 Part 6 §7.2.8.4) and complete
    /// main (A/52 Table G.3: number_of_channels `101` requires it), and both substreams fit
    /// their rates.
    pub fn build(self) -> Result<Eac3SevenOneConfig, ConfigError> {
        let c = self.core;
        if !matches!(c.coding_mode, AudioCodingMode::ThreeTwo { .. }) || !c.lfe {
            return Err(ConfigError::SevenOneCore {
                acmod: c.coding_mode.acmod(),
                lfe: c.lfe,
            });
        }
        if c.bitstream_mode != BitstreamMode::CompleteMain {
            return Err(ConfigError::SevenOneService(c.bitstream_mode));
        }
        let core = c.build()?;
        let surround = c
            .coding_mode
            .surround_mix_level()
            .unwrap_or(crate::config::SurroundMixLevel::Minus6Db);
        let extension = Eac3Config {
            b: Eac3ConfigBuilder {
                coding_mode: AudioCodingMode::TwoTwo { surround },
                lfe: false,
                bit_rate: self.extension_rate,
                ..c
            },
            role: Role::Dependent {
                chanmap: SEVEN_ONE_CHANMAP,
            },
        };
        crate::encoder::check_feasible(&crate::config::AnyConfig::Eac3(extension))?;
        Ok(Eac3SevenOneConfig { core, extension })
    }
}

/// A validated 7.1 E-AC-3 configuration: independent substream 0 with the 5.1 downmix and
/// dependent substream 0 with the four surrounds (A/53 Part 6:2013 §7.2.8.4, §10; A/52 §E3.8.2).
/// Both substreams are 48 kHz with six blocks, so every access unit is one frame of each, in
/// that order (A/52 §E2.3.1.2, §G3.3).
///
/// On air this is allowed only on a virtual channel of service_type 7 (A/53 Part 6 §7.2): see
/// [`crate::broadcast`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eac3SevenOneConfig {
    core: Eac3Config,
    extension: Eac3Config,
}

impl Eac3SevenOneConfig {
    /// Defaults for `kbps` kbit/s in all, validated ([`Eac3SevenOneBuilder::new`]).
    pub fn new(kbps: u32) -> Result<Self, ConfigError> {
        Eac3SevenOneBuilder::new(kbps)?.build()
    }

    /// Independent substream 0: the 5.1 downmix.
    pub fn core(&self) -> &Eac3Config {
        &self.core
    }

    /// Dependent substream 0: Ls, Rs, Lrs, Rrs.
    pub fn extension(&self) -> &Eac3Config {
        &self.extension
    }

    /// All channels: 8, the number of input slices the encoder takes ([`SEVEN_ONE_CHANNELS`]).
    pub fn channels(&self) -> usize {
        SEVEN_ONE_CHANNELS.len()
    }

    /// Bytes of one access unit: both syncframes.
    pub fn access_unit_bytes(&self) -> usize {
        self.core.frame_bytes() + self.extension.frame_bytes()
    }

    /// Bit rate of both substreams together, in bit/s.
    pub fn bps(&self) -> u32 {
        self.core.bit_rate().bps() + self.extension.bit_rate().bps()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::BitRate;

    #[test]
    fn bit_rate_range_and_units() {
        assert!(Eac3BitRate::from_kbps(31).is_err());
        assert!(Eac3BitRate::from_kbps(1025).is_err());
        assert!(Eac3BitRate::from_kbps(u32::MAX).is_err());
        let r = Eac3BitRate::from_kbps(192).unwrap();
        assert_eq!(
            (r.frame_words(), r.frame_bytes(), r.frmsiz()),
            (384, 768, 383)
        );
        assert_eq!(r.bps(), 192_000);
        let half = Eac3BitRate::from_frame_words(385).unwrap();
        assert_eq!((half.bps(), half.kbps()), (192_500, 192));
        assert_eq!(Eac3BitRate::from_kbps(1024).unwrap().frmsiz(), 2047);
        for r in BitRate::ALL {
            assert_eq!(Eac3BitRate::from(r).bps(), r.kbps() * 1000);
        }
    }

    #[test]
    fn every_layout_builds_from_32_to_1024_kbps() {
        for kbps in [32, 48, 64, 96, 128, 192, 256, 384, 448, 640, 768, 1024] {
            for m in [
                AudioCodingMode::Mono,
                AudioCodingMode::STEREO,
                AudioCodingMode::THREE_TWO,
            ] {
                for lfe in [false, true] {
                    let r = Eac3BitRate::from_kbps(kbps).unwrap();
                    Eac3Config::new(m, lfe, r)
                        .unwrap_or_else(|e| panic!("{m:?} {lfe} {kbps}: {e}"));
                }
            }
        }
    }

    #[test]
    fn bsmod_seven_depends_on_acmod() {
        let r = Eac3BitRate::from_kbps(96).unwrap();
        let vo = Eac3ConfigBuilder {
            bitstream_mode: BitstreamMode::VoiceOver,
            ..Eac3ConfigBuilder::new(AudioCodingMode::STEREO, false, r)
        };
        assert!(matches!(vo.build(), Err(ConfigError::BsmodForAcmod { .. })));
    }
}
