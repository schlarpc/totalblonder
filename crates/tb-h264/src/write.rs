//! Writers: repackaging of NAL units and the SEI payloads an encoder attaches to a picture.
//!
//! Nothing here changes coded slice data: NAL units are copied byte for byte. The parsing
//! and verifying modules of this crate do not use this module.
//!
//! - Annex B framing of an access unit from its NAL units (B.1).
//! - An access unit delimiter (§7.3.2.4), and the re-insertion of SPS and PPS at a random
//!   access point, in the order of SCTE 128-2 §6.4.1 Figure 1.
//! - SEI: user_data_registered_itu_t_t35 payloads for A/53 captions (cc_data), AFD and bar
//!   data (SCTE 128-1 §8), as payload bytes for an encoder's extra-SEI interface (x264 takes
//!   payload type 4 and these bytes), and a whole SEI NAL unit for repackaging.

use thiserror::Error;

use crate::au::AccessUnit;
use crate::nal::NalType;
use crate::sei::{
    T35_COUNTRY_US, T35_PROVIDER_ATSC, USER_DATA_TYPE_BAR, USER_DATA_TYPE_CC, USER_ID_DTG1,
    USER_ID_GA94,
};

/// A value cannot be written.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum WriteError {
    /// More caption constructs than cc_count (5 bits) can say.
    #[error("{0} caption constructs; cc_data() holds at most 31")]
    TooManyConstructs(usize),
    /// active_format does not fit 4 bits.
    #[error("active_format {0} does not fit 4 bits")]
    ActiveFormat(u8),
    /// A bar position does not fit 14 bits.
    #[error("bar position {0} does not fit 14 bits")]
    BarPosition(u16),
    /// primary_pic_type does not fit 3 bits.
    #[error("primary_pic_type {0} does not fit 3 bits")]
    PrimaryPicType(u8),
    /// A NAL unit is empty.
    #[error("empty NAL unit")]
    EmptyNal,
}

/// Appends one NAL unit to an Annex B byte stream with a start code: four bytes (zero_byte
/// and start_code_prefix_one_3bytes) when `long`, three otherwise (B.1.2).
pub fn put_annex_b(nal: &[u8], long: bool, out: &mut Vec<u8>) {
    if long {
        out.push(0);
    }
    out.extend_from_slice(&[0, 0, 1]);
    out.extend_from_slice(nal);
}

/// Writes NAL units as one access unit of an Annex B byte stream: a four-byte start code
/// before the first NAL unit and before every SPS and PPS (B.1.2 requires zero_byte there),
/// three bytes before the others.
pub fn annex_b_access_unit<'a>(nals: impl IntoIterator<Item = &'a [u8]>, out: &mut Vec<u8>) {
    for (i, nal) in nals.into_iter().enumerate() {
        let t = nal.first().map_or(0, |b| b & 0x1F);
        put_annex_b(nal, i == 0 || t == 7 || t == 8, out);
    }
}

/// Converts length-prefixed NAL units (an MP4 or FLV sample) to Annex B, unaltered.
pub fn length_prefixed_to_annex_b(
    sample: &[u8],
    length_size: u8,
    out: &mut Vec<u8>,
) -> Result<(), crate::error::FramingError> {
    let nals = crate::nal::split_length_prefixed(sample, length_size)?;
    annex_b_access_unit(nals, out);
    Ok(())
}

/// An access unit delimiter NAL unit (§7.3.2.4): nal_ref_idc 0, nal_unit_type 9,
/// primary_pic_type and rbsp_trailing_bits.
pub fn aud_nal(primary_pic_type: u8) -> Result<[u8; 2], WriteError> {
    if primary_pic_type > 7 {
        return Err(WriteError::PrimaryPicType(primary_pic_type));
    }
    Ok([0x09, (primary_pic_type << 5) | 0x10])
}

