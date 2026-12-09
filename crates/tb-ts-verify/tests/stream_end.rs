//! A video stream that ends while its program goes on (a server's stop: the last picture
//! sent its buffer delay ahead of its decoding time, the audio sent up to its own end, the
//! PCR on the video PID to the last packet).
//!
//! H.222.0 §2.7.4 (p.109): "the maximum difference between coded presentation timestamps
//! referring to each elementary video or audio stream is 0.7 s", for consecutive presentation
//! units Pn(k) and Pn(k″) that both have one; the informative text of §2.7.4 measures it "in
//! presentation time ... not in terms of the times that the fields are transmitted". TR 101
//! 290 §5.2.2 item 2.5 (PTS_error, p.23-24) refers to it. A stream that has ended, its last
//! access unit carrying the end of its sequence (H.262 §6.2.2 sequence_end_code; H.264
//! §7.4.1.2.3, end of sequence or end of stream NAL unit), has no next presentation unit:
//! nothing is owed after its last PTS. One that only stops is still owed its next PTS.
//!
//! Production on nixark, 2026-12-09, two restarts: an H.264 program's video PID reported "PTS
//! ... none for 713 ms" (and 718 ms) before its carrier's last packet. Its stream was whole
//! (its last picture presented with the others', ending with the end of sequence); its
//! buffer delay is longer than the audio's lead.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod common;

use common::*;
use tb_ts_verify::{Options, check};

/// The default stream with program 1's video ending at 1.5 s, at a PES boundary: every packet
/// of the video PID with a payload from the first PES start after 1.5 s is a null packet;
/// its PCR-only packets stay. With `end`, the last PES sent ends with `sequence_end_code`.
fn ended(end: bool) -> (Stream, Options, u16) {
    let spec = Spec::default();
    let mut s = build(&spec);
    let pid = spec.programs[0].pcr_pid;
    let cut = s.start_after(pid, s.at(&spec, 1.5));
    let payload = |s: &Stream, i: usize| s.packets[i][3] & 0x10 != 0;
    let last = (0..cut)
        .rev()
        .find(|&i| s.pid(i) == pid && payload(&s, i))
        .unwrap();
    if end {
        s.packets[last][184..188].copy_from_slice(&[0, 0, 1, 0xB7]);
    }
    for i in cut..s.packets.len() {
        if s.pid(i) == pid && payload(&s, i) {
            s.null(i);
        }
    }
    (s, opts(&spec), pid)
}

#[test]
#[ignore = "finding: PTS-REPETITION after a video stream has ended with its end of sequence (H.222.0 §2.7.4: no next PTS)"]
fn no_pts_is_owed_after_the_end_of_a_stream() {
    let count = |end: bool| {
        let (s, o, pid) = ended(end);
        let r = check(&s.bytes(), &o);
        let lines: Vec<String> = r
            .details()
            .lines()
            .filter(|l| l.contains("PTS-REPETITION") && l.contains(&format!("0x{pid:04X}")))
            .map(str::to_owned)
            .collect();
        (lines.len(), lines.join("\n"))
    };
    // ended with its end of sequence: nothing owed
    let (n, lines) = count(true);
    assert_eq!(n, 0, "{lines}");
    // stopped without it: its next PTS is owed, and late
    let (n, _) = count(false);
    assert!(n > 0);
}
