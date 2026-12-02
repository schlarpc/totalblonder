//! Test support: an MPEG-2 syntax writer (the one `tb-m2v-verify`'s tests use, cut down),
//! stream generators, and a driver that runs a gate over a simulated producer.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "test helpers"
)]

use tb_m2v_verify::tables::{self, Code};
use tb_media::{CodecId, Packet, Rational, StreamIndex, StreamInfo};
use tb_passthrough::{
    AudioGate, AudioOutput, AudioSwitch, ClaimInterval, GateConfig, ModeEvent, ReleasedAu,
    ReleasedFrame, Scan, SwitchPlan, VideoCodec, VideoGate, VideoOutput, VideoTarget,
};
use tb_timeline::Ticks27;

pub const HZ: i64 = 27_000_000;

// ------------------------------------------------------------------ MPEG-2 syntax writer

#[derive(Default, Clone)]
pub struct BitW {
    pub bytes: Vec<u8>,
    cur: u8,
    n: u32,
}

impl BitW {
    pub fn put(&mut self, n: u32, v: u32) {
        for i in (0..n).rev() {
            self.cur = (self.cur << 1) | ((v >> i) & 1) as u8;
            self.n += 1;
            if self.n == 8 {
                self.bytes.push(self.cur);
                self.cur = 0;
                self.n = 0;
            }
        }
    }
    pub fn code(&mut self, c: Code) {
        self.put(u32::from(c.len), c.bits);
    }
    pub fn align(&mut self) {
        while self.n != 0 {
            self.put(1, 0);
        }
    }
    pub fn start(&mut self, code: u8) {
        self.align();
        self.bytes.extend_from_slice(&[0, 0, 1, code]);
    }
}

/// The sequence: 1280×720 59.94 progressive, MP@HL, 16:9, by default.
#[derive(Clone, Debug)]
pub struct Seq {
    pub w: u32,
    pub h: u32,
    pub aspect: u8,
    pub frc: u8,
    /// bit_rate in units of 400 bit/s.
    pub bit_rate: u32,
    /// vbv_buffer_size in units of 16 384 bits.
    pub vbv: u32,
    pub pli: u8,
    pub progressive: bool,
}

impl Default for Seq {
    fn default() -> Self {
        Self {
            w: 1280,
            h: 720,
            aspect: 3,
            frc: 7,
            bit_rate: 20_000, // 8 Mbit/s
            vbv: 244,         // 4 Mbit: D = 0.5 s at 8 Mbit/s
            pli: 0x44,
            progressive: true,
        }
    }
}

impl Seq {
    /// A tiny sequence for long simulations (not an A/53 format: verify with H.262 only).
    pub fn tiny() -> Self {
        Self {
            w: 64,
            h: 48,
            aspect: 1,
            frc: 7,
            pli: 0x44,
            vbv: 20,
            bit_rate: 2_500, // 1 Mbit/s: D = 0.33 s
            ..Self::default()
        }
    }
    pub fn mb_w(&self) -> u32 {
        self.w.div_ceil(16)
    }
    pub fn mb_h(&self) -> u32 {
        self.h.div_ceil(16)
    }
}

pub const I: u8 = 1;
pub const P: u8 = 2;
pub const B: u8 = 3;

#[derive(Clone, Copy, Debug)]
pub struct Pic {
    pub tr: u16,
    pub ptype: u8,
    pub vbv_delay: u16,
    /// top_field_first, repeat_first_field, progressive_frame (frame pictures).
    pub flags: Flags,
}

/// The display flags of a frame picture (H.262 §6.3.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags {
    pub tff: bool,
    pub rff: bool,
    pub progressive_frame: bool,
}

impl Flags {
    /// What the writer always wrote: a progressive frame, two fields, bottom first.
    pub const PROGRESSIVE: Flags = Flags {
        tff: false,
        rff: false,
        progressive_frame: true,
    };
    /// An interlaced frame of video, top field first.
    pub const VIDEO: Flags = Flags {
        tff: true,
        rff: false,
        progressive_frame: false,
    };

