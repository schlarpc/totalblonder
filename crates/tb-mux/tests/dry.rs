//! The guarantee that a video PID never runs dry (`tb_mux` module documentation, SPEC §6.6):
//! the first packet of every video PES leaves at least `VIDEO_DRY_MARGIN` before the largest
//! DTS sent before it, whatever the encoder does: late pictures, missing pictures, a stream
//! that stops, a switch to a stream that comes late. Streams with real headers (MPEG-2 from
//! `tb-m2v-syntax`, H.264 from the `tb-h264` fixtures), so the mux can make its repeats.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    missing_docs,
    reason = "tests"
)]

mod common;
use common::*;

use tb_m2v_syntax::PicType;
use tb_m2v_syntax::headers::{PicInfo, SeqInfo, write_headers, write_skip_slices};
use tb_m2v_syntax::profile::{Profile, SeqConfig, check};
use tb_mux::{Mux, PushError, VIDEO_DRY_MARGIN, VideoAu, VideoReconfig};
use tb_ts::Stc;

const VPID: u16 = 0x31;

fn seq() -> SeqInfo {
    let c = SeqConfig {
        width: 704,
        height: 480,
        fps_n: 30_000,
        fps_d: 1001,
        interlaced: true,
        aspect: 2,
        max_bitrate: 4_000_000,
        vbv_bits: 112 * 16_384,
        color: None,
    };
    SeqInfo {
        width: 704,
        height: 480,
        interlaced: true,
        par: check(&c, Profile::Scte43Qam256).unwrap(),
    }
}

/// The marker of a real access unit (user data), so the output tells it from a repeat.
const MARK: [u8; 6] = [0, 0, 1, 0xB2, 0x7B, 0x7B];

/// The same for H.264: filler data (nal_unit_type 12) after the picture.
const MARK_AVC: [u8; 8] = [0, 0, 1, 0x0C, 0xFF, 0xFF, 0xFF, 0x80];

/// An MPEG-2 stream of closed GOPs of 15 (I P B B ...), every GOP with a sequence header,
/// DTS from `t0`; each access unit about `bytes` long. Its last access unit ends the sequence
/// when `end`.
fn mpeg2(t0: u64, n: usize, bytes: usize, end: bool) -> Vec<VideoAu> {
    const ORDER: [u64; 15] = [0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 12, 10, 11, 14, 13];
    let s = seq();
    (0..n)
        .map(|j| {
            let gop = j as u64 / 15;
            let k = j % 15;
            let disp = gop * 15 + ORDER[k];
            let ty = if k == 0 {
                PicType::I
            } else if ORDER[k] > ORDER[..k].iter().copied().max().unwrap_or(0) {
                PicType::P
            } else {
                PicType::B
            };
            let p = PicInfo {
                pic_type: ty,
                disp,
                time: disp,
                tref_base: gop * 15,
                f_code: [[3; 2]; 2],
                tff: true,
                rff: false,
                frame_pred_frame_dct: true,
                intra_vlc_format: false,
                alt_scan: false,
                progressive_frame: false,
            };
            let mut data = Vec::new();
            write_headers(&mut data, &s, &p, k == 0, k == 0, &[]);
            data.extend_from_slice(&MARK);
            write_skip_slices(&mut data, 44, 30, PicType::P, true);
            data.resize(data.len().max(bytes), 0);
            if end && j + 1 == n {
                data.extend_from_slice(&[0, 0, 1, 0xB7]);
            }
            VideoAu {
                data,
                pts: Stc(t0 + (disp + 1) * FRAME),
                dts: Stc(t0 + j as u64 * FRAME),
                keyframe: k == 0,
                max_bps: None,
                reconfig: None,
            }
        })
        .collect()
}

/// A 3:2 film stream (24 pictures a second on 29.97 Hz fields): pictures of three and two
/// fields in turn, I and P only (closed GOPs of 15, every one with a sequence header), each
/// picture's first field the parity of where it starts on the field grid, its PTS there.
/// The key frames start on the top and the bottom field in turn (a GOP of 15 pictures is 37
/// or 38 fields).
fn film_mpeg2(t0: u64, n: usize, bytes: usize) -> Vec<VideoAu> {
    let s = seq();
    let field = FRAME / 2;
    let mut at = 0u64; // the field this picture starts at
    (0..n)
        .map(|j| {
            let k = j % 15;
            let three = j % 2 == 0;
            let p = PicInfo {
                pic_type: if k == 0 { PicType::I } else { PicType::P },
                disp: j as u64,
                time: at / 2,
                tref_base: (j - k) as u64,
                f_code: [[3; 2]; 2],
                tff: at.is_multiple_of(2),
                rff: three,
                frame_pred_frame_dct: true,
                intra_vlc_format: false,
                alt_scan: false,
                progressive_frame: true,
            };
            let mut data = Vec::new();
            write_headers(&mut data, &s, &p, k == 0, k == 0, &[]);
            data.extend_from_slice(&MARK);
            write_skip_slices(&mut data, 44, 30, PicType::P, true);
            data.resize(data.len().max(bytes), 0);
            // (no B pictures: each is shown when the next is decoded, a frame period on)
            let au = VideoAu {
                data,
                pts: Stc(t0 + at * field + FRAME),
                dts: Stc(t0 + at * field),
                keyframe: k == 0,
                max_bps: None,
                reconfig: None,
            };
            at += if three { 3 } else { 2 };
            au
        })
        .collect()
}

