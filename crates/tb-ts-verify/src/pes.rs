//! PES packets (H.222.0 §2.4.3.6, §2.4.3.7, p.33-41), the per-stream buffer model, and the
//! rules that join the transport layer to the elementary stream: random access and priority
//! flags (H.222.0 §2.4.3.5; SCTE 128-2 §6.4.2), AVC access units (H.222.0 §2.14; SCTE 128-2
//! §6.4, §6.5) and E-AC-3 access units (A/52 Annex G §G3.3).

use crate::avc::{self, Avc, AvcAu, Sps};
use crate::eac3::{Eac3, Eac3Au, Eac3Header};
use crate::es::{Ac3, EsEvent, M2v};
use crate::psi::{EsDesc, Kind};
use crate::psip::Eac3Details;
use crate::report::Sink;
use crate::rules::Rule;
use crate::time::{Repeat, SYSTEM_CLOCK, TimeBase, pcr_diff, ts_diff};
use crate::tstd::{self, EsModel, EsParams};

/// The E-AC-3 stream_info_details of a channel's primary and alternate
/// component_list_descriptors, when they have them.
pub(crate) type ClistEac3 = [Option<Eac3Details>; 2];

/// Limits of the PTS repetition check.
pub(crate) static PTS_LIMITS: [(f64, Rule); 1] = [(0.7, Rule::PtsRepetition)];

/// random_access_indicator and elementary_stream_priority_indicator in the adaptation field's
/// flags byte (H.222.0 Table 2-6).
pub(crate) const AF_RAI: u8 = 0x40;
pub(crate) const AF_ESPI: u8 = 0x20;

/// EQAM-VIDEO-DRY: how long before the largest decoding time already sent on a video PID the
/// next PES must begin to arrive, s. The modulator of this plant drops the whole carrier when
/// it arrives after that time (SPEC §10.5, measured: about 0 of slack for a stream at its
/// cap). 50 ms: the server keeps 66.7 ms by construction, and a PES that comes within 50 ms
/// of the edge is one picture from a drop.
pub(crate) const DRY_MARGIN_S: f64 = 0.050;

/// EQAM-VIDEO-DRY: a PES whose first packet comes within this of the last packet of the PES
/// before it follows that one back to back (it could not have begun earlier), s.
const BACK_TO_BACK_S: f64 = 0.001;

/// A parsed PES header.
#[derive(Debug, Clone, Copy, Default)]
struct PesHdr {
    stream_id: u8,
    length: u16,
    align: bool,
    pts: Option<u64>,
    dts: Option<u64>,
}

/// Bytes of the header: 6 for streams without the optional header, else 9 +
/// PES_header_data_length; `None` while fewer bytes than that are known.
fn header_len(h: &[u8]) -> Option<usize> {
    let id = *h.get(3)?;
    if matches!(id, 0xBC | 0xBE | 0xBF | 0xF0 | 0xF1 | 0xFF | 0xF2 | 0xF8) {
        return Some(6);
    }
    Some(9 + usize::from(*h.get(8)?))
}

fn timestamp(b: &[u8], prefix: u8, what: &str, pid: u16, sink: &mut Sink) -> u64 {
    if b[0] >> 4 != prefix || b[0] & 1 == 0 || b[2] & 1 == 0 || b[4] & 1 == 0 {
        sink.emit(Rule::PesTsMarker, Some(pid), || {
            format!(
                "{what}: prefix {:04b} (shall be {prefix:04b}) or a marker bit 0",
                b[0] >> 4
            )
        });
    }
    (u64::from((b[0] >> 1) & 7) << 30)
        | (u64::from(b[1]) << 22)
        | (u64::from(b[2] >> 1) << 15)
        | (u64::from(b[3]) << 7)
        | u64::from(b[4] >> 1)
}

/// Parses a complete PES header and makes its checks.
fn parse_header(h: &[u8], kind: Kind, stream_type: u8, pid: u16, sink: &mut Sink) -> PesHdr {
    let p = Some(pid);
    let mut r = PesHdr {
        stream_id: h[3],
        length: u16::from_be_bytes([h[4], h[5]]),
        ..PesHdr::default()
    };
    let id = r.stream_id;
    let ok_id = match kind {
        Kind::Mpeg2Video | Kind::Avc => (0xE0..=0xEF).contains(&id),
        Kind::Ac3 | Kind::Eac3 => id == 0xBD,
        _ => true,
    };
    if !ok_id {
        sink.emit(Rule::PesStreamId, p, || {
            format!("stream_id 0x{id:02X} for stream_type 0x{stream_type:02X}")
        });
    }
    if r.length == 0 && !kind.is_video() {
        sink.emit(Rule::PesLengthZero, p, || {
            format!("PES_packet_length 0 on a {} stream", kind.name())
        });
    }
    if r.length != 0 && stream_type == 0x02 {
        sink.emit(Rule::PesLengthVideo, p, || {
            format!("MPEG-2 video PES_packet_length {} (shall be 0)", r.length)
        });
    }
    if h.len() < 9 {
        return r;
    }
    if h[6] >> 6 != 2 {
        sink.emit(Rule::PesHeader, p, || {
            format!(
                "PES header byte 6 starts with {:02b} (shall be 10)",
                h[6] >> 6
            )
        });
        return r;
    }
    let scrambling = (h[6] >> 4) & 3;
    r.align = h[6] & 0x04 != 0;
    let flags = h[7];
    let pts_dts = flags >> 6;
    let escr = flags & 0x20 != 0;
    let es_rate = flags & 0x10 != 0;
    let trick = flags & 0x08 != 0;
    let add_copy = flags & 0x04 != 0;
    let crc = flags & 0x02 != 0;
    let ext = flags & 0x01 != 0;
    let hdl = usize::from(h[8]);
    let opt = &h[9..];
    if pts_dts == 1 {
        sink.emit(Rule::PesHeader, p, || {
            "PTS_DTS_flags 01 is forbidden".into()
        });
    }
    let mut need = match pts_dts {
        2 => 5,
        3 => 10,
        _ => 0,
    };
    need += usize::from(escr) * 6
        + usize::from(es_rate) * 3
        + usize::from(trick)
        + usize::from(add_copy)
        + usize::from(crc) * 2;
    let mut ext_flags = 0u8;
    if ext {
        if let Some(&ef) = opt.get(need) {
            ext_flags = ef;
            need += 1;
            if ef & 0x80 != 0 {
                need += 16;
            }
            if ef & 0x40 != 0 {
                need += 1 + usize::from(opt.get(need).copied().unwrap_or(0));
            }
            if ef & 0x20 != 0 {
                need += 2;
            }
            if ef & 0x10 != 0 {
                need += 2;
            }
            if ef & 0x01 != 0 {
                need += 1 + usize::from(opt.get(need).copied().unwrap_or(0) & 0x7F);
            }
        } else {
            need += 1;
        }
    }
    if need > hdl {
        sink.emit(Rule::PesHeader, p, || {
            format!("PES_header_data_length {hdl} is shorter than the {need} bytes of the flagged fields")
        });
        return r;
    }
    if pts_dts >= 2 {
        let pts = timestamp(
            &opt[0..5],
            if pts_dts == 3 { 3 } else { 2 },
            "PTS",
            pid,
            sink,
        );
        r.pts = Some(pts);
        if pts_dts == 3 {
            let dts = timestamp(&opt[5..10], 1, "DTS", pid, sink);
            r.dts = Some(dts);
            let d = ts_diff(pts, dts);
            if d == 0 {
                sink.emit(Rule::PesDtsRedundant, p, || {
                    format!("DTS equals PTS ({pts})")
                });
            } else if d < 0 {
                sink.emit(Rule::PesDtsOrder, p, || {
                    format!("DTS {dts} is {} ticks after PTS {pts}", -d)
                });
            }
        }
    }
    if kind.is_video() || kind.is_audio() {
        let mut bad = Vec::new();
        if scrambling != 0 {
            bad.push("PES_scrambling_control");
        }
        if escr {
            bad.push("ESCR_flag");
        }
        if es_rate {
            bad.push("ES_rate_flag");
        }
        if crc {
            bad.push("PES_CRC_flag");
        }
        if ext_flags & 0x80 != 0 {
            bad.push("PES_private_data_flag");
        }
        if ext_flags & 0x40 != 0 {
            bad.push("pack_header_field_flag");
        }
        if ext_flags & 0x20 != 0 {
            bad.push("program_packet_sequence_counter_flag");
        }
        if ext_flags & 0x10 != 0 {
            bad.push("P-STD_buffer_flag");
        }
        if !bad.is_empty() {
            sink.emit(Rule::PesFlags, p, || format!("set: {}", bad.join(", ")));
        }
    }
    if stream_type == 0x02 {
        if r.pts.is_none() {
            sink.emit(Rule::PesVideoPts, p, || {
                "MPEG-2 video PES header without PTS".into()
            });
        }
        if !r.align {
            sink.emit(Rule::PesVideoAlign, p, || {
                "MPEG-2 video PES with data_alignment_indicator 0".into()
            });
        }
    }
    if stream_type == 0x1B && r.pts.is_none() {
        sink.emit(Rule::PesAvcPts, p, || {
            "AVC video PES header without PTS".into()
        });
    }
    r
}

