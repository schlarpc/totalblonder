//! SEI messages (H.264 §7.3.2.3, Annex D) and the ATSC user data carried in them
//! (SCTE 128-1 §8, A/53 Part 4 §6.2, CTA-708-E §4.3).
//!
//! An SEI NAL unit is split into messages by [`split_sei`]. The messages that depend on the
//! active SPS (buffering period, picture timing) are parsed with it once the access unit's
//! picture says which SPS is active (D.2.3 NOTE 1).

use crate::bits::BitReader;
use crate::error::ParseError;
use crate::sps::Sps;

/// payloadType of the buffering period SEI message.
pub const BUFFERING_PERIOD: u32 = 0;
/// payloadType of the picture timing SEI message.
pub const PIC_TIMING: u32 = 1;
/// payloadType of the pan-scan rectangle SEI message.
pub const PAN_SCAN_RECT: u32 = 2;
/// payloadType of the filler payload SEI message.
pub const FILLER_PAYLOAD: u32 = 3;
/// payloadType of user_data_registered_itu_t_t35.
pub const USER_DATA_REGISTERED: u32 = 4;
/// payloadType of user_data_unregistered.
pub const USER_DATA_UNREGISTERED: u32 = 5;
/// payloadType of the recovery point SEI message.
pub const RECOVERY_POINT: u32 = 6;

/// One SEI message: its type and its payload bytes (from the RBSP, emulation prevention
/// removed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeiMessage {
    /// payloadType.
    pub payload_type: u32,
    /// The payload, payloadSize bytes.
    pub payload: Vec<u8>,
}

/// The largest payloadType or payloadSize accepted: a run of more ff bytes than this is
/// refused as an error before it is summed.
const MAX_FF_RUN: usize = 1 << 16;

/// Splits sei_rbsp() (§7.3.2.3) into its messages and checks rbsp_trailing_bits().
pub fn split_sei(rbsp: &[u8]) -> Result<Vec<SeiMessage>, ParseError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    loop {
        let payload_type = read_ff_coded(rbsp, &mut pos, "payloadType")?;
        let size = read_ff_coded(rbsp, &mut pos, "payloadSize")? as usize;
        let payload = rbsp
            .get(pos..pos + size)
            .ok_or(ParseError::Truncated {
                element: "sei_payload",
            })?
            .to_vec();
        pos += size;
        out.push(SeiMessage {
            payload_type,
            payload,
        });
        // more_rbsp_data(): anything before the stop bit byte 0x80 at the end.
        let rest = rbsp.get(pos..).unwrap_or(&[]);
        match rest {
            [] => {
                return Err(ParseError::TrailingBits {
                    structure: "sei_rbsp",
                    detail: "the data ends before the stop bit",
                });
            }
            [0x80] => return Ok(out),
            _ => {
                if out.len() > 4096 {
                    return Err(ParseError::TooMany {
                        element: "sei_message",
                        limit: 4096,
                    });
                }
            }
        }
    }
}

fn read_ff_coded(rbsp: &[u8], pos: &mut usize, element: &'static str) -> Result<u32, ParseError> {
    let mut v: u32 = 0;
    let mut run = 0usize;
    loop {
        let b = *rbsp.get(*pos).ok_or(ParseError::Truncated { element })?;
        *pos += 1;
        v = v.saturating_add(u32::from(b));
        if b != 0xFF {
            return Ok(v);
        }
        run += 1;
        if run > MAX_FF_RUN / 255 {
            return Err(ParseError::TooMany {
                element,
                limit: (MAX_FF_RUN / 255) as u32,
            });
        }
    }
}

/// The initial removal delay of one schedule (D.1.2), in units of a 90 kHz clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InitialDelay {
    /// initial_cpb_removal_delay.
    pub delay: u32,
    /// initial_cpb_removal_delay_offset.
    pub offset: u32,
}

/// The buffering period SEI message (D.1.2, D.2.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BufferingPeriod {
    /// seq_parameter_set_id.
    pub sps_id: u8,
    /// One entry per NAL HRD schedule (empty without NAL HRD).
    pub nal: Vec<InitialDelay>,
    /// One entry per VCL HRD schedule (empty without VCL HRD).
    pub vcl: Vec<InitialDelay>,
}

