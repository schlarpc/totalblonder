//! The access unit assembler (H.264 §7.4.1.2.3, §7.4.1.2.4): NAL units in decoding order in,
//! access units with their facts out.
//!
//! The assembler keeps the parameter sets it has seen (at most 32 SPS and 256 PPS), the
//! state of the picture order count process and the facts of the previous picture; nothing
//! else. Every NAL unit that cannot be parsed is kept in the access unit with the error, so
//! the verifier can report it; the assembler itself never stops.

use std::sync::Arc;

use crate::error::ParseError;
use crate::nal::{Nal, NalHeader, NalType};
use crate::poc::{PicInfo, Poc, PocState};
use crate::pps::Pps;
use crate::sei::{
    BUFFERING_PERIOD, BufferingPeriod, CcData, PAN_SCAN_RECT, PIC_TIMING, PicTiming,
    RECOVERY_POINT, RecoveryPoint, SeiMessage, T35, USER_DATA_REGISTERED, split_sei,
};
use crate::slice::{DecRefPicMarking, SliceHeader, SliceKind};
use crate::sps::Sps;

/// How a picture is coded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PictureStructure {
    /// A frame (frame_mbs_only_flag 1, or a frame picture without MBAFF).
    Frame,
    /// A frame with macroblock-adaptive frame/field coding (MbaffFrameFlag 1).
    MbaffFrame,
    /// A coded top field.
    TopField,
    /// A coded bottom field.
    BottomField,
}

impl PictureStructure {
    /// True for a coded field.
    pub fn is_field(self) -> bool {
        matches!(
            self,
            PictureStructure::TopField | PictureStructure::BottomField
        )
    }
}

/// Which slice types a picture contains.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct SliceTypes {
    /// Contains P slices.
    pub p: bool,
    /// Contains B slices.
    pub b: bool,
    /// Contains I slices.
    pub i: bool,
    /// Contains SP slices.
    pub sp: bool,
    /// Contains SI slices.
    pub si: bool,
}

impl SliceTypes {
    fn add(&mut self, k: SliceKind) {
        match k {
            SliceKind::P => self.p = true,
            SliceKind::B => self.b = true,
            SliceKind::I => self.i = true,
            SliceKind::Sp => self.sp = true,
            SliceKind::Si => self.si = true,
        }
    }

    /// True if every slice is I or SI.
    pub fn intra_only(&self) -> bool {
        !(self.p || self.b || self.sp)
    }

    /// The letters of the types present, for messages ("I", "PB", ...).
    pub fn letters(&self) -> String {
        let mut s = String::new();
        for (on, l) in [
            (self.i, "I"),
            (self.p, "P"),
            (self.b, "B"),
            (self.si, "SI"),
            (self.sp, "SP"),
        ] {
            if on {
                s.push_str(l);
            }
        }
        s
    }

    /// The smallest primary_pic_type (Table 7-5) whose set contains these types.
    pub fn primary_pic_type(&self) -> u8 {
        let ip = self.i || self.p;
        let ipb = ip || self.b;
        let si_sp = self.si || self.sp;
        if !si_sp {
            if !(self.p || self.b) {
                0
            } else if !self.b {
                1
            } else {
                2
            }
        } else if !(ipb || self.sp) {
            3
        } else if !(ipb) {
            4
        } else if !self.b {
            6
        } else {
            7
        }
    }
}

/// Whether slice types are allowed by an access unit delimiter's primary_pic_type
/// (Table 7-5).
pub fn primary_pic_type_allows(primary_pic_type: u8, types: &SliceTypes) -> bool {
    let (i, p, b, si, sp) = match primary_pic_type {
        0 => (true, false, false, false, false),
        1 => (true, true, false, false, false),
        2 => (true, true, true, false, false),
        3 => (false, false, false, true, false),
        4 => (false, false, false, true, true),
        5 => (true, false, false, true, false),
        6 => (true, true, false, true, true),
        _ => (true, true, true, true, true),
    };
    (!types.i || i) && (!types.p || p) && (!types.b || b) && (!types.si || si) && (!types.sp || sp)
}

