//! Film mode on the real worker: pictures of three and two fields (1080i, 480i) and frames
//! shown once, twice and three times (720p59.94), as the server's film assembler makes them
//! from 24 Hz sources, steady 3:2 and with breaks. Per stream: the server's cable verifier
//! finds nothing blocking (`pic_struct` against the fields' order counts, field parity in
//! output order); every picture's `pic_struct` is the one asked for and the first field of
//! each follows the last of the one before; PTS and DTS are on the field grid, DTS strictly
//! increasing and never after PTS; the buffer model holds at the decoding times the client
//! gives; IDR pictures stay on the time grid (at most two fields or two frame periods late).
//! And the bits it saves against coding the pull-down.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stderr,
    reason = "tests"
)]

mod common;

use common::*;
use tb_encoder_client::proto::params::{FrameRate, RateCap, Scan};
use tb_encoder_client::{AccessUnit, PicStruct};

/// The pictures of a film run: how each is shown and when it starts.
struct Plan {
    shown: Vec<PicStruct>,
    pts: Vec<i64>,
    /// 27 MHz per display unit (a field, or a frame period of a progressive session).
    unit_27: i64,
    /// Display units per frame period.
    upf: i64,
}

/// Pictures of `units` display units each (fields when interlaced, else frame periods),
/// the first field top when `top_first`, on the grid of `rate` from `origin_27`, rounded to
/// 90 kHz as the server rounds.
fn plan(rate: FrameRate, interlaced: bool, top_first: bool, units: &[u8], origin_27: i64) -> Plan {
    let (n, d) = rate.rational();
    let upf: i64 = if interlaced { 2 } else { 1 };
    let unit_27 = 27_000_000 * i64::from(d) / (i64::from(n) * upf);
    let (mut at, mut top) = (0i64, top_first);
    let (mut shown, mut pts) = (Vec::new(), Vec::new());
    for &u in units {
        shown.push(PicStruct::of_units(interlaced, u, top).unwrap());
        pts.push((origin_27 + at * unit_27 + 150).div_euclid(300));
        at += i64::from(u);
        if u % 2 == 1 {
            top = !top;
        }
    }
    Plan {
        shown,
        pts,
        unit_27,
        upf,
    }
}

/// `count` units of a steady 3:2 cadence starting with `first`, with a break every `every`
/// pictures (`0`: none): a picture of two units where three were due, as at a cut.
fn cadence(count: usize, first: u8, every: usize, two_for_one: bool) -> Vec<u8> {
    let mut v = Vec::with_capacity(count);
    let mut next = first;
    for i in 0..count {
        if every > 0 && i % every == every - 1 {
            v.push(2);
            if two_for_one {
                v.push(1);
            }
            continue;
        }
        v.push(next);
        next = if next == 3 { 2 } else { 3 };
    }
    v
}

/// The buffer model at the decoding times the client gives (the T-STD's view, as the mux
/// delivers): the decoder's buffer fills at the cap up to its size between two decoding
/// times, and a picture's bits leave it at its DTS; it must never go below zero. Returns the
/// lowest fullness, in bits.
fn bucket_at_dts(aus: &[AccessUnit], cap: impl Fn(usize) -> RateCap) -> f64 {
    let mut fill = cap(0).vbv_bits as f64;
    let mut low = fill;
    for (i, au) in aus.iter().enumerate() {
        let c = cap(i);
        if i > 0 {
            let dt = (au.dts - aus[i - 1].dts) as f64 / 90_000.0;
            fill = (fill + c.max_bps as f64 * dt).min(c.vbv_bits as f64);
        }
        fill -= (au.data.len() * 8) as f64;
        low = low.min(fill);
        assert!(fill >= 0.0, "buffer underflow at access unit {i} ({c:?})");
    }
    low
}

