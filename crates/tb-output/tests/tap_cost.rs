//! What the virtual tuner's tap costs the mux thread per packet (SPEC §13.6): a carrier
//! capture (`TB_TAP_CARRIER`, a file of 188-byte packets) fed through a port with viewers of
//! each of its first two programs, timed. Ignored: it needs the file, and is a measurement.
//!
//! ```sh
//! TB_TAP_CARRIER=carrier.ts nix develop -c cargo test --release -p tb-output \
//!     --test tap_cost -- --ignored --nocapture
//! ```
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::print_stdout,
    reason = "a measurement"
)]

use std::time::Instant;

use tb_output::tap::{Viewer, port};

#[test]
#[ignore = "a measurement: needs TB_TAP_CARRIER"]
fn per_packet_cost() {
    let path = std::env::var("TB_TAP_CARRIER").expect("TB_TAP_CARRIER");
    let data = std::fs::read(path).unwrap();
    let packets: Vec<[u8; 188]> = data.as_chunks::<188>().0.to_vec();
    for viewers in [0usize, 1, 2] {
        let (j, mut port) = port(4);
        let mut readers = Vec::new();
        for k in 0..viewers {
            let (v, c) = Viewer::new(k as u16 + 1, 1 << 20);
            j.join(v).unwrap();
            readers.push(c);
        }
        port.poll();
        let mut best = f64::MAX;
        for _ in 0..5 {
            let t = Instant::now();
            for p in &packets {
                port.feed(p);
            }
            best = best.min(t.elapsed().as_secs_f64());
            for c in &mut readers {
                let mut out = Vec::new();
                while c.pop(&mut out, 1 << 16) > 0 {
                    out.clear();
                }
            }
        }
        println!(
            "{viewers} viewer(s): {:.1} ns per carrier packet ({} packets, best of 5)",
            best * 1e9 / packets.len() as f64,
            packets.len()
        );
    }
}