    /// Frame `k` (display order) of 3:2 soft telecine: top-bottom-top, bottom-top,
    /// bottom-top-bottom, top-bottom; the output fields alternate (H.262 §7.12).
    pub fn film(k: u32) -> Flags {
        let (tff, rff) = match k % 4 {
            0 => (true, true),
            1 => (false, false),
            2 => (false, true),
            _ => (true, false),
        };
        Flags {
            tff,
            rff,
            progressive_frame: true,
        }
    }

    /// Fields shown in an interlaced sequence.
    pub fn fields(self) -> i64 {
        if self.rff { 3 } else { 2 }
    }
}

pub struct Bld {
    pub w: BitW,
    pub seq: Seq,
    ptype: u8,
    /// Bytes of user data after each picture coding extension.
    pub pad: usize,
    /// User data (identifier and payload) after each picture coding extension.
    pub pic_user_data: Vec<Vec<u8>>,
}

impl Bld {
    pub fn new(seq: Seq) -> Self {
        Self {
            w: BitW::default(),
            seq,
            ptype: I,
            pad: 0,
            pic_user_data: Vec::new(),
        }
    }

    pub fn take(&mut self) -> Vec<u8> {
        self.w.align();
        std::mem::take(&mut self.w.bytes)
    }

    pub fn seq(&mut self) {
        let s = self.seq.clone();
        let w = &mut self.w;
        w.start(0xB3);
        w.put(12, s.w & 0xFFF);
        w.put(12, s.h & 0xFFF);
        w.put(4, u32::from(s.aspect));
        w.put(4, u32::from(s.frc));
        w.put(18, s.bit_rate);
        w.put(1, 1);
        w.put(10, s.vbv);
        w.put(1, 0);
        w.put(1, 0);
        w.put(1, 0);
        w.start(0xB5);
        w.put(4, 1);
        w.put(8, u32::from(s.pli));
        w.put(1, u32::from(s.progressive));
        w.put(2, 1);
        w.put(2, 0);
        w.put(2, 0);
        w.put(12, 0);
        w.put(1, 1);
        w.put(8, 0);
        w.put(1, 0);
        w.put(2, 0);
        w.put(5, 0);
        // sequence display extension: component video, BT.709
        w.start(0xB5);
        w.put(4, 2);
        w.put(3, 0);
        w.put(1, 1);
        w.put(8, 1);
        w.put(8, 1);
        w.put(8, 1);
        w.put(14, s.w);
        w.put(1, 1);
        w.put(14, s.h);
    }

    /// A GOP header with time code `frames` at 60 frames a second (drop_frame 0).
    pub fn gop(&mut self, frames: u32, closed: bool) {
        self.gop_link(frames, closed, false);
    }

    /// A GOP header with broken_link.
    pub fn gop_link(&mut self, frames: u32, closed: bool, broken: bool) {
        let w = &mut self.w;
        w.start(0xB8);
        w.put(1, 0);
        w.put(5, frames / 216_000 % 24);
        w.put(6, frames / 3600 % 60);
        w.put(1, 1);
        w.put(6, frames / 60 % 60);
        w.put(6, frames % 60);
        w.put(1, u32::from(closed));
        w.put(1, u32::from(broken));
    }

    /// user_data() with these bytes (identifier and structure).
    pub fn user_data_bytes(&mut self, bytes: &[u8]) {
        self.w.start(0xB2);
        self.w.bytes.extend_from_slice(bytes);
    }

    pub fn user_data(&mut self, len: usize) {
        self.w.start(0xB2);
        self.w.align();
        self.w.bytes.extend(std::iter::repeat_n(0xFF, len));
    }

    pub fn seq_end(&mut self) {
        self.w.start(0xB7);
    }