/// One video PES as it left the mux.
#[derive(Debug, Clone)]
struct Pes {
    first: u64,
    last: u64,
    dts: u64,
    /// (for a reader of a failure's output)
    #[allow(dead_code, reason = "debug output")]
    pts: u64,
    data: Vec<u8>,
}

impl Pes {
    fn real(&self) -> bool {
        self.data.windows(6).any(|w| w == MARK) || self.data.windows(8).any(|w| w == MARK_AVC)
    }

    fn key(&self) -> bool {
        self.data.windows(4).any(|w| w == [0, 0, 1, 0xB8])
            || (self.data.windows(8).any(|w| w == MARK_AVC) && tb_h264::repeat::has_idr(&self.data))
    }
}

/// Runs the mux with `aus` pushed at `arrive` (None: never) for `seconds`; returns the video
/// PES in order.
fn run(m: &mut Mux, aus: Vec<VideoAu>, arrive: &[Option<u64>], seconds: u64) -> Vec<Pes> {
    run_ending(m, aus, arrive, seconds, false)
}

/// [`run`]; `end`: the stream is ended ([`Mux::end_video`]) once its last access unit is pushed.
fn run_ending(
    m: &mut Mux,
    aus: Vec<VideoAu>,
    arrive: &[Option<u64>],
    seconds: u64,
    end: bool,
) -> Vec<Pes> {
    let mut queue: Vec<(u64, VideoAu)> = aus
        .into_iter()
        .zip(arrive)
        .filter_map(|(a, t)| t.map(|t| (t, a)))
        .collect();
    // in order: an access unit arrives no earlier than the one before
    for k in 1..queue.len() {
        queue[k].0 = queue[k].0.max(queue[k - 1].0);
    }
    let mut next = 0;
    let slots = seconds * 38_800_000 / 1504;
    let mut out: Vec<Pes> = Vec::new();
    let mut cur: Option<Pes> = None;
    for _ in 0..slots {
        let now = m.clock().stc(m.slot()).0;
        while next < queue.len() && queue[next].0 <= now {
            match m.push_video(tb_mux::ProgramKey(0), queue[next].1.clone()) {
                Ok(()) | Err(PushError::Full) => {}
                Err(e) => panic!("{e}"),
            }
            next += 1;
            if end && next == queue.len() {
                m.end_video(tb_mux::ProgramKey(0));
            }
        }
        let (slot, p) = m.next_slot();
        let v = p.view().unwrap();
        if v.pid().get() != VPID || !v.has_payload() {
            continue;
        }
        let t = m.clock().stc(slot).0;
        if v.pusi() {
            if let Some(c) = cur.take() {
                out.push(c);
            }
            let h = tb_ts::pes::parse(v.payload()).unwrap();
            let pts = h.pts.unwrap().get() * 300;
            cur = Some(Pes {
                first: t,
                last: t,
                dts: h.dts.map_or(pts, |d| d.get() * 300),
                pts,
                data: v.payload()[h.header_len..].to_vec(),
            });
        } else if let Some(c) = cur.as_mut() {
            c.last = t;
            c.data.extend_from_slice(v.payload());
        }
    }
    out.extend(cur);
    out
}

/// The STC of slot 0 modulo the 33-bit PTS wrap, for comparing with PES times.
fn wrap(t: u64) -> u64 {
    (t / 300) % (1 << 33) * 300
}

/// Every PES after the first starts at least the margin before the largest DTS before it,
/// or right after the one before (which then ended before its DTS). DTS increase.
fn assert_never_dry(pes: &[Pes], what: &str) -> i64 {
    let mut max_dts: Option<u64> = None;
    let mut worst = i64::MIN;
    for (k, p) in pes.iter().enumerate() {
        if let Some(d) = max_dts {
            let dry = wrap(p.first) as i64 - d as i64;
            worst = worst.max(dry);
            // (back to back: within 1 ms of the PES before, as tb-ts-verify counts it; the
            // next one waits at most a token after it)
            let back_to_back = k > 0 && p.first <= pes[k - 1].last + MS;
            assert!(
                dry <= -(VIDEO_DRY_MARGIN as i64) || (back_to_back && dry <= 0),
                "{what}: PES {k} ran dry: {:.1} ms",
                dry as f64 / 27_000.0
            );
            assert!(p.dts > d, "{what}: PES {k}: DTS did not increase");
        }
        max_dts = Some(max_dts.map_or(p.dts, |d| d.max(p.dts)));
    }
    worst
}

/// After a repeat the stream goes on at a key frame.
fn assert_resumes_at_keys(pes: &[Pes], what: &str) {
    for w in pes.windows(2) {
        if !w[0].real() && w[1].real() {
            assert!(
                w[1].key(),
                "{what}: the stream went on after repeats without a key frame"
            );
        }
    }
}

fn arrivals(aus: &[VideoAu]) -> Vec<Option<u64>> {
    aus.iter().map(|a| Some(a.dts.0 - D - 2 * FRAME)).collect()
}

fn t0(m: &Mux) -> u64 {
    m.clock().stc(0).0 + 600 * MS
}

