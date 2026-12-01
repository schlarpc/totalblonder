//! Helpers of the worker's integration tests: an encoder on the worker binary of this build,
//! synthetic moving pictures, a loop that feeds and collects, and a small reader of the
//! H.264 syntax the tests check (written here from H.264 §7.3, independent of the code that
//! makes the stream).
#![allow(dead_code, reason = "each test binary uses a part")]
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::time::{Duration, Instant};

use tb_encoder_client::proto::params::{FrameRate, RateCap, Scan, SessionParams};
use tb_encoder_client::{
    AccessUnit, Encoder, EncoderConfig, EncoderPool, Event, PicStruct, RateTicket, Sei, SubmitError,
};
use tb_h264::au::Assembler;
use tb_h264::nal::{Nal, split_annex_b};
use tb_h264::rules::Rule;
use tb_h264::verify::{AuTiming, Config, Verifier};

pub const WORKER: &str = env!("CARGO_BIN_EXE_tb-encworker");

pub fn config() -> EncoderConfig {
    // best effort: these tests also run where there are no user namespaces (the Nix build
    // sandbox)
    let mut c = EncoderConfig::best_effort(WORKER);
    c.sandbox.set_stderr(tb_sandbox::Stderr::Inherit);
    // A busy machine (the tests of `nix flake check` all at once) can keep a worker from
    // answering a heartbeat within the default 2 s: the watchdog then kills it, the pictures
    // in flight are lost, and a test of what a worker codes sees a restart instead. Only the
    // fault tests are about the watchdog, with their own times.
    c.watchdog.stall_ms = 20_000;
    c.watchdog.startup_ms = 20_000;
    c.watchdog.heartbeat_timeout_ms = 20_000;
    c
}

pub fn params(w: u32, h: u32, rate: FrameRate, scan: Scan, bps: u64) -> SessionParams {
    let mut p = SessionParams::new(w, h, rate, scan, RateCap::with_standard_delay(bps));
    p.threads = 2;
    p
}

pub fn open(c: EncoderConfig, p: SessionParams) -> Encoder {
    let mut e = EncoderPool::new(c).unwrap().open("test", p).unwrap();
    assert!(e.wait_ready(Duration::from_secs(30)), "worker not ready");
    e
}

/// Moving test pictures: a fixed textured plane (noise and gradients, made once) seen
/// through a window that moves a little each frame, so that every picture differs from the
/// last and motion search has something to find.
pub struct Source {
    w: usize,
    h: usize,
    big: [Vec<u8>; 3],
    bw: [usize; 3],
}

const MARGIN: usize = 128;

impl Source {
    pub fn new(w: u32, h: u32) -> Self {
        let (w, h) = (w as usize, h as usize);
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut plane = |pw: usize, ph: usize, bias: u32| {
            let mut v = vec![0u8; pw * ph];
            for y in 0..ph {
                for x in 0..pw {
                    let g = ((x * 3 + y * 2) / 5) as u32 + bias;
                    let blocks = if (x / 24 + y / 16) % 3 == 0 { 60 } else { 0 };
                    let n = (rnd() % 48) as u32;
                    v[y * pw + x] = (16 + (g + blocks + n) % 220) as u8;
                }
            }
            v
        };
        let (bw, bh) = (w + 2 * MARGIN, h + 2 * MARGIN);
        let y = plane(bw, bh, 0);
        let u = plane(bw / 2, bh / 2, 40);
        let v = plane(bw / 2, bh / 2, 90);
        Self {
            w,
            h,
            big: [y, u, v],
            bw: [bw, bw / 2, bw / 2],
        }
    }

    /// Picture `n` into Y, U, V planes (rows unpadded).
    pub fn fill(&self, n: u64, planes: [&mut [u8]; 3]) {
        let t = n as usize;
        let (dx, dy) = ((t * 5) % (2 * MARGIN), (t * 3) % (2 * MARGIN));
        for (i, dst) in planes.into_iter().enumerate() {
            let (pw, ph, sx, sy) = if i == 0 {
                (self.w, self.h, dx, dy)
            } else {
                (self.w / 2, self.h / 2, dx / 2, dy / 2)
            };
            for r in 0..ph {
                let s = (r + sy) * self.bw[i] + sx;
                dst[r * pw..(r + 1) * pw].copy_from_slice(&self.big[i][s..s + pw]);
            }
        }
    }
}

