//! The parameters of the transport-stream system target decoder (T-STD) that the mux admits
//! packets against, per codec, so that a caller never writes these numbers by hand.
//!
//! Video (Rec. §2.4.2.3, p.14–17, for MPEG-2; Rec. §2.14.3.1, p.137–139, for H.264): a
//! transport buffer TBn of 512 bytes drained at `Rx`, then a multiplexing buffer MBn of `MBS`
//! bytes drained by the leak method at `Rbx` while the elementary buffer EBn is not full, then
//! EBn. The mux keeps TBn and MBn from overflowing ([`crate::VideoConfig`]), with EBn in the
//! model of MBn (`crate::bucket::LeakMb`); EBn is the encoder's buffer model, which the mux
//! keeps by sending an access unit no earlier than `DTS − D`.
//!
//! Audio: TBn at 2 Mbit/s (Rec. §2.4.2.3, p.15) and the main buffer Bn of the codec: 2,592
//! bytes for AC-3 (A/52 Annex A §A4.4, p.120; A/53-5 §5.7), 12,896 bytes for E-AC-3 (A/52
//! Annex G §G3.6.1, p.269). Both are named in A/53-3 §5.1.2 and SCTE 54 §7.1.2.
//!
//! "Rec." is ITU-T H.222.0 (06/2012), printed pages.

use vstd::prelude::*;

// (the contracts are used in specifications only, which the plain build erases)
#[allow(unused_imports)]
use crate::contracts as c;

// Verus does not read constants of crates it does not verify: the value is repeated here and
// compared when the crate is compiled.
const _: () = assert!(STC_HZ == tb_ts::STC_HZ);

verus! {

const STC_HZ: u64 = 27_000_000;

/// The video codec of a program, for the rules that differ between the two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VideoCodec {
    /// MPEG-2 video (H.262), stream_type 0x02.
    Mpeg2,
    /// H.264 (AVC), stream_type 0x1B.
    H264,
}

impl VideoCodec {
    /// The longest time a byte of an access unit may spend in the decoder's buffers: 1 s for
    /// MPEG-2 (Rec. §2.4.2.6, p.19), 10 s for H.264 (Rec. §2.14.3.1, p.138), in 27 MHz ticks.
    /// The mux sends an access unit from `DTS − D`, so `D` may not be longer.
    pub const fn max_buffer_delay(self) -> (r: u64)
        ensures
            c::max_buffer_delay_post(self == VideoCodec::H264, r),
    {
        match self {
            VideoCodec::Mpeg2 => STC_HZ,
            VideoCodec::H264 => 10 * STC_HZ,
        }
    }
}

/// The multiplexing buffer MBn of a video stream with the leak method, and the elementary
/// buffer EBn it leaks into while EBn is not full (Rec. §2.4.2.3, p.15–16).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Multiplex {
    /// MBS, bytes.
    pub bytes: u64,
    /// Rbx, the leak from MBn into EBn, bit/s.
    pub rbx_bps: u64,
    /// EBS, bytes: the stream's vbv_buffer_size (MPEG-2) or CPB size (H.264).
    pub eb_bytes: u64,
    /// The most MBn and EBn may hold together, bytes, when the mux is to keep within it:
    /// a passed-through stream's own buffer (its vbv_buffer_size), which a decoder or a
    /// modulator that models the elementary buffer alone takes as the limit (SPEC §6.4).
    /// The leak method lets MBn hold up to its size more while EBn is full; `None`: it may.
    pub within_bytes: Option<u64>,
}

/// The T-STD parameters of one video stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct VideoTstd {
    /// The codec.
    pub codec: VideoCodec,
    /// Rx, the drain of the 512-byte transport buffer, bit/s.
    pub rx_bps: u64,
    /// MBn and its leak.
    pub mb: Multiplex,
    /// EBS, the elementary buffer, bytes (the encoder's vbv_buffer_size or cpb_size).
    pub eb_bytes: u64,
}

/// An MPEG-2 video level, with the limits of H.262 Tables 8-13 and 8-14 for Main profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Mpeg2Level {
    /// Main level: Rmax 15 Mbit/s, VBVmax 1,835,008 bits.
    Main,
    /// High-1440 level: Rmax 60 Mbit/s, VBVmax 7,340,032 bits.
    High1440,
    /// High level: Rmax 80 Mbit/s, VBVmax 9,781,248 bits.
    High,
}