/// Nothing late: no repeat, the output as before the guarantee (each access unit enters at
/// DTS − D).
#[test]
fn steady_state_needs_no_repeat() {
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 150, 8_000, false);
    let arrive = arrivals(&aus);
    let pes = run(&mut m, aus, &arrive, 5);
    let worst = assert_never_dry(&pes[..140], "steady");
    assert!(worst < -400 * MS as i64, "{worst}");
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(s.repeats.total(), 0);
    assert!(pes.iter().all(Pes::real));
}

/// The encoder delivers nothing for 1.5 s (a stall, a restarted worker): repeats on the
/// cadence, then the stream again at its next key frame.
#[test]
fn a_stall_is_filled_with_repeats() {
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 150, 8_000, false);
    let mut arrive = arrivals(&aus);
    for a in arrive.iter_mut().skip(20).take(45) {
        *a = None;
    }
    let pes = run(&mut m, aus, &arrive, 6);
    assert_never_dry(&pes, "stall");
    assert_resumes_at_keys(&pes, "stall");
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert!(s.repeats.missing > 30, "{:?}", s.repeats);
    assert_eq!(s.dry_over, 0);
    // the repeats are on the frame grid: DTS one frame period apart
    for w in pes.windows(2).filter(|w| !w[1].real()) {
        assert_eq!((w[1].dts - w[0].dts) % FRAME, 0);
    }
}

/// Pictures that come too late to be decoded in time are dropped up to a key frame, and the
/// hole they leave is filled.
#[test]
fn late_pictures_are_replaced() {
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 150, 8_000, false);
    let mut arrive = arrivals(&aus);
    // 30 pictures arrive 0.8 s late (after their DTS − D + D: the first are past their DTS)
    for (k, a) in arrive.iter_mut().enumerate().skip(30).take(30) {
        *a = Some(aus[k].dts.0 + 300 * MS);
    }
    let pes = run(&mut m, aus, &arrive, 6);
    assert_never_dry(&pes, "late");
    assert_resumes_at_keys(&pes, "late");
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert!(s.repeats.total() > 10, "{:?}", s.repeats);
    assert!(s.video_dropped + s.resync_dropped > 0);
}

/// Without the guarantee (an experiment) the hole stays.
#[test]
fn guard_off_leaves_the_hole() {
    let mut m = mux(1, 4_000_000);
    m.set_dry_guard(tb_mux::ProgramKey(0), false);
    let aus = mpeg2(t0(&m), 150, 8_000, false);
    let mut arrive = arrivals(&aus);
    for a in arrive.iter_mut().skip(20).take(45) {
        *a = None;
    }
    let pes = run(&mut m, aus, &arrive, 6);
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(s.repeats.total(), 0);
    assert!(s.dry_max.unwrap() > 0);
    assert!(pes.iter().all(Pes::real));
}

/// A switch whose new stream may enter only after the old one's last DTS plus D: the old
/// stream's end code moves to the new stream's start, repeats fill the time between.
#[test]
fn a_late_switch_is_filled_and_the_end_code_moves() {
    let mut m = mux(1, 4_000_000);
    let t = t0(&m);
    let old = mpeg2(t, 45, 8_000, true);
    let last_dts = old.last().unwrap().dts.0;
    // the new stream: first DTS D and three frames after the old one's last, not before it
    let mut new = mpeg2(last_dts + D + 3 * FRAME, 60, 8_000, false);
    let tstd = tb_mux::VideoTstd::mpeg2(tb_mux::Mpeg2Level::Main, 112 * 16_384, 4_000_000);
    let mut r = VideoReconfig::new(&tstd, tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30), D);
    r.not_before = Some(Stc(last_dts));
    new[0].reconfig = Some(r);
    let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
    let arrive = arrivals(&aus);
    let pes = run(&mut m, aus, &arrive, 6);
    assert_never_dry(&pes, "switch");
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert_eq!(s.end_codes_moved, 1);
    assert!(s.repeats.waiting > 0, "{:?}", s.repeats);
    // the end code ends the last repeat, the PES before the new stream's first; nothing else
    // before it ends the sequence
    let first_new = pes
        .iter()
        .position(|p| p.dts > last_dts && p.real())
        .unwrap();
    assert!(pes[first_new].data.starts_with(&[0, 0, 1, 0xB3]));
    let before = &pes[first_new - 1];
    assert!(!before.real() && before.data.ends_with(&[0, 0, 1, 0xB7]));
    assert!(
        pes[..first_new - 1]
            .iter()
            .all(|p| !p.data.ends_with(&[0, 0, 1, 0xB7]))
    );
}

/// A switch whose new stream is in time keeps its end code where it is, and sends no repeat.
#[test]
fn a_switch_in_time_is_unchanged() {
    let mut m = mux(1, 4_000_000);
    let t = t0(&m);
    let old = mpeg2(t, 45, 8_000, true);
    let last_dts = old.last().unwrap().dts.0;
    let mut new = mpeg2(last_dts + FRAME, 60, 8_000, false);
    let tstd = tb_mux::VideoTstd::mpeg2(tb_mux::Mpeg2Level::Main, 112 * 16_384, 4_000_000);
    new[0].reconfig = Some(VideoReconfig::new(
        &tstd,
        tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30),
        D,
    ));
    let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
    let arrive = arrivals(&aus);
    let pes = run(&mut m, aus, &arrive, 5);
    assert_never_dry(&pes, "switch in time");
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    // (repeats come only after the stream's end, which it did not say)
    assert_eq!(s.end_codes_moved, 0);
    assert!(pes[..105].iter().all(Pes::real));
    assert!(pes[44].data.ends_with(&[0, 0, 1, 0xB7]));
}