impl BufferingPeriod {
    /// Parses the payload with the SPS it names (`lookup` finds an SPS by id).
    pub fn parse<'a>(
        payload: &[u8],
        lookup: impl Fn(u8) -> Option<&'a Sps>,
    ) -> Result<Self, ParseError> {
        let mut r = BitReader::new(payload);
        let sps_id = r.ue_max(31, "seq_parameter_set_id")? as u8;
        let sps = lookup(sps_id).ok_or(ParseError::MissingParameterSet {
            kind: "SPS",
            id: u32::from(sps_id),
        })?;
        let mut read =
            |hrd: Option<&crate::sps::HrdParameters>| -> Result<Vec<InitialDelay>, ParseError> {
                let mut v = Vec::new();
                if let Some(h) = hrd {
                    let n = u32::from(h.initial_cpb_removal_delay_length);
                    for _ in &h.schedules {
                        let delay = r.u(n, "initial_cpb_removal_delay")?;
                        let offset = r.u(n, "initial_cpb_removal_delay_offset")?;
                        v.push(InitialDelay { delay, offset });
                    }
                }
                Ok(v)
            };
        let nal = read(sps.nal_hrd())?;
        let vcl = read(sps.vcl_hrd())?;
        Ok(Self { sps_id, nal, vcl })
    }
}

/// The picture timing SEI message (D.1.3, D.2.3). Clock timestamps are skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PicTiming {
    /// (cpb_removal_delay, dpb_output_delay), if CpbDpbDelaysPresentFlag.
    pub delays: Option<(u32, u32)>,
    /// pic_struct, if pic_struct_present_flag.
    pub pic_struct: Option<u8>,
}

impl PicTiming {
    /// Parses the payload with the SPS that is active for the access unit's picture.
    pub fn parse(payload: &[u8], sps: &Sps) -> Result<Self, ParseError> {
        let mut r = BitReader::new(payload);
        let mut delays = None;
        if let Some(h) = sps.timing_hrd() {
            let c = r.u(u32::from(h.cpb_removal_delay_length), "cpb_removal_delay")?;
            let d = r.u(u32::from(h.dpb_output_delay_length), "dpb_output_delay")?;
            delays = Some((c, d));
        }
        let mut pic_struct = None;
        if sps.pic_struct_present() {
            let ps = r.u(4, "pic_struct")? as u8;
            pic_struct = Some(ps);
            let time_offset_length = sps
                .timing_hrd()
                .map_or(24, |h| u32::from(h.time_offset_length));
            for _ in 0..num_clock_ts(ps) {
                if r.bit("clock_timestamp_flag")? {
                    r.skip(2 + 1 + 5, "ct_type, nuit_field_based_flag, counting_type")?;
                    let full = r.bit("full_timestamp_flag")?;
                    r.skip(2 + 8, "discontinuity_flag, cnt_dropped_flag, n_frames")?;
                    if full {
                        r.skip(6 + 6 + 5, "seconds_value, minutes_value, hours_value")?;
                    } else if r.bit("seconds_flag")? {
                        r.skip(6, "seconds_value")?;
                        if r.bit("minutes_flag")? {
                            r.skip(6, "minutes_value")?;
                            if r.bit("hours_flag")? {
                                r.skip(5, "hours_value")?;
                            }
                        }
                    }
                    if time_offset_length > 0 {
                        r.skip(time_offset_length as usize, "time_offset")?;
                    }
                }
            }
        }
        Ok(Self { delays, pic_struct })
    }
}

/// NumClockTS of a pic_struct (Table D-1); 0 for the reserved values.
pub fn num_clock_ts(pic_struct: u8) -> u32 {
    match pic_struct {
        0..=2 => 1,
        3 | 4 | 7 => 2,
        5 | 6 | 8 => 3,
        _ => 0,
    }
}

/// The recovery point SEI message (D.1.8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPoint {
    /// recovery_frame_cnt.
    pub recovery_frame_cnt: u32,
    /// exact_match_flag.
    pub exact_match: bool,
    /// broken_link_flag.
    pub broken_link: bool,
    /// changing_slice_group_idc.
    pub changing_slice_group_idc: u8,
}

impl RecoveryPoint {
    /// Parses the payload. recovery_frame_cnt is at most MaxFrameNum − 1 (D.2.8), which the
    /// caller checks; here it is bounded by 2^16.
    pub fn parse(payload: &[u8]) -> Result<Self, ParseError> {
        let mut r = BitReader::new(payload);
        Ok(Self {
            recovery_frame_cnt: r.ue_max(65535, "recovery_frame_cnt")?,
            exact_match: r.bit("exact_match_flag")?,
            broken_link: r.bit("broken_link_flag")?,
            changing_slice_group_idc: r.u(2, "changing_slice_group_idc")? as u8,
        })
    }
}

/// itu_t_t35_country_code of the United States (SCTE 128-1 §8.1.2).
pub const T35_COUNTRY_US: u8 = 0xB5;
/// itu_t_t35_provider_code registered by ATSC (SCTE 128-1 §8.1.2).
pub const T35_PROVIDER_ATSC: u16 = 0x0031;
/// user_identifier "GA94": ATSC1_data() (SCTE 128-1 Table 13).
pub const USER_ID_GA94: u32 = 0x4741_3934;
/// user_identifier "DTG1": afd_data() (SCTE 128-1 Table 13).
pub const USER_ID_DTG1: u32 = 0x4454_4731;
/// user_data_type_code of cc_data() (SCTE 128-1 Table 15).
pub const USER_DATA_TYPE_CC: u8 = 0x03;
/// user_data_type_code of bar_data() (SCTE 128-1 Table 15).
pub const USER_DATA_TYPE_BAR: u8 = 0x06;