    pub fn picture(&mut self, p: Pic) {
        self.ptype = p.ptype;
        let w = &mut self.w;
        w.start(0x00);
        w.put(10, u32::from(p.tr));
        w.put(3, u32::from(p.ptype));
        w.put(16, u32::from(p.vbv_delay));
        if p.ptype == P || p.ptype == B {
            w.put(1, 0);
            w.put(3, 7);
        }
        if p.ptype == B {
            w.put(1, 0);
            w.put(3, 7);
        }
        w.put(1, 0);
        // picture coding extension: frame picture, progressive
        let f: [[u32; 2]; 2] = match p.ptype {
            I => [[15, 15], [15, 15]],
            P => [[2, 2], [15, 15]],
            _ => [[2, 2], [2, 2]],
        };
        w.start(0xB5);
        w.put(4, 8);
        for row in f {
            for v in row {
                w.put(4, v);
            }
        }
        w.put(2, 0); // intra_dc_precision
        w.put(2, 3); // frame picture
        let fl = p.flags;
        for b in [
            fl.tff,
            true,
            false,
            false,
            false,
            false,
            fl.rff,
            fl.progressive_frame,
            fl.progressive_frame,
            false,
        ] {
            // tff, fpfd, cmv, qst, intra_vlc, alt_scan, rff, chroma_420_type, progressive_frame,
            // composite
            w.put(1, u32::from(b));
        }
        for u in self.pic_user_data.clone() {
            self.user_data_bytes(&u);
        }
        if self.pad > 0 {
            let n = self.pad;
            self.user_data(n);
        }
        self.picture_data();
    }

    fn inc(&mut self, mut n: u32) {
        while n > 33 {
            self.w.code(tables::MB_ESCAPE);
            n -= 33;
        }
        let c = tables::MB_ADDR_INC
            .iter()
            .find(|c| u32::from(c.1) == n)
            .unwrap();
        self.w.code(c.0);
    }

    fn mb_type(&mut self, fwd: bool, bwd: bool, intra: bool) {
        let t = match self.ptype {
            I => tables::MB_TYPE_I,
            P => tables::MB_TYPE_P,
            _ => tables::MB_TYPE_B,
        };
        let c = t
            .iter()
            .find(|m| {
                !m.quant
                    && m.motion_forward == fwd
                    && m.motion_backward == bwd
                    && !m.pattern
                    && m.intra == intra
            })
            .unwrap();
        self.w.code(c.code);
    }

    fn zero_mv(&mut self) {
        let c = tables::MOTION_CODE.iter().find(|c| c.1 == 0).unwrap();
        self.w.code(c.0);
        self.w.code(c.0);
    }

    fn dc0(&mut self, luma: bool) {
        let t = if luma {
            tables::DC_SIZE_LUMA
        } else {
            tables::DC_SIZE_CHROMA
        };
        let c = t.iter().find(|c| c.1 == 0).unwrap();
        self.w.code(c.0);
    }

    fn picture_data(&mut self) {
        let (mw, rows) = (self.seq.mb_w(), self.seq.mb_h());
        for row in 0..rows {
            self.w.start((row + 1) as u8);
            self.w.put(5, 4);
            self.w.put(1, 0);
            match self.ptype {
                I => {
                    for _ in 0..mw {
                        self.inc(1);
                        self.mb_type(false, false, true);
                        for i in 0..6 {
                            self.dc0(i < 4);
                            self.w.code(tables::DCT_ZERO_EOB);
                        }
                    }
                }
                P => {
                    for inc in [1, mw - 1] {
                        self.inc(inc);
                        self.mb_type(true, false, false);
                        self.zero_mv();
                    }
                }
                _ => {
                    for inc in [1, mw - 1] {
                        self.inc(inc);
                        self.mb_type(false, true, false);
                        self.zero_mv();
                    }
                }
            }
        }
    }
}

/// How the pictures of a group are shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Cadence {
    /// Progressive frames, bottom field first (what the writer always made).
    Progressive,
    /// Interlaced video, top field first.
    Video,
    /// 3:2 soft telecine; the group's first frame is frame `phase` of the pattern.
    Film { phase: u32 },
}