/// A switch whose new stream comes after the old stream's last access unit has gone (so its
/// end code was taken off) but in time to start with no repeat: the end code never begins
/// the new stream's first PES (A/53-3 §5.5.1: a PES begins with an access unit). It ends a
/// repeat sent before it; the new stream goes on at its next key frame if its first one no
/// longer follows that repeat.
#[test]
fn an_end_code_never_begins_a_pes() {
    for late_ms in [150, 250, 350] {
        let mut m = mux(1, 4_000_000);
        let t = t0(&m);
        let old = mpeg2(t, 45, 8_000, true);
        let last_dts = old.last().unwrap().dts.0;
        let mut new = mpeg2(last_dts + FRAME, 60, 8_000, false);
        let tstd = tb_mux::VideoTstd::mpeg2(tb_mux::Mpeg2Level::Main, 112 * 16_384, 4_000_000);
        new[0].reconfig = Some(VideoReconfig::new(
            &tstd,
            tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30),
            D,
        ));
        let n_old = old.len();
        let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
        let mut arrive = arrivals(&aus);
        // (the new stream from `late_ms` before the old one's last DTS: after its last access
        // unit has gone, D before its DTS, and before the PID is urgent)
        for a in arrive.iter_mut().skip(n_old) {
            *a = a.map(|x| x.max(last_dts - late_ms * MS));
        }
        let pes = run(&mut m, aus, &arrive, 5);
        let what = format!("new stream {late_ms} ms before the old one's last DTS");
        for p in &pes {
            assert!(
                p.data.starts_with(&[0, 0, 1, 0xB3])
                    || p.data.starts_with(&[0, 0, 1, 0xB8])
                    || p.data.starts_with(&[0, 0, 1, 0x00]),
                "{what}: a PES begins {:02X?}",
                &p.data[..4]
            );
        }
        assert_never_dry(&pes, &what);
        // the end code ends exactly one PES, before the new stream's first
        let ends: Vec<usize> = (0..pes.len())
            .filter(|&k| pes[k].data.ends_with(&[0, 0, 1, 0xB7]))
            .collect();
        let first_new = pes
            .iter()
            .position(|p| p.dts > last_dts && p.real())
            .unwrap();
        assert_eq!(ends.len(), 1, "{what}: {ends:?}");
        assert!(ends[0] < first_new, "{what}");
        assert!(pes[first_new].data.starts_with(&[0, 0, 1, 0xB3]), "{what}");
        let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
        eprintln!(
            "{what}: repeats {:?}, dropped {} + {} to a key frame, first new DTS {:.1} ms \
             after the old",
            s.repeats,
            s.video_dropped,
            s.resync_dropped,
            (pes[first_new].dts - last_dts) as f64 / 27_000.0
        );
    }
}

/// A clean stop: no repeat after the last access unit, its end code in place.
#[test]
fn a_clean_stop_ends_the_stream() {
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 45, 8_000, true);
    let arrive = arrivals(&aus);
    m.end_video(tb_mux::ProgramKey(0));
    let pes = run(&mut m, aus, &arrive, 4);
    assert_eq!(pes.len(), 45);
    assert!(pes[44].data.ends_with(&[0, 0, 1, 0xB7]));
    assert_eq!(
        m.program_stats(tb_mux::ProgramKey(0))
            .unwrap()
            .repeats
            .total(),
        0
    );
    // a hole before the end is still filled, while the queue holds the rest
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 45, 8_000, true);
    let mut arrive = arrivals(&aus);
    // (pictures 10 to 29 never come; the stream goes on at 30, a key frame)
    for a in arrive.iter_mut().skip(10).take(20) {
        *a = None;
    }
    let pes = run_ending(&mut m, aus, &arrive, 4, true);
    assert_never_dry(&pes, "stop after a hole");
    assert!(
        m.program_stats(tb_mux::ProgramKey(0))
            .unwrap()
            .repeats
            .total()
            > 0
    );
    assert!(pes.last().unwrap().real());
    assert!(pes.last().unwrap().data.ends_with(&[0, 0, 1, 0xB7]));
}

