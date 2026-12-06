//! The headers and extensions of H.262 6.2.2 and 6.2.3, read field by field (6.3 gives the
//! semantics). A reader takes the payload of one start-code unit (the bytes after the start
//! code) and returns the fields, or `None` when the unit is shorter than its fixed part. It
//! judges nothing: the verifier has its own reading of the headers with every rule, the
//! decoder takes these.

use crate::bits::BitReader;
use crate::tables;

/// sequence_header() (6.2.2.1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SequenceHeader {
    /// horizontal_size_value.
    pub horizontal_size_value: u32,
    /// vertical_size_value.
    pub vertical_size_value: u32,
    /// aspect_ratio_information.
    pub aspect_ratio_information: u8,
    /// frame_rate_code.
    pub frame_rate_code: u8,
    /// bit_rate_value (units of 400 bit/s).
    pub bit_rate_value: u32,
    /// vbv_buffer_size_value.
    pub vbv_buffer_size_value: u32,
    /// intra_quantiser_matrix in raster order, if loaded.
    pub intra_quantiser_matrix: Option<[u8; 64]>,
    /// non_intra_quantiser_matrix in raster order, if loaded.
    pub non_intra_quantiser_matrix: Option<[u8; 64]>,
}

/// sequence_extension() (6.2.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceExtension {
    /// profile_and_level_indication.
    pub profile_and_level: u8,
    /// progressive_sequence.
    pub progressive_sequence: bool,
    /// chroma_format: 1 4:2:0, 2 4:2:2, 3 4:4:4 (0 is reserved).
    pub chroma_format: u8,
    /// horizontal_size_extension.
    pub horizontal_size_extension: u32,
    /// vertical_size_extension.
    pub vertical_size_extension: u32,
    /// low_delay.
    pub low_delay: bool,
    /// frame_rate_extension_n.
    pub frame_rate_extension_n: u32,
    /// frame_rate_extension_d.
    pub frame_rate_extension_d: u32,
}

/// The colour description of sequence_display_extension() (6.2.2.4, Tables 6-7 to 6-9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SequenceDisplayExtension {
    /// video_format.
    pub video_format: u8,
    /// (colour_primaries, transfer_characteristics, matrix_coefficients), if present.
    pub colour: Option<(u8, u8, u8)>,
    /// display_horizontal_size.
    pub display_horizontal_size: u32,
    /// display_vertical_size.
    pub display_vertical_size: u32,
}

/// quant_matrix_extension() (6.2.3.2): each matrix in raster order, if loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuantMatrixExtension {
    /// intra_quantiser_matrix.
    pub intra: Option<[u8; 64]>,
    /// non_intra_quantiser_matrix.
    pub non_intra: Option<[u8; 64]>,
    /// chroma_intra_quantiser_matrix.
    pub chroma_intra: Option<[u8; 64]>,
    /// chroma_non_intra_quantiser_matrix.
    pub chroma_non_intra: Option<[u8; 64]>,
}

/// group_of_pictures_header() (6.2.2.6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GopHeader {
    /// time_code (25 bits).
    pub time_code: u32,
    /// closed_gop.
    pub closed_gop: bool,
    /// broken_link.
    pub broken_link: bool,
}

/// picture_header() (6.2.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureHeader {
    /// temporal_reference.
    pub temporal_reference: u16,
    /// picture_coding_type.
    pub picture_coding_type: u8,
    /// vbv_delay.
    pub vbv_delay: u16,
}