/// How the k-th group of an MPEG-2 stream is written.
#[derive(Clone, Debug)]
pub struct GroupSpec {
    pub seq: Seq,
    /// Frames in the group (I P B B …, ending on an anchor).
    pub frames: u16,
    pub closed: bool,
    /// broken_link of the GOP header.
    pub broken_link: bool,
    /// Two B pictures before the I picture in display order (coded after it).
    pub leading: bool,
    /// Bytes of user data added to every picture.
    pub padding: usize,
    /// vbv_delay of every picture.
    pub vbv_delay: u16,
    /// Leave the last slice row out of the first P picture (a corrupt picture).
    pub corrupt: bool,
    /// End the group with sequence_end_code.
    pub seq_end: bool,
    /// How the pictures are shown.
    pub cadence: Cadence,
    /// User data after the GOP header (identifier and structure).
    pub gop_user_data: Vec<Vec<u8>>,
    /// User data after every picture coding extension.
    pub pic_user_data: Vec<Vec<u8>>,
}

impl Default for GroupSpec {
    fn default() -> Self {
        Self {
            seq: Seq::default(),
            frames: 30,
            closed: true,
            broken_link: false,
            leading: false,
            padding: 0,
            vbv_delay: 0xFFFF,
            corrupt: false,
            seq_end: false,
            cadence: Cadence::Progressive,
            gop_user_data: Vec::new(),
            pic_user_data: Vec::new(),
        }
    }
}

impl GroupSpec {
    /// The flags of display frame `k` of the group.
    pub fn flags(&self, k: u16) -> Flags {
        match self.cadence {
            Cadence::Progressive => Flags::PROGRESSIVE,
            Cadence::Video => Flags::VIDEO,
            Cadence::Film { phase } => Flags::film(phase + u32::from(k)),
        }
    }
}

/// The coded order of a group: anchors every 3 frames, the last frame an anchor, B pictures
/// between; with `leading`, the I picture is frame 2 and B pictures 0 and 1 follow it.
fn coded_order(frames: u16, leading: bool) -> Vec<Pic> {
    let first = if leading { 2 } else { 0 };
    let mut anchors: Vec<u16> = (first..frames).step_by(3).collect();
    if anchors.last() != Some(&(frames - 1)) {
        anchors.push(frames - 1);
    }
    let pic = |tr, ptype| Pic {
        tr,
        ptype,
        vbv_delay: 0xFFFF,
        flags: Flags::PROGRESSIVE,
    };
    let mut out = Vec::new();
    let mut prev: Option<u16> = None;
    for a in anchors {
        out.push(pic(a, if a == first { I } else { P }));
        let from = match prev {
            Some(p) => p + 1,
            None => 0,
        };
        for b in from..a {
            out.push(pic(b, B));
        }
        prev = Some(a);
    }
    out
}

/// One access unit of a written group: bytes, temporal_reference, picture type, fields
/// shown.
pub type Au = (Vec<u8>, u16, u8, i64);

/// One group as access units with the fields each is shown for.
pub fn m2v_group_fields(spec: &GroupSpec, time_code: u32) -> Vec<Au> {
    let mut b = Bld::new(spec.seq.clone());
    let mut out = Vec::new();
    let order = coded_order(spec.frames, spec.leading);
    let n = order.len();
    for (i, mut p) in order.into_iter().enumerate() {
        if i == 0 {
            b.seq();
            b.gop_link(time_code, spec.closed, spec.broken_link);
            for u in &spec.gop_user_data {
                b.user_data_bytes(u);
            }
        }
        p.vbv_delay = spec.vbv_delay;
        p.flags = spec.flags(p.tr);
        b.pad = spec.padding;
        b.pic_user_data.clone_from(&spec.pic_user_data);
        if spec.corrupt && p.ptype == P && out.len() == 1 {
            // a P picture whose last row has no slice
            let rows = b.seq.h;
            b.seq.h = rows - 16;
            b.picture(p);
            b.seq.h = rows;
        } else {
            b.picture(p);
        }
        if spec.seq_end && i + 1 == n {
            b.seq_end();
        }
        let fields = if spec.seq.progressive {
            2
        } else {
            p.flags.fields()
        };
        out.push((b.take(), p.tr, p.ptype, fields));
    }
    out
}