/// The primary coded picture of an access unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureFacts {
    /// An IDR picture (nal_unit_type 5).
    pub idr: bool,
    /// nal_ref_idc of the picture's slices (0: not used for reference).
    pub nal_ref_idc: u8,
    /// Frame, MBAFF frame or field.
    pub structure: PictureStructure,
    /// The slice types present.
    pub slice_types: SliceTypes,
    /// Number of slices of the primary coded picture.
    pub slice_count: u32,
    /// Number of slices of redundant coded pictures (redundant_pic_cnt > 0).
    pub redundant_slices: u32,
    /// first_mb_in_slice of every slice of the primary picture, in order (at most the
    /// picture's macroblock count).
    pub first_mbs: Vec<u32>,
    /// frame_num.
    pub frame_num: u32,
    /// idr_pic_id (IDR pictures).
    pub idr_pic_id: Option<u32>,
    /// Picture order counts (§8.2.1); for a picture with mmco 5, after the reset.
    pub poc: Poc,
    /// A memory_management_control_operation 5 is present.
    pub mmco5: bool,
    /// no_output_of_prior_pics_flag (IDR pictures).
    pub no_output_of_prior_pics: bool,
    /// The second field of a complementary field pair (§3.29, §3.30).
    pub second_field: bool,
    /// The header of the first slice.
    pub first_slice: SliceHeader,
}

impl PictureFacts {
    /// True if a new picture order starts here (IDR or mmco 5): every earlier picture is
    /// output before this one (C.4.4).
    pub fn starts_poc_epoch(&self) -> bool {
        self.idr || self.mmco5
    }
}

/// The SEI content of an access unit.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SeiFacts {
    /// Every message: (index of the SEI NAL unit in the access unit, payloadType), in order.
    pub messages: Vec<(usize, u32)>,
    /// The buffering period message, parsed.
    pub buffering_period: Option<BufferingPeriod>,
    /// Number of buffering period messages.
    pub buffering_period_count: u32,
    /// The picture timing message, parsed with the active SPS.
    pub pic_timing: Option<PicTiming>,
    /// Number of picture timing messages.
    pub pic_timing_count: u32,
    /// The recovery point message.
    pub recovery_point: Option<RecoveryPoint>,
    /// Every user_data_registered_itu_t_t35 message, parsed.
    pub t35: Vec<T35>,
    /// A pan-scan rectangle message is present.
    pub pan_scan: bool,
}

impl SeiFacts {
    /// The cc_data() structures (A/53 captions) of the access unit.
    pub fn captions(&self) -> impl Iterator<Item = &CcData> {
        self.t35.iter().filter_map(|t| match t {
            T35::Captions { cc, .. } => Some(cc),
            _ => None,
        })
    }
}

/// A NAL unit order that §7.4.1.2.3 forbids inside an access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderViolation {
    /// An access unit delimiter that is not the first NAL unit.
    AudNotFirst,
    /// More than one access unit delimiter.
    MultipleAud,
    /// An SEI NAL unit after the first slice of the primary coded picture.
    SeiAfterPicture,
    /// A buffering period that is not the first message of the first SEI NAL unit.
    BufferingPeriodNotFirst,
    /// End of sequence before the primary coded picture ended (a slice follows it).
    EndOfSequenceBeforePicture,
    /// End of stream that is not the last NAL unit.
    EndOfStreamNotLast,
    /// A NAL unit of type 0, 12 or 20 to 31 before the first slice of the primary picture.
    BeforeFirstSlice(NalType),
    /// A redundant coded picture slice before the primary coded picture.
    RedundantBeforePrimary,
}

/// A NAL unit that could not be parsed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NalProblem {
    /// Index of the NAL unit in the access unit.
    pub nal_index: usize,
    /// Its type.
    pub nal_type: NalType,
    /// What was wrong.
    pub error: ParseError,
}

/// A parameter set NAL unit in an access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParamSetUpdate {
    /// The id.
    pub id: u8,
    /// Index of the NAL unit in the access unit.
    pub nal_index: usize,
    /// True if a parameter set with this id was stored before and its content differs.
    pub changed: bool,
}

