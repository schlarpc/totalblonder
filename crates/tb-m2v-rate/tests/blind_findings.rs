//! Findings of the blind-contract experiment (`contracts/blind.rs`): each test states what
//! H.262 Annex C / H.222.0 2.4.2.6 demand of the model against the mux that really delivers,
//! and FAILS on the code as it is. They are `#[ignore]`d: nothing is fixed here.
//!
//! `cargo test -p tb-m2v-rate --test blind_findings -- --ignored` shows them failing.
#![allow(
    clippy::unwrap_used,
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test code: small integers"
)]

use tb_kernel_abi::{PIC_I, PIC_P, PicStat, RowStat};
use tb_m2v_rate::RateControl;
use tb_m2v_rate::control::{Pass, PicCtx, PictureClock, first_min, first_picture_bits, min_rate};

/// 1080i at 29.97: 120 x 68 macroblocks, picture times in fields.
const NMB: u32 = 120 * 68;
const MBH: u32 = 68;
const CLOCK: PictureClock = PictureClock {
    fps_n: 30000,
    fps_d: 1001,
    upf: 2,
};

/// As the server opens every session (`crates/totalblonder/src/video.rs`, `session_config`:
/// `bitrate: p.max_bps`): at its ceiling, with the buffer of `max / 2` in units of 16384.
fn opened_as_the_server_does(max: u64) -> RateControl {
    let vbv = (max / 2) / 16_384 * 16_384;
    RateControl::new(max, max, vbv, NMB, MBH, CLOCK).unwrap()
}

fn ctx(rate: u64) -> PicCtx {
    PicCtx {
        pic_type: PIC_I,
        key: true,
        have_ref: false,
        nmb: NMB,
        fps: CLOCK.fps(),
        rate: rate as f64,
        gop: 15,
        m: 3,
        to_next_key: 15,
        gop_frames: 15.0,
        frames: 1.0,
        hdr_bits: 0.0,
        cap_bytes: 1 << 24,
        fixed_q: [6, 6, 8],
    }
}

fn rows() -> Vec<RowStat> {
    vec![
        RowStat {
            nz: [4000; 16],
            ..RowStat::default()
        };
        MBH as usize
    ]
}

/// Finding 1 (contract O1/O4; H.222.0 2.4.2.6 "EBn shall not underflow", H.262 C.6).
///
/// The server opens a session at its ceiling and gives it the statmux's grant before the
/// first picture (`video.rs`: `enc.set_rate(g)` right after `open_encoder`, and the mux's
/// `rate_bps` is the grant's). The grant takes effect with the first picture, at time 0. The
/// mux was never told the ceiling; it delivers at the grant from the first byte. The model
/// keeps the opening rate "since forever" in rhobar for the first D
/// (`vbv.rs`, the test `the_opening_rate_counts_for_the_first_d`), so it believes that
/// `max * D` (the whole buffer) can be delivered in the first D.
#[test]
fn the_first_d_is_delivered_at_the_rate_the_mux_was_told() {
    let (max, grant) = (12_000_000u64, 3_000_000u64);
    let mut rc = opened_as_the_server_does(max);
    rc.begin_picture(0, Some(grant), PIC_I, 0);
    assert_eq!(rc.vbv.rate(), grant);
    // what a mux told `grant` delivers in D, in bit-ticks
    let delivered = u128::from(grant) * rc.vbv.d;
    assert!(
        rc.vbv.cap() <= delivered,
        "the model counts {} bits deliverable in the first D; a mux at the grant delivers {}",
        rc.vbv.cap() / rc.vbv.per_second,
        delivered / rc.vbv.per_second
    );
}