/// One group as access units: (bytes, temporal_reference, picture type).
pub fn m2v_group(spec: &GroupSpec, time_code: u32) -> Vec<(Vec<u8>, u16, u8)> {
    m2v_group_fields(spec, time_code)
        .into_iter()
        .map(|(b, tr, t, _)| (b, tr, t))
        .collect()
}

/// Time stamps a producer gives groups whose pictures are shown for their own fields (3:2
/// soft telecine and video mixed): each picture presented when the one before it in display
/// order ends, an anchor decoded when the anchor before it is presented, a B picture when it
/// is presented; arrival at the decoding time plus `delay`. `field` in 27 MHz ticks.
pub fn produce_fields(groups: &[Vec<Au>], field: i64, delay: i64) -> Vec<Sent> {
    let mut out = Vec::new();
    // presentation starts two frames in, so that the first anchor is decoded before it
    let mut base = 4 * field;
    let mut prev_anchor_pts = 0i64;
    for g in groups {
        let mut order: Vec<usize> = (0..g.len()).collect();
        order.sort_by_key(|&i| g[i].1);
        let mut pts = vec![0i64; g.len()];
        let mut t = base;
        for &i in &order {
            pts[i] = t;
            t += g[i].3 * field;
        }
        for (i, (data, _, ptype, _)) in g.iter().enumerate() {
            let dts = if *ptype == B {
                pts[i]
            } else {
                std::mem::replace(&mut prev_anchor_pts, pts[i])
            };
            out.push(Sent {
                data: data.clone(),
                pts: pts[i] / 300,
                dts: dts / 300,
                arrival: dts + delay,
                loss: false,
            });
        }
        base = t;
    }
    out
}

/// Cuts an interlaced MPEG-2 elementary stream into groups (from one access unit with a
/// sequence header to the next) of access units (a picture with the headers before it and
/// the sequence end after it), with temporal_reference, picture_coding_type and the fields
/// each picture is shown for (three with repeat_first_field).
pub fn split_m2v(es: &[u8]) -> Vec<Vec<Au>> {
    let starts: Vec<usize> = (0..es.len().saturating_sub(3))
        .filter(|&i| es[i] == 0 && es[i + 1] == 0 && es[i + 2] == 1)
        .collect();
    let mut groups: Vec<Vec<Au>> = Vec::new();
    let mut au_start = 0;
    let mut seq = false;
    let mut pic: Option<(u16, u8, i64)> = None;
    let flush = |end: usize, seq: bool, pic: (u16, u8, i64), from: usize, gs: &mut Vec<Vec<Au>>| {
        if seq || gs.is_empty() {
            gs.push(Vec::new());
        }
        gs.last_mut()
            .unwrap()
            .push((es[from..end].to_vec(), pic.0, pic.1, pic.2));
    };
    for &s in &starts {
        let code = es[s + 3];
        if matches!(code, 0xB3 | 0xB8 | 0x00)
            && let Some(p) = pic
        {
            flush(s, seq, p, au_start, &mut groups);
            au_start = s;
            seq = false;
            pic = None;
        }
        match code {
            0xB3 => seq = true,
            0x00 => {
                let tr = (u16::from(es[s + 4]) << 2) | u16::from(es[s + 5] >> 6);
                let t = (es[s + 5] >> 3) & 7;
                pic = Some((tr, t, 2));
            }
            // picture coding extension: top_field_first and repeat_first_field
            0xB5 if es[s + 4] >> 4 == 8 => {
                if let Some(p) = pic.as_mut() {
                    let rff = es[s + 7] & 0x02 != 0;
                    p.2 = if rff { 3 } else { 2 };
                }
            }
            _ => {}
        }
    }
    if let Some(p) = pic {
        flush(es.len(), seq, p, au_start, &mut groups);
    }
    groups
}