/// One access unit with its facts.
#[derive(Debug, Clone)]
pub struct AccessUnit {
    /// Number of the access unit in decoding order, from 0.
    pub index: u64,
    /// The NAL units, unaltered, in order.
    pub nals: Vec<Nal>,
    /// The primary coded picture; `None` if no slice of it could be parsed (or there is none).
    pub picture: Option<PictureFacts>,
    /// The SPS active for the picture.
    pub sps: Option<Arc<Sps>>,
    /// The PPS active for the picture.
    pub pps: Option<Arc<Pps>>,
    /// primary_pic_type of the access unit delimiter, if one is present.
    pub aud: Option<u8>,
    /// The sequence parameter sets sent in this access unit.
    pub sps_sent: Vec<ParamSetUpdate>,
    /// The picture parameter sets sent in this access unit.
    pub pps_sent: Vec<ParamSetUpdate>,
    /// SEI content.
    pub sei: SeiFacts,
    /// An end of sequence NAL unit is present.
    pub end_of_sequence: bool,
    /// An end of stream NAL unit is present.
    pub end_of_stream: bool,
    /// Order violations found inside the access unit.
    pub order_violations: Vec<OrderViolation>,
    /// NAL units that could not be parsed.
    pub problems: Vec<NalProblem>,
}

impl AccessUnit {
    /// The first NAL unit is an access unit delimiter.
    pub fn starts_with_aud(&self) -> bool {
        self.nals
            .first()
            .is_some_and(|n| n.nal_type() == NalType::AUD)
    }

    /// Size in bytes of the access unit in the byte stream format as this crate's writer
    /// writes it: a four-byte start code (zero_byte and
    /// start code prefix) before the first NAL unit and before every parameter set, three
    /// bytes before the others (B.1.2). This is b(n) of the Type II conformance point (C.1.1).
    pub fn annex_b_size(&self) -> u64 {
        self.nals
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let sc = if i == 0 || matches!(n.nal_type(), NalType::SPS | NalType::PPS) {
                    4
                } else {
                    3
                };
                n.bytes.len() as u64 + sc
            })
            .sum()
    }

    /// Size in bytes of the VCL and filler data NAL units: b(n) of the Type I conformance
    /// point (C.1.1).
    pub fn vcl_size(&self) -> u64 {
        self.nals
            .iter()
            .filter(|n| n.nal_type().is_vcl() || n.nal_type() == NalType::FILLER)
            .map(|n| n.bytes.len() as u64)
            .sum()
    }

    /// The picture is intra only (all slices I or SI).
    pub fn is_intra(&self) -> bool {
        self.picture
            .as_ref()
            .is_some_and(|p| p.slice_types.intra_only())
    }

    /// The picture is an IDR picture.
    pub fn is_idr(&self) -> bool {
        self.picture.as_ref().is_some_and(|p| p.idr)
    }

    /// The access unit can start a group of pictures for SCTE 128-2 §6.4.1: its picture is
    /// an IDR or I picture (the first field, for a field pair). Whether the parameter sets
    /// are present is a separate rule.
    pub fn is_random_access_candidate(&self) -> bool {
        self.picture
            .as_ref()
            .is_some_and(|p| (p.idr || p.slice_types.intra_only()) && !p.second_field)
    }

    /// Display duration in fields: from pic_struct when present (Table D-1, frame doubling
    /// counts four and tripling six), otherwise 2 for a frame and 1 for a field (D.2.3 NOTE 6).
    pub fn duration_fields(&self) -> u32 {
        let Some(p) = &self.picture else {
            return 2;
        };
        if let Some(ps) = self.sei.pic_timing.and_then(|t| t.pic_struct) {
            return match ps {
                1 | 2 => 1,
                0 | 3 | 4 => 2,
                5 | 6 => 3,
                7 => 4,
                8 => 6,
                _ => {
                    if p.structure.is_field() {
                        1
                    } else {
                        2
                    }
                }
            };
        }
        if p.structure.is_field() { 1 } else { 2 }
    }
}

#[derive(Debug, Clone)]
struct StoredSps {
    sps: Arc<Sps>,
    rbsp: Vec<u8>,
}