/// H.264 (the CABAC fixture with B pictures and an HRD): a stall filled with P_Skip repeats,
/// the stream again at its next IDR picture.
#[test]
fn h264_stall_is_filled() {
    let stream = include_bytes!("fixtures/sd_ibbp_hrd.264");
    let (nals, _) = tb_h264::nal::split_annex_b(stream);
    let mut asm = tb_h264::au::Assembler::new();
    let mut units = Vec::new();
    for n in nals {
        units.extend(asm.push(tb_h264::nal::Nal::new(n.to_vec()).unwrap()));
    }
    units.extend(asm.finish());
    let mut m = mux(1, 4_000_000);
    let t = t0(&m);
    // decoding order is the fixture's; PTS from the order counts (2 per frame), two frames
    // of reordering
    let mut base = 0i64;
    let aus: Vec<VideoAu> = units
        .iter()
        .enumerate()
        .map(|(j, u)| {
            let p = u.picture.as_ref().unwrap();
            if p.idr {
                base = j as i64;
            }
            let disp = base + p.poc.pic_order_cnt() / 2;
            let mut data = Vec::new();
            tb_h264::write::annex_b_access_unit(
                u.nals.iter().map(|n| n.bytes.as_slice()),
                &mut data,
            );
            data.extend_from_slice(&MARK_AVC);
            VideoAu {
                data,
                pts: Stc(t + (disp as u64 + 2) * FRAME),
                dts: Stc(t + j as u64 * FRAME),
                keyframe: p.idr,
                max_bps: None,
                reconfig: None,
            }
        })
        .collect();
    let mut aus = aus;
    // the program is an H.264 one from its first access unit
    let tstd = tb_mux::VideoTstd::h264(100, 30, None).unwrap();
    aus[0].reconfig = Some(VideoReconfig::new(
        &tstd,
        tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30),
        D,
    ));
    let mut arrive = arrivals(&aus);
    for a in arrive.iter_mut().skip(8).take(25) {
        *a = None;
    }
    let pes = run(&mut m, aus, &arrive, 4);
    assert_never_dry(&pes, "h264");
    assert_resumes_at_keys(&pes, "h264");
    assert!(
        m.program_stats(tb_mux::ProgramKey(0))
            .unwrap()
            .repeats
            .total()
            > 5
    );
}

/// SCTE 128-2 §6.4.2.3: the decoding times of successive SRAP pictures are at most 1 s
/// apart, plus less than two pictures; SPEC §6.6 keeps that bound except through a run of
/// repeats. An H.264 encoder that delivers nothing for 1.4 s (a worker starved of CPU, or
/// restarted) leaves the PID to the mux's repeats, which are P pictures: no random access
/// point goes while they run, and the stream goes on at the encoder's next IDR picture that
/// follows them. So a gap past the bound has a run of repeats in it, ends at the first access
/// unit after that run, and is past the bound by no more than the run lasts.
///
/// Seen on bagel under load: random access points 1.50 s and 2.00 s apart on two H.264
/// programs of a carrier file, each the span of a run of repeats (x264 `veryfast` behind its
/// slack; its IDR pictures in the run came after repeats with their DTS had gone, and were
/// dropped with the pictures around them, `video_resync_dropped_total`).
#[test]
fn h264_srap_interval_holds_but_through_a_run_of_repeats() {
    let stream = include_bytes!("fixtures/sd_ibbp_hrd.264");
    let (nals, _) = tb_h264::nal::split_annex_b(stream);
    let mut asm = tb_h264::au::Assembler::new();
    let mut units = Vec::new();
    for n in nals {
        units.extend(asm.push(tb_h264::nal::Nal::new(n.to_vec()).unwrap()));
    }
    units.extend(asm.finish());
    let mut m = mux(1, 4_000_000);
    let t = t0(&m);
    // the fixture over and over, each time from its IDR picture, on one time line
    let mut aus: Vec<VideoAu> = Vec::new();
    let mut base = 0i64;
    for j in 0..150 {
        let u = &units[j % units.len()];
        let p = u.picture.as_ref().unwrap();
        if p.idr {
            base = j as i64;
        }
        let disp = base + p.poc.pic_order_cnt() / 2;
        let mut data = Vec::new();
        tb_h264::write::annex_b_access_unit(u.nals.iter().map(|n| n.bytes.as_slice()), &mut data);
        data.extend_from_slice(&MARK_AVC);
        aus.push(VideoAu {
            data,
            pts: Stc(t + (disp as u64 + 2) * FRAME),
            dts: Stc(t + j as u64 * FRAME),
            keyframe: p.idr,
            max_bps: None,
            reconfig: None,
        });
    }
    let tstd = tb_mux::VideoTstd::h264(100, 30, None).unwrap();
    aus[0].reconfig = Some(VideoReconfig::new(
        &tstd,
        tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30),
        D,
    ));
    let keys: Vec<usize> = (0..aus.len()).filter(|&j| aus[j].keyframe).collect();
    assert!(keys.len() >= 4, "{keys:?}");
    // nothing from just after the second IDR picture for 42 frame periods (1.4 s)
    let mut arrive = arrivals(&aus);
    for a in arrive.iter_mut().skip(keys[1] + 1).take(42) {
        *a = None;
    }
    let pes = run(&mut m, aus, &arrive, 6);
    assert_never_dry(&pes, "h264");
    assert_resumes_at_keys(&pes, "h264");
    // every random access point on the wire, by content (an SPS, a PPS and an IDR picture)
    let raps: Vec<usize> = (0..pes.len())
        .filter(|&i| tb_h264::repeat::has_idr(&pes[i].data))
        .collect();
    assert!(raps.len() >= 3, "{raps:?}");
    let bound = 27_000_000 + 2 * FRAME;
    let mut past = 0;
    for w in raps.windows(2) {
        let (a, b) = (w[0], w[1]);
        let gap = pes[b].dts - pes[a].dts;
        if gap < bound {
            continue;
        }
        past += 1;
        let secs = gap as f64 / 27e6;
        // a run of repeats in it, and the gap ends at the first access unit after the run
        let reps: Vec<usize> = (a + 1..b).filter(|&i| !pes[i].real()).collect();
        let (Some(&first), Some(&last)) = (reps.first(), reps.last()) else {
            panic!("random access points {secs:.3} s apart with no repeat between");
        };
        assert_eq!(
            last + 1,
            b,
            "a gap of {secs:.3} s goes on after its repeats without a random access point"
        );
        // past the bound by no more than the run of repeats lasts
        let run = pes[last].dts - pes[first].dts + FRAME;
        assert!(
            gap - run < bound,
            "random access points {secs:.3} s apart, {:.3} s of it repeats",
            run as f64 / 27e6
        );
    }
    // (the stall is longer than the bound: one gap is past it)
    assert_eq!(past, 1, "{raps:?}");
}

