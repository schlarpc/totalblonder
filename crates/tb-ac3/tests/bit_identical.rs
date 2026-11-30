//! The AC-3 and single-substream E-AC-3 output must not change when the encoder grows: these
//! are the FNV-1a hashes of streams made by the encoder before 7.1 was added (commit 47a7fad).
//! A failure here means the bytes on air changed.
#![allow(
    clippy::print_stdout,
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "tests: helpers fail the test"
)]

mod common;

use common::{Signal, encode_all_any};
use tb_ac3::{AnyConfig, AudioCodingMode, BitRate, Config, Eac3BitRate, Eac3Config};

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| {
        (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn configs() -> Vec<(&'static str, AnyConfig)> {
    let e = |m, lfe, kbps| -> AnyConfig {
        Eac3Config::new(m, lfe, Eac3BitRate::from_kbps(kbps).unwrap())
            .unwrap()
            .into()
    };
    let a = |m, lfe, r| -> AnyConfig { Config::new(m, lfe, r).unwrap().into() };
    vec![
        (
            "ac3 1/0 96",
            a(AudioCodingMode::Mono, false, BitRate::Kbps96),
        ),
        (
            "ac3 2/0 192",
            a(AudioCodingMode::STEREO, false, BitRate::Kbps192),
        ),
        (
            "ac3 3/2.1 448",
            a(AudioCodingMode::THREE_TWO, true, BitRate::Kbps448),
        ),
        ("eac3 1/0 64", e(AudioCodingMode::Mono, false, 64)),
        ("eac3 2/0 192", e(AudioCodingMode::STEREO, false, 192)),
        ("eac3 3/2.1 384", e(AudioCodingMode::THREE_TWO, true, 384)),
        ("eac3 3/2.1 1024", e(AudioCodingMode::THREE_TWO, true, 1024)),
    ]
}

fn stream_hash(cfg: AnyConfig) -> u64 {
    let n = cfg.channels();
    let len = 1536 * 6;
    let sigs = [Signal::Pink(-14.0), Signal::Clicks, Signal::Sweep(-6.0)];
    let input: Vec<Vec<f32>> = (0..n).map(|c| sigs[c % 3].generate(len, c)).collect();
    let mut all = encode_all_any(cfg, &input);
    all.extend(cfg.silent_frame());
    fnv1a(&all)
}

#[test]
fn streams_are_unchanged() {
    let want: [(&str, u64); 7] = [
        ("ac3 1/0 96", 0xe279_d879_3dad_cd18),
        ("ac3 2/0 192", 0xc21a_f17f_4e12_2c39),
        ("ac3 3/2.1 448", 0x942b_6766_7aef_e421),
        ("eac3 1/0 64", 0x72eb_51e4_6b71_0d69),
        ("eac3 2/0 192", 0x8214_8368_00d1_124d),
        ("eac3 3/2.1 384", 0xac91_c66b_1d22_ed70),
        ("eac3 3/2.1 1024", 0x493e_42a5_6042_910d),
    ];
    let mut bad = Vec::new();
    for ((name, cfg), (wname, h)) in configs().into_iter().zip(want) {
        assert_eq!(name, wname);
        let got = stream_hash(cfg);
        println!("{name}: {got:#018x}");
        if got != h {
            bad.push(name);
        }
    }
    assert!(bad.is_empty(), "changed: {bad:?}");
}