/// Everything the PES layer needs from the packet and the program.
pub(crate) struct PktCtx<'a> {
    pub(crate) sink: &'a mut Sink,
    pub(crate) tb: &'a TimeBase,
    /// The program's clock: stream time of its latest PCR and that PCR.
    pub(crate) clock: Option<(f64, u64)>,
    /// Arrival of the packet's first and last byte, when the time base is known.
    pub(crate) arrival: Option<(f64, f64)>,
    pub(crate) packet_pos: u64,
    pub(crate) model: bool,
    /// The flags byte of the packet's adaptation field (0 without one).
    pub(crate) af_flags: u8,
}

/// A packet of an AVC PES packet, kept for the flag rules: the elementary-stream bytes its
/// payload carries and its flags.
#[derive(Debug, Clone, Copy)]
struct PktRec {
    /// Packets of the PES before it.
    index: u32,
    start: u64,
    end: u64,
    espi: bool,
}

/// Packets kept per PES for the flag rules (the first two and every flagged one).
const MAX_RECS: usize = 64;

/// State of one PES elementary stream.
#[derive(Debug, Clone)]
pub(crate) struct EsState {
    pub(crate) program: u16,
    pub(crate) stream_type: u8,
    pub(crate) kind: Kind,
    pid: u16,
    in_pes: bool,
    hdr: Vec<u8>,
    hdr_done: bool,
    declared: Option<usize>,
    received: usize,
    cur: PesHdr,
    au_in_pes: u32,
    payload_seen: usize,
    first4: Vec<u8>,
    m2v: M2v,
    avc: Avc,
    pub(crate) ac3: Ac3,
    eac3: Eac3,
    es_off: u64,
    pub(crate) pts_rep: Repeat,
    /// The last three bytes of the elementary stream (a start code across two packets).
    es_tail: [u8; 3],
    model: Option<EsModel>,
    params: Option<EsParams>,
    lead_pending: bool,
    last_au_time: Option<f64>,
    last_field: bool,
    /// What the PMT says about the stream: the PMT valid when the packet being read arrived.
    pub(crate) desc: EsDesc,
    /// What newer PMTs say, with the time each becomes valid (its last byte has left Bsys,
    /// H.222.0 §2.4.4, p.46): the stream's bytes that arrive from then on are judged by it.
    pub(crate) next_desc: std::collections::VecDeque<(f64, EsDesc)>,
    ac3_compared: Option<(crate::es::Ac3Header, EsDesc)>,
    eac3_compared: Option<(Eac3Header, EsDesc)>,
    eac3_checked: Option<Eac3Header>,
    eac3_au_checked: Option<(Eac3Au, EsDesc, Option<u8>, ClistEac3)>,
    /// The descriptor valid when the E-AC-3 access unit in progress began: the one it is
    /// judged by.
    eac3_au_desc: EsDesc,
    /// The service_type of the program's virtual channel, once a VCT has said it: it decides
    /// which E-AC-3 substreams are allowed (A/53-6 §7.1, §7.2).
    pub(crate) service_type: Option<u8>,
    /// The E-AC-3 stream_info_details of the channel's component_list_descriptors (A/53-6
    /// §7.2.9), each access unit is judged against on service_type 0x07.
    pub(crate) clist_eac3: ClistEac3,
    avc_checked: Option<(Sps, EsDesc)>,
    ev: Vec<EsEvent>,
    seq_noted: bool,
    pub(crate) pes_count: u64,
    /// random_access_indicator seen; it applies to the next PES that starts.
    rai_pending: bool,
    /// The PES in progress began after random_access_indicator.
    cur_rai: bool,
    /// AVC: packets of the PES in progress, and how many there were.
    recs: Vec<PktRec>,
    pkts_in_pes: u32,
    /// AVC: access unit delimiters in the PES in progress.
    auds_in_pes: u32,
    /// AVC: the decoding time of the last random access point, and of the last PES.
    last_srap: Option<u64>,
    last_ts: Option<u64>,
    /// AVC: the decoding-time step between pictures, 90 kHz ticks.
    picture_step: Option<u64>,
    level_noted: bool,
    /// Audio: the PTS of the last PES with a frame at its start, and the access units begun
    /// since (included).
    audio_clock: Option<(u64, u32)>,
    /// Video (EQAM-VIDEO-DRY): the largest decoding time of the PES started so far (stream
    /// time), the arrival of the last byte of the PES before the one in progress, and of the
    /// last packet with payload.
    dry_dts: Option<f64>,
    pes_start_prev_end: Option<f64>,
    pes_first: Option<f64>,
    payload_end: Option<f64>,
}

impl EsState {
    pub(crate) fn new(program: u16, stream_type: u8, pid: u16) -> Self {
        let kind = Kind::of(stream_type);
        Self {
            program,
            stream_type,
            kind,
            pid,
            in_pes: false,
            hdr: Vec::new(),
            hdr_done: false,
            declared: None,
            received: 0,
            cur: PesHdr::default(),
            au_in_pes: 0,
            payload_seen: 0,
            first4: Vec::new(),
            m2v: M2v::default(),
            avc: Avc::default(),
            ac3: Ac3::default(),
            eac3: Eac3::default(),
            es_off: 0,
            pts_rep: Repeat::new(format!("PTS on PID 0x{pid:04X}"), pid, &PTS_LIMITS),
            es_tail: [0xFF; 3],
            model: None,
            params: tb_only_params(kind),
            lead_pending: false,
            last_au_time: None,
            last_field: false,
            desc: EsDesc::default(),
            next_desc: std::collections::VecDeque::new(),
            ac3_compared: None,
            eac3_compared: None,
            eac3_checked: None,
            eac3_au_checked: None,
            eac3_au_desc: EsDesc::default(),
            service_type: None,
            clist_eac3: [None; 2],
            avc_checked: None,
            ev: Vec::new(),
            seq_noted: false,
            pes_count: 0,
            rai_pending: false,
            cur_rai: false,
            recs: Vec::new(),
            pkts_in_pes: 0,
            auds_in_pes: 0,
            last_srap: None,
            last_ts: None,
            picture_step: None,
            level_noted: false,
            audio_clock: None,
            dry_dts: None,
            pes_start_prev_end: None,
            pes_first: None,
            payload_end: None,
        }
    }