/// One caption construct of cc_data() (CTA-708-E §4.3 Table 2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CcConstruct {
    /// cc_valid.
    pub valid: bool,
    /// cc_type, 0 to 3.
    pub cc_type: u8,
    /// cc_data_1 and cc_data_2.
    pub data: [u8; 2],
    /// The marker bits (one_bit and the four reserved bits) were all ones.
    pub markers_ok: bool,
}

/// cc_data() (CTA-708-E §4.3 Table 2) as carried in ATSC1_data().
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CcData {
    /// process_cc_data_flag.
    pub process_cc_data: bool,
    /// The reserved bit before process_cc_data_flag ('1').
    pub reserved_bit: bool,
    /// zero_bit ('0').
    pub zero_bit: bool,
    /// The reserved byte after cc_count ('1111 1111').
    pub reserved_byte: u8,
    /// The constructs, cc_count of them.
    pub constructs: Vec<CcConstruct>,
}

/// afd_data() (SCTE 128-1 Table 18).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Afd {
    /// zero_bit ('0').
    pub zero_bit: bool,
    /// The six alignment bits ('00 0001').
    pub alignment: u8,
    /// active_format, if active_format_flag; with the four reserved bits ('1111').
    pub active_format: Option<(u8, u8)>,
}

/// bar_data() (SCTE 128-1 Table 16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BarData {
    /// line_number_end_of_top_bar, if top_bar_flag.
    pub top: Option<u16>,
    /// line_number_start_of_bottom_bar, if bottom_bar_flag.
    pub bottom: Option<u16>,
    /// pixel_number_end_of_left_bar, if left_bar_flag.
    pub left: Option<u16>,
    /// pixel_number_start_of_right_bar, if right_bar_flag.
    pub right: Option<u16>,
    /// The reserved nibble ('1111').
    pub reserved: u8,
    /// All marker_bits pairs were '11'.
    pub markers_ok: bool,
}

/// What a user_data_registered_itu_t_t35 SEI message carries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum T35 {
    /// ATSC cc_data(), with the marker byte after it (shall be 0xFF, SCTE 128-1 Table 14).
    Captions {
        /// The cc_data().
        cc: CcData,
        /// marker_bits after the structure, if present.
        marker: Option<u8>,
    },
    /// ATSC bar_data(), with the marker byte after it.
    Bars {
        /// The bar_data().
        bars: BarData,
        /// marker_bits after the structure, if present.
        marker: Option<u8>,
    },
    /// afd_data().
    Afd(Afd),
    /// Another ATSC user_data_type_code (reserved or not parsed here).
    OtherAtsc {
        /// user_data_type_code.
        user_data_type_code: u8,
    },
    /// Registered to ATSC (0xB5, 0x0031) with another user_identifier.
    OtherAtscIdentifier {
        /// user_identifier.
        user_identifier: u32,
    },
    /// Another country or provider.
    Other {
        /// itu_t_t35_country_code.
        country: u8,
        /// The two bytes after it (the provider code for 0xB5).
        provider: u16,
    },
}

impl T35 {
    /// Parses a user_data_registered_itu_t_t35 payload.
    pub fn parse(payload: &[u8]) -> Result<T35, ParseError> {
        let mut r = BitReader::new(payload);
        let country = r.u8("itu_t_t35_country_code")?;
        if country == 0xFF {
            // itu_t_t35_country_code_extension_byte follows (D.1.6).
            r.u8("itu_t_t35_country_code_extension_byte")?;
        }
        let provider = r.u(16, "itu_t_t35_provider_code").unwrap_or(0) as u16;
        if country != T35_COUNTRY_US || provider != T35_PROVIDER_ATSC {
            return Ok(T35::Other { country, provider });
        }
        let user_identifier = r.u(32, "user_identifier")?;
        match user_identifier {
            USER_ID_GA94 => {
                let code = r.u8("user_data_type_code")?;
                match code {
                    USER_DATA_TYPE_CC => {
                        let cc = parse_cc_data(&mut r)?;
                        let marker = r.u8("marker_bits").ok();
                        Ok(T35::Captions { cc, marker })
                    }
                    USER_DATA_TYPE_BAR => {
                        let bars = parse_bar_data(&mut r)?;
                        let marker = r.u8("marker_bits").ok();
                        Ok(T35::Bars { bars, marker })
                    }
                    _ => Ok(T35::OtherAtsc {
                        user_data_type_code: code,
                    }),
                }
            }
            USER_ID_DTG1 => Ok(T35::Afd(parse_afd(&mut r)?)),
            _ => Ok(T35::OtherAtscIdentifier { user_identifier }),
        }
    }
}