/// Inserts emulation_prevention_three_byte where an RBSP needs it (§7.4.1): after two zero
/// bytes, before a byte of 0x00 to 0x03, and at the end after a final zero byte.
pub fn escape_rbsp(rbsp: &[u8], out: &mut Vec<u8>) {
    let mut zeros = 0;
    for &b in rbsp {
        if zeros >= 2 && b <= 3 {
            out.push(3);
            zeros = 0;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    if rbsp.last() == Some(&0) {
        out.push(3);
    }
}

/// A whole SEI NAL unit (§7.3.2.3) with the given messages: (payloadType, payload bytes).
pub fn sei_nal(messages: &[(u32, &[u8])]) -> Vec<u8> {
    let mut rbsp = Vec::new();
    for (t, payload) in messages {
        ff_code(*t as usize, &mut rbsp);
        ff_code(payload.len(), &mut rbsp);
        rbsp.extend_from_slice(payload);
    }
    rbsp.push(0x80);
    let mut out = vec![0x06];
    escape_rbsp(&rbsp, &mut out);
    out
}

fn ff_code(mut v: usize, out: &mut Vec<u8>) {
    while v >= 255 {
        out.push(0xFF);
        v -= 255;
    }
    out.push(v as u8);
}

fn t35_header(user_identifier: u32, out: &mut Vec<u8>) {
    out.push(T35_COUNTRY_US);
    out.extend_from_slice(&T35_PROVIDER_ATSC.to_be_bytes());
    out.extend_from_slice(&user_identifier.to_be_bytes());
}

/// The payload of a user_data_registered_itu_t_t35 SEI message (payloadType 4) carrying
/// A/53 captions: country 0xB5, provider 0x0031, "GA94", user_data_type_code 3, cc_data()
/// and marker_bits 0xFF (SCTE 128-1 Tables 12 and 14).
///
/// Each construct is the three bytes of CTA-708-E Table 2 after cc_count: (one_bit,
/// reserved, cc_valid, cc_type), cc_data_1, cc_data_2 (the form of ffmpeg's A53 side data).
/// The five marker bits are written as ones; cc_valid, cc_type and the data are kept.
pub fn t35_cc_data(constructs: &[[u8; 3]], process_cc_data: bool) -> Result<Vec<u8>, WriteError> {
    if constructs.len() > 31 {
        return Err(WriteError::TooManyConstructs(constructs.len()));
    }
    let mut out = Vec::with_capacity(11 + 3 * constructs.len());
    t35_header(USER_ID_GA94, &mut out);
    out.push(USER_DATA_TYPE_CC);
    // reserved '1', process_cc_data_flag, zero_bit '0', cc_count
    out.push(0x80 | (u8::from(process_cc_data) << 6) | constructs.len() as u8);
    out.push(0xFF);
    for c in constructs {
        out.push(0xF8 | (c[0] & 0x07));
        out.push(c[1]);
        out.push(c[2]);
    }
    out.push(0xFF);
    Ok(out)
}

/// The payload of a user_data_registered_itu_t_t35 SEI message carrying afd_data()
/// (SCTE 128-1 Table 18): "DTG1", then active_format if given.
pub fn t35_afd(active_format: Option<u8>) -> Result<Vec<u8>, WriteError> {
    let mut out = Vec::with_capacity(9);
    t35_header(USER_ID_DTG1, &mut out);
    match active_format {
        Some(af) if af > 15 => return Err(WriteError::ActiveFormat(af)),
        Some(af) => {
            out.push(0x41);
            out.push(0xF0 | af);
        }
        None => out.push(0x01),
    }
    Ok(out)
}

/// Letterbox or pillarbox bars (SCTE 128-1 §8.2.3: one pair, never both).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Bars {
    /// Top and bottom bars: line_number_end_of_top_bar, line_number_start_of_bottom_bar.
    TopBottom(u16, u16),
    /// Left and right bars: pixel_number_end_of_left_bar, pixel_number_start_of_right_bar.
    LeftRight(u16, u16),
}

/// The payload of a user_data_registered_itu_t_t35 SEI message carrying bar_data()
/// (SCTE 128-1 Tables 14 and 16).
pub fn t35_bar_data(bars: Bars) -> Result<Vec<u8>, WriteError> {
    let (flags, a, b) = match bars {
        Bars::TopBottom(a, b) => (0xC0u8, a, b),
        Bars::LeftRight(a, b) => (0x30u8, a, b),
    };
    for v in [a, b] {
        if v > 0x3FFF {
            return Err(WriteError::BarPosition(v));
        }
    }
    let mut out = Vec::with_capacity(13);
    t35_header(USER_ID_GA94, &mut out);
    out.push(USER_DATA_TYPE_BAR);
    out.push(flags | 0x0F);
    for v in [a, b] {
        out.extend_from_slice(&(0xC000 | v).to_be_bytes());
    }
    out.push(0xFF);
    Ok(out)
}

/// What [`repackage`] adds to an access unit.
#[derive(Debug, Clone, Default)]
pub struct Repackage<'a> {
    /// Put an access unit delimiter first if the access unit has none. Its primary_pic_type
    /// is the smallest that allows the picture's slice types (Table 7-5).
    pub insert_aud: bool,
    /// Parameter set NAL units (whole NAL units, header byte included) to put after the
    /// delimiter of a random access access unit (IDR or I picture) when the access unit does
    /// not already carry a parameter set with the same id and type.
    pub parameter_sets: &'a [&'a [u8]],
}