/// What a run gives back.
#[derive(Debug, Default)]
pub struct Run {
    pub aus: Vec<AccessUnit>,
    pub events: Vec<Event>,
    /// The PTS of each picture submitted, in order.
    pub submitted: Vec<i64>,
    /// Tickets issued, and the number of pictures submitted before each.
    pub tickets: Vec<(RateTicket, RateCap, usize)>,
}

/// Feeds `frames` pictures with PTS `pts(i)`, SEI `sei(i)`; before picture `i` calls
/// `before(i, enc, run)`; drains at the end and collects everything.
pub fn run(
    e: &mut Encoder,
    src: &Source,
    frames: u64,
    pts: impl Fn(u64) -> i64,
    sei: impl Fn(u64) -> Vec<Sei>,
    before: impl FnMut(u64, &mut Encoder, &mut Run),
) -> Run {
    let ordinary = PicStruct::ordinary(e.params().scan);
    run_shown(e, src, frames, pts, |_| ordinary, sei, before)
}

/// [`run`] with picture `i` shown as `shown(i)` (film mode).
pub fn run_shown(
    e: &mut Encoder,
    src: &Source,
    frames: u64,
    pts: impl Fn(u64) -> i64,
    shown: impl Fn(u64) -> PicStruct,
    sei: impl Fn(u64) -> Vec<Sei>,
    mut before: impl FnMut(u64, &mut Encoder, &mut Run),
) -> Run {
    let mut r = Run::default();
    let end = Instant::now() + Duration::from_secs(600);
    for i in 0..frames {
        before(i, e, &mut r);
        loop {
            let res = match e.slot() {
                Ok(mut slot) => {
                    src.fill(i, slot.planes_mut().unwrap());
                    slot.submit_shown(pts(i), shown(i), false, sei(i))
                }
                Err(err) => Err(err),
            };
            match res {
                Ok(()) => {
                    r.submitted.push(pts(i));
                    break;
                }
                Err(SubmitError::Full | SubmitError::Unavailable) => {
                    // a test may wait; the server drops and counts
                    e.wait(Instant::now() + Duration::from_millis(5));
                    collect(e, &mut r);
                    assert!(Instant::now() < end, "stuck: {:?}", r.events);
                }
                Err(err) => panic!("{err:?}"),
            }
        }
        collect(e, &mut r);
    }
    e.drain().unwrap();
    while !r.events.iter().any(|ev| matches!(ev, Event::Drained)) {
        e.wait(Instant::now() + Duration::from_millis(20));
        collect(e, &mut r);
        assert!(Instant::now() < end, "no Drained: {:?}", r.events);
    }
    collect(e, &mut r);
    r
}

pub fn collect(e: &mut Encoder, r: &mut Run) {
    while let Some(au) = e.poll() {
        r.aus.push(au);
    }
    r.events.extend(e.events());
}

/// Rules the stream breaks on purpose, by the verifier's strict reading:
///
/// - `VUI-CHROMA-LOC`: libx264 writes `chroma_loc_info_present_flag` only for
///   `chroma_sample_loc_type` 1 to 5. The pictures are sited as MPEG-2 4:2:0 (type 0, which
///   is also what an absent element means), so signaling a type x264 can write would be
///   false.
pub const EXPECTED: [&str; 1] = ["VUI-CHROMA-LOC"];

fn expected(r: Rule) -> bool {
    EXPECTED.contains(&r.info().id)
}

/// The server's H.264 cable verifier (`tb_h264::verify`) on every access unit, with its own
/// DTS and PTS (27 MHz), group by group (a group starts at an IDR picture); returns the
/// blocking findings that are not expected, and every expected rule seen.
pub fn verify(aus: &[AccessUnit], field_ticks: i64) -> (Vec<String>, Vec<&'static str>) {
    let mut asm = Assembler::new();
    let mut assembled = Vec::new();
    for au in aus {
        let (nals, _) = split_annex_b(&au.data);
        for n in nals {
            assembled.extend(asm.push(Nal::new(n.to_vec()).unwrap()));
        }
    }
    assembled.extend(asm.finish());
    assert_eq!(
        assembled.len(),
        aus.len(),
        "access units as the verifier cuts them"
    );
    let mut v = Verifier::new(Config {
        field_ticks: Some(field_ticks),
        ..Config::default()
    });
    let (mut bad, mut seen) = (Vec::new(), Vec::new());
    let mut judge = |verdict: tb_h264::verify::GroupVerdict| {
        for f in verdict.blocking() {
            if expected(f.rule) {
                if !seen.contains(&f.rule.info().id) {
                    seen.push(f.rule.info().id);
                }
            } else {
                bad.push(format!("{} AU {}: {}", f.citation(), f.au, f.message));
            }
        }
    };
    for (k, (a, ours)) in assembled.iter().zip(aus).enumerate() {
        if k > 0 && ours.idr {
            judge(v.end_group(Some(ours.dts * 300)));
        }
        let _ = v.push(
            a,
            AuTiming {
                dts: ours.dts * 300,
                pts: ours.pts * 300,
            },
        );
    }
    judge(v.end_group(None));
    (bad, seen)
}