impl Mpeg2Level {
    /// The level of a profile_and_level_indication (H.262 §8.1, Table 8-1, 8-3) whose limits
    /// are these: Main profile at Main, High-1440 and High level, and Simple profile at Main
    /// level (Rmax and VBVmax as Main profile's, Tables 8-13 and 8-14). `None` for the others
    /// (Low level, 4:2:2 and the escape codes).
    pub const fn of_profile_and_level(pl: u8) -> (r: Option<Self>)
        ensures
            match r {
                Some(l) => c::m2_level_of(pl) == Some(l.ix()),
                None => c::m2_level_of(pl).is_none(),
            },
    {
        match pl {
            0x48 | 0x58 => Some(Mpeg2Level::Main),
            0x46 => Some(Mpeg2Level::High1440),
            0x44 => Some(Mpeg2Level::High),
            _ => None,
        }
    }

    /// The level as `contracts/blind.rs` numbers it: 0 Main, 1 High-1440, 2 High.
    pub open spec fn ix(self) -> int {
        match self {
            Mpeg2Level::Main => 0,
            Mpeg2Level::High1440 => 1,
            Mpeg2Level::High => 2,
        }
    }

    /// Rmax, bit/s (H.262 Table 8-13, Main profile).
    pub const fn rmax(self) -> (r: u64)
        ensures
            r == c::m2_rmax(self.ix()),
    {
        match self {
            Mpeg2Level::Main => 15_000_000,
            Mpeg2Level::High1440 => 60_000_000,
            Mpeg2Level::High => 80_000_000,
        }
    }

    /// VBVmax, bits (H.262 Table 8-14, Main profile).
    pub const fn vbv_max(self) -> (r: u64)
        ensures
            r == c::m2_vbv_max(self.ix()),
    {
        match self {
            Mpeg2Level::Main => 1_835_008,
            Mpeg2Level::High1440 => 7_340_032,
            Mpeg2Level::High => 9_781_248,
        }
    }
}

/// HRD parameters an H.264 stream signals in its VUI (NAL `hrd_parameters()`, for the byte
/// stream format), when it does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AvcHrd {
    /// BitRate[cpb_cnt_minus1], bit/s.
    pub bit_rate: u64,
    /// CpbSize[cpb_cnt_minus1], bits.
    pub cpb_size: u64,
}

/// MaxBR and MaxCPB of H.264 Table A-1 (V16, p.298) by level_idc: the numbers of the table,
/// in units of `cpbBrNalFactor` bit/s and bits for the byte stream, for every level of the
/// table, 1 to 6.2 (levels 6, 6.1 and 6.2, level_idc 60 to 62, were missing until
/// 2026-12-02). Level 1b is level_idc 9 (or 11 with constraint_set3, which the caller maps
/// to 9). `None` for a level_idc the table does not have.
pub const fn avc_level_limits(level_idc: u8) -> (r: Option<(u64, u64)>)
    ensures
        match r {
            Some((br, cpb)) => c::avc_limits(level_idc) == Some((br as int, cpb as int)),
            None => c::avc_limits(level_idc).is_none(),
        },
{
    Some(match level_idc {
        9 => (128, 350),
        10 => (64, 175),
        11 => (192, 500),
        12 => (384, 1_000),
        13 => (768, 2_000),
        20 => (2_000, 2_000),
        21 | 22 => (4_000, 4_000),
        30 => (10_000, 10_000),
        31 => (14_000, 14_000),
        32 => (20_000, 20_000),
        40 => (20_000, 25_000),
        41 | 42 => (50_000, 62_500),
        50 => (135_000, 135_000),
        51 | 52 | 60 => (240_000, 240_000),
        61 => (480_000, 480_000),
        62 => (800_000, 800_000),
        _ => return None,
    })
}

