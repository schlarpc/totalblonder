//! The compiled code against what the proofs state, driven through random sequences: the
//! proofs are of the source Verus read; these runs are of what this compiler made of it.

use super::*;

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

/// `wf` of lib.rs, run.
fn well_formed(c: &Class) -> bool {
    let s = &c.slots;
    let homes = s
        .iter()
        .all(|x| x.home == NONE || x.held == NONE || x.held == x.home);
    let unique = s.iter().enumerate().all(|(i, x)| {
        x.home == NONE
            || s.iter()
                .enumerate()
                .all(|(j, y)| i == j || y.home != x.home)
    });
    let home_first = s.iter().all(|x| {
        x.held == NONE || x.home != NONE || s.iter().all(|y| y.home != x.held || y.held == x.held)
    });
    homes && unique && home_first
}

fn entitled_now(c: &Class, o: u32) -> bool {
    c.slots.iter().any(|x| x.home == o)
}

fn held_by(c: &Class, o: u32) -> Vec<usize> {
    (0..c.len()).filter(|&i| c.holder(i) == o).collect()
}

#[test]
fn random_sequences_keep_every_guarantee() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..400 {
        let cap = 1 + rng.below(12) as usize;
        let owners = 1 + rng.below(10) as u32;
        let mut c = Class::new(cap);
        assert!(well_formed(&c));
        for _ in 0..300 {
            let o = rng.below(u64::from(owners)) as u32;
            let before: Vec<(u32, u32)> = c.slots.iter().map(|s| (s.home, s.held)).collect();
            let was_entitled: Vec<bool> = (0..owners).map(|p| entitled_now(&c, p)).collect();
            let mine = held_by(&c, o);
            match rng.below(4) {
                0 => {
                    let owed = was_entitled[o as usize] && mine.is_empty();
                    let shared_free = before.iter().any(|&(h, d)| h == NONE && d == NONE);
                    let got = c.take(o);
                    match got {
                        Some(i) => {
                            // the slot was free; it is `o`'s now; nothing else changed
                            assert_eq!(before[i].1, NONE, "round {round}");
                            assert_eq!(c.holder(i), o);
                            assert!(before[i].0 == o || before[i].0 == NONE);
                            for (k, b) in before.iter().enumerate() {
                                assert_eq!(c.slots[k].home, b.0);
                                if k != i {
                                    assert_eq!(c.slots[k].held, b.1);
                                }
                            }
                        }
                        None => {
                            assert!(!owed, "round {round}: an owed slot was refused");
                            assert!(
                                !shared_free,
                                "round {round}: refused with a shared slot free"
                            );
                        }
                    }
                    if owed {
                        assert_eq!(got.map(|i| before[i].0), Some(o));
                    }
                }
                1 => {
                    if let Some(&i) = mine.first() {
                        let shared_before = before.iter().filter(|b| b.0 == NONE).count();
                        c.give(o, i);
                        assert_eq!(c.holder(i), NONE);
                        // as many shared slots as before: a switch within the class leaves
                        // the class as it found it
                        let shared_after = c.slots.iter().filter(|s| s.home == NONE).count();
                        assert_eq!(shared_before, shared_after);
                    }
                }
                2 => {
                    let ok = c.entitle(o);
                    assert_eq!(ok, entitled_now(&c, o));
                    if !ok {
                        assert!(
                            before
                                .iter()
                                .all(|b| b.0 != NONE || (b.1 != NONE && b.1 != o))
                        );
                    }
                }
                _ => {
                    let ok = c.disentitle(o);
                    assert_eq!(ok, !entitled_now(&c, o));
                }
            }
            assert!(well_formed(&c), "round {round}");
            // holders change only by take and give of the acting owner; other owners'
            // entitlements never change
            for p in 0..owners {
                if p != o {
                    assert_eq!(entitled_now(&c, p), was_entitled[p as usize]);
                    assert_eq!(
                        held_by(&c, p),
                        (0..cap).filter(|&i| before[i].1 == p).collect::<Vec<_>>()
                    );
                }
            }
        }
    }
}

/// The step-down pattern of the server: every program entitled in its own format's class and
/// in a lower one; steps down and up in any order are never refused, and a switch within a
/// class is refused only when more are in progress than the class has shared slots.
#[test]
fn steps_in_any_order_are_never_refused() {
    let mut rng = Rng(42);
    let programs = 8u32;
    let shared = 2usize;
    // (the top class holds the programs; the lower one, the programs and two shared slots)
    let mut top = Class::new(programs as usize);
    let mut low = Class::new(programs as usize + shared);
    for p in 0..programs {
        assert!(top.entitle(p));
        assert!(low.entitle(p));
    }
    // each program's slots: (top slot, low slots)
    let mut at_top: Vec<Option<usize>> = (0..programs).map(|p| top.take(p)).collect();
    let mut at_low: Vec<Vec<usize>> = vec![Vec::new(); programs as usize];
    assert!(at_top.iter().all(Option::is_some));
    for _ in 0..20_000 {
        let p = rng.below(u64::from(programs)) as usize;
        let o = p as u32;
        match (at_top[p], at_low[p].len()) {
            // a step down: the new session first, then the old one ends
            (Some(i), 0) => {
                at_low[p].push(low.take(o).expect("a step down is never refused"));
                top.give(o, i);
                at_top[p] = None;
            }
            (None, 1) => match rng.below(3) {
                // a step up
                0 => {
                    at_top[p] = Some(top.take(o).expect("a step up is never refused"));
                    low.give(o, at_low[p].remove(0));
                }
                // a switch within the class begins
                _ => {
                    let in_progress = at_low.iter().filter(|v| v.len() == 2).count();
                    match low.take(o) {
                        Some(i) => at_low[p].push(i),
                        None => assert_eq!(in_progress, shared, "refused with a shared slot left"),
                    }
                }
            },
            // a switch within the class ends: the old session's slot goes back
            (None, 2) => low.give(o, at_low[p].remove(0)),
            other => panic!("{other:?}"),
        }
        assert!(well_formed(&top) && well_formed(&low));
    }
}

#[test]
fn regions_do_not_overlap_and_end_is_the_size() {
    let mut rng = Rng(7);
    for _ in 0..2000 {
        let n = rng.below(20) as usize;
        let lens: Vec<u64> = (0..n).map(|_| rng.below(1 << 30)).collect();
        let align = 1 << rng.below(13);
        let base = rng.below(1 << 20);
        let (at, end) = place(base, &lens, align).expect("fits");
        assert_eq!(at.len(), n);
        let mut last = base;
        for (o, l) in at.iter().zip(&lens) {
            assert!(*o >= last && o % align == 0 && o + l <= end);
            // (packed: no more than the alignment between two regions)
            assert!(*o - last < align);
            last = o + l;
        }
        assert!(end - last < align && end >= base);
    }
    assert_eq!(place(0, &[], 64), Some((vec![], 0)));
    assert_eq!(place(0, &[u64::MAX, 2], 64), None);
    assert_eq!(round_up(65, 64), Some(128));
    assert_eq!(round_up(u64::MAX, 64), None);
}