/// A 29.97/59.94 grid as the server makes it: 27 MHz times from an origin, rounded to
/// 90 kHz (half up).
pub fn grid(rate: FrameRate, origin_27: i64) -> impl Fn(u64) -> i64 {
    let (n, d) = rate.rational();
    move |k| {
        let t = origin_27 + (k as i64) * 27_000_000 * i64::from(d) / i64::from(n);
        (t + 150).div_euclid(300)
    }
}

// ---------------------------------------------------------------------------------------------
// H.264 syntax, read here

/// NAL units of an access unit: (type, payload without the header, emulation prevention
/// removed).
pub fn nals(b: &[u8]) -> Vec<(u8, Vec<u8>)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= b.len() {
        if b[i] == 0 && b[i + 1] == 0 && b[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let mut out = Vec::new();
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).map_or(b.len(), |n| n - 3);
        // a 4-byte start code's leading zero belongs to no NAL unit
        while e > s && b[e - 1] == 0 && starts.get(k + 1).is_some() {
            e -= 1;
        }
        let raw = &b[s..e];
        let t = raw[0] & 0x1f;
        let mut rbsp = Vec::with_capacity(raw.len());
        let mut zeros = 0;
        for &c in &raw[1..] {
            if zeros >= 2 && c == 3 {
                zeros = 0;
                continue;
            }
            zeros = if c == 0 { zeros + 1 } else { 0 };
            rbsp.push(c);
        }
        out.push((t, rbsp));
    }
    out
}

pub struct Bits<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Bits<'a> {
    pub fn new(b: &'a [u8]) -> Self {
        Self { b, pos: 0 }
    }
    pub fn u(&mut self, n: u32) -> u32 {
        let mut v = 0;
        for _ in 0..n {
            let byte = self.b[self.pos / 8];
            v = (v << 1) | u32::from((byte >> (7 - self.pos % 8)) & 1);
            self.pos += 1;
        }
        v
    }
    pub fn flag(&mut self) -> bool {
        self.u(1) == 1
    }
    pub fn ue(&mut self) -> u32 {
        let mut z = 0;
        while self.u(1) == 0 {
            z += 1;
        }
        (1 << z) - 1 + self.u(z)
    }
    pub fn se(&mut self) -> i32 {
        let k = self.ue();
        if k % 2 == 1 {
            k.div_ceil(2) as i32
        } else {
            -((k / 2) as i32)
        }
    }
}

/// The SPS fields the cable rules constrain (H.264 §7.3.2.1.1, Annex E.1.1).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Sps {
    pub profile_idc: u32,
    pub constraint_flags: u32,
    pub level_idc: u32,
    pub chroma_format_idc: u32,
    pub num_ref_frames: u32,
    pub gaps_allowed: bool,
    pub width_mbs: u32,
    pub height_map_units: u32,
    pub frame_mbs_only: bool,
    pub mbaff: bool,
    pub crop: (u32, u32, u32, u32),
    pub vui: bool,
    pub aspect_ratio_idc: Option<u32>,
    pub video_format: Option<u32>,
    pub full_range: Option<bool>,
    pub color: Option<(u32, u32, u32)>,
    pub timing: Option<(u32, u32, bool)>,
    pub nal_hrd: bool,
    pub vcl_hrd: bool,
    pub pic_struct_present: bool,
    pub max_num_reorder: Option<u32>,
    pub max_dec_frame_buffering: Option<u32>,
}

fn skip_scaling_list(r: &mut Bits<'_>, size: usize) {
    let (mut last, mut next) = (8i32, 8i32);
    for _ in 0..size {
        if next != 0 {
            next = (last + r.se() + 256) % 256;
        }
        last = if next == 0 { last } else { next };
    }
}

fn skip_hrd(r: &mut Bits<'_>) {
    let cnt = r.ue() + 1;
    r.u(4);
    r.u(4);
    for _ in 0..cnt {
        r.ue();
        r.ue();
        r.u(1);
    }
    r.u(5);
    r.u(5);
    r.u(5);
    r.u(5);
}