/// cpbBrNalFactor of H.264 Table A-2 (p.302) by profile_idc: 1,200 for Baseline, Main and
/// Extended (A.3.1), 1,500 for High, 3,600 for High 10, 4,800 for High 4:2:2 and 4:4:4.
pub const fn cpb_br_nal_factor(profile_idc: u8) -> (r: u64)
    ensures
        match c::avc_nal_factor(profile_idc) {
            Some(f) => r == f,
            None => r == 1_200 || r == 4_800,
        },
{
    match profile_idc {
        100 => 1_500,
        110 => 3_600,
        122 | 244 | 44 => 4_800,
        _ => 1_200,
    }
}

impl VideoTstd {
    /// The parameters in the terms of `contracts/blind.rs`.
    pub open spec fn model(&self) -> c::TstdM {
        c::TstdM {
            rx: self.rx_bps as int,
            mbs: self.mb.bytes as int,
            rbx: self.mb.rbx_bps as int,
            mb_ebs: self.mb.eb_bytes as int,
            ebs: self.eb_bytes as int,
        }
    }

    /// MPEG-2 video at `level` with the sequence header's `vbv_bits` (vbv_buffer_size × 16,384)
    /// and `bit_rate` (bit/s), after Rec. §2.4.2.3 (p.14–17):
    /// `Rx = 1.2 × Rmax`; `BSmux = 0.004 s × Rmax`; `BSoh = Rmax / 750 s`; at Main level
    /// `MBS = BSmux + BSoh + VBVmax − vbv` and `Rbx = Rmax`; at High-1440 and High level
    /// `MBS = BSmux + BSoh` and `Rbx = min(1.05 × bit_rate, Rmax)`.
    pub fn mpeg2(level: Mpeg2Level, vbv_bits: u64, bit_rate: u64) -> (r: VideoTstd)
        requires
            // no overflow of `bit_rate * 105` (a bit rate below 1.7e17 bit/s)
            bit_rate <= 0xffff_ffff_ffff_ffffu64 / 105,
        ensures
            r.codec == VideoCodec::Mpeg2,
            r.mb.within_bytes.is_none(),
            c::tstd_mpeg2_pre(level.ix(), vbv_bits, bit_rate) ==> c::tstd_mpeg2_post(
                level.ix(),
                vbv_bits,
                bit_rate,
                r.model(),
            ),
    {
        let rmax = level.rmax();
        let bs = rmax * 4 / 1000 + rmax / 750;
        let (mbs_bits, rbx) = match level {
            Mpeg2Level::Main => (bs + level.vbv_max().saturating_sub(vbv_bits), rmax),
            // (was `(bit_rate * 105 / 100).min(rmax)`)
            Mpeg2Level::High1440 | Mpeg2Level::High => (
                bs,
                if bit_rate * 105 / 100 <= rmax { bit_rate * 105 / 100 } else { rmax },
            ),
        };
        VideoTstd {
            codec: VideoCodec::Mpeg2,
            rx_bps: rmax * 6 / 5,
            mb: Multiplex {
                bytes: mbs_bits / 8,
                rbx_bps: rbx,
                eb_bytes: vbv_bits / 8,
                within_bytes: None,
            },
            eb_bytes: vbv_bits / 8,
        }
    }

