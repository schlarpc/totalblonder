//! Damaged input: the decoder never panics, a lost slice is concealed and the slices after
//! it are decoded, lost transport packets (cut ranges) cost pictures but not the stream, and
//! a stream joined in the middle starts at the next I-picture.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

mod common;

use common::{decode, golden_streams, pictures, psnr};

const DVD: &[u8] = include_bytes!("../../tb-passthrough/tests/fixtures/dvd_like.m2v");

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

#[test]
fn random_damage_never_panics() {
    let mut rng = Rng(0x1234_5678_9ABC_DEF1);
    let mut bases: Vec<Vec<u8>> = golden_streams()
        .into_iter()
        .map(|(_, d)| d)
        .take(6)
        .collect();
    bases.push(DVD[..60_000].to_vec());
    for base in &bases {
        for k in 0..40 {
            let mut d = base.clone();
            match k % 4 {
                0 => {
                    for _ in 0..1 + rng.below(20) {
                        let bit = rng.below(d.len() * 8);
                        d[bit / 8] ^= 0x80 >> (bit % 8);
                    }
                }
                1 => {
                    let at = rng.below(d.len());
                    let n = (1 + rng.below(184 * 3)).min(d.len() - at);
                    d.drain(at..at + n);
                }
                2 => {
                    let at = rng.below(d.len());
                    for b in d.iter_mut().skip(at).take(1 + rng.below(500)) {
                        *b = rng.next() as u8;
                    }
                }
                _ => {
                    let at = rng.below(d.len());
                    d.truncate(at);
                }
            }
            let (frames, _) = decode(&d, 1 + rng.below(3000));
            for f in &frames {
                assert_eq!(f.planes.y.len(), f.planes.width * f.planes.height);
            }
        }
    }
}

/// The offset of the `nth` slice start code with this value (in coded order).
fn slice_at(es: &[u8], value: u8, nth: usize) -> usize {
    es.windows(4)
        .enumerate()
        .filter(|(_, w)| w[..3] == [0, 0, 1] && w[3] == value)
        .nth(nth)
        .map(|(i, _)| i)
        .unwrap()
}

#[test]
fn a_lost_slice_is_concealed_and_decoding_goes_on() {
    let (clean, _) = decode(DVD, 4096);
    let clean = pictures(&clean);
    // damage the middle of the 5th slice of the second picture: its data becomes garbage
    let mut es = DVD.to_vec();
    let s = slice_at(&es, 5, 1);
    let next = slice_at(&es, 6, 1);
    for b in &mut es[s + 6..next] {
        *b = 0xFF;
    }
    let (frames, st) = decode(&es, 4096);
    assert_eq!(frames.len(), clean.len(), "no frame is lost");
    assert!(st.slices_lost >= 1);
    assert!(st.concealed >= 1);
    let damaged = pictures(&frames);
    // the damage is in one picture and whatever predicts from it (copied from the reference,
    // a static background conceals invisibly); the next sequence of the fixture starts with
    // an intra picture and is clean again
    let last = psnr(clean.last().unwrap(), damaged.last().unwrap()).0;
    assert!(last >= 99.0, "the stream recovers: last frame {last:.1} dB");
    // only the rest of the lost slice's row is concealed (45 macroblocks a row): the slices
    // after it are decoded
    assert!(st.concealed <= 45, "concealed {}", st.concealed);
}

#[test]
fn joined_mid_gop_starts_at_an_i_picture() {
    // start at the third picture start code
    let at = DVD
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1, 0])
        .nth(2)
        .map(|(i, _)| i)
        .unwrap();
    let (frames, st) = decode(&DVD[at..], 4096);
    assert!(
        st.skipped >= 1,
        "pictures without their references are skipped"
    );
    assert!(!frames.is_empty());
    assert_eq!(st.concealed, 0);
}