/// picture_coding_extension() (6.2.3.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureCodingExtension {
    /// f_code\[s\]\[t\].
    pub f_code: [[u8; 2]; 2],
    /// intra_dc_precision.
    pub intra_dc_precision: u8,
    /// picture_structure.
    pub picture_structure: u8,
    /// top_field_first.
    pub top_field_first: bool,
    /// frame_pred_frame_dct.
    pub frame_pred_frame_dct: bool,
    /// concealment_motion_vectors.
    pub concealment_motion_vectors: bool,
    /// q_scale_type.
    pub q_scale_type: bool,
    /// intra_vlc_format.
    pub intra_vlc_format: bool,
    /// alternate_scan.
    pub alternate_scan: bool,
    /// repeat_first_field.
    pub repeat_first_field: bool,
    /// chroma_420_type.
    pub chroma_420_type: bool,
    /// progressive_frame.
    pub progressive_frame: bool,
}

/// extension_start_code_identifier values (Table 6-2).
pub mod ext_id {
    /// Sequence extension.
    pub const SEQUENCE: u8 = 1;
    /// Sequence display extension.
    pub const SEQUENCE_DISPLAY: u8 = 2;
    /// Quant matrix extension.
    pub const QUANT_MATRIX: u8 = 3;
    /// Picture coding extension.
    pub const PICTURE_CODING: u8 = 8;
}

fn matrix(br: &mut BitReader<'_>) -> [u8; 64] {
    // in the default zigzag scan order (6.3.11)
    let mut m = [16u8; 64];
    for n in 0..64usize {
        let v = br.read(8) as u8;
        let (r, c) = zigzag_position(n);
        if let Some(e) = m.get_mut(r * 8 + c) {
            *e = v.max(1);
        }
    }
    m
}

/// Row and column of scan position `n` in the zigzag scan (Figure 7-2).
fn zigzag_position(n: usize) -> (usize, usize) {
    for (v, row) in tables::SCAN_ZIGZAG.iter().enumerate() {
        for (u, &k) in row.iter().enumerate() {
            if usize::from(k) == n {
                return (v, u);
            }
        }
    }
    (0, 0)
}

fn done<T>(br: &BitReader<'_>, v: T) -> Option<T> {
    (!br.overrun()).then_some(v)
}

impl SequenceHeader {
    /// Reads the payload of a sequence_header_code unit.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        let horizontal_size_value = br.read(12);
        let vertical_size_value = br.read(12);
        let aspect_ratio_information = br.read(4) as u8;
        let frame_rate_code = br.read(4) as u8;
        let bit_rate_value = br.read(18);
        br.skip(1); // marker_bit
        let vbv_buffer_size_value = br.read(10);
        br.skip(1); // constrained_parameters_flag
        let intra_quantiser_matrix = br.bit().then(|| matrix(&mut br));
        let non_intra_quantiser_matrix = br.bit().then(|| matrix(&mut br));
        done(
            &br,
            Self {
                horizontal_size_value,
                vertical_size_value,
                aspect_ratio_information,
                frame_rate_code,
                bit_rate_value,
                vbv_buffer_size_value,
                intra_quantiser_matrix,
                non_intra_quantiser_matrix,
            },
        )
    }
}

/// The extension_start_code_identifier of an extension unit's payload.
pub fn extension_id(payload: &[u8]) -> Option<u8> {
    payload.first().map(|b| b >> 4)
}

impl SequenceExtension {
    /// Reads the payload of an extension unit with identifier 1.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        br.skip(4);
        let profile_and_level = br.read(8) as u8;
        let progressive_sequence = br.bit();
        let chroma_format = br.read(2) as u8;
        let horizontal_size_extension = br.read(2);
        let vertical_size_extension = br.read(2);
        br.skip(12 + 1 + 8); // bit_rate_extension, marker, vbv_buffer_size_extension
        let low_delay = br.bit();
        let frame_rate_extension_n = br.read(2);
        let frame_rate_extension_d = br.read(5);
        done(
            &br,
            Self {
                profile_and_level,
                progressive_sequence,
                chroma_format,
                horizontal_size_extension,
                vertical_size_extension,
                low_delay,
                frame_rate_extension_n,
                frame_rate_extension_d,
            },
        )
    }
}