    /// H.264 at `profile_idc` and `level_idc`, after Rec. §2.14.3.1 (p.137–138), leak method
    /// (no AVC timing and HRD descriptor):
    ///
    /// - `Rx = 1.2 × BitRate`: the HRD's bit rate, or by default (H.264 Annex E)
    ///   `cpbBrNalFactor × MaxBR`;
    /// - `EBS = cpb_size`: the HRD's, or by default `1200 × MaxCPB`;
    /// - `MBS = BSmux + BSoh + 1200 × MaxCPB − cpb_size` with `BSmux = 0.004 s × B`,
    ///   `BSoh = B / 750 s`, `B = max(1200 × MaxBR, 2 Mbit/s)`;
    /// - `Rbx = 1200 × MaxBR`.
    ///
    /// The factor 1200 in MBS and Rbx is the text of H.222.0 (06/2012). For High profile it is
    /// smaller than cpbBrNalFactor (1500), so a High stream may have a CPB larger than
    /// `1200 × MaxCPB` (then the third term of MBS is taken as 0) and a rate above Rbx, which
    /// MBn cannot absorb: deliver such a stream at no more than [`VideoTstd::max_ts_bps`].
    /// `None` for a level H.264 does not define.
    pub fn h264(profile_idc: u8, level_idc: u8, hrd: Option<AvcHrd>) -> (r: Option<VideoTstd>)
        requires
            // no overflow of `bit_rate * 6` (a bit rate below 3e18 bit/s)
            match hrd {
                Some(h) => h.bit_rate <= 0xffff_ffff_ffff_ffffu64 / 6,
                None => true,
            },
        ensures
            c::tstd_h264_post(
                profile_idc,
                level_idc,
                match hrd {
                    Some(h) => Some((h.bit_rate as int, h.cpb_size as int)),
                    None => None,
                },
                match r {
                    Some(t) => Some(t.model()),
                    None => None,
                },
            ),
    {
        // (was `let (max_br, max_cpb) = avc_level_limits(level_idc)?;`)
        #[allow(clippy::question_mark, reason = "the form Verus takes")]
        let (max_br, max_cpb) = match avc_level_limits(level_idc) {
            Some(l) => l,
            None => return None,
        };
        // (was `hrd.map_or(cpb_br_nal_factor(profile_idc) * max_br, |h| h.bit_rate)`)
        let default_rate = cpb_br_nal_factor(profile_idc) * max_br;
        let bit_rate = match hrd {
            Some(h) => h.bit_rate,
            None => default_rate,
        };
        let cpb_default = 1_200 * max_cpb;
        // (was `hrd.map_or(cpb_default, |h| h.cpb_size)`)
        let cpb = match hrd {
            Some(h) => h.cpb_size,
            None => cpb_default,
        };
        // (was `(1_200 * max_br).max(2_000_000)`)
        let b = if 1_200 * max_br >= 2_000_000 { 1_200 * max_br } else { 2_000_000 };
        let mbs_bits = b * 4 / 1000 + b / 750 + cpb_default.saturating_sub(cpb);
        Some(VideoTstd {
            codec: VideoCodec::H264,
            rx_bps: bit_rate * 6 / 5,
            mb: Multiplex {
                bytes: mbs_bits / 8,
                rbx_bps: 1_200 * max_br,
                eb_bytes: cpb / 8,
                within_bytes: None,
            },
            eb_bytes: cpb / 8,
        })
    }

    /// The highest transport-level delivery rate whose PES bytes MBn drains as fast as they
    /// come: `Rbx × 188 / 184`. A program delivered faster fills MBn, and the mux holds its
    /// packets back.
    pub const fn max_ts_bps(&self) -> (r: u64)
        requires
            self.mb.rbx_bps <= 0xffff_ffff_ffff_ffffu64 / 188,
        ensures
            c::tstd_max_ts_bps_post(self.model(), r),
    {
        self.mb.rbx_bps * 188 / 184
    }
}

/// The audio main buffer Bn of AC-3: 2,592 bytes (A/52 Annex A §A4.4, p.120: BSmux 736 +
/// BSpad 64 + BSdec 1,792; A/53-5 §5.7).
pub const AC3_BUFFER_BYTES: u64 = 2_592;

/// The audio main buffer Bn of E-AC-3 on ATSC: 12,896 bytes (A/52 Annex G §G3.6.1, p.269:
/// BSmux 736 + BSpad 64 + BSdec 12,096, the 1,536 samples of the 3,024 kbit/s maximum).
pub const EAC3_BUFFER_BYTES: u64 = 12_896;

/// The transport-level rate of an audio stream of 1,536-sample access units at 48 kHz (AC-3,
/// and E-AC-3 with six blocks per frame, A/53-6 §5.1) of at most `frame_bytes` each, one
/// access unit per PES with a 14-byte header: whole packets per access unit, 31.25 a second.
/// For E-AC-3 7.1 `frame_bytes` is the access unit: both substreams' syncframes (A/52 §G3.3).
pub const fn audio_ts_rate_for(frame_bytes: u64) -> (r: u64)
    requires
        // an access unit below 2^40 bytes
        frame_bytes <= 0xff_ffff_ffff,
    ensures
        c::audio_ts_rate_for_post(frame_bytes, r),
{
    // (was `(frame_bytes + 14).div_ceil(184)`)
    let x = frame_bytes + 14;
    #[allow(clippy::manual_is_multiple_of, reason = "the form Verus takes")]
    let packets = if x % 184 == 0 { x / 184 } else { x / 184 + 1 };
    packets * 1504 * 125 / 4
}

} // verus!