#[derive(Debug, Clone)]
struct StoredPps {
    rbsp: Vec<u8>,
    sps_id: u8,
    /// Parsed with the SPS stored when it arrived (re-parsed when that SPS changes).
    parsed: Result<Arc<Pps>, ParseError>,
}

/// The parameter sets received so far.
#[derive(Debug, Clone)]
pub struct ParameterSets {
    sps: Vec<Option<StoredSps>>,
    pps: Vec<Option<StoredPps>>,
}

impl Default for ParameterSets {
    fn default() -> Self {
        Self {
            sps: vec![None; 32],
            pps: vec![None; 256],
        }
    }
}

impl ParameterSets {
    /// The SPS with this id.
    pub fn sps(&self, id: u8) -> Option<&Arc<Sps>> {
        self.sps.get(usize::from(id))?.as_ref().map(|s| &s.sps)
    }

    /// The PPS with this id, if it was received and parsed.
    pub fn pps(&self, id: u8) -> Option<&Arc<Pps>> {
        self.pps
            .get(usize::from(id))?
            .as_ref()
            .and_then(|p| p.parsed.as_ref().ok())
    }

    /// Stores an SPS. Returns (id, changed) or the parse error.
    pub fn put_sps(&mut self, rbsp: &[u8]) -> Result<(u8, bool), ParseError> {
        let sps = Sps::parse(rbsp)?;
        let id = sps.id;
        let slot = &mut self.sps[usize::from(id)];
        let changed = slot.as_ref().is_some_and(|s| s.rbsp != rbsp);
        let same = slot.as_ref().is_some_and(|s| s.rbsp == rbsp);
        if !same {
            *slot = Some(StoredSps {
                sps: Arc::new(sps),
                rbsp: rbsp.to_vec(),
            });
            // PPSs that refer to this SPS are parsed again with it.
            let new = self.sps[usize::from(id)].as_ref().map(|s| s.sps.clone());
            if let Some(new) = new {
                for p in self.pps.iter_mut().flatten() {
                    if p.sps_id == id {
                        p.parsed = Pps::parse(&p.rbsp, &new).map(Arc::new);
                    }
                }
            }
        }
        Ok((id, changed))
    }

    /// Stores a PPS. Returns (id, changed) or the parse error (a PPS whose SPS is missing is
    /// stored and parsed when the SPS arrives).
    pub fn put_pps(&mut self, rbsp: &[u8]) -> Result<(u8, bool), ParseError> {
        let (id, sps_id) = Pps::peek_ids(rbsp)?;
        let parsed = match self.sps(sps_id) {
            Some(s) => Pps::parse(rbsp, s).map(Arc::new),
            None => Err(ParseError::MissingParameterSet {
                kind: "SPS",
                id: u32::from(sps_id),
            }),
        };
        let slot = &mut self.pps[usize::from(id)];
        let changed = slot.as_ref().is_some_and(|p| p.rbsp != rbsp);
        let result = match &parsed {
            Ok(_) => Ok((id, changed)),
            Err(ParseError::MissingParameterSet { .. }) => Ok((id, changed)),
            Err(e) => Err(e.clone()),
        };
        *slot = Some(StoredPps {
            rbsp: rbsp.to_vec(),
            sps_id,
            parsed,
        });
        result
    }

    /// The (SPS, PPS) pair a slice with this pic_parameter_set_id uses.
    pub fn for_slice(&self, pps_id: u8) -> Result<(Arc<Sps>, Arc<Pps>), ParseError> {
        let stored = self
            .pps
            .get(usize::from(pps_id))
            .and_then(|p| p.as_ref())
            .ok_or(ParseError::MissingParameterSet {
                kind: "PPS",
                id: u32::from(pps_id),
            })?;
        let pps = stored.parsed.clone()?;
        let sps = self
            .sps(pps.sps_id)
            .cloned()
            .ok_or(ParseError::MissingParameterSet {
                kind: "SPS",
                id: u32::from(pps.sps_id),
            })?;
        Ok((sps, pps))
    }
}

/// A slice of the access unit being built.
#[derive(Debug, Clone)]
struct ParsedSlice {
    header: NalHeader,
    slice: SliceHeader,
    sps: Arc<Sps>,
    pps: Arc<Pps>,
}