/// Finding 1, as a picture: rate control accepts a first picture that the mux cannot deliver
/// by its decoding time.
#[test]
fn the_first_picture_accepted_leaves_the_mux_within_d() {
    let (max, grant) = (12_000_000u64, 3_000_000u64);
    let mut rc = opened_as_the_server_does(max);
    rc.begin_picture(0, Some(grant), PIC_I, 0);
    let mut c = ctx(grant);
    let rows = rows();
    let mut rowq = vec![0u8; MBH as usize];
    rc.plan_picture(&c, &rows, &mut rowq);
    // a picture of 3 Mbit whatever the quantizer: twice what the mux delivers in D (1.5 Mbit),
    // half of what the model believes (6 Mbit)
    let pic = PicStat {
        bytes: 3_000_000 / 8,
        tex_bits: 2_000_000,
        ..PicStat::default()
    };
    let mut accepted = false;
    for _ in 0..64 {
        if rc.after_pass(&mut c, &rows, pic, &mut rowq) == Pass::Accept {
            accepted = true;
            break;
        }
    }
    assert!(accepted);
    let au_bits = 8 * u64::from(pic.bytes);
    rc.finish_picture(&c, pic, au_bits, &rowq);
    // the mux, at the rate it was told, has D to deliver the picture. This one stays 3 Mbit
    // whatever is tried, so it is accepted only at the end of the ladder (the first picture of
    // a stream: rung 36) and counted. (Before the fix: rung 0, no violation; the model saw
    // room to spare.)
    let delivered = u128::from(grant) * rc.vbv.d;
    assert!(
        u128::from(au_bits) * rc.vbv.per_second <= delivered
            || (rc.cur.rung == 36 && rc.stats.violations > 0),
        "a first picture of {au_bits} bits was accepted without a violation; the mux delivers {} \
         bits before its decoding time",
        delivered / rc.vbv.per_second
    );
    assert!(rc.vbv.room() < 0);
}

/// Finding 1, the other direction: a first picture that the mux delivers within D at the rate
/// it was told is accepted as it is.
#[test]
fn a_first_picture_that_leaves_the_mux_within_d_is_accepted() {
    let (max, grant) = (12_000_000u64, 3_000_000u64);
    let mut rc = opened_as_the_server_does(max);
    rc.begin_picture(0, Some(grant), PIC_I, 0);
    let mut c = ctx(grant);
    let rows = rows();
    let mut rowq = vec![0u8; MBH as usize];
    rc.plan_picture(&c, &rows, &mut rowq);
    // exactly the target: nothing to correct
    let bytes = (rc.cur.target / 8.0) as u32;
    let pic = PicStat {
        bytes,
        tex_bits: 8 * bytes - 100_000,
        ..PicStat::default()
    };
    assert_eq!(rc.after_pass(&mut c, &rows, pic, &mut rowq), Pass::Accept);
    rc.finish_picture(&c, pic, 8 * u64::from(pic.bytes), &rowq);
    assert_eq!((rc.cur.rung, rc.stats.violations), (0, 0));
    assert!(u128::from(8 * pic.bytes) * rc.vbv.per_second <= u128::from(grant) * rc.vbv.d);
}

/// Finding 2 (contract O6 / N4): the floor that makes the first picture certain to fit
/// ([`first_min`]) holds for the rate the first picture is coded and delivered at, not only
/// for the rate the session is opened at. A rate set before the first picture is held to
/// `max(min_rate, first_min)` ([`RateControl::admit_rate`], which
/// `tb_m2v_encoder::Encoder::set_rate` clamps with), and the server's configuration gives no
/// program a floor below it (`config/load.rs`, `start_floor`; before the fix the default
/// floor, `max_kbps / 4`, lay below `first_min` for 1080i at 8 Mbit/s: 2,000,000 against
/// 2,050,391).
#[test]
fn the_first_picture_fits_at_every_rate_a_session_can_start_with() {
    let max = 8_000_000u64;
    let vbv_bits = (max / 2) / 16_384 * 16_384;
    let fm = first_min(NMB, MBH, max, vbv_bits);
    // (the case: a quarter of the ceiling is a rate later pictures can have, not the first)
    assert!(min_rate(MBH, CLOCK.fps()) <= max / 4 && max / 4 < fm);
    for asked in [1, max / 4, fm - 1, fm, fm + 1, 3_000_000, max, max + 1] {
        let mut rc = opened_as_the_server_does(max);
        assert_eq!(rc.rate_floor(), fm);
        rc.begin_picture(0, Some(asked), PIC_I, 0);
        // the rate the session starts with
        let rate = rc.vbv.rate();
        assert_eq!(rate, rc.admit_rate(asked));
        // both directions: a rate in the range is taken as it is, one outside is not
        assert_eq!(rate, asked.clamp(fm, max));
        // the smallest form the first picture can take (rung 36), with the 64 bits kept free
        let need = u128::from(first_picture_bits(NMB, MBH) + 64) * rc.vbv.per_second;
        assert!(
            need <= rc.vbv.cap() && rc.vbv.cap() == u128::from(rate) * rc.vbv.d,
            "asked {asked}: at {rate} bit/s the first picture's smallest form does not leave \
             the mux within D (first_min is {fm})"
        );
    }
    // first_min is exact: one bit/s lower and the picture does not fit
    let d = opened_as_the_server_does(max).vbv;
    let need = u128::from(first_picture_bits(NMB, MBH) + 64) * d.per_second;
    assert!(need > u128::from(fm - 1) * d.d);
    // and from the first picture on the floor is min_rate
    let mut rc = opened_as_the_server_does(max);
    rc.repeat_picture(0, 1000, PIC_I);
    assert_eq!(rc.rate_floor(), min_rate(MBH, CLOCK.fps()));
    rc.begin_picture(2, Some(max / 4), PIC_P, 0);
    assert_eq!(rc.vbv.rate(), max / 4);
}

