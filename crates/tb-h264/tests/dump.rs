//! A tool more than a test: prints the access units of an Annex B file and the verifier's
//! findings. Run it with
//!
//! ```text
//! TB_H264_DUMP=stream.264 nix develop -c cargo nextest run -p tb-h264 --test dump \
//!   --run-ignored only --no-capture
//! ```
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "a tool"
)]

mod common;

use tb_h264::verify::Config;

#[test]
#[ignore = "prints a stream given by TB_H264_DUMP"]
fn dump() {
    let Some(path) = std::env::var_os("TB_H264_DUMP") else {
        {
            let why = String::from("set TB_H264_DUMP");
            assert!(
                std::env::var_os("TB_ALLOW_SKIP").is_some(),
                "this test cannot run here: {why} (TB_ALLOW_SKIP=1 lets it skip)"
            );
            eprintln!("SKIPPED, NOT A PASS: {why}")
        };
        return;
    };
    let data = std::fs::read(path).unwrap();
    for au in common::assemble(&data) {
        let types: Vec<u8> = au.nals.iter().map(|n| n.nal_type().0).collect();
        match &au.picture {
            Some(p) => println!(
                "au {:3} nals {:?} idr {} ref {} {:?} {} frame_num {} poc {:?}/{:?} second {} dur {} sei {:?} pt {:?} bytes {}",
                au.index,
                types,
                p.idr,
                p.nal_ref_idc,
                p.structure,
                p.slice_types.letters(),
                p.frame_num,
                p.poc.top,
                p.poc.bottom,
                p.second_field,
                au.duration_fields(),
                au.sei.messages.iter().map(|m| m.1).collect::<Vec<_>>(),
                au.sei.pic_timing,
                au.annex_b_size()
            ),
            None => println!("au {:3} nals {:?} (no picture)", au.index, types),
        }
        for pr in &au.problems {
            println!("    problem {pr:?}");
        }
        for o in &au.order_violations {
            println!("    order {o:?}");
        }
    }
    let field = std::env::var("TB_H264_FIELD_TICKS")
        .ok()
        .and_then(|v| v.parse().ok());
    let vs = common::verify(
        &data,
        Config {
            field_ticks: field,
            ..Config::default()
        },
    );
    common::print_findings(&vs);
    println!("{:?}", common::rule_counts(&vs));
    if let Some(f) = vs.last().and_then(|v| v.facts.clone()) {
        println!("{f:?}");
    }
}