/// Every check of a film stream (see the module's text). `n`: the IDR interval, frames.
fn check_film(aus: &[AccessUnit], p: &Plan, rate: FrameRate, n: u16) {
    assert_eq!(aus.len(), p.pts.len(), "every picture comes out once");
    let mut by_pts: Vec<&AccessUnit> = aus.iter().collect();
    by_pts.sort_by_key(|a| a.pts);
    let pts: Vec<i64> = by_pts.iter().map(|a| a.pts).collect();
    assert_eq!(pts, p.pts, "PTS as submitted");
    // pic_struct: as asked, in the SEI and in what the client reports
    for (a, want) in by_pts.iter().zip(&p.shown) {
        assert_eq!(a.pic_struct, *want);
        assert_eq!(pic_struct_of(a), want.code(), "PTS {}", a.pts);
    }
    // field parity in display order (H.264 §D.2.3)
    for w in p.shown.windows(2) {
        if w[0].interlaced() {
            assert_eq!(w[1].bottom_first(), !w[0].ends_bottom(), "{w:?}");
        }
    }
    // times: PTS and DTS on the grid of display units, DTS increasing and not after PTS
    let origin = p.pts[0] * 300;
    let on_grid = |t: i64| {
        let k = (t * 300 - origin + p.unit_27 / 2).div_euclid(p.unit_27);
        (t * 300 - (origin + k * p.unit_27)).abs() <= 300
    };
    for w in aus.windows(2) {
        assert!(w[1].dts > w[0].dts, "DTS not increasing");
    }
    for a in aus {
        assert!(a.dts <= a.pts, "DTS {} after PTS {}", a.dts, a.pts);
        assert!(on_grid(a.dts) && on_grid(a.pts), "off the grid: {a:?}");
        assert!(
            p.pts.contains(&a.dts) || a.dts < p.pts[0],
            "DTS {} is no picture's PTS",
            a.dts
        );
    }
    // IDR pictures in display time: the first at or after each grid point, so at most two
    // units late (a picture of three units began one unit before it), and never more than N
    // frame periods and two units apart
    let unit_90 = p.unit_27 as f64 / 300.0;
    let units = |a: &AccessUnit| ((a.pts - p.pts[0]) as f64 / unit_90).round() as i64;
    let grid = i64::from(n) * p.upf;
    let idrs: Vec<i64> = by_pts.iter().filter(|a| a.idr).map(|a| units(a)).collect();
    assert_eq!(idrs[0], 0);
    for w in idrs.windows(2) {
        let m = w[1] / grid * grid;
        assert!(w[0] < m && w[1] - m <= 2, "IDR at units {idrs:?}");
        assert!(w[1] - w[0] <= grid + 2, "IDR at units {idrs:?}");
    }
    let last = units(by_pts[by_pts.len() - 1]);
    assert!(idrs.len() as i64 >= last / grid, "IDR at units {idrs:?}");
    let (num, den) = rate.rational();
    let field_ticks = 27_000_000 * i64::from(den) / i64::from(num) / 2;
    let (bad, seen) = verify(aus, field_ticks);
    eprintln!("expected findings seen: {seen:?}");
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// `pic_struct` of an access unit's picture timing SEI (no HRD delays: its first 4 bits).
fn pic_struct_of(au: &AccessUnit) -> u8 {
    let m = nals(&au.data)
        .into_iter()
        .filter(|x| x.0 == 6)
        .flat_map(|x| sei_messages(&x.1))
        .find(|m| m.0 == 1)
        .unwrap();
    m.1[0] >> 4
}

/// A film session: picture `i` is film frame `i` of the source, shown as the plan says; the
/// cap is lowered to a third a third of the way in and raised again at two thirds (the
/// parameters each picture carries must not undo it). Returns the stream and the lowest
/// fullness of the buffer model.
fn film_case(
    (w, h): (u32, u32),
    rate: FrameRate,
    scan: Scan,
    bps: u64,
    p: &Plan,
) -> (Vec<AccessUnit>, f64) {
    let mut sp = params(w, h, rate, scan, bps);
    sp.film = true;
    let n = sp.idr_interval;
    let mut e = open(config(), sp);
    let src = Source::new(w, h);
    let frames = p.pts.len() as u64;
    let low = RateCap::with_standard_delay(bps / 3);
    let high = RateCap::with_standard_delay(bps);
    let r = run_shown(
        &mut e,
        &src,
        frames,
        |i| p.pts[i as usize],
        |i| p.shown[i as usize],
        |_| Vec::new(),
        |i, e, _| {
            if i == frames / 3 {
                e.set_rate(low).unwrap();
            } else if i == 2 * frames / 3 {
                e.set_rate(high).unwrap();
            }
        },
    );
    assert!(
        !r.events.iter().any(|ev| matches!(
            ev,
            tb_encoder_client::Event::Violation { .. } | tb_encoder_client::Event::Exited { .. }
        )),
        "{:?}",
        r.events
    );
    check_film(&r.aus, p, rate, n);
    // the cap of each access unit (SPEC §8.5): a decrease from the access unit with its
    // conservative ticket, an increase from the first with the eager one
    let caps: Vec<RateCap> = r
        .aus
        .iter()
        .map(|a| {
            if a.ticket_eager.0 >= 2 {
                high
            } else if a.ticket.0 >= 1 {
                low
            } else {
                high
            }
        })
        .collect();
    let lowest = bucket_at_dts(&r.aus, |i| caps[i]);
    (r.aus, lowest)
}

#[test]
fn hd_1080i_steady_3_2() {
    let units = cadence(120, 3, 0, false);
    let p = plan(FrameRate::Fps29_97, true, true, &units, 0);
    let (aus, low) = film_case(
        (1920, 1080),
        FrameRate::Fps29_97,
        Scan::InterlacedTff,
        12_000_000,
        &p,
    );
    eprintln!(
        "1080i 3:2: {} pictures, lowest fullness {low:.0} bits",
        aus.len()
    );
}

#[test]
fn sd_480i_3_2_with_breaks_from_either_field() {
    // breaks every 7 pictures; one run starting on the bottom field (after an odd field)
    let units = cadence(150, 2, 7, false);
    let p = plan(FrameRate::Fps29_97, true, true, &units, 1_234_567);
    film_case(
        (704, 480),
        FrameRate::Fps29_97,
        Scan::InterlacedTff,
        3_000_000,
        &p,
    );
    let p = plan(FrameRate::Fps29_97, true, false, &units, 0);
    film_case(
        (704, 480),
        FrameRate::Fps29_97,
        Scan::InterlacedBff,
        3_000_000,
        &p,
    );
}

#[test]
fn hd_720p_frames_shown_three_and_two_times_and_once() {
    let units = cadence(150, 3, 9, true);
    let p = plan(FrameRate::Fps59_94, false, false, &units, 0);
    film_case(
        (1280, 720),
        FrameRate::Fps59_94,
        Scan::Progressive,
        8_000_000,
        &p,
    );
}

/// A film session may still be sent ordinary pictures (video between films): frames of one
/// period on 720p, pictures of two fields on 480i.
#[test]
fn film_sessions_take_ordinary_pictures() {
    let p = plan(FrameRate::Fps59_94, false, false, &[1u8; 90], 0);
    film_case(
        (1280, 720),
        FrameRate::Fps59_94,
        Scan::Progressive,
        8_000_000,
        &p,
    );
    let p = plan(FrameRate::Fps29_97, true, true, &[2u8; 45], 0);
    film_case(
        (704, 480),
        FrameRate::Fps29_97,
        Scan::InterlacedTff,
        3_000_000,
        &p,
    );
}

/// The same 24 Hz film frames on 480i, coded as film (one picture per film frame, shown for
/// three and two fields) and as the channel shows them without film mode (30 pictures a
/// second, two in five woven from two film frames), at the same quality setting: film mode
/// takes fewer bits for the same display time.
#[test]
fn film_mode_saves_bits_against_coding_the_pull_down() {
    let (w, h, rate) = (704u32, 480u32, FrameRate::Fps29_97);
    let film_frames = 96usize;
    let units = cadence(film_frames, 3, 0, false);
    let p = plan(rate, true, true, &units, 0);
    let src = Source::new(w, h);
    // film mode, at a cap high enough not to bind: the bits are the encoder's choice
    let bps = 8_000_000;
    let mut sp = params(w, h, rate, Scan::InterlacedTff, bps);
    sp.film = true;
    let mut e = open(config(), sp);
    let film = run_shown(
        &mut e,
        &src,
        film_frames as u64,
        |i| p.pts[i as usize],
        |i| p.shown[i as usize],
        |_| Vec::new(),
        |_, _, _| {},
    );
    // the pull-down coded: field f of the display shows film frame `owner[f]`
    let owner: Vec<u64> = units
        .iter()
        .enumerate()
        .flat_map(|(k, &u)| std::iter::repeat_n(k as u64, usize::from(u)))
        .collect();
    let frames = owner.len() / 2;
    let woven = WovenSource {
        src: &src,
        owner: &owner,
        w: w as usize,
        h: h as usize,
    };
    let mut e = open(config(), params(w, h, rate, Scan::InterlacedTff, bps));
    let video = woven.run(&mut e, frames as u64, grid(rate, 0));
    let bits = |aus: &[AccessUnit]| aus.iter().map(|a| a.data.len() as u64 * 8).sum::<u64>();
    let (fb, vb) = (bits(&film.aus), bits(&video.aus));
    eprintln!(
        "480i, {film_frames} film frames ({frames} frame periods): film mode {} pictures, \
         {fb} bits; coded pull-down {} pictures, {vb} bits; film mode {:.1} % fewer",
        film.aus.len(),
        video.aus.len(),
        100.0 * (vb as f64 - fb as f64) / vb as f64
    );
    assert!(fb < vb, "film mode {fb} bits, pull-down {vb}");
}

/// Frames of the pull-down: each field from the film frame it shows.
struct WovenSource<'a> {
    src: &'a Source,
    owner: &'a [u64],
    w: usize,
    h: usize,
}