#[derive(Debug, Default)]
struct Builder {
    nals: Vec<Nal>,
    /// Index of the first VCL NAL unit, if any.
    first_vcl: Option<usize>,
    /// The first parsed slice of the primary picture.
    first: Option<ParsedSlice>,
    /// The first slice failed to parse (boundary detection falls back to first_mb == 0).
    first_unparsed: bool,
    slice_types: SliceTypes,
    slice_count: u32,
    redundant_slices: u32,
    first_mbs: Vec<u32>,
    mmco5: bool,
    aud: Option<u8>,
    sps_sent: Vec<ParamSetUpdate>,
    pps_sent: Vec<ParamSetUpdate>,
    end_of_sequence: bool,
    end_of_stream: bool,
    order: Vec<OrderViolation>,
    problems: Vec<NalProblem>,
}

/// Facts of the previous picture that the next one needs.
#[derive(Debug, Clone, Copy)]
struct PrevField {
    frame_num: u32,
    bottom: bool,
    reference: bool,
    /// The previous picture was a first field (not yet paired).
    open: bool,
}

/// The access unit assembler.
#[derive(Debug, Default)]
pub struct Assembler {
    params: ParameterSets,
    cur: Builder,
    poc: PocState,
    prev_field: Option<PrevField>,
    next_index: u64,
    rbsp: Vec<u8>,
}

/// The largest number of NAL units kept in one access unit. A picture has at most one slice
/// per macroblock (139 264 at level 6.2); beyond this bound the access unit is closed and
/// the rest begins a new one, which the verifier reports.
pub const MAX_NALS_PER_AU: usize = 8192;

impl Assembler {
    /// A new assembler with no parameter sets.
    pub fn new() -> Self {
        Self::default()
    }

    /// The parameter sets received so far.
    pub fn parameter_sets(&self) -> &ParameterSets {
        &self.params
    }

    /// Adds parameter sets received out of band (an AVCDecoderConfigurationRecord). They are
    /// stored but not added to any access unit.
    pub fn add_out_of_band(&mut self, nal: &Nal) -> Result<(), ParseError> {
        nal.rbsp_into(&mut self.rbsp)?;
        match nal.nal_type() {
            NalType::SPS => self.params.put_sps(&self.rbsp).map(|_| ()),
            NalType::PPS => self.params.put_pps(&self.rbsp).map(|_| ()),
            _ => Ok(()),
        }
    }