/// Finding 3 (contract F2, H.262 C.6 in real arithmetic): a picture that does not fit the
/// buffer is a violation, whatever the excess. `finish_picture` / `repeat_add` compare in
/// `f64` with half a bit of slack, so an excess of under half a bit is not counted, although
/// the exact model has it (`Vbv::room` is negative).
#[test]
#[ignore = "finding 3: an excess of under half a bit is not counted as a violation"]
fn a_picture_that_does_not_fit_is_counted() {
    let clock = PictureClock {
        fps_n: 30,
        fps_d: 1,
        upf: 1,
    };
    // D = 500000 / 1000001 s; a frame period delivers 33333.3667 bits
    let mut rc = RateControl::new(1_000_001, 1_000_001, 500_000, 99, 9, clock).unwrap();
    rc.repeat_picture(0, 100_000, PIC_P);
    // two frame periods later the queue holds 33333.2667 bits and 466666.7333 fit
    rc.repeat_picture(2, 466_667, PIC_P);
    assert!(rc.vbv.room() < 0, "the picture does not fit");
    assert_eq!(rc.stats.violations, 1);
}

/// Finding 4 (contract F2): one picture that does not fit is one violation. At the end of the
/// ladder `after_pass` counts it and `finish_picture` counts it again.
#[test]
#[ignore = "finding 4: a picture at the end of the ladder is counted twice"]
fn one_picture_is_one_violation() {
    let max = 12_000_000u64;
    let mut rc = opened_as_the_server_does(max);
    rc.begin_picture(0, None, PIC_I, 0);
    let mut c = ctx(max);
    let rows = rows();
    let mut rowq = vec![0u8; MBH as usize];
    rc.plan_picture(&c, &rows, &mut rowq);
    // 8 Mbit whatever is tried: more than the buffer
    let pic = PicStat {
        bytes: 1_000_000,
        tex_bits: 1,
        ..PicStat::default()
    };
    for _ in 0..64 {
        if rc.after_pass(&mut c, &rows, pic, &mut rowq) == Pass::Accept {
            break;
        }
    }
    rc.finish_picture(&c, pic, 8 * u64::from(pic.bytes), &rowq);
    assert_eq!(rc.stats.violations, 1);
}