    /// After lost packets or a loss of sync: drop the PES in progress and the buffer model.
    pub(crate) fn reset(&mut self) {
        self.in_pes = false;
        self.model = None;
        self.last_au_time = None;
        self.ac3.resync();
        self.eac3.resync();
        self.m2v.reset_scan();
        self.avc.reset_scan();
        self.rai_pending = false;
        self.cur_rai = false;
        self.recs.clear();
        self.audio_clock = None;
        self.last_ts = None;
        self.last_srap = None;
    }

    pub(crate) fn tstd_stats(&self, out: &mut Vec<crate::report::BufferStats>) {
        if let Some(m) = &self.model {
            m.stats(out);
        }
    }

    /// Judges the E-AC-3 access unit still open at the end of the input: its end is known
    /// only when the next one starts, so the framer holds it. It is judged when its frames
    /// are complete.
    pub(crate) fn finish_audio(&mut self, sink: &mut Sink) {
        if self.kind == Kind::Eac3
            && let Some(au) = self.eac3.finish()
        {
            self.judge_eac3_au(au, sink);
        }
    }

    /// Checks one whole E-AC-3 access unit (skipping a repeat of the last one judged): by the
    /// descriptor valid at its start, the service type and the channel's stream_info_details.
    fn judge_eac3_au(&mut self, au: Eac3Au, sink: &mut Sink) {
        let desc = self.eac3_au_desc;
        let key = (au, desc, self.service_type, self.clist_eac3);
        if self.eac3_au_checked == Some(key) {
            return;
        }
        self.eac3_au_checked = Some(key);
        check_eac3_au(au, desc, self.service_type, self.pid, sink);
        if self.service_type == Some(0x07) {
            check_clist_eac3(au, self.clist_eac3, self.pid, sink);
        }
    }

    /// Runs the model to the end of the stream.
    pub(crate) fn finish(&mut self, t: f64, sink: &mut Sink) {
        if let Some(m) = &mut self.model {
            m.finish(t, sink);
        }
    }

    /// One packet of the PID. `payload` is `None` for packets that carry no payload or
    /// are duplicates (they still enter the transport buffer).
    pub(crate) fn packet(&mut self, payload: Option<&[u8]>, pusi: bool, ctx: &mut PktCtx<'_>) {
        // A PMT applies to the data that arrives once it is valid (H.222.0 §2.4.4, p.46).
        if let Some((t0, _)) = ctx.arrival {
            while let Some(&(at, d)) = self.next_desc.front() {
                if at > t0 {
                    break;
                }
                self.desc = d;
                self.next_desc.pop_front();
            }
        }
        if ctx.af_flags & AF_RAI != 0 {
            self.rai_pending = true;
        }
        let mut units = 0.0;
        match payload {
            Some(data) => {
                if pusi {
                    self.pes_start_prev_end = self.payload_end;
                    self.pes_first = ctx.arrival.map(|a| a.0);
                }
                units = self.payload(data, pusi, ctx);
                if let Some((_, t1)) = ctx.arrival {
                    self.payload_end = Some(t1);
                }
            }
            None if ctx.af_flags & AF_ESPI != 0 && (self.kind.is_video()) => {
                ctx.sink.emit(Rule::TsEspi, Some(self.pid), || {
                    "elementary_stream_priority_indicator on a packet without payload".into()
                });
            }
            None => {}
        }
        if let (Some(m), Some((t0, t1))) = (&mut self.model, ctx.arrival) {
            m.packet(t0, t1, units, ctx.sink);
        }
    }

    fn end_pes(&mut self, ctx: &mut PktCtx<'_>) {
        if !self.in_pes {
            return;
        }
        self.in_pes = false;
        let p = Some(self.pid);
        let sink = &mut *ctx.sink;
        if let Some(d) = self.declared
            && self.received != d
        {
            let got = self.received;
            sink.emit(Rule::PesLength, p, || {
                format!("PES_packet_length {d} but {got} bytes follow it before the next PES")
            });
        }
        if !self.hdr_done {
            return;
        }
        let starts_nal = self.first4.len() >= 3
            && (self.first4[..3] == [0, 0, 1] || self.first4 == [0, 0, 0, 1]);
        let no_au = match self.kind {
            Kind::Mpeg2Video | Kind::Ac3 => self.au_in_pes == 0,
            Kind::Eac3 => self.au_in_pes == 0 && self.eac3.frames > 0,
            Kind::Avc => self.payload_seen > 0 && self.auds_in_pes == 0 && !starts_nal,
            _ => false,
        };
        if self.cur.pts.is_some() && no_au {
            sink.emit(Rule::PesPtsNoAu, p, || {
                format!(
                    "PES with a PTS in which no {} begins",
                    match self.kind {
                        Kind::Ac3 | Kind::Eac3 => "syncframe",
                        Kind::Avc => "access unit",
                        _ => "picture",
                    }
                )
            });
        }
        if self.kind == Kind::Avc && self.payload_seen > 0 {
            if !starts_nal {
                let f = self.first4.clone();
                sink.emit(Rule::PesAvcAu, p, || {
                    format!("AVC PES payload begins {f:02X?}, not with an access unit")
                });
            }
            if self.auds_in_pes > 1 {
                let n = self.auds_in_pes;
                sink.emit(Rule::PesAvcAu, p, || {
                    format!("{n} access unit delimiters in one AVC PES packet")
                });
            }
        }
        if self.kind == Kind::Eac3 && self.eac3.frames > 0 && self.eac3.mid_au() {
            sink.emit(Rule::PesEac3Au, p, || {
                "an E-AC-3 PES packet ends inside an access unit".into()
            });
        }
    }

    /// Checks the AVC access units that have ended.
    fn take_aus(&mut self, ctx: &mut PktCtx<'_>) {
        while let Some(au) = self.avc.done.pop_front() {
            self.avc_au(&au, ctx);
        }
    }

