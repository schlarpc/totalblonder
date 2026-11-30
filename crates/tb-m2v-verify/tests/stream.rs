//! The group-by-group entry gives the findings of the whole-stream entry, group by group,
//! except the rules that need the end of the stream.
#![allow(clippy::unwrap_used, reason = "tests")]

mod common;

use common::{B, Bld, I, P, Pic, Seq, find_unit};
use tb_m2v_verify::{Options, Profile, Report, Rule, StreamVerifier, verify};

/// Three closed groups (I P B B each), a sequence header at each.
fn three_groups(break_second: bool) -> (Vec<u8>, Vec<usize>) {
    let mut b = Bld::new(Seq::default());
    let mut cuts = Vec::new();
    for g in 0..3u32 {
        b.w.align();
        cuts.push(b.w.bytes.len());
        b.seq();
        b.sde(0, Some((1, 1, 1)), true);
        b.gop(g * 4, true);
        b.picture(&Pic::new(I, 0));
        if break_second && g == 1 {
            // a P-picture with no slice data
            b.pic(&Pic::new(P, 3));
        } else {
            b.picture(&Pic::new(P, 3));
        }
        b.picture(&Pic::new(B, 1));
        b.picture(&Pic::new(B, 2));
    }
    b.w.align();
    (b.w.bytes, cuts)
}

fn groups(data: &[u8], cuts: &[usize]) -> Vec<Report> {
    let mut v = StreamVerifier::new(&Options::default());
    let mut out = Vec::new();
    for (i, &c) in cuts.iter().enumerate() {
        let end = cuts.get(i + 1).copied().unwrap_or(data.len());
        out.push(v.push_group(&data[c..end]));
    }
    out
}

const END_ONLY: [Rule; 6] = [
    Rule::SeqEndMissing,
    Rule::VbvUnderflow,
    Rule::VbvOverflow,
    Rule::VbvDelayRate,
    Rule::VbvPictureSize,
    Rule::VbvOperating,
];

#[test]
fn clean_stream_has_clean_groups() {
    let (data, cuts) = three_groups(false);
    let whole = verify(&data, &Options::default());
    let rest: Vec<Rule> = whole
        .rules()
        .into_iter()
        .filter(|r| !END_ONLY.contains(r))
        .collect();
    assert!(rest.is_empty(), "{}", whole.details());
    for (i, g) in groups(&data, &cuts).iter().enumerate() {
        assert!(g.counts.is_empty(), "group {i}: {}", g.details());
    }
}

#[test]
fn a_broken_picture_is_reported_with_its_group() {
    let (data, cuts) = three_groups(true);
    let gs = groups(&data, &cuts);
    assert!(gs[0].counts.is_empty(), "{}", gs[0].details());
    assert!(gs[1].count(Rule::OrdNoSlice) > 0, "{}", gs[1].details());
    // positions count from the start of the stream
    assert!(
        gs[1]
            .findings
            .iter()
            .all(|f| f.position.byte >= cuts[1] as u64)
    );
    assert!(gs[2].counts.is_empty(), "{}", gs[2].details());
    // the same rule from the whole-stream entry
    assert!(verify(&data, &Options::default()).count(Rule::OrdNoSlice) > 0);
}

#[test]
fn a_changed_repeat_header_is_found_across_groups() {
    let (mut data, cuts) = three_groups(false);
    // bit_rate_value of the third group's sequence header
    let at = find_unit(&data, 0xB3, None, 2).unwrap();
    common::set_bits(&mut data, at, 32, 18, 20000);
    let gs = groups(&data, &cuts);
    assert!(gs[2].count(Rule::SeqRepeatDiff) > 0, "{}", gs[2].details());
    assert!(gs[0].counts.is_empty() && gs[1].counts.is_empty());
}

#[test]
fn broadcast_profile_and_last_picture_of_the_stream() {
    let (data, cuts) = three_groups(false);
    let opts = Options {
        profile: Profile::A53,
        ..Options::default()
    };
    let mut v = StreamVerifier::new(&opts);
    let first = v.push_group(&data[..cuts[1]]);
    // the tiny test format is not an A/53 format: reported in the first group
    assert!(first.count(Rule::BcFormat) > 0, "{}", first.details());
    assert_eq!(v.offset(), cuts[1] as u64);
}