impl WovenSource<'_> {
    fn run(
        &self,
        e: &mut tb_encoder_client::Encoder,
        frames: u64,
        pts: impl Fn(u64) -> i64,
    ) -> Run {
        let (w, h) = (self.w, self.h);
        let mut a = [vec![0u8; w * h], vec![0u8; w * h / 4], vec![0u8; w * h / 4]];
        let mut b = a.clone();
        let mut r = Run::default();
        for i in 0..frames {
            let (top, bot) = (self.owner[2 * i as usize], self.owner[2 * i as usize + 1]);
            {
                let [y, u, v] = &mut a;
                self.src.fill(top, [&mut y[..], &mut u[..], &mut v[..]]);
                let [y, u, v] = &mut b;
                self.src.fill(bot, [&mut y[..], &mut u[..], &mut v[..]]);
            }
            loop {
                let sent = match e.slot() {
                    Ok(mut slot) => {
                        let planes = slot.planes_mut().unwrap();
                        for (pi, dst) in planes.into_iter().enumerate() {
                            let pw = if pi == 0 { w } else { w / 2 };
                            for (row, line) in dst.chunks_mut(pw).enumerate() {
                                let from = if row % 2 == 0 { &a[pi] } else { &b[pi] };
                                line.copy_from_slice(&from[row * pw..(row + 1) * pw]);
                            }
                        }
                        slot.submit(pts(i), false, Vec::new()).unwrap();
                        true
                    }
                    Err(_) => false,
                };
                if sent {
                    break;
                }
                e.wait(std::time::Instant::now() + std::time::Duration::from_millis(5));
                collect(e, &mut r);
            }
            collect(e, &mut r);
        }
        e.drain().unwrap();
        while !r
            .events
            .iter()
            .any(|ev| matches!(ev, tb_encoder_client::Event::Drained))
        {
            e.wait(std::time::Instant::now() + std::time::Duration::from_millis(20));
            collect(e, &mut r);
        }
        collect(e, &mut r);
        r
    }
}