    fn payload(&mut self, data: &[u8], pusi: bool, ctx: &mut PktCtx<'_>) -> f64 {
        let pid = self.pid;
        let mut rest = data;
        let mut header_units = 0usize;
        let audio_units = matches!(self.kind, Kind::Ac3 | Kind::Eac3);
        if pusi {
            self.end_pes(ctx);
            if self.kind == Kind::Avc {
                self.avc.pes_start(self.es_off);
                self.take_aus(ctx);
            }
            if rest.len() < 3 || rest[..3] != [0, 0, 1] {
                ctx.sink.emit(Rule::PesStart, Some(pid), || {
                    format!(
                        "payload starts {:02X?} instead of a packet start code",
                        &rest[..rest.len().min(4)]
                    )
                });
                // The access units of the lost PES are not counted.
                self.audio_clock = None;
                return 0.0;
            }
            self.in_pes = true;
            self.hdr.clear();
            self.hdr_done = false;
            self.declared = None;
            self.received = 0;
            self.cur = PesHdr::default();
            self.au_in_pes = 0;
            self.payload_seen = 0;
            self.first4.clear();
            self.pes_count += 1;
            self.cur_rai = std::mem::take(&mut self.rai_pending);
            self.recs.clear();
            self.pkts_in_pes = 0;
            self.auds_in_pes = 0;
        } else if !self.in_pes {
            return 0.0;
        }
        if !self.hdr_done {
            // Collect the header (usually all in the first packet).
            loop {
                let want = match header_len(&self.hdr) {
                    Some(n) => n,
                    None if self.hdr.len() < 6 => 6,
                    None => 9,
                };
                if self.hdr.len() >= want {
                    break;
                }
                let take = (want - self.hdr.len()).min(rest.len());
                if take == 0 {
                    break;
                }
                self.hdr.extend_from_slice(&rest[..take]);
                header_units += take;
                rest = &rest[take..];
            }
            let complete = header_len(&self.hdr).is_some_and(|n| self.hdr.len() >= n);
            if !complete {
                return if self.model.is_some() && audio_units {
                    header_units as f64
                } else {
                    0.0
                };
            }
            self.hdr_done = true;
            let hdr = std::mem::take(&mut self.hdr);
            self.cur = parse_header(&hdr, self.kind, self.stream_type, pid, ctx.sink);
            self.dry_check(ctx);
            self.received = hdr.len() - 6;
            if self.cur.length != 0 {
                self.declared = Some(usize::from(self.cur.length));
            }
            if self.cur.pts.is_some() && (self.kind.is_video() || self.kind.is_audio()) {
                self.pts_rep.occur(ctx.packet_pos, ctx.tb, ctx.sink);
            }
            if self.kind == Kind::Ac3
                && self.cur.align
                && self.ac3.frames > 0
                && self.ac3.misaligned()
            {
                ctx.sink.emit(Rule::EsAc3Sync, Some(pid), || {
                    "PES with data_alignment_indicator 1 does not begin with an AC-3 syncframe"
                        .into()
                });
            }
            if self.kind == Kind::Eac3 && self.eac3.frames > 0 && self.eac3.mid_au() {
                ctx.sink.emit(Rule::PesEac3Au, Some(pid), || {
                    "an E-AC-3 PES packet begins inside an access unit".into()
                });
            }
            if self.kind == Kind::Avc
                && let Some(t) = self.cur.dts.or(self.cur.pts)
            {
                if let Some(last) = self.last_ts {
                    let d = ts_diff(t, last);
                    if d > 0 && d < 90_000 {
                        self.picture_step = Some(d as u64);
                    }
                }
                self.last_ts = Some(t);
            }
            self.maybe_start_model(ctx);
            self.hdr = hdr;
        }
        // Payload bytes of this PES in this packet.
        let allowed = match self.declared {
            Some(d) => d.saturating_sub(self.received).min(rest.len()),
            None => rest.len(),
        };
        self.received += rest.len();
        let body = &rest[..allowed];
        if self.first4.len() < 4 {
            let take = (4 - self.first4.len()).min(body.len());
            self.first4.extend_from_slice(&body[..take]);
            if self.first4.len() == 4 {
                self.first_bytes(ctx);
            }
        }
        let fed_before = self.model.as_ref().map(|m| m.fed()).unwrap_or(0.0);
        let chunk_unit_base = fed_before
            + if audio_units {
                header_units as f64
            } else {
                0.0
            };
        let es_base = self.es_off;
        let mut ev = std::mem::take(&mut self.ev);
        ev.clear();
        match self.kind {
            Kind::Mpeg2Video => self.m2v.push(body, es_base, &mut ev),
            Kind::Avc => {
                self.avc.push(body, es_base);
                for off in self.avc.aud_offs.drain(..) {
                    ev.push(EsEvent::AuStart { off });
                }
            }
            Kind::Ac3 => self.ac3.push(body, es_base, &mut ev),
            Kind::Eac3 => self.eac3.push(body, es_base, &mut ev),
            _ => {}
        }
        self.es_off += body.len() as u64;
        // A video stream that ends (H.262 §6.2.2 sequence_end_code; H.264 §7.4.1.2.3, NAL
        // unit types 10 and 11, end of sequence and end of stream) is owed no next PTS
        // (H.222.0 §2.7.4: between consecutive presentation units with one); the next PES
        // with a PTS starts the clock again.
        if matches!(self.kind, Kind::Mpeg2Video | Kind::Avc) && self.ends_stream(body) {
            self.pts_rep.pause();
        }
        let espi = ctx.af_flags & AF_ESPI != 0;
        if espi && self.kind == Kind::Mpeg2Video && !self.m2v.chunk_intra {
            ctx.sink.emit(Rule::TsEspi, Some(pid), || {
                "elementary_stream_priority_indicator on a packet without bytes of an I picture's slice".into()
            });
        }
        if self.kind == Kind::Avc {
            let rai = ctx.af_flags & AF_RAI != 0;
            if (self.pkts_in_pes < 2 || rai || espi) && self.recs.len() < MAX_RECS {
                self.recs.push(PktRec {
                    index: self.pkts_in_pes,
                    start: es_base,
                    end: self.es_off,
                    espi,
                });
            }
            self.pkts_in_pes += 1;
        }
        for e in &ev {
            self.event(*e, es_base, chunk_unit_base, ctx);
        }
        self.ev = ev;
        if self.kind == Kind::Avc {
            self.take_aus(ctx);
        }
        self.payload_seen += body.len();
        if self.model.is_some() {
            if audio_units {
                (header_units + body.len()) as f64
            } else {
                body.len() as f64
            }
        } else {
            0.0
        }
    }

    /// Checks on the first four bytes of a PES payload.
    fn first_bytes(&mut self, ctx: &mut PktCtx<'_>) {
        let pid = Some(self.pid);
        let f = self.first4.clone();
        if self.stream_type == 0x02 && !(f[..3] == [0, 0, 1] && matches!(f[3], 0xB3 | 0xB8 | 0x00))
        {
            ctx.sink.emit(Rule::PesVideoAlign, pid, || {
                format!("MPEG-2 video PES payload begins {f:02X?}, not with an access unit")
            });
        }
        let sync = f[..2] == [0x0B, 0x77];
        if self.kind == Kind::Eac3
            && self.eac3.frames > 0
            && !(sync && f[2] >> 6 != 1 && (f[2] >> 3) & 7 == 0)
        {
            ctx.sink.emit(Rule::PesEac3Au, pid, || {
                format!(
                    "E-AC-3 PES payload begins {f:02X?}, not with a syncframe of independent substream 0"
                )
            });
        }
        if self.cur_rai {
            // H.222.0 §2.4.3.5: an elementary stream access point (AVC: at the end of the
            // access unit) and a PTS.
            let ok = match self.kind {
                Kind::Mpeg2Video => f[..3] == [0, 0, 1] && matches!(f[3], 0xB3 | 0xB7),
                Kind::Ac3 | Kind::Eac3 => sync,
                _ => true,
            };
            if !ok {
                ctx.sink.emit(Rule::TsRai, pid, || {
                    format!(
                        "random_access_indicator, but the next PES begins {f:02X?}, not with an access point"
                    )
                });
            }
            if self.cur.pts.is_none() && (self.kind.is_video() || self.kind.is_audio()) {
                ctx.sink.emit(Rule::TsRai, pid, || {
                    "random_access_indicator, but the next PES has no PTS".into()
                });
            }
        }
    }