/// 480i at 29.97 (704 x 480: 44 x 30 macroblocks) at a 4 Mbit/s ceiling with the Main level
/// buffer, lowered to 0.4 Mbit/s at the second key frame, which is coded large: the state an
/// independent oracle found finding 5 in. Returns rate control with picture 16 (a B picture)
/// planned, its context, the row statistics and the row quantizers.
///
/// At picture 16 the buffer has about 157 kbit of room and is fuller than the reserve kept
/// for the next I picture (30 % of what is deliverable), so the picture's `limit` is 1.5
/// times its target, and its target is the least there is (an eighth of what is delivered
/// while it is shown): `limit` 2,502 bits, less than any picture of this size can be (the
/// all-skipped picture is 2,880 bits).
fn after_a_rate_drop() -> (RateControl, PicCtx, Vec<RowStat>, Vec<u8>) {
    const SD_NMB: u32 = 44 * 30;
    const SD_MBH: u32 = 30;
    let (max, low) = (4_000_000u64, 400_000u64);
    let mut rc = RateControl::new(max, max, 1_835_008, SD_NMB, SD_MBH, CLOCK).unwrap();
    let rows = vec![
        RowStat {
            nz: [4000; 16],
            ..RowStat::default()
        };
        SD_MBH as usize
    ];
    let mut rowq = vec![0u8; SD_MBH as usize];
    for n in 0u32..=16 {
        let g = n % 15;
        let key = g == 0;
        let ty = if key {
            PIC_I
        } else if g % 3 == 0 || g == 14 {
            PIC_P
        } else {
            tb_kernel_abi::PIC_B
        };
        let rate = if n >= 15 { low } else { max };
        rc.begin_picture(2 * u64::from(n), (n == 15).then_some(low), ty, 0);
        let mut c = PicCtx {
            pic_type: ty,
            key,
            have_ref: n > 0,
            nmb: SD_NMB,
            to_next_key: 15 - g,
            gop_frames: f64::from(15 - g),
            ..ctx(rate)
        };
        rc.plan_picture(&c, &rows, &mut rowq);
        if n == 16 {
            return (rc, c, rows, rowq);
        }
        // every picture on its target, but the key frame at the change: 1.4 Mbit, which
        // fits, and stands after the one correction toward the target
        let bytes = if n == 15 {
            1_400_000 / 8
        } else {
            (rc.cur.target / 8.0) as u32
        };
        let pic = PicStat {
            bytes,
            tex_bits: 4 * bytes,
            ..PicStat::default()
        };
        while rc.after_pass(&mut c, &rows, pic, &mut rowq) != Pass::Accept {}
        rc.finish_picture(&c, pic, 8 * u64::from(bytes), &rowq);
        assert_eq!((rc.cur.rung, rc.stats.violations), (0, 0), "picture {n}");
    }
    unreachable!()
}

/// Finding 5 (contract F2, the direction the other tests do not have: "a picture that fits
/// the buffer is not a violation"; H.262 C.6). Not found by the blind contracts: an
/// independent oracle reproduced it. `after_pass` judges the all-skipped picture, the last
/// rung, by `limit`, which for a P or B picture is 1.5 times its target while the buffer is
/// fuller than the reserve kept for the next I picture, not by the room the buffer has: an
/// all-skipped picture of 2,880 bits with 157 kbit of room is "over" a limit of 2,502 bits,
/// and is counted as a buffer violation.
#[test]
#[ignore = "finding 5: an all-skipped picture that fits the buffer is counted as a violation"]
fn a_picture_that_fits_is_not_a_violation() {
    let (mut rc, mut c, rows, mut rowq) = after_a_rate_drop();
    let room = rc.cur.cap - rc.cur.e_before;
    assert!(rc.cur.limit < 2880.0 && room > 150_000.0, "{:?}", rc.cur);
    // the all-skipped picture of this size, whatever is tried
    let pic = PicStat {
        bytes: 360,
        ..PicStat::default()
    };
    while rc.after_pass(&mut c, &rows, pic, &mut rowq) != Pass::Accept {}
    rc.finish_picture(&c, pic, 2880, &rowq);
    assert!(rc.vbv.room() > 0, "the picture fits");
    assert_eq!(rc.stats.violations, 0);
}

/// Finding 5, its cause: the same comparison sends the picture to the all-skipped rung. The
/// ladder's last step gives the picture up ("last resort": an all-skipped picture, an I
/// picture replaced); `after_pass` documents it for a picture that "cannot fit". Here every
/// pass is 20 kbit, an eighth of the room the buffer has, and the picture is given up
/// because it is over `limit`, the 2,502 bits of the reserve's rule.
#[test]
#[ignore = "finding 5: a picture that fits the buffer is given up as an all-skipped picture"]
fn a_picture_that_fits_is_not_given_up() {
    let (mut rc, mut c, rows, mut rowq) = after_a_rate_drop();
    assert!(rc.cur.hard > 150_000.0);
    let pic = PicStat {
        bytes: 2500,
        tex_bits: 10_000,
        ..PicStat::default()
    };
    loop {
        match rc.after_pass(&mut c, &rows, pic, &mut rowq) {
            Pass::Accept => break,
            Pass::Again { all_skipped, .. } => {
                assert!(!all_skipped, "given up with {} bits of room", rc.cur.hard);
            }
        }
    }
    // the reserve's rule still makes it as small as a coded picture can be
    assert_eq!(rc.cur.rung, 36);
    rc.finish_picture(&c, pic, 20_000, &rowq);
    assert_eq!((rc.stats.skip_pics, rc.stats.violations), (0, 0));
}