pub fn parse_sps(b: &[u8]) -> Sps {
    let mut r = Bits::new(b);
    let mut s = Sps {
        profile_idc: r.u(8),
        constraint_flags: r.u(8),
        level_idc: r.u(8),
        ..Sps::default()
    };
    r.ue(); // seq_parameter_set_id
    s.chroma_format_idc = 1;
    if [100, 110, 122, 244, 44, 83, 86, 118, 128, 138, 139, 134, 135].contains(&s.profile_idc) {
        s.chroma_format_idc = r.ue();
        if s.chroma_format_idc == 3 {
            r.u(1);
        }
        r.ue();
        r.ue();
        r.u(1);
        if r.flag() {
            for i in 0..8 {
                if r.flag() {
                    skip_scaling_list(&mut r, if i < 6 { 16 } else { 64 });
                }
            }
        }
    }
    r.ue(); // log2_max_frame_num_minus4
    let poc = r.ue();
    if poc == 0 {
        r.ue();
    } else if poc == 1 {
        r.u(1);
        r.se();
        r.se();
        for _ in 0..r.ue() {
            r.se();
        }
    }
    s.num_ref_frames = r.ue();
    s.gaps_allowed = r.flag();
    s.width_mbs = r.ue() + 1;
    s.height_map_units = r.ue() + 1;
    s.frame_mbs_only = r.flag();
    if !s.frame_mbs_only {
        s.mbaff = r.flag();
    }
    r.u(1); // direct_8x8_inference
    if r.flag() {
        s.crop = (r.ue(), r.ue(), r.ue(), r.ue());
    }
    s.vui = r.flag();
    if s.vui {
        if r.flag() {
            let idc = r.u(8);
            s.aspect_ratio_idc = Some(idc);
            if idc == 255 {
                r.u(16);
                r.u(16);
            }
        }
        if r.flag() {
            r.u(1);
        }
        if r.flag() {
            s.video_format = Some(r.u(3));
            s.full_range = Some(r.flag());
            if r.flag() {
                s.color = Some((r.u(8), r.u(8), r.u(8)));
            }
        }
        if r.flag() {
            r.ue();
            r.ue();
        }
        if r.flag() {
            s.timing = Some((r.u(32), r.u(32), r.flag()));
        }
        s.nal_hrd = r.flag();
        if s.nal_hrd {
            skip_hrd(&mut r);
        }
        s.vcl_hrd = r.flag();
        if s.vcl_hrd {
            skip_hrd(&mut r);
        }
        if s.nal_hrd || s.vcl_hrd {
            r.u(1);
        }
        s.pic_struct_present = r.flag();
        if r.flag() {
            r.u(1);
            r.ue();
            r.ue();
            r.ue();
            r.ue();
            s.max_num_reorder = Some(r.ue());
            s.max_dec_frame_buffering = Some(r.ue());
        }
    }
    s
}

/// SEI messages of an SEI NAL unit's RBSP: (payloadType, payload).
pub fn sei_messages(rbsp: &[u8]) -> Vec<(u32, Vec<u8>)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < rbsp.len() && rbsp[i] != 0x80 {
        let mut t = 0u32;
        while rbsp[i] == 0xff {
            t += 255;
            i += 1;
        }
        t += u32::from(rbsp[i]);
        i += 1;
        let mut n = 0usize;
        while rbsp[i] == 0xff {
            n += 255;
            i += 1;
        }
        n += usize::from(rbsp[i]);
        i += 1;
        out.push((t, rbsp[i..i + n].to_vec()));
        i += n;
    }
    out
}

/// The buffer model the encoder is held to, from the decoder's side (x264's VBV): the buffer
/// fills at the rate up to its size between pictures and each picture's bits leave it at
/// once; it must never go below zero. `caps(i)` gives the cap of access unit `i` in coding
/// order. Returns the lowest fullness seen, in bits.
pub fn leaky_bucket(aus: &[AccessUnit], fps: f64, caps: impl Fn(usize) -> RateCap) -> f64 {
    let first = caps(0);
    let mut fill = first.vbv_bits as f64;
    let mut low = fill;
    for (i, au) in aus.iter().enumerate() {
        let c = caps(i);
        fill = fill.min(c.vbv_bits as f64);
        let bits = (au.data.len() * 8) as f64;
        fill -= bits;
        low = low.min(fill);
        assert!(
            fill >= 0.0,
            "buffer underflow at access unit {i} ({} bits, cap {c:?})",
            bits
        );
        fill = (fill + c.max_bps as f64 / fps).min(c.vbv_bits as f64);
    }
    low
}