/// Runs groups through a gate of `target` (field period `field`, 27 MHz) with `cfg` and ends
/// the input.
pub fn run_fields_with(
    target: VideoTarget,
    gc: GateConfig,
    gs: &[Vec<Au>],
    field: i64,
) -> (Log, Vec<Sent>) {
    let sent = produce_fields(gs, field, HZ / 10);
    let mut g = VideoGate::new("video", target, gc).unwrap();
    g.start(
        Ticks27(0),
        &info(CodecId::Mpeg2Video, Rational::MPEG_90K, Vec::new()),
    );
    let mut log = Log::default();
    run_video(&mut g, &sent, &mut log);
    let end = sent.last().unwrap().arrival + HZ / 100;
    g.end(Ticks27(end));
    log.drain(end, &mut g);
    (log, sent)
}

/// [`run_fields_with`] with the default configuration.
pub fn run_fields(target: VideoTarget, gs: &[Vec<Au>], field: i64) -> (Log, Vec<Sent>) {
    run_fields_with(target, cfg(), gs, field)
}

/// Whether the gate switched into passthrough.
pub fn entered(log: &Log) -> bool {
    log.switches
        .iter()
        .any(|s| matches!(s.1, SwitchPlan::ToPassthrough { .. }))
}

/// Every released access unit is the input's, in order, from the entry on; the last has the
/// end of sequence appended, unless the input's ends with one.
pub fn bit_exact(log: &Log, sent: &[Sent]) {
    let first = &log.released[0].data;
    let start = sent.iter().position(|s| &s.data == first).unwrap();
    let n = log.released.len();
    for (k, a) in log.released.iter().enumerate() {
        let input = &sent[start + k].data;
        let own_end = input.ends_with(&[0, 0, 1, 0xB7]);
        if k + 1 == n && !own_end {
            assert_eq!(&a.data[..a.data.len() - 4], &input[..]);
            assert!(a.data.ends_with(&[0, 0, 1, 0xB7]));
        } else {
            assert_eq!(&a.data, input, "access unit {k}");
        }
    }
}

// ------------------------------------------------------------------ the simulated producer

/// One access unit as the producer sends it: bytes, input PTS and DTS (90 kHz), arrival.
#[derive(Clone, Debug)]
pub struct Sent {
    pub data: Vec<u8>,
    pub pts: i64,
    pub dts: i64,
    pub arrival: i64,
    pub loss: bool,
}

/// Time stamps a producer at `period` (27 MHz) whose clock runs `ppm` fast gives MPEG-2 access
/// units of consecutive groups (IBBP: decoding one frame ahead of presentation). Arrival is
/// the DTS on our clock plus `delay`.
pub fn produce_m2v(
    groups: &[Vec<(Vec<u8>, u16, u8)>],
    period: i64,
    ppm: f64,
    delay: i64,
) -> Vec<Sent> {
    let mut out = Vec::new();
    let mut base = 0i64;
    for g in groups {
        let n = g.len() as i64;
        for (k, (data, tr, ptype)) in g.iter().enumerate() {
            let pts = base + (i64::from(*tr) + 1) * period;
            let dts = if *ptype == B {
                pts
            } else {
                base + k as i64 * period
            };
            let ours = (dts as f64 / (1.0 + ppm * 1e-6)) as i64;
            out.push(Sent {
                data: data.clone(),
                pts: pts / 300,
                dts: dts / 300,
                arrival: ours + delay,
                loss: false,
            });
        }
        base += n * period;
    }
    out
}

pub fn info(codec: CodecId, time_base: Rational, extradata: Vec<u8>) -> StreamInfo {
    StreamInfo {
        index: StreamIndex(1),
        codec,
        time_base,
        extradata,
        video: Default::default(),
        audio: Default::default(),
        language: None,
    }
}