    /// Adds the next NAL unit in decoding order. Returns the previous access unit when this
    /// NAL unit begins a new one.
    pub fn push(&mut self, nal: Nal) -> Option<AccessUnit> {
        let t = nal.nal_type();
        let mut out = None;
        let after_vcl = self.cur.first_vcl.is_some();
        let starts_new = match t {
            NalType::AUD | NalType::SPS | NalType::PPS | NalType::SEI => after_vcl,
            NalType(14..=18) => after_vcl,
            _ => false,
        } || self.cur.end_of_stream
            || self.cur.nals.len() >= MAX_NALS_PER_AU;
        if starts_new && !self.cur.nals.is_empty() {
            out = self.finish_current();
        }
        let idx = self.cur.nals.len();
        match t {
            NalType::AUD => {
                if idx != 0 {
                    self.cur.order.push(OrderViolation::AudNotFirst);
                }
                if self.cur.aud.is_some() {
                    self.cur.order.push(OrderViolation::MultipleAud);
                }
                match self.rbsp_of(&nal).and_then(|r| parse_aud(&r)) {
                    Ok(v) => self.cur.aud = Some(v),
                    Err(e) => self.problem(idx, t, e),
                }
            }
            NalType::SPS => match self.rbsp_of(&nal) {
                Ok(r) => match self.params.put_sps(&r) {
                    Ok((id, changed)) => self.cur.sps_sent.push(ParamSetUpdate {
                        id,
                        nal_index: idx,
                        changed,
                    }),
                    Err(e) => self.problem(idx, t, e),
                },
                Err(e) => self.problem(idx, t, e),
            },
            NalType::PPS => match self.rbsp_of(&nal) {
                Ok(r) => match self.params.put_pps(&r) {
                    Ok((id, changed)) => self.cur.pps_sent.push(ParamSetUpdate {
                        id,
                        nal_index: idx,
                        changed,
                    }),
                    Err(e) => self.problem(idx, t, e),
                },
                Err(e) => self.problem(idx, t, e),
            },
            NalType::SEI => {}
            NalType::SLICE | NalType::IDR => {
                let parsed = self.parse_slice(&nal);
                match parsed {
                    Ok(s) => {
                        if s.slice.redundant_pic_cnt > 0 {
                            if self.cur.first.is_none() {
                                self.cur.order.push(OrderViolation::RedundantBeforePrimary);
                            }
                            self.cur.redundant_slices += 1;
                        } else {
                            let new_pic = match &self.cur.first {
                                Some(f) => first_vcl_of_new_picture(f, &s),
                                None => self.cur.first_unparsed && s.slice.first_mb_in_slice == 0,
                            };
                            if new_pic {
                                out = out.or(self.finish_current());
                            }
                            self.add_slice(idx_now(&self.cur), s);
                        }
                    }
                    Err(e) => {
                        // Fall back on first_mb_in_slice for the boundary.
                        let first_mb = self
                            .rbsp_of(&nal)
                            .ok()
                            .and_then(|r| SliceHeader::peek(&r).ok())
                            .map(|p| p.0);
                        if self.cur.first_vcl.is_some() && first_mb == Some(0) {
                            out = out.or(self.finish_current());
                        }
                        if self.cur.first_vcl.is_none() {
                            self.cur.first_unparsed = true;
                        }
                        let i = idx_now(&self.cur);
                        self.problem(i, t, e);
                        self.cur.slice_count += 1;
                    }
                }
                if self.cur.first_vcl.is_none() {
                    self.cur.first_vcl = Some(idx_now(&self.cur));
                }
                if self.cur.end_of_sequence {
                    self.cur
                        .order
                        .push(OrderViolation::EndOfSequenceBeforePicture);
                }
            }
            NalType::PARTITION_A | NalType::PARTITION_B | NalType::PARTITION_C => {
                if self.cur.first_vcl.is_none() {
                    self.cur.first_vcl = Some(idx);
                }
            }
            NalType::END_OF_SEQUENCE => self.cur.end_of_sequence = true,
            NalType::END_OF_STREAM => self.cur.end_of_stream = true,
            _ => {
                if self.cur.first_vcl.is_none() && (t.0 == 0 || t.0 == 12 || t.0 >= 20) {
                    self.cur.order.push(OrderViolation::BeforeFirstSlice(t));
                }
            }
        }
        if nal.header.forbidden_zero_bit {
            let i = idx_now(&self.cur);
            self.problem(i, t, ParseError::ForbiddenZeroBit);
        }
        if self.cur.end_of_stream && t != NalType::END_OF_STREAM {
            self.cur.order.push(OrderViolation::EndOfStreamNotLast);
        }
        self.cur.nals.push(nal);
        out
    }

    /// Ends the stream: returns the last access unit, if any NAL units are pending.
    pub fn finish(&mut self) -> Option<AccessUnit> {
        self.finish_current()
    }

    fn rbsp_of(&mut self, nal: &Nal) -> Result<Vec<u8>, ParseError> {
        nal.rbsp_into(&mut self.rbsp)?;
        Ok(self.rbsp.clone())
    }

    fn problem(&mut self, nal_index: usize, nal_type: NalType, error: ParseError) {
        if self.cur.problems.len() < 64 {
            self.cur.problems.push(NalProblem {
                nal_index,
                nal_type,
                error,
            });
        }
    }

    fn parse_slice(&mut self, nal: &Nal) -> Result<ParsedSlice, ParseError> {
        nal.rbsp_into(&mut self.rbsp)?;
        let (_, _, pps_id) = SliceHeader::peek(&self.rbsp)?;
        let (sps, pps) = self.params.for_slice(pps_id)?;
        let slice = SliceHeader::parse(&self.rbsp, nal.header, &sps, &pps)?;
        Ok(ParsedSlice {
            header: nal.header,
            slice,
            sps,
            pps,
        })
    }