    /// The rules on one AVC access unit and the packets that carried it.
    fn avc_au(&mut self, au: &AvcAu, ctx: &mut PktCtx<'_>) {
        let p = Some(self.pid);
        let Some(first) = au.nals.first() else {
            return;
        };
        let sink = &mut *ctx.sink;
        if first.kind != avc::NAL_AUD {
            let k = first.kind;
            sink.emit(Rule::EsAvcAud, p, || {
                format!("an AVC access unit begins with NAL unit type {k}, not a delimiter")
            });
        }
        let rai = au.at_pes && self.cur_rai;
        let ap = au.access_point();
        if ap && au.at_pes && !self.cur_rai {
            sink.emit(Rule::TsAvcRai, p, || {
                "an AVC random access point without random_access_indicator on its PES header packet".into()
            });
        }
        let recs: Vec<PktRec> = self
            .recs
            .iter()
            .copied()
            .filter(|r| r.end > au.start && r.start < au.end.max(au.start + 1))
            .collect();
        if rai {
            let sps = au.before_slice(avc::NAL_SPS);
            let pps = au.before_slice(avc::NAL_PPS);
            if sps == 0 || pps == 0 || au.first_slice().is_none() {
                sink.emit(Rule::TsRai, p, || {
                    "random_access_indicator, but the access unit has no SPS and PPS before its first slice".into()
                });
            }
            if self.cur.pts.is_none() {
                sink.emit(Rule::TsRai, p, || {
                    "random_access_indicator, but the next PES has no PTS".into()
                });
            }
            let mut bad: Vec<String> = Vec::new();
            if sps != 1 {
                bad.push(format!(
                    "{sps} SPS before the first slice (shall be exactly one)"
                ));
            }
            if pps == 0 {
                bad.push("no PPS before the first slice".into());
            }
            let sei_first = au
                .nals
                .iter()
                .take_while(|n| n.kind != avc::NAL_SPS)
                .any(|n| n.kind == avc::NAL_SEI);
            if sei_first && sps > 0 {
                bad.push("an SEI before the SPS".into());
            }
            if !au.first_slice().is_some_and(avc::Nal::intra) {
                bad.push("the picture is not I or IDR".into());
            }
            if au.sps.is_some_and(|s| !s.vui) {
                bad.push("the SPS has no VUI".into());
            }
            for m in bad {
                sink.emit(Rule::EsAvcSrap, p, || {
                    format!("AVC random access point: {m}")
                });
            }
            if let Some(s) = au.first_slice() {
                // The NAL header byte, or the start code prefix, in a flagged packet.
                let carrier = recs
                    .iter()
                    .find(|r| r.start <= s.off && s.off < r.end)
                    .copied();
                if let Some(r) = carrier {
                    let prefix_flagged = recs.iter().any(|q| {
                        q.espi
                            && q.start <= s.off.saturating_sub(3)
                            && s.off.saturating_sub(3) < q.end
                    });
                    if !r.espi && !prefix_flagged {
                        sink.emit(Rule::TsAvcEspi, p, || {
                            format!(
                                "elementary_stream_priority_indicator not set on packet {} of the random access point, which carries its first slice",
                                r.index
                            )
                        });
                    }
                    if r.index > 1 {
                        sink.emit(Rule::TsAvcEspi, p, || {
                            format!(
                                "the first slice of the random access point starts in packet {} of its PES (shall be the first or the second)",
                                r.index
                            )
                        });
                    }
                } else if recs.len() < MAX_RECS
                    && !recs.iter().any(|r| r.espi)
                    && recs.last().is_some_and(|r| r.index >= 1)
                {
                    sink.emit(Rule::TsAvcEspi, p, || {
                        "the first slice of the random access point is not in the first two packets and no packet has elementary_stream_priority_indicator".into()
                    });
                }
            }
        }
        // H.222.0: the flag only where the payload holds bytes of an intra slice.
        for r in recs.iter().filter(|r| r.espi) {
            let mut known = true;
            let hit = (0..au.nals.len()).any(|i| {
                let n = &au.nals[i];
                if !n.vcl() {
                    return false;
                }
                let (s, e) = au.range(i);
                let overlap = s < r.end && r.start < e;
                if overlap && n.slice_type.is_none() && n.kind != avc::NAL_IDR {
                    known = false;
                }
                overlap && n.intra()
            });
            if !hit && known {
                let i = r.index;
                sink.emit(Rule::TsEspi, p, || {
                    format!(
                        "elementary_stream_priority_indicator on packet {i} of an AVC PES, which holds no byte of an I or SI slice"
                    )
                });
            }
        }
        if (rai || ap) && au.at_pes {
            let t = self.cur.dts.or(self.cur.pts);
            if let (Some(t), Some(last)) = (t, self.last_srap) {
                let gap = ts_diff(t, last);
                // Less than two pictures over 1 s (at 23.976 Hz when the step is not known).
                let step = self.picture_step.unwrap_or(3754) as i64;
                if gap >= 90_000 + 2 * step {
                    sink.emit(Rule::EsAvcSrapInterval, p, || {
                        format!(
                            "AVC random access points {:.3} s apart (decoding times)",
                            gap as f64 / 90_000.0
                        )
                    });
                }
            }
            if t.is_some() {
                self.last_srap = t;
            }
        }
        if let Some(s) = au.sps.or(self.avc.sps) {
            let key = (s, self.desc);
            if self.avc_checked != Some(key) {
                self.avc_checked = Some(key);
                check_sps(s, self.desc, self.pid, ctx.sink);
            }
        }
    }

    fn maybe_start_model(&mut self, ctx: &mut PktCtx<'_>) {
        if self.model.is_some() || !ctx.model {
            return;
        }
        let Some((t0, _)) = ctx.arrival else {
            return;
        };
        let params = match self.kind {
            Kind::Mpeg2Video => {
                let s = self.m2v.seq;
                match s.profile_level {
                    Some(pl) => {
                        let p = tstd::m2v_params(pl, s.vbv_bits, s.bit_rate, s.low_delay);
                        if p.is_none() && !self.seq_noted {
                            self.seq_noted = true;
                            ctx.sink.emit(Rule::EsVideoSeq, Some(self.pid), || {
                                format!("profile_and_level_indication 0x{pl:02X}: MBn and EBn not modeled")
                            });
                        }
                        p
                    }
                    None => None,
                }
            }
            Kind::Avc => match self.avc.sps {
                Some(s) if self.avc.auds > 0 => {
                    let p = tstd::avc_params(s.profile_idc, s.level_idc, s.constraints & 0x10 != 0);
                    if p.is_none() && !self.level_noted {
                        self.level_noted = true;
                        ctx.sink.emit(Rule::EsAvcLevel, Some(self.pid), || {
                            format!(
                                "AVC profile_idc {} level_idc {}: MBn and EBn not modeled",
                                s.profile_idc, s.level_idc
                            )
                        });
                    }
                    p
                }
                _ => None,
            },
            Kind::Ac3 => self.ac3.last.map(|_| tstd::ac3_params()),
            Kind::Eac3 => self.eac3.last.map(|_| tstd::eac3_params()).or(self.params),
            _ => self.params,
        };
        let Some(params) = params else {
            return;
        };
        let timed = match self.kind {
            Kind::Mpeg2Video | Kind::Avc | Kind::Ac3 => true,
            Kind::Eac3 => params.audio,
            _ => false,
        };
        if timed && (self.cur.pts.is_none() || ctx.clock.is_none()) {
            return;
        }
        self.params = Some(params);
        self.model = Some(EsModel::new(params, self.pid, t0));
        self.lead_pending = timed;
        self.last_au_time = None;
    }