pub fn target_720p() -> VideoTarget {
    VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
        codec: VideoCodec::Mpeg2,
        width: 1280,
        height: 720,
        scan: Scan::Progressive,
        frame_rate: (60_000, 1_001),
        max_bps: 10_000_000,
        max_buffer_delay: Ticks27::from_secs(1),
        h264_profile_idc: 100,
        h264_level_idc: 40,
        m2v_profile: tb_m2v_verify::Profile::A53,
        max_group: Ticks27::from_secs(1),
        sidecar_captions: false,
        origin: Ticks27(0),
        encoder_buffer_delay: Ticks27::from_ms(500),
        encoder_rap_slack: None,
        rx_bps: 96_000_000,
        pcr_ms: 30,
        m2v_vbv_delay: tb_passthrough::VbvDelay::Accept,
    }
}

/// A 480i29.97 MPEG-2 program (704×480, the server's 480i) under SCTE 43's rules.
pub fn target_480i() -> VideoTarget {
    VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
        width: 704,
        height: 480,
        scan: Scan::Interlaced,
        frame_rate: (30_000, 1_001),
        max_bps: 8_000_000,
        m2v_profile: tb_m2v_verify::Profile::Scte43Qam256,
        rx_bps: 18_000_000,
        ..target_720p()
    }
}

/// A 480-line interlaced 29.97 Hz sequence at Main level (8 Mbit/s, vbv_buffer_size 112).
pub fn seq_480i(w: u32, aspect: u8) -> Seq {
    Seq {
        w,
        h: 480,
        aspect,
        frc: 4,
        bit_rate: 20_000,
        vbv: 112,
        pli: 0x48,
        progressive: false,
    }
}

pub const P2997: i64 = 900_900;

pub fn target_tiny() -> VideoTarget {
    VideoTarget {
        h264_widths: Vec::new(),
        display_aspect: None,
        width: 64,
        height: 48,
        max_bps: 1_000_000,
        m2v_profile: tb_m2v_verify::Profile::H262,
        ..target_720p()
    }
}

pub const P5994: i64 = 450_450;

/// Everything a gate said.
#[derive(Default, Debug)]
pub struct Log {
    pub released: Vec<ReleasedAu>,
    pub decoded: usize,
    /// The arrival of each access unit given to the decoder, in order, and how many switches
    /// had been planned when it was.
    pub decoded_at: Vec<(i64, usize)>,
    pub switches: Vec<(i64, SwitchPlan)>,
    pub events: Vec<ModeEvent>,
    /// (time, claims) sampled when a group was released.
    pub claims: Vec<ClaimInterval>,
}

impl Log {
    pub fn drain(&mut self, now: i64, g: &mut VideoGate) {
        while let Some(o) = g.poll() {
            match o {
                VideoOutput::Release(v) => {
                    self.released.extend(v);
                    for c in g.claims() {
                        if !self.claims.contains(&c) {
                            self.claims.push(c);
                        }
                    }
                }
                VideoOutput::Decode(v) => {
                    self.decoded += v.len();
                    let n = self.switches.len();
                    self.decoded_at.extend(v.iter().map(|d| (d.arrival.0, n)));
                }
                VideoOutput::Switch(s) => self.switches.push((now, s)),
                VideoOutput::Event(e) => {
                    println!("{e}");
                    self.events.push(e);
                }
            }
        }
    }

    pub fn rules(&self) -> Vec<String> {
        let mut v: Vec<String> = self
            .events
            .iter()
            .flat_map(|e| e.reasons.iter().map(|r| r.rule.id.clone()))
            .collect();
        v.sort();
        v.dedup();
        v
    }
}