fn parse_cc_data(r: &mut BitReader<'_>) -> Result<CcData, ParseError> {
    let reserved_bit = r.bit("reserved")?;
    let process_cc_data = r.bit("process_cc_data_flag")?;
    let zero_bit = r.bit("zero_bit")?;
    let count = r.u(5, "cc_count")?;
    let reserved_byte = r.u8("reserved")?;
    let mut constructs = Vec::with_capacity(count as usize);
    for _ in 0..count {
        let markers = r.u(5, "one_bit, reserved")?;
        let valid = r.bit("cc_valid")?;
        let cc_type = r.u(2, "cc_type")? as u8;
        let d1 = r.u8("cc_data_1")?;
        let d2 = r.u8("cc_data_2")?;
        constructs.push(CcConstruct {
            valid,
            cc_type,
            data: [d1, d2],
            markers_ok: markers == 0x1F,
        });
    }
    Ok(CcData {
        process_cc_data,
        reserved_bit,
        zero_bit,
        reserved_byte,
        constructs,
    })
}

fn parse_bar_data(r: &mut BitReader<'_>) -> Result<BarData, ParseError> {
    let t = r.bit("top_bar_flag")?;
    let b = r.bit("bottom_bar_flag")?;
    let l = r.bit("left_bar_flag")?;
    let rt = r.bit("right_bar_flag")?;
    let reserved = r.u(4, "reserved")? as u8;
    let mut markers_ok = true;
    let mut field = |present: bool, name: &'static str| -> Result<Option<u16>, ParseError> {
        if !present {
            return Ok(None);
        }
        markers_ok &= r.u(2, "marker_bits")? == 3;
        Ok(Some(r.u(14, name)? as u16))
    };
    let top = field(t, "line_number_end_of_top_bar")?;
    let bottom = field(b, "line_number_start_of_bottom_bar")?;
    let left = field(l, "pixel_number_end_of_left_bar")?;
    let right = field(rt, "pixel_number_start_of_right_bar")?;
    Ok(BarData {
        top,
        bottom,
        left,
        right,
        reserved,
        markers_ok,
    })
}

fn parse_afd(r: &mut BitReader<'_>) -> Result<Afd, ParseError> {
    let zero_bit = r.bit("zero_bit")?;
    let flag = r.bit("active_format_flag")?;
    let alignment = r.u(6, "alignment_bits")? as u8;
    let active_format = if flag {
        let reserved = r.u(4, "reserved")? as u8;
        let af = r.u(4, "active_format")? as u8;
        Some((af, reserved))
    } else {
        None
    };
    Ok(Afd {
        zero_bit,
        alignment,
        active_format,
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;

    #[test]
    fn split_messages() {
        // type 5 size 2, type 300 (ff 2d) size 1, stop
        let rbsp = [5, 2, 0xAA, 0xBB, 0xFF, 0x2D, 1, 0xCC, 0x80];
        let m = split_sei(&rbsp).unwrap();
        assert_eq!(m.len(), 2);
        assert_eq!(m[1].payload_type, 300);
        assert_eq!(m[1].payload, [0xCC]);
        assert!(split_sei(&[5, 9, 0, 0x80]).is_err());
        assert!(split_sei(&[5, 0]).is_err());
        let mut long = vec![0xFF; 1000];
        long.push(0);
        assert!(matches!(split_sei(&long), Err(ParseError::TooMany { .. })));
    }

    #[test]
    fn atsc_payloads() {
        let cc = [
            0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0xC2, 0xFF, 0xFC, 0x94, 0x2C, 0xFE,
            0x00, 0x00, 0xFF,
        ];
        match T35::parse(&cc).unwrap() {
            T35::Captions { cc, marker } => {
                assert!(cc.process_cc_data);
                assert_eq!(cc.constructs.len(), 2);
                assert_eq!(cc.constructs[0].cc_type, 0);
                assert!(cc.constructs[0].valid);
                assert!(cc.constructs.iter().all(|c| c.markers_ok));
                assert_eq!(marker, Some(0xFF));
            }
            other => panic!("{other:?}"),
        }
        let afd = [0xB5, 0x00, 0x31, b'D', b'T', b'G', b'1', 0x41, 0xF8];
        assert_eq!(
            T35::parse(&afd).unwrap(),
            T35::Afd(Afd {
                zero_bit: false,
                alignment: 1,
                active_format: Some((8, 0xF))
            })
        );
        for n in 0..cc.len() - 1 {
            // truncated payloads are errors or parse partially, never panic
            let _ = T35::parse(&cc[..n]);
        }
    }
}