    /// EQAM-VIDEO-DRY, at the header of a video PES: its first packet's arrival against the
    /// largest decoding time of the PES before it on the PID. A requirement of this plant's
    /// modulator (SPEC §10.5), not of a standard.
    /// Whether `body`, the next bytes of the elementary stream, holds the start code that ends
    /// a video stream: sequence_end_code (0xB7) for MPEG-2, an end of sequence or end of
    /// stream NAL unit (types 10 and 11) for H.264. A start code split across packets counts.
    fn ends_stream(&mut self, body: &[u8]) -> bool {
        let mut w: Vec<u8> = Vec::with_capacity(3 + body.len());
        w.extend_from_slice(&self.es_tail);
        w.extend_from_slice(body);
        let n = w.len();
        self.es_tail.copy_from_slice(&w[n - 3..]);
        w.windows(4).any(|x| {
            x[..3] == [0, 0, 1]
                && match self.kind {
                    Kind::Mpeg2Video => x[3] == 0xB7,
                    _ => x[3] & 0x80 == 0 && matches!(x[3] & 0x1F, 10 | 11),
                }
        })
    }

    fn dry_check(&mut self, ctx: &mut PktCtx<'_>) {
        if !matches!(self.kind, Kind::Mpeg2Video | Kind::Avc) {
            return;
        }
        let Some(ts) = self.cur.dts.or(self.cur.pts) else {
            return;
        };
        let Some(time) = self.stc_to_stream(ts, ctx.clock) else {
            return;
        };
        if let (Some(max), Some(first)) = (self.dry_dts, self.pes_first) {
            let dry = first - max;
            // (a PES that follows the one before at once is as early as that one's end
            // allows: the rule then asks only that it is not after the decoding time)
            let back_to_back = self
                .pes_start_prev_end
                .is_some_and(|e| first - e <= BACK_TO_BACK_S);
            let limit = if back_to_back { 0.0 } else { -DRY_MARGIN_S };
            if dry > limit {
                ctx.sink.emit(Rule::EqamVideoDry, Some(self.pid), || {
                    format!(
                        "the PES's first packet arrived {:.1} ms after the largest decoding time sent before it (negative: before); required: {}",
                        dry * 1000.0,
                        if back_to_back {
                            "not after it, back to back with the PES before".to_string()
                        } else {
                            format!("at least {:.0} ms before it", DRY_MARGIN_S * 1000.0)
                        }
                    )
                });
            }
        }
        self.dry_dts = Some(self.dry_dts.map_or(time, |m| m.max(time)));
    }

    fn stc_to_stream(&self, ts90: u64, clock: Option<(f64, u64)>) -> Option<f64> {
        let (t, pcr) = clock?;
        Some(t + pcr_diff(ts90 * 300, pcr) as f64 / SYSTEM_CLOCK)
    }

    /// The audio frame period, s, and in 90 kHz ticks.
    fn audio_period(&self) -> Option<f64> {
        match self.kind {
            Kind::Ac3 => self.ac3.last.map(|h| match h.fscod {
                1 => 1536.0 / 44100.0,
                2 => 1536.0 / 32000.0,
                _ => 1536.0 / 48000.0,
            }),
            Kind::Eac3 => self.eac3.last.map(|h| 1536.0 / f64::from(h.rate)),
            _ => None,
        }
    }

    /// Successive audio PTS against the frames between them (ES-AUDIO-PTS-STEP).
    fn audio_step(&mut self, first_in_pes: bool, sink: &mut Sink) {
        let pts = if first_in_pes { self.cur.pts } else { None };
        match pts {
            Some(pts) => {
                if let (Some((last, n)), Some(period)) = (self.audio_clock, self.audio_period()) {
                    let want = (f64::from(n) * period * 90_000.0).round() as i64;
                    let got = ts_diff(pts, last);
                    if (got - want).abs() > 1 {
                        sink.emit(Rule::EsAudioPtsStep, Some(self.pid), || {
                            format!("PTS moved {got} ticks over {n} frames of {want} ticks")
                        });
                    }
                }
                self.audio_clock = Some((pts, 1));
            }
            None => {
                if let Some((_, n)) = self.audio_clock.as_mut() {
                    *n += 1;
                }
            }
        }
    }

    fn event(&mut self, e: EsEvent, es_base: u64, unit_base: f64, ctx: &mut PktCtx<'_>) {
        let unit = |off: u64| unit_base + (off as f64 - es_base as f64);
        match e {
            EsEvent::AuStart { off } => {
                self.eac3_au_desc = self.desc;
                let first_in_pes = self.au_in_pes == 0;
                self.au_in_pes += 1;
                if self.kind == Kind::Avc {
                    self.auds_in_pes += 1;
                }
                if self.kind.is_audio() {
                    self.audio_step(first_in_pes, ctx.sink);
                }
                let Some(model) = &self.model else {
                    return;
                };
                if model.p.mb.is_none() && !model.p.audio {
                    return;
                }
                let ts = if first_in_pes {
                    self.cur.dts.or(self.cur.pts)
                } else {
                    None
                };
                let time = match ts {
                    Some(ts) => self.stc_to_stream(ts, ctx.clock),
                    None => self.last_au_time.and_then(|t| {
                        let period = match self.kind {
                            Kind::Mpeg2Video if self.m2v.seq.frame_rate > 0.0 => {
                                let f = 1.0 / self.m2v.seq.frame_rate;
                                Some(if self.last_field { f / 2.0 } else { f })
                            }
                            Kind::Ac3 | Kind::Eac3 => self.audio_period(),
                            _ => None,
                        };
                        period.map(|p| t + p)
                    }),
                };
                self.last_field = false;
                let Some(time) = time else {
                    // Cannot time this access unit: stop modeling until the next timestamp.
                    self.model = None;
                    return;
                };
                self.last_au_time = Some(time);
                let arrival = ctx.arrival.map(|a| a.0).unwrap_or(time);
                let u = unit(off);
                let sink = &mut *ctx.sink;
                if let Some(m) = &mut self.model {
                    if self.lead_pending {
                        self.lead_pending = false;
                        if u > 0.5 {
                            m.au_start(0.0, time, arrival, sink);
                        }
                    }
                    m.au_start(u.max(0.0), time, arrival, sink);
                }
            }
            EsEvent::AuMore { off } => {
                if let Some(m) = &mut self.model
                    && m.p.audio
                {
                    m.extend_end(unit(off), ctx.sink);
                }
            }
            EsEvent::Eac3Au(au) => self.judge_eac3_au(au, ctx.sink),
            EsEvent::AuEnd { off } => {
                if let Some(m) = &mut self.model
                    && m.p.audio
                {
                    m.set_end(unit(off), ctx.sink);
                }
            }
            EsEvent::FieldPicture => self.last_field = true,
            EsEvent::Sequence => {
                // New buffer parameters: restart the model at the next timestamped PES.
                if self.model.is_some() {
                    let s = self.m2v.seq;
                    let new = s
                        .profile_level
                        .and_then(|pl| tstd::m2v_params(pl, s.vbv_bits, s.bit_rate, s.low_delay));
                    if new != self.params {
                        self.model = None;
                    }
                }
            }
            EsEvent::Eac3Frame(h) => {
                // The first frames replace the transport-buffer-only model by the full one.
                if self.model.as_ref().is_some_and(|m| !m.p.audio) {
                    self.model = None;
                }
                if self.eac3_checked != Some(h) {
                    self.eac3_checked = Some(h);
                    check_eac3_atsc(h, self.pid, ctx.sink);
                }
                if h.primary() && self.eac3_compared != Some((h, self.desc)) {
                    self.eac3_compared = Some((h, self.desc));
                    if let Some(d) = self.desc.eac3 {
                        compare_eac3(h, d, self.pid, ctx.sink);
                    }
                }
            }
            EsEvent::Ac3SyncLost { off: _, why } => {
                let rule = if self.kind == Kind::Eac3 {
                    Rule::EsEac3Sync
                } else {
                    Rule::EsAc3Sync
                };
                let what = if self.kind == Kind::Eac3 {
                    "E-AC-3"
                } else {
                    "AC-3"
                };
                ctx.sink
                    .emit(rule, Some(self.pid), || format!("{what}: {why}"));
                self.model = None;
                self.audio_clock = None;
            }
        }
        if self.kind == Kind::Ac3
            && let (Some(h), Some(d)) = (self.ac3.last, self.desc.ac3)
            && self.ac3_compared != Some((h, self.desc))
        {
            self.ac3_compared = Some((h, self.desc));
            compare_ac3(h, d, self.pid, ctx.sink);
        }
    }
}