    fn add_slice(&mut self, _idx: usize, s: ParsedSlice) {
        let c = &mut self.cur;
        c.slice_types.add(s.slice.kind());
        c.slice_count += 1;
        if c.first_mbs.len() < 4096 {
            c.first_mbs.push(s.slice.first_mb_in_slice);
        }
        if s.slice
            .dec_ref_pic_marking
            .as_ref()
            .is_some_and(DecRefPicMarking::has_mmco5)
        {
            c.mmco5 = true;
        }
        if c.first.is_none() {
            c.first = Some(s);
        }
    }

    fn finish_current(&mut self) -> Option<AccessUnit> {
        let b = std::mem::take(&mut self.cur);
        if b.nals.is_empty() {
            return None;
        }
        let index = self.next_index;
        self.next_index += 1;
        let (sps, pps) = match &b.first {
            Some(f) => (Some(f.sps.clone()), Some(f.pps.clone())),
            None => (None, None),
        };
        let mut problems = b.problems;
        let mut order = b.order;
        let picture = b.first.as_ref().map(|f| {
            let s = &f.slice;
            let idr = f.header.nal_unit_type == NalType::IDR;
            let structure = if s.field_pic {
                if s.bottom_field {
                    PictureStructure::BottomField
                } else {
                    PictureStructure::TopField
                }
            } else if f.sps.mb_adaptive_frame_field {
                PictureStructure::MbaffFrame
            } else {
                PictureStructure::Frame
            };
            let poc = self.poc.decode(
                &f.sps,
                &PicInfo {
                    idr,
                    nal_ref_idc: f.header.nal_ref_idc,
                    mmco5: b.mmco5,
                    slice: s,
                },
            );
            let reference = f.header.nal_ref_idc != 0;
            let second_field = s.field_pic
                && self.prev_field.is_some_and(|p| {
                    p.open
                        && p.frame_num == s.frame_num
                        && p.bottom != s.bottom_field
                        && p.reference == reference
                        && !idr
                        && !b.mmco5
                });
            self.prev_field = if s.field_pic {
                Some(PrevField {
                    frame_num: s.frame_num,
                    bottom: s.bottom_field,
                    reference,
                    open: !second_field,
                })
            } else {
                None
            };
            let no_output_of_prior_pics = matches!(
                s.dec_ref_pic_marking,
                Some(DecRefPicMarking::Idr {
                    no_output_of_prior_pics: true,
                    ..
                })
            );
            PictureFacts {
                idr,
                nal_ref_idc: f.header.nal_ref_idc,
                structure,
                slice_types: b.slice_types,
                slice_count: b.slice_count,
                redundant_slices: b.redundant_slices,
                first_mbs: b.first_mbs.clone(),
                frame_num: s.frame_num,
                idr_pic_id: s.idr_pic_id,
                poc,
                mmco5: b.mmco5,
                no_output_of_prior_pics,
                second_field,
                first_slice: s.clone(),
            }
        });
        if picture.is_none() {
            self.prev_field = None;
        }
        let sei = self.sei_facts(
            &b.nals,
            b.first_vcl,
            sps.as_deref(),
            &mut problems,
            &mut order,
        );
        Some(AccessUnit {
            index,
            nals: b.nals,
            picture,
            sps,
            pps,
            aud: b.aud,
            sps_sent: b.sps_sent,
            pps_sent: b.pps_sent,
            sei,
            end_of_sequence: b.end_of_sequence,
            end_of_stream: b.end_of_stream,
            order_violations: order,
            problems,
        })
    }