/// Feeds the access units at their arrival times (ticking every 10 ms between them).
pub fn run_video(g: &mut VideoGate, sent: &[Sent], log: &mut Log) {
    let mut now = sent.first().map_or(0, |s| s.arrival);
    for s in sent {
        while now + 270_000 < s.arrival {
            now += 270_000;
            g.tick(Ticks27(now));
            log.drain(now, g);
        }
        now = now.max(s.arrival);
        let p = Packet {
            stream: StreamIndex(1),
            pts: Some(s.pts),
            dts: Some(s.dts),
            duration: None,
            keyframe: false,
            data: s.data.clone(),
        };
        g.push(Ticks27(now), &p, Ticks27(s.arrival), s.loss);
        log.drain(now, g);
    }
}

/// Checks the claims against the multiplexer's model of what was released: every access
/// unit, delivered from max(previous end, DTS − D) at the claim in force when it starts, ends
/// by its DTS; the claim never exceeds `max_bps`.
pub fn check_claims(log: &Log, max_bps: u64) {
    let mut end = i64::MIN;
    let mut d = 0i64;
    for au in &log.released {
        if let Some(p) = au.reconfig {
            d = p.buffer_delay.0;
            end = i64::MIN;
        }
        let from = end.max(au.dts.0 - d);
        let rate = log
            .claims
            .iter()
            .filter(|c| c.from.0 <= from && from < c.until.0)
            .map(|c| c.rate.ts_bps)
            .max()
            .unwrap_or_else(|| {
                panic!("no claim at {from} for the access unit of DTS {}", au.dts.0)
            });
        let pk = (au.data.len() as u64 + 19).div_ceil(184);
        end = from + (u128::from(pk) * 1504 * 27_000_000).div_ceil(u128::from(rate)) as i64;
        assert!(end <= au.dts.0, "late by {} ticks", end - au.dts.0);
        if au.ends_stream {
            end = i64::MIN;
        }
    }
    assert!(log.claims.iter().all(|c| c.rate.es_bps <= max_bps));
}

// ------------------------------------------------------------------ audio

/// AC-3 stereo frames at 192 kbit/s of a quiet tone, dialnorm 24.
pub fn ac3_frames(n: usize) -> Vec<Vec<u8>> {
    use tb_ac3::{AudioCodingMode, BitRate, Config, Encoder};
    let cfg = Config::new(AudioCodingMode::STEREO, false, BitRate::Kbps192).unwrap();
    let mut enc = Encoder::new(cfg);
    let mut out = Vec::new();
    for k in 0..n {
        let s: Vec<f32> = (0..1536)
            .map(|i| ((k * 1536 + i) as f32 * 0.05).sin() * 0.1)
            .collect();
        out.push(enc.encode_frame(&[&s, &s]).unwrap().to_vec());
    }
    out
}

/// E-AC-3 stereo frames at 192 kbit/s.
pub fn eac3_frames(n: usize) -> Vec<Vec<u8>> {
    use tb_ac3::{AnyEncoder, AudioCodingMode, Eac3BitRate, Eac3Config};
    let rate = Eac3BitRate::from_kbps(192).unwrap();
    let cfg = Eac3Config::new(AudioCodingMode::STEREO, false, rate).unwrap();
    let mut enc = AnyEncoder::new(cfg);
    let silence = [0.0f32; 1536];
    (0..n)
        .map(|_| enc.encode_frame(&[&silence, &silence]).unwrap().to_vec())
        .collect()
}

#[derive(Default, Debug)]
pub struct ALog {
    pub released: Vec<ReleasedFrame>,
    pub decoded: usize,
    pub switches: Vec<AudioSwitch>,
    pub events: Vec<ModeEvent>,
}

impl ALog {
    pub fn drain(&mut self, g: &mut AudioGate) {
        while let Some(o) = g.poll() {
            match o {
                AudioOutput::Release(f) => self.released.push(f),
                AudioOutput::Decode(v) => self.decoded += v.len(),
                AudioOutput::Switch(s) => self.switches.push(s),
                AudioOutput::Event(e) => {
                    println!("{e}");
                    self.events.push(e);
                }
            }
        }
    }
}

/// A gate config for tests: the defaults.
pub fn cfg() -> GateConfig {
    GateConfig::default()
}