impl SequenceDisplayExtension {
    /// Reads the payload of an extension unit with identifier 2.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        br.skip(4);
        let video_format = br.read(3) as u8;
        let colour = br
            .bit()
            .then(|| (br.read(8) as u8, br.read(8) as u8, br.read(8) as u8));
        let display_horizontal_size = br.read(14);
        br.skip(1);
        let display_vertical_size = br.read(14);
        done(
            &br,
            Self {
                video_format,
                colour,
                display_horizontal_size,
                display_vertical_size,
            },
        )
    }
}

impl QuantMatrixExtension {
    /// Reads the payload of an extension unit with identifier 3.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        br.skip(4);
        let intra = br.bit().then(|| matrix(&mut br));
        let non_intra = br.bit().then(|| matrix(&mut br));
        let chroma_intra = br.bit().then(|| matrix(&mut br));
        let chroma_non_intra = br.bit().then(|| matrix(&mut br));
        done(
            &br,
            Self {
                intra,
                non_intra,
                chroma_intra,
                chroma_non_intra,
            },
        )
    }
}

impl GopHeader {
    /// Reads the payload of a group_start_code unit.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        let time_code = br.read(25);
        let closed_gop = br.bit();
        let broken_link = br.bit();
        done(
            &br,
            Self {
                time_code,
                closed_gop,
                broken_link,
            },
        )
    }
}

impl PictureHeader {
    /// Reads the payload of a picture_start_code unit (the MPEG-1 f_codes that follow are
    /// not used by MPEG-2).
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        let temporal_reference = br.read(10) as u16;
        let picture_coding_type = br.read(3) as u8;
        let vbv_delay = br.read(16) as u16;
        done(
            &br,
            Self {
                temporal_reference,
                picture_coding_type,
                vbv_delay,
            },
        )
    }
}

impl PictureCodingExtension {
    /// Reads the payload of an extension unit with identifier 8.
    pub fn read(payload: &[u8]) -> Option<Self> {
        let mut br = BitReader::new(payload);
        br.skip(4);
        let mut f_code = [[0u8; 2]; 2];
        for s in &mut f_code {
            for t in s.iter_mut() {
                *t = br.read(4) as u8;
            }
        }
        let intra_dc_precision = br.read(2) as u8;
        let picture_structure = br.read(2) as u8;
        let top_field_first = br.bit();
        let frame_pred_frame_dct = br.bit();
        let concealment_motion_vectors = br.bit();
        let q_scale_type = br.bit();
        let intra_vlc_format = br.bit();
        let alternate_scan = br.bit();
        let repeat_first_field = br.bit();
        let chroma_420_type = br.bit();
        let progressive_frame = br.bit();
        done(
            &br,
            Self {
                f_code,
                intra_dc_precision,
                picture_structure,
                top_field_first,
                frame_pred_frame_dct,
                concealment_motion_vectors,
                q_scale_type,
                intra_vlc_format,
                alternate_scan,
                repeat_first_field,
                chroma_420_type,
                progressive_frame,
            },
        )
    }
}

/// The default intra matrix (6.3.11) in raster order.
pub fn default_intra_matrix() -> [u8; 64] {
    let mut m = [16u8; 64];
    for (v, row) in tables::DEFAULT_INTRA_MATRIX.iter().enumerate() {
        for (u, &x) in row.iter().enumerate() {
            if let Some(e) = m.get_mut(v * 8 + u) {
                *e = x;
            }
        }
    }
    m
}

/// frame_rate_value of Table 6-4 as a fraction, before the extension's factors.
pub fn frame_rate(code: u8) -> Option<(u32, u32)> {
    Some(match code {
        1 => (24000, 1001),
        2 => (24, 1),
        3 => (25, 1),
        4 => (30000, 1001),
        5 => (30, 1),
        6 => (50, 1),
        7 => (60000, 1001),
        8 => (60, 1),
        _ => return None,
    })
}