fn tb_only_params(kind: Kind) -> Option<EsParams> {
    match kind {
        Kind::Eac3 => Some(EsParams {
            rx: tstd::RX_AUDIO,
            mb: None,
            eb: f64::INFINITY,
            max_delay: 1.0,
            low_delay: false,
            audio: false,
        }),
        _ => None,
    }
}

/// An AVC sequence parameter set against SCTE 128-1 (§7.2, Tables 6 and 7), the PMT's AVC
/// descriptor (H.222.0 §2.6.65) and the need for a timing descriptor (H.222.0 §2.6.66).
fn check_sps(s: Sps, desc: EsDesc, pid: u16, sink: &mut Sink) {
    let p = Some(pid);
    let set = |k: u8| s.constraints & (0x80 >> k) != 0;
    let mut bad: Vec<String> = Vec::new();
    if !matches!((s.profile_idc, set(1)), (100, false) | (77, true)) {
        bad.push(format!(
            "profile_idc {} with constraint_set1_flag {} (shall be 100 with 0 or 77 with 1)",
            s.profile_idc,
            u8::from(set(1))
        ));
    }
    if set(0) || set(2) || set(3) {
        bad.push("constraint_set0, 2 or 3 flag set".into());
    }
    if !matches!(s.level_idc, 30 | 40 | 42) {
        bad.push(format!("level_idc {} (shall be 30, 40 or 42)", s.level_idc));
    }
    if s.chroma_format_idc != 1 {
        bad.push(format!("chroma_format_idc {}", s.chroma_format_idc));
    }
    if s.gaps_allowed {
        bad.push("gaps_in_frame_num_value_allowed_flag 1".into());
    }
    if !s.vui {
        bad.push("no VUI".into());
    } else if s.timing.is_none() {
        bad.push("VUI without timing information".into());
    } else if !s.fixed_frame_rate {
        bad.push("fixed_frame_rate_flag 0".into());
    }
    for m in bad {
        sink.emit(Rule::EsAvcSps, p, || format!("AVC SPS: {m}"));
    }
    if s.timing.is_none() && !desc.avc_timing {
        sink.emit(Rule::PmtAvcTiming, p, || {
            "the SPS has no VUI timing and the PMT no AVC_timing_and_HRD_descriptor".into()
        });
    }
    if let Some(d) = desc.avc {
        let mut bad: Vec<String> = Vec::new();
        if s.level_idc > d.level_idc {
            bad.push(format!(
                "SPS level_idc {} above the descriptor's {}",
                s.level_idc, d.level_idc
            ));
        }
        let constrained_baseline = s.profile_idc == 66 && set(1);
        let within = s.profile_idc == d.profile_idc
            || (d.profile_idc == 100 && (s.profile_idc == 77 || constrained_baseline))
            || (d.profile_idc == 77 && constrained_baseline);
        if !within {
            bad.push(format!(
                "SPS profile_idc {} not within the descriptor's {}",
                s.profile_idc, d.profile_idc
            ));
        }
        if d.constraints & !s.constraints & 0xFC != 0 {
            bad.push(format!(
                "the descriptor sets constraint flags {:08b} the SPS does not ({:08b})",
                d.constraints, s.constraints
            ));
        }
        if d.still || d.h24 {
            bad.push("AVC_still_present or AVC_24_hour_picture_flag set".into());
        }
        for m in bad {
            sink.emit(Rule::DescAvcStream, p, || {
                format!("AVC_video_descriptor: {m}")
            });
        }
    }
}

/// An E-AC-3 syncframe against A/53 Part 6 (§5.1, §5.3, §7.1.5, §7.2.8.1–2). The rules on the
/// substreams together are [`check_eac3_au`]'s.
fn check_eac3_atsc(h: Eac3Header, pid: u16, sink: &mut Sink) {
    let mut bad: Vec<String> = Vec::new();
    if h.fscod != 0 {
        bad.push(format!("fscod {:02b} (shall be 00, 48 kHz)", h.fscod));
    }
    if h.bsid != 16 {
        bad.push(format!("bsid {} (shall be 16)", h.bsid));
    }
    if h.blocks != 6 {
        bad.push(format!(
            "{} blocks per syncframe (numblkscod shall be 11)",
            h.blocks
        ));
    }
    if h.bsid > 10 && h.acmod == 0 {
        bad.push("acmod 0 (1+1) is prohibited".into());
    }
    if h.bsid > 10 && h.strmtyp == 2 {
        bad.push("strmtyp 2 (converted from AC-3): substreams are strmtyp 0 or 1".into());
    }
    for m in bad {
        sink.emit(Rule::EsEac3Atsc, Some(pid), || format!("E-AC-3: {m}"));
    }
}