/// A small generator of random numbers (xorshift), for the property test.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

/// Random arrival times and gaps: pictures late by up to 3 s, runs of missing pictures,
/// pictures of every size up to the buffer's, a stream that stops. No PES ever starts with
/// the PID dry, and after repeats the stream goes on only at a key frame.
#[test]
fn random_lateness_never_runs_dry() {
    for seed in 1..=120u64 {
        let mut r = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let mut m = mux(1, 4_000_000);
        let n = 120;
        let mut aus = mpeg2(t0(&m), n, 2_000, false);
        for a in &mut aus {
            // sizes from 2 kB to 60 kB (an I picture near the buffer's size at 4 Mbit/s)
            let size = 2_000 + r.below(58_000) as usize;
            a.data.resize(size, 0);
        }
        let mut arrive = arrivals(&aus);
        for _ in 0..r.below(4) + 1 {
            let from = r.below(n as u64) as usize;
            let len = 1 + r.below(40) as usize;
            let late = r.below(3_000) * MS;
            let missing = r.below(3) == 0;
            for a in arrive.iter_mut().skip(from).take(len) {
                *a = if missing { None } else { a.map(|t| t + late) };
            }
        }
        if r.below(5) == 0 {
            let stop = r.below(n as u64) as usize;
            for a in arrive.iter_mut().skip(stop) {
                *a = None;
            }
        }
        let pes = run(&mut m, aus, &arrive, 7);
        let what = format!("seed {seed}");
        assert_never_dry(&pes, &what);
        assert_resumes_at_keys(&pes, &what);
        assert_eq!(
            m.program_stats(tb_mux::ProgramKey(0))
                .unwrap()
                .repeats_refused,
            0,
            "{what}"
        );
    }
}

/// Access units the queue refused (full): the next one queued may refer to them, so the
/// stream goes on at a key frame; no PID runs dry meanwhile.
#[test]
fn a_full_queue_resumes_at_a_key() {
    let mut m = mux(1, 4_000_000);
    let aus = mpeg2(t0(&m), 150, 4_000, false);
    // a hundred at once: the queue (64) refuses the rest until it drains
    let first = aus[0].dts.0 - D - 2 * FRAME;
    let arrive: Vec<Option<u64>> = aus
        .iter()
        .enumerate()
        .map(|(k, a)| {
            Some(if k < 100 {
                first
            } else {
                a.dts.0 - D - 2 * FRAME
            })
        })
        .collect();
    let pes = run(&mut m, aus, &arrive, 6);
    assert_never_dry(&pes, "full");
    for w in pes.windows(2) {
        if w[0].real() && w[1].real() && w[1].dts - w[0].dts > FRAME {
            assert!(w[1].key(), "after refused access units, not a key frame");
        }
    }
    assert_resumes_at_keys(&pes, "full");
    // the first queued after the refusal (not a key frame) was not sent
    assert!(
        pes.iter()
            .all(|p| !(p.real() && p.dts == first + D + 2 * FRAME + 100 * FRAME))
    );
}

/// The first field of an MPEG-2 PES (top_field_first, H.262 §6.3.10) and the fields it is
/// shown for.
fn shown_fields(data: &[u8]) -> (bool, u64) {
    let i = data
        .windows(5)
        .position(|w| w[..4] == [0, 0, 1, 0xB5] && w[4] >> 4 == 8)
        .unwrap();
    let flags = data[i + 7];
    (flags & 0x80 != 0, if flags & 0x02 != 0 { 3 } else { 2 })
}