    fn sei_facts(
        &mut self,
        nals: &[Nal],
        first_vcl: Option<usize>,
        active: Option<&Sps>,
        problems: &mut Vec<NalProblem>,
        order: &mut Vec<OrderViolation>,
    ) -> SeiFacts {
        let mut f = SeiFacts::default();
        let mut first_sei_nal = true;
        for (i, nal) in nals.iter().enumerate() {
            if nal.nal_type() != NalType::SEI {
                continue;
            }
            if first_vcl.is_some_and(|v| i > v) {
                order.push(OrderViolation::SeiAfterPicture);
            }
            let msgs: Result<Vec<SeiMessage>, ParseError> = nal
                .rbsp_into(&mut self.rbsp)
                .and_then(|()| split_sei(&self.rbsp));
            let msgs = match msgs {
                Ok(m) => m,
                Err(e) => {
                    if problems.len() < 64 {
                        problems.push(NalProblem {
                            nal_index: i,
                            nal_type: NalType::SEI,
                            error: e,
                        });
                    }
                    first_sei_nal = false;
                    continue;
                }
            };
            for (k, m) in msgs.iter().enumerate() {
                if f.messages.len() < 256 {
                    f.messages.push((i, m.payload_type));
                }
                let mut err = None;
                match m.payload_type {
                    BUFFERING_PERIOD => {
                        f.buffering_period_count += 1;
                        if !(first_sei_nal && k == 0) {
                            order.push(OrderViolation::BufferingPeriodNotFirst);
                        }
                        match BufferingPeriod::parse(&m.payload, |id| {
                            self.params.sps(id).map(|s| s.as_ref())
                        }) {
                            Ok(bp) => f.buffering_period = f.buffering_period.take().or(Some(bp)),
                            Err(e) => err = Some(e),
                        }
                    }
                    PIC_TIMING => {
                        f.pic_timing_count += 1;
                        if let Some(sps) = active {
                            match PicTiming::parse(&m.payload, sps) {
                                Ok(pt) => f.pic_timing = f.pic_timing.or(Some(pt)),
                                Err(e) => err = Some(e),
                            }
                        }
                    }
                    PAN_SCAN_RECT => f.pan_scan = true,
                    RECOVERY_POINT => match RecoveryPoint::parse(&m.payload) {
                        Ok(rp) => f.recovery_point = f.recovery_point.or(Some(rp)),
                        Err(e) => err = Some(e),
                    },
                    USER_DATA_REGISTERED => match T35::parse(&m.payload) {
                        Ok(t) => {
                            if f.t35.len() < 16 {
                                f.t35.push(t);
                            }
                        }
                        Err(e) => err = Some(e),
                    },
                    _ => {}
                }
                if let Some(e) = err
                    && problems.len() < 64
                {
                    problems.push(NalProblem {
                        nal_index: i,
                        nal_type: NalType::SEI,
                        error: e,
                    });
                }
            }
            first_sei_nal = false;
        }
        f
    }
}

fn idx_now(b: &Builder) -> usize {
    b.nals.len()
}

/// access_unit_delimiter_rbsp() (§7.3.2.4).
fn parse_aud(rbsp: &[u8]) -> Result<u8, ParseError> {
    let mut r = crate::bits::BitReader::new(rbsp);
    let t = r.u(3, "primary_pic_type")? as u8;
    r.trailing_bits("access_unit_delimiter_rbsp")?;
    Ok(t)
}

/// §7.4.1.2.4: does slice `b` begin a new primary coded picture after slice `a`?
fn first_vcl_of_new_picture(a: &ParsedSlice, b: &ParsedSlice) -> bool {
    let (sa, sb) = (&a.slice, &b.slice);
    let idr_a = a.header.nal_unit_type == NalType::IDR;
    let idr_b = b.header.nal_unit_type == NalType::IDR;
    let poc0 = |s: &ParsedSlice| matches!(s.sps.poc, crate::sps::PocType::Type0 { .. });
    let poc1 = |s: &ParsedSlice| matches!(s.sps.poc, crate::sps::PocType::Type1 { .. });
    sa.frame_num != sb.frame_num
        || sa.pps_id != sb.pps_id
        || sa.field_pic != sb.field_pic
        || (sa.field_pic && sb.field_pic && sa.bottom_field != sb.bottom_field)
        || ((a.header.nal_ref_idc == 0) != (b.header.nal_ref_idc == 0))
        || (poc0(a)
            && poc0(b)
            && (sa.pic_order_cnt_lsb != sb.pic_order_cnt_lsb
                || sa.delta_pic_order_cnt_bottom != sb.delta_pic_order_cnt_bottom))
        || (poc1(a) && poc1(b) && sa.delta_pic_order_cnt != sb.delta_pic_order_cnt)
        || idr_a != idr_b
        || (idr_a && idr_b && sa.idr_pic_id != sb.idr_pic_id)
}