/// An E-AC-3 access unit, all its substreams, against A/53 Part 6 for the program's service
/// type (§5.1, §7.1, §7.1.5, §7.2.8), and the E-AC-3 descriptor's number_of_channels and
/// substream flags against it (A/52 §G3.5, Table G.3; A/53-3 §5.8.1.3). A program whose
/// service type is not known yet is judged as service_type 0x02, what a cable channel is.
fn check_eac3_au(au: Eac3Au, desc: EsDesc, service_type: Option<u8>, pid: u16, sink: &mut Sink) {
    let mut bad: Vec<String> = Vec::new();
    let kbps = au.kbps();
    if !(32.0..=3024.0).contains(&kbps) {
        bad.push(format!(
            "{kbps:.0} kbit/s in all substreams (shall be 32 to 3,024, A/53-6 §5.1)"
        ));
    }
    if au.ac3_inside && au.independent + au.dependent > 1 {
        bad.push("an AC-3 frame in a stream of several substreams (bsid shall be 16)".into());
    }
    let channels = au.channels();
    let parameterized = service_type == Some(0x07);
    if parameterized {
        if au.independent > 4 {
            bad.push(format!(
                "{} independent substreams (at most 4, A/53-6 §7.2.8)",
                au.independent
            ));
        }
        if au.dependent > 1 {
            bad.push(format!(
                "{} dependent substreams (at most 1, A/53-6 §7.2.8)",
                au.dependent
            ));
        }
        if let Some(id) = au.dependent_of {
            bad.push(format!(
                "a dependent substream of independent substream {id} (only of substream 0, \
                 A/53-6 §7.2.8)"
            ));
        }
        if channels > 8 {
            bad.push(format!(
                "a main service of {channels} channels (at most 7.1, A/53-6 §7.2)"
            ));
        }
        if au.dependent > 0 && au.dependent_of.is_none() {
            if channels <= 6 {
                bad.push(format!(
                    "a dependent substream on a main service of {channels} channels (none up to \
                     5.1, A/53-6 §7.2.8.3)"
                ));
            }
            if au.main.acmod != 7 || !au.main.lfeon {
                bad.push(format!(
                    "more than 5.1 with independent substream 0 in acmod {} lfeon {} (3/2 with \
                     LFE, A/53-6 §7.2.8.4)",
                    au.main.acmod,
                    u8::from(au.main.lfeon)
                ));
            }
        }
    } else if au.independent != 1 || au.dependent != 0 {
        bad.push(format!(
            "{} independent and {} dependent substreams: service_type 0x{:02X} allows \
             independent substream 0 alone (A/53-6 §7.1.5)",
            au.independent,
            au.dependent,
            service_type.unwrap_or(0x02)
        ));
    }
    for m in bad {
        sink.emit(Rule::EsEac3Atsc, Some(pid), || format!("E-AC-3: {m}"));
    }
    let Some(d) = desc.eac3 else {
        return;
    };
    if au.main.bsid > 10 {
        let fits = match au.main.acmod {
            _ if channels > 6 => d.channels == 5,
            0 => d.channels == 1,
            1 => d.channels == 0,
            2 => matches!(d.channels, 2 | 3),
            _ => d.channels == 4,
        };
        if !fits {
            sink.emit(Rule::DescEac3Stream, Some(pid), || {
                format!(
                    "E-AC-3 descriptor: number_of_channels {:03b} but the main service has \
                     acmod {} and {channels} channels",
                    d.channels, au.main.acmod
                )
            });
        }
    }
    let mut atsc: Vec<String> = Vec::new();
    if parameterized {
        let associated = au.independent.saturating_sub(1);
        if d.substreams != associated {
            atsc.push(format!(
                "{} substream flags for {associated} independent substreams besides 0 (A/52 \
                 §G3.5)",
                d.substreams
            ));
        }
    } else {
        if d.channels == 5 {
            atsc.push(format!(
                "number_of_channels 101 (more than 5.1) on service_type 0x{:02X} (A/53-6 §7.1)",
                service_type.unwrap_or(0x02)
            ));
        }
        if d.substreams > 0 {
            atsc.push(
                "substreams announced: the stream is one independent substream (A/53-6 §7.1.5)"
                    .into(),
            );
        }
    }
    for m in atsc {
        sink.emit(Rule::DescEac3Atsc, Some(pid), || {
            format!("E-AC-3 descriptor: {m}")
        });
    }
}

/// An E-AC-3 access unit against the E-AC-3 stream_info_details of the channel's
/// component_list_descriptors (A/53-6 §7.2.9, Table 7.1): fscod is the stream's, and
/// max_channels is at least the channels of the main service.
fn check_clist_eac3(au: Eac3Au, details: ClistEac3, pid: u16, sink: &mut Sink) {
    let channels = au.channels();
    for d in details.into_iter().flatten() {
        if d.fscod != au.main.fscod {
            sink.emit(Rule::VctClistEac3Stream, Some(pid), || {
                format!(
                    "E-AC-3 stream_info_details fscod {:02b}, the stream {:02b}",
                    d.fscod, au.main.fscod
                )
            });
        }
        if u32::from(d.max_channels) < channels {
            sink.emit(Rule::VctClistEac3Stream, Some(pid), || {
                format!(
                    "E-AC-3 stream_info_details max_channels {}, but an access unit carries \
                     {channels} channels",
                    d.max_channels
                )
            });
        }
    }
}

/// Compares an E-AC-3 descriptor with independent substream 0 (A/53-3 §5.8.1.3; A/52 §G3.5).
fn compare_eac3(h: Eac3Header, d: crate::psi::Eac3Desc, pid: u16, sink: &mut Sink) {
    let mut bad: Vec<String> = Vec::new();
    let bsmod = h.bsmod.unwrap_or(0);
    if bsmod != d.service_type {
        bad.push(format!(
            "audio_service_type {} in the descriptor, bsmod {bsmod} in the stream",
            d.service_type
        ));
    }
    if let Some(b) = d.bsid
        && b != h.bsid
    {
        bad.push(format!(
            "bsid {b} in the descriptor, {} in the stream",
            h.bsid
        ));
    }
    // number_of_channels describes the main service with its dependent substreams: it is
    // compared with the whole access unit (check_eac3_au).
    for m in bad {
        sink.emit(Rule::DescEac3Stream, Some(pid), || {
            format!("E-AC-3 descriptor: {m}")
        });
    }
}

/// Compares an AC-3 descriptor with the stream (A/53-3 §5.8.1.1; A/52 §A4.3).
fn compare_ac3(h: crate::es::Ac3Header, d: crate::psi::Ac3Desc, pid: u16, sink: &mut Sink) {
    let mut bad: Vec<String> = Vec::new();
    if h.bsmod != d.bsmod {
        bad.push(format!(
            "bsmod {} in the descriptor, {} in the stream",
            d.bsmod, h.bsmod
        ));
    }
    if h.bsid != d.bsid {
        bad.push(format!(
            "bsid {} in the descriptor, {} in the stream",
            d.bsid, h.bsid
        ));
    }
    let src_ok = match d.sample_rate_code {
        0 => h.fscod == 0,
        1 => h.fscod == 1,
        2 => h.fscod == 2,
        4 => h.fscod <= 1,
        5 => h.fscod == 0 || h.fscod == 2,
        6 => h.fscod >= 1,
        7 => true,
        _ => true,
    };
    if !src_ok {
        bad.push(format!(
            "sample_rate_code {:03b} does not include the stream's fscod {}",
            d.sample_rate_code, h.fscod
        ));
    }
    if d.num_channels < 8 && d.num_channels != 0 && h.acmod != d.num_channels {
        bad.push(format!(
            "num_channels {} but the stream's acmod is {}",
            d.num_channels, h.acmod
        ));
    }
    let kbps = crate::es::AC3_KBPS[usize::from(h.frmsizecod / 2)];
    if d.bit_rate_code < 32 {
        let want = crate::es::AC3_KBPS
            .get(usize::from(d.bit_rate_code))
            .copied();
        if want != Some(kbps) {
            bad.push(format!(
                "bit_rate_code {} ({want:?} kbit/s exact) but the stream is {kbps} kbit/s",
                d.bit_rate_code
            ));
        }
    } else if let Some(max) = crate::es::AC3_KBPS.get(usize::from(d.bit_rate_code - 32))
        && kbps > *max
    {
        bad.push(format!(
            "bit_rate_code {} (at most {max} kbit/s) but the stream is {kbps} kbit/s",
            d.bit_rate_code
        ));
    }
    for m in bad {
        sink.emit(Rule::DescAc3Stream, Some(pid), || {
            format!("AC-3 descriptor: {m}")
        });
    }
}

/// The stream time at which `ts` (90 kHz) falls, given a program clock (used by tests).
#[allow(dead_code)]
pub(crate) fn ts_time(ts90: u64, clock: (f64, u64)) -> f64 {
    clock.0 + pcr_diff(ts90 * 300, clock.1) as f64 / SYSTEM_CLOCK
}