/// A film stream (pictures of three and two fields) that stalls, at every phase of its
/// cadence: the repeats are presented where the picture before ends (on the field grid, no
/// overlap), and the fields alternate through the repeats into the key frame the stream goes
/// on at, whichever field that key frame starts with (the last repeat is three fields long
/// where that is needed). Before 2026-12-01 a repeat after a picture of three fields was
/// presented a field early, and a key frame could start on the field the repeats ended on.
#[test]
fn film_repeats_keep_the_field_order_into_the_key_frame() {
    let field = FRAME / 2;
    let mut shaped = 0;
    for from in 16..32 {
        let mut m = mux(1, 4_000_000);
        let t = t0(&m);
        let aus = film_mpeg2(t, 120, 6_000);
        let mut arrive = arrivals(&aus);
        for a in arrive.iter_mut().skip(from).take(20) {
            *a = None;
        }
        let pes = run(&mut m, aus, &arrive, 4);
        let what = format!("stall from {from}");
        assert_never_dry(&pes, &what);
        assert_resumes_at_keys(&pes, &what);
        assert!(
            m.program_stats(tb_mux::ProgramKey(0))
                .unwrap()
                .repeats
                .total()
                > 5,
            "{what}"
        );
        // display order: each picture where the one before ended, or whole frame periods
        // later; its first field the other one than the last field shown
        let mut shown: Vec<(u64, bool, u64, bool)> = pes
            .iter()
            .map(|p| {
                let (top, n) = shown_fields(&p.data);
                (p.pts, top, n, p.real())
            })
            .collect();
        shown.sort_by_key(|s| s.0);
        for w in shown.windows(2) {
            let ((pts, top, n, _), (next, next_top, _, real)) = (w[0], w[1]);
            let end = pts + n * field;
            // (the PES carry 90 kHz: a field is 1501.5 ticks, so within a tick)
            let gap = next as i64 - end as i64;
            assert!(
                gap >= -300,
                "{what}: PTS {next} overlaps the picture before ({gap})"
            );
            let fields = (gap + 300).div_euclid(field as i64);
            assert_eq!(
                fields % 2,
                0,
                "{what}: PTS {next}: {fields} fields after the last"
            );
            let last_top = if n == 3 { top } else { !top };
            assert_ne!(
                next_top, last_top,
                "{what}: PTS {next} (real {real}): the field repeats"
            );
        }
        shaped += pes
            .iter()
            .filter(|p| !p.real() && shown_fields(&p.data).1 == 3)
            .count();
    }
    assert!(shaped > 0, "some last repeats were three fields long");
}

/// A switch whose new stream changes the PMT's video entry (a codec or caption change, SPEC
/// §7.8) and may enter only well after the old stream's last DTS: the repeats that keep the
/// PID from running dry are pictures of the old stream, so the PMT is sent only after the last
/// of them, once the new stream's first access unit may start, and no repeat follows it; the
/// access unit starts once the PMT is valid, and the PID never runs dry.
#[test]
fn a_video_pmt_switch_goes_after_the_last_repeat() {
    let mut m = mux(1, 4_000_000);
    let t = t0(&m);
    let old = mpeg2(t, 45, 8_000, true);
    let last_dts = old.last().unwrap().dts.0;
    let mut new = mpeg2(last_dts + D + 3 * FRAME, 60, 8_000, false);
    let tstd = tb_mux::VideoTstd::mpeg2(tb_mux::Mpeg2Level::Main, 112 * 16_384, 4_000_000);
    let mut r = VideoReconfig::new(&tstd, tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30), D);
    let nb = last_dts + D / 2;
    r.not_before = Some(Stc(nb));
    new[0].reconfig = Some(r);
    // the new PMT: another content of the video entry (its STD_descriptor)
    let mut p = program(1);
    p.video.leak_valid = true;
    let mut versions = tb_psip::version::Versions::new();
    let _ = tb_psip::build::pmt_table(&program(1), &mut versions).unwrap();
    let (pmt, _) = tb_psip::build::pmt_table(&p, &mut versions).unwrap();
    assert_eq!(pmt.version.get(), 1);
    let n_old = old.len();
    let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
    let arrive = arrivals(&aus);
    let mut next = 0;
    let mut pes: Vec<Pes> = Vec::new();
    let mut cur: Option<Pes> = None;
    let mut pmt_at: Option<u64> = None;
    for _ in 0..(5 * 38_800_000 / 1504) {
        let now = m.clock().stc(m.slot()).0;
        while next < aus.len() && arrive[next].is_some_and(|a| a <= now) {
            if next == n_old {
                m.pmt_at(tb_mux::ProgramKey(0), tb_mux::Stream::Video, pmt.clone())
                    .unwrap();
            }
            m.push_video(tb_mux::ProgramKey(0), aus[next].clone())
                .unwrap();
            next += 1;
        }
        let (slot, pk) = m.next_slot();
        let v = pk.view().unwrap();
        let at = m.clock().stc(slot).0;
        // the switch's PMT: a section of version 1 starting on the PMT PID
        if v.pid().get() == 0x30 && v.pusi() && pmt_at.is_none() {
            let pl = v.payload();
            let s = 1 + usize::from(pl[0]);
            if pl.get(s) == Some(&0x02) && pl.get(s + 5).is_some_and(|b| (b >> 1) & 0x1F == 1) {
                pmt_at = Some(at);
            }
        }
        if v.pid().get() != VPID || !v.has_payload() {
            continue;
        }
        if v.pusi() {
            pes.extend(cur.take());
            let h = tb_ts::pes::parse(v.payload()).unwrap();
            let pts = h.pts.unwrap().get() * 300;
            cur = Some(Pes {
                first: at,
                last: at,
                dts: h.dts.map_or(pts, |d| d.get() * 300),
                pts,
                data: v.payload()[h.header_len..].to_vec(),
            });
        } else if let Some(c) = cur.as_mut() {
            c.last = at;
            c.data.extend_from_slice(v.payload());
        }
    }
    pes.extend(cur);
    let pmt_at = pmt_at.expect("the switch's PMT was sent");
    let first_new = pes
        .iter()
        .position(|p| p.dts > last_dts && p.real())
        .unwrap();
    // the PID keeps its margin, but for the new stream's first PES, which waits the PMT's
    // validity (about 20 ms, SPEC §7.8) after the last repeat: still 30 ms inside the
    // margin, never dry (the server's own codec switches are filled and make no repeat)
    assert_never_dry(&pes[..first_new], "video PMT switch, before");
    assert_never_dry(&pes[first_new..], "video PMT switch, after");
    let max_before = pes[..first_new].iter().map(|p| p.dts).max().unwrap();
    let dry = wrap(pes[first_new].first) as i64 - max_before as i64;
    assert!(
        dry <= -((VIDEO_DRY_MARGIN - 30 * MS) as i64),
        "the new stream's first PES: {:.1} ms",
        dry as f64 / 27_000.0
    );
    let s = m.program_stats(tb_mux::ProgramKey(0)).unwrap();
    assert!(s.repeats.waiting > 0, "{:?}", s.repeats);
    // the PMT after the last repeat and once the access unit may start; the access unit
    // after the PMT; nothing of the old stream after the PMT
    assert!(
        pmt_at > pes[first_new - 1].last,
        "the PMT went before the last repeat"
    );
    assert!(
        pmt_at >= nb,
        "the PMT went before its access unit could start"
    );
    assert!(pes[first_new..].iter().all(|p| p.first > pmt_at));
}