#[cfg(test)]
mod tests {
    use super::*;

    /// MP@HL as the server configures it: Rx 96 Mbit/s; MBS = 320,000 + 106,666 bits.
    #[test]
    fn mpeg2_high_level() {
        let t = VideoTstd::mpeg2(Mpeg2Level::High, 488 * 16_384, 15_990_784);
        assert_eq!(t.rx_bps, 96_000_000);
        assert_eq!(t.mb.bytes, (320_000 + 106_666) / 8);
        assert_eq!(t.mb.rbx_bps, 15_990_784 * 105 / 100);
        assert_eq!(t.eb_bytes, 488 * 16_384 / 8);
        let m = VideoTstd::mpeg2(Mpeg2Level::Main, 1_835_008, 15_000_000);
        assert_eq!(m.rx_bps, 18_000_000);
        assert_eq!(m.mb.bytes, (60_000 + 20_000) / 8);
        assert_eq!(m.mb.rbx_bps, 15_000_000);
    }

    /// High profile at level 4.0 without HRD: Rx = 1.2 × 1500 × 20,000; Rbx = 1200 × 20,000;
    /// EBS = 1200 × 25,000 bits; MBS = 0.004 × 24 M + 24 M / 750.
    #[test]
    fn h264_level_4() {
        let t = VideoTstd::h264(100, 40, None).unwrap();
        assert_eq!(t.rx_bps, 36_000_000);
        assert_eq!(t.mb.rbx_bps, 24_000_000);
        assert_eq!(t.eb_bytes, 30_000_000 / 8);
        assert_eq!(t.mb.bytes, (96_000 + 32_000) / 8);
        assert_eq!(t.max_ts_bps(), 24_000_000 * 188 / 184);
        // An HRD with a smaller CPB leaves MBn the difference.
        let h = VideoTstd::h264(
            100,
            40,
            Some(AvcHrd {
                bit_rate: 10_000_000,
                cpb_size: 5_000_000,
            }),
        )
        .unwrap();
        assert_eq!(h.rx_bps, 12_000_000);
        assert_eq!(h.eb_bytes, 625_000);
        assert_eq!(h.mb.bytes, (128_000 + 25_000_000) / 8);
        // Main profile at 3.0: factor 1200.
        let m = VideoTstd::h264(77, 30, None).unwrap();
        assert_eq!(m.rx_bps, 14_400_000);
        assert!(VideoTstd::h264(100, 43, None).is_none());
        // Level 6.2, High profile: Rx = 1.2 × 1500 × 800,000; Rbx = 1200 × 800,000.
        let t = VideoTstd::h264(100, 62, None).unwrap();
        assert_eq!(t.rx_bps, 1_440_000_000);
        assert_eq!(t.mb.rbx_bps, 960_000_000);
        assert_eq!(t.eb_bytes, 960_000_000 / 8);
    }

    /// 192 kbit/s AC-3: 768 bytes, five packets a frame, 235 kbit/s (SPEC §6.2); 640 kbit/s
    /// E-AC-3: 2,560 bytes, fourteen packets, 658 kbit/s. 7.1 at 768 kbit/s: 3,072 bytes in
    /// two syncframes, seventeen packets, 799 kbit/s; at 2048 kbit/s, the most two substreams
    /// can say (two frames of 2,048 words), 8,192 bytes, 45 packets.
    #[test]
    fn audio_rates() {
        assert_eq!(audio_ts_rate_for(768), 235_000);
        assert_eq!(audio_ts_rate_for(2560), 658_000);
        assert_eq!(audio_ts_rate_for(3072), 799_000);
        assert_eq!(audio_ts_rate_for(8192), 2_115_000);
        assert_eq!(EAC3_BUFFER_BYTES, 736 + 64 + 12_096);
        // The largest access unit within A/53-6 §5.1 (3,024 kbit/s) is BSdec: an E-AC-3 buffer
        // holds it with BSmux and BSpad to spare, whatever its substreams.
        assert_eq!(3_024_000 / 8 * 1536 / 48_000, 12_096);
        const { assert!(8192 + 736 + 64 <= EAC3_BUFFER_BYTES) };
    }
}