/// Writes an access unit as Annex B, adding a delimiter and parameter sets as `opts` says.
/// Every NAL unit of the access unit is written unaltered and in its order; added NAL units
/// go first (delimiter), then the parameter sets (SPS before PPS), as in SCTE 128-2 §6.4.1
/// Figure 1.
pub fn repackage(au: &AccessUnit, opts: &Repackage<'_>, out: &mut Vec<u8>) {
    let mut nals: Vec<&[u8]> = Vec::with_capacity(au.nals.len() + 3 + opts.parameter_sets.len());
    let aud;
    let has_aud = au.starts_with_aud();
    let mut rest = au.nals.iter().map(|n| n.bytes.as_slice()).peekable();
    if has_aud {
        if let Some(first) = rest.next() {
            nals.push(first);
        }
    } else if opts.insert_aud {
        let ppt = au
            .picture
            .as_ref()
            .map_or(7, |p| p.slice_types.primary_pic_type());
        aud = aud_nal(ppt).unwrap_or([0x09, 0xF0]);
        nals.push(&aud);
    }
    if au.is_random_access_candidate() {
        let present = |t: u8, id: u8| match t {
            7 => au.sps_sent.iter().any(|u| u.id == id),
            _ => au.pps_sent.iter().any(|u| u.id == id),
        };
        let mut sets: Vec<(u8, &[u8])> = opts
            .parameter_sets
            .iter()
            .filter_map(|ps| {
                let t = ps.first()? & 0x1F;
                if t != NalType::SPS.0 && t != NalType::PPS.0 {
                    return None;
                }
                let id = parameter_set_id(ps)?;
                (!present(t, id)).then_some((t, *ps))
            })
            .collect();
        sets.sort_by_key(|(t, _)| *t);
        nals.extend(sets.into_iter().map(|(_, ps)| ps));
    }
    nals.extend(rest);
    annex_b_access_unit(nals, out);
}

/// The id of an SPS or PPS NAL unit, read from its first bytes.
fn parameter_set_id(nal: &[u8]) -> Option<u8> {
    let n = crate::nal::Nal::new(nal.to_vec()).ok()?;
    let rbsp = n.rbsp().ok()?;
    match n.nal_type() {
        NalType::SPS => {
            let rest = rbsp.get(3..)?;
            let mut r = crate::bits::BitReader::new(rest);
            r.ue_max(31, "seq_parameter_set_id").ok().map(|v| v as u8)
        }
        NalType::PPS => crate::pps::Pps::peek_ids(&rbsp).ok().map(|(id, _)| id),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, reason = "tests")]
    use super::*;
    use crate::nal::{Nal, unescape};
    use crate::sei::{T35, split_sei};

    #[test]
    fn escape_round_trips() {
        let cases: [&[u8]; 5] = [
            &[0, 0, 0, 1],
            &[0, 0, 1, 0, 0, 2, 0, 0, 3],
            &[1, 2, 3],
            &[0, 0],
            &[0, 0, 0, 0, 0, 0],
        ];
        for c in cases {
            let mut e = Vec::new();
            escape_rbsp(c, &mut e);
            let mut back = Vec::new();
            unescape(&e, &mut back).unwrap();
            assert_eq!(back, c, "{e:?}");
        }
    }

    #[test]
    fn sei_payloads_parse_back() {
        let cc = t35_cc_data(&[[0xFC, 0x94, 0x2C], [0x02, 0, 0]], true).unwrap();
        let afd = t35_afd(Some(9)).unwrap();
        let bars = t35_bar_data(Bars::TopBottom(60, 420)).unwrap();
        let nal = sei_nal(&[(4, &cc), (4, &afd), (4, &bars)]);
        let rbsp = Nal::new(nal).unwrap().rbsp().unwrap();
        let msgs = split_sei(&rbsp).unwrap();
        assert_eq!(msgs.len(), 3);
        match T35::parse(&msgs[0].payload).unwrap() {
            T35::Captions { cc, marker } => {
                assert_eq!(marker, Some(0xFF));
                assert!(cc.reserved_bit && !cc.zero_bit && cc.reserved_byte == 0xFF);
                assert_eq!(cc.constructs.len(), 2);
                assert!(cc.constructs.iter().all(|c| c.markers_ok));
                assert_eq!(cc.constructs[1].cc_type, 2);
                assert!(!cc.constructs[1].valid);
            }
            other => panic!("{other:?}"),
        }
        match T35::parse(&msgs[1].payload).unwrap() {
            T35::Afd(a) => assert_eq!(a.active_format, Some((9, 0xF))),
            other => panic!("{other:?}"),
        }
        match T35::parse(&msgs[2].payload).unwrap() {
            T35::Bars { bars, marker } => {
                assert_eq!(marker, Some(0xFF));
                assert_eq!((bars.top, bars.bottom), (Some(60), Some(420)));
                assert!(bars.markers_ok && bars.reserved == 0xF);
            }
            other => panic!("{other:?}"),
        }
        assert!(t35_cc_data(&[[0; 3]; 32], true).is_err());
        assert!(t35_afd(Some(16)).is_err());
        assert!(t35_bar_data(Bars::LeftRight(0x4000, 0)).is_err());
    }

    #[test]
    fn long_sei_types_and_sizes() {
        let payload = vec![0xAB; 300];
        let nal = sei_nal(&[(256, &payload)]);
        let rbsp = Nal::new(nal).unwrap().rbsp().unwrap();
        let msgs = split_sei(&rbsp).unwrap();
        assert_eq!(msgs[0].payload_type, 256);
        assert_eq!(msgs[0].payload.len(), 300);
    }

    #[test]
    fn aud_values() {
        assert_eq!(aud_nal(0).unwrap(), [0x09, 0x10]);
        assert_eq!(aud_nal(7).unwrap(), [0x09, 0xF0]);
        assert!(aud_nal(8).is_err());
    }
}