/// Table sets that come while a video PMT switch waits keep their MGT and CVCT back until the
/// switch is done (SPEC §7.8); two of them with different versions must both air, in order,
/// so every version steps by one (A/65 §6.2). Until 2026-12-01 the later replaced the
/// earlier: a reload storm found `SECT-VERSION-STEP` (an MGT 24 -> 26).
#[test]
fn kept_back_tables_air_every_version() {
    use tb_psip::build::TableKind;
    let mut m = mux(1, 4_000_000);
    let leap = tb_psip::gps::LeapSeconds(18);
    let now = tb_psip::gps::GpsSeconds::from_unix(UNIX0, leap).unwrap();
    let mut versions = tb_psip::version::Versions::new();
    let mut set_named = |name: &str, video: Option<&tb_psip::lineup::Program>| {
        let mut p = video.cloned().unwrap_or_else(|| program(1));
        p.channel.short_name = tb_psip::text::ShortName::new(name).unwrap();
        let c = tb_psip::lineup::Carrier::new(0x0101, vec![p]).unwrap();
        tb_psip::build::build(
            &c,
            &[],
            &tb_psip::build::GuideConfig::default(),
            now,
            leap,
            &mut versions,
        )
        .unwrap()
    };
    m.set_tables(&set_named("A", None));
    let t = t0(&m);
    let old = mpeg2(t, 30, 8_000, true);
    let last_dts = old.last().unwrap().dts.0;
    let mut new = mpeg2(last_dts + FRAME, 60, 8_000, false);
    let tstd = tb_mux::VideoTstd::mpeg2(tb_mux::Mpeg2Level::Main, 112 * 16_384, 4_000_000);
    new[0].reconfig = Some(VideoReconfig::new(
        &tstd,
        tb_mux::ts_rate_for(4_000_000, 30_000, 1001, 30),
        D,
    ));
    // the switch: the PMT of another video entry with its MGT and CVCT
    let mut p = program(1);
    p.video.leak_valid = true;
    let with = set_named("B", Some(&p));
    let pick = |s: &tb_psip::build::TableSet, k: TableKind| {
        s.tables.iter().find(|t| t.kind == k).unwrap().clone()
    };
    let pmt = pick(
        &with,
        TableKind::Pmt(tb_psip::lineup::ProgramNumber::new(1).unwrap()),
    );
    let also = vec![pick(&with, TableKind::Mgt), pick(&with, TableKind::Cvct)];
    let later = [set_named("C", Some(&p)), set_named("D", Some(&p))];
    let n_old = old.len();
    let aus: Vec<VideoAu> = old.into_iter().chain(new).collect();
    let arrive = arrivals(&aus);
    let mut next = 0;
    let mut seen: Vec<(u8, u8)> = Vec::new();
    for _ in 0..(4 * 38_800_000 / 1504) {
        let now = m.clock().stc(m.slot()).0;
        while next < aus.len() && arrive[next].is_some_and(|a| a <= now) {
            if next == n_old {
                m.pmt_at_with(
                    tb_mux::ProgramKey(0),
                    tb_mux::Stream::Video,
                    pmt.clone(),
                    also.clone(),
                )
                .unwrap();
                // two table sets while the switch waits
                for s in &later {
                    m.set_tables(s);
                }
            }
            m.push_video(tb_mux::ProgramKey(0), aus[next].clone())
                .unwrap();
            next += 1;
        }
        let (_, pk) = m.next_slot();
        let v = pk.view().unwrap();
        if v.pid().get() != 0x1FFB || !v.pusi() {
            continue;
        }
        let pl = v.payload();
        let s = 1 + usize::from(pl[0]);
        if let (Some(&tid), Some(&b)) = (pl.get(s), pl.get(s + 5))
            && matches!(tid, 0xC7 | 0xC9)
            && seen
                .iter()
                .rev()
                .find(|x| x.0 == tid)
                .is_none_or(|x| x.1 != (b >> 1) & 0x1F)
        {
            seen.push((tid, (b >> 1) & 0x1F));
        }
    }
    for tid in [0xC7u8, 0xC9] {
        let v: Vec<u8> = seen.iter().filter(|x| x.0 == tid).map(|x| x.1).collect();
        assert_eq!(v, vec![0, 1, 2, 3], "table 0x{tid:X}: versions as aired");
    }
}
