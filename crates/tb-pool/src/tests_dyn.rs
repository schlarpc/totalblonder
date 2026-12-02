//! The extents, the selection rule and the budget as compiled, against what their proofs
//! state, through random sequences; and what the proofs leave to tests (extents.rs: that
//! consolidation empties an extent in fewer moves than the quantum).

use std::collections::BTreeMap;

use crate::NONE;
use crate::budget::{Budget, Estimate};
use crate::extents::{MovePlan, Place, Pool, Slot, extent_range};
use crate::select::{Cand, Pick, sound};
use crate::{place, round_up};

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

fn occupied(p: &Pool, i: usize) -> usize {
    p.ext[i].slots.iter().filter(|s| s.sess != NONE).count()
}

/// `wf` of extents.rs, run.
fn well_formed(p: &Pool) -> bool {
    let all: Vec<(usize, usize, Slot)> = p
        .ext
        .iter()
        .enumerate()
        .flat_map(|(i, x)| x.slots.iter().enumerate().map(move |(a, s)| (i, a, *s)))
        .collect();
    let shape = p.ext.iter().all(|x| {
        if x.kind == NONE {
            x.slots.is_empty()
        } else {
            x.mapped && !x.slots.is_empty()
        }
    });
    let quantum = p.ext.iter().all(|x| {
        p.ext
            .iter()
            .all(|y| x.kind != y.kind || x.slots.len() == y.slots.len())
    });
    let arriving = all.iter().all(|(i, a, s)| {
        !s.arriving
            || p.moving
                .is_some_and(|m| m.to == Place { ext: *i, slot: *a })
    });
    let unique = all.iter().all(|(i, a, s)| {
        s.sess == NONE
            || all
                .iter()
                .all(|(j, b, t)| (i, a) == (j, b) || t.sess != s.sess || t.arriving != s.arriving)
    });
    let moving = p.moving.is_none_or(|m| {
        let at = |q: Place| p.ext.get(q.ext).and_then(|x| x.slots.get(q.slot)).copied();
        m.from.ext != m.to.ext
            && m.sess != NONE
            && at(m.from)
                == Some(Slot {
                    sess: m.sess,
                    arriving: false,
                })
            && at(m.to)
                == Some(Slot {
                    sess: m.sess,
                    arriving: true,
                })
            && p.ext[m.from.ext].kind == p.ext[m.to.ext].kind
    });
    shape && quantum && arriving && unique && moving
}

/// `has_room` of extents.rs, run.
fn room(p: &Pool, kind: u32) -> bool {
    p.ext.iter().enumerate().any(|(i, x)| {
        (x.kind == kind && x.slots.iter().any(|s| s.sess == NONE))
            || (x.mapped && occupied(p, i) == 0)
    })
}

/// The quantum of the kinds the tests use.
fn quantum(kind: u32) -> usize {
    [4, 9, 25][kind as usize % 3]
}

/// A device beside the pool: what each slot contains, and what each session's contents are.
#[derive(Default)]
struct Device {
    mem: BTreeMap<(usize, usize), u64>,
    want: BTreeMap<u32, u64>,
    at: BTreeMap<u32, Place>,
}

impl Device {
    /// Every session's contents are where it is held.
    fn intact(&self, p: &Pool) -> bool {
        self.at.iter().all(|(s, pl)| {
            p.ext[pl.ext].slots[pl.slot]
                == Slot {
                    sess: *s,
                    arriving: false,
                }
                && self.mem.get(&(pl.ext, pl.slot)) == self.want.get(s)
        })
    }
}

#[test]
fn random_steps_keep_every_guarantee() {
    for seed in 1..=12u64 {
        let mut r = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
        let cap = 3 + r.below(8) as usize;
        let mut p = Pool::new(cap);
        let mut d = Device::default();
        let mut next = 0u32;
        for _ in 0..4000 {
            match r.below(100) {
                // a session opens
                0..=34 => {
                    let kind = r.below(3) as u32;
                    let expect = p.moving.is_none() && room(&p, kind);
                    assert_eq!(p.can_take(kind), room(&p, kind));
                    let got = p.take(kind, quantum(kind), next);
                    assert_eq!(got.is_some(), expect, "refused exactly without room");
                    if let Some(pl) = got {
                        assert_eq!(p.ext[pl.ext].kind, kind);
                        d.at.insert(next, pl);
                        d.want.insert(next, r.next());
                        d.mem.insert((pl.ext, pl.slot), d.want[&next]);
                        next += 1;
                    }
                }
                // a session closes
                35..=54 => {
                    let Some((&s, &pl)) =
                        d.at.iter().nth(r.below(d.at.len().max(1) as u64) as usize)
                    else {
                        continue;
                    };
                    let source = p.moving.is_some_and(|m| m.from == pl);
                    assert_eq!(p.give(pl, s), !source);
                    if !source {
                        d.at.remove(&s);
                        d.want.remove(&s);
                    }
                    // a slot given twice, or by another, is refused
                    assert!(!p.give(pl, s.wrapping_add(1)));
                }
                // a session codes a picture: its contents change where it is held
                55..=64 => {
                    if let Some((&s, &pl)) =
                        d.at.iter().nth(r.below(d.at.len().max(1) as u64) as usize)
                    {
                        let c = r.next();
                        d.want.insert(s, c);
                        d.mem.insert((pl.ext, pl.slot), c);
                        // (the model's step: a copy made of this slot is stale)
                        if let Some(m) = p.moving.as_mut()
                            && m.from == pl
                        {
                            m.copied = false;
                        }
                    }
                }
                // an extent's memory comes or goes
                65..=74 => {
                    let i = r.below(cap as u64 + 1) as usize;
                    let was = p.ext.get(i).map(|x| x.mapped);
                    assert_eq!(p.map(i), was == Some(false));
                }
                75..=79 => {
                    let i = r.below(cap as u64 + 1) as usize;
                    let can = p.ext.get(i).is_some_and(|x| x.mapped) && occupied(&p, i) == 0;
                    assert_eq!(p.is_spare(i), can);
                    assert_eq!(p.unmap(i), can);
                }
                // a move starts, is copied, ends
                80..=87 => {
                    let kind = r.below(3) as u32;
                    match p.plan_move(kind) {
                        MovePlan::Busy => assert!(p.moving.is_some()),
                        MovePlan::Tidy => assert!(p.moving.is_none()),
                        MovePlan::Move(from, to) => {
                            assert!(p.begin_move(from, to), "a planned move is accepted");
                        }
                    }
                }
                88..=92 => {
                    let m = p.moving;
                    assert_eq!(p.note_copied(), m.is_some());
                    if let Some(m) = m {
                        let v = d.mem[&(m.from.ext, m.from.slot)];
                        d.mem.insert((m.to.ext, m.to.slot), v);
                    }
                }
                93..=96 => {
                    let m = p.moving;
                    let done = p.commit();
                    assert_eq!(done.is_some(), m.is_some_and(|m| m.copied));
                    if let Some(m) = done {
                        d.at.insert(m.sess, m.to);
                    }
                }
                _ => {
                    let m = p.moving;
                    assert_eq!(p.abort(), m.is_some());
                }
            }
            assert!(well_formed(&p), "seed {seed}");
            assert!(
                d.intact(&p),
                "seed {seed}: a session's contents are where it is held"
            );
        }
    }
}

/// What the proofs leave to this test: repeating the planned move empties one extent in
/// fewer moves than the quantum, and when nothing is left to move the kind occupies as few
/// extents as its sessions need.
#[test]
fn consolidation_empties_an_extent_in_fewer_moves_than_the_quantum() {
    for seed in 1..=60u64 {
        let mut r = Rng(0xD1B5_4A32_D192_ED03 ^ seed);
        let cap = 12;
        let mut p = Pool::new(cap);
        for i in 0..cap {
            assert!(p.map(i));
        }
        let mut held: Vec<(u32, u32, Place)> = Vec::new();
        for s in 0..(20 + r.below(60)) as u32 {
            let kind = r.below(3) as u32;
            if let Some(pl) = p.take(kind, quantum(kind), s) {
                held.push((s, kind, pl));
            }
        }
        // sessions close at random: the kinds' extents are left thin
        for _ in 0..held.len() / 2 {
            let (s, _, pl) = held.swap_remove(r.below(held.len() as u64) as usize);
            assert!(p.give(pl, s));
        }
        for kind in 0..3u32 {
            let q = quantum(kind);
            let of_kind = |p: &Pool| -> Vec<usize> {
                (0..cap)
                    .filter(|&i| p.ext[i].kind == kind && occupied(p, i) > 0)
                    .collect()
            };
            let sessions: usize = of_kind(&p).iter().map(|&i| occupied(&p, i)).sum();
            let (mut moves_here, mut source) = (0usize, None);
            loop {
                match p.plan_move(kind) {
                    MovePlan::Move(from, to) => {
                        if source != Some(from.ext) {
                            // (the extent chosen before is empty: another one is begun)
                            assert!(source.is_none_or(|i| occupied(&p, i) == 0));
                            source = Some(from.ext);
                            moves_here = 0;
                        }
                        moves_here += 1;
                        assert!(moves_here < q, "fewer moves than the quantum per extent");
                        assert!(p.begin_move(from, to));
                        assert!(p.note_copied());
                        assert!(p.commit().is_some());
                    }
                    MovePlan::Tidy => break,
                    MovePlan::Busy => panic!("no move is in flight"),
                }
            }
            let left = of_kind(&p);
            assert_eq!(left.len(), sessions.div_ceil(q), "seed {seed} kind {kind}");
            let slack: usize = left.iter().map(|&i| q - occupied(&p, i)).sum();
            assert!(slack < q);
        }
        assert!(well_formed(&p));
    }
}

#[test]
fn extents_lie_apart() {
    let (ext0, len) = (1u64 << 30, 256u64 << 20);
    let mut end = ext0;
    for k in 0..64 {
        let (off, e) = extent_range(ext0, len, k).unwrap();
        assert_eq!(off, end);
        assert_eq!(e - off, len);
        end = e;
    }
    assert_eq!(extent_range(u64::MAX - 10, 8, 1), None);
    assert_eq!(extent_range(0, u64::MAX, 2), None);
}

/// `ok` of select.rs, run.
fn ok(c: &[Cand], need: u64, k: &[Pick]) -> bool {
    let real = k
        .iter()
        .all(|p| p.cand < c.len() && p.gain > 0 && p.gain <= c[p.cand].most);
    if !real {
        return false;
    }
    let once = k
        .iter()
        .enumerate()
        .all(|(x, p)| k.iter().skip(x + 1).all(|q| q.cand != p.cand));
    let strict = k.iter().all(|p| {
        let below: u128 = c
            .iter()
            .filter(|x| x.prio < c[p.cand].prio)
            .map(|x| u128::from(x.most))
            .sum();
        below < u128::from(need)
    });
    // each of those below one that gives, gives its most
    let at_most = k.iter().all(|p| {
        c.iter().enumerate().all(|(i, x)| {
            x.prio >= c[p.cand].prio
                || x.most == 0
                || k.iter().any(|q| q.cand == i && q.gain == x.most)
        })
    });
    let gain: u128 = k.iter().map(|p| u128::from(p.gain)).sum();
    let all: u128 = c.iter().map(|x| u128::from(x.most)).sum();
    once && strict && at_most && (gain >= u128::from(need) || gain == all)
}

#[test]
fn a_selection_is_sound_exactly_by_the_rule() {
    let c = vec![
        Cand { prio: 0, most: 5 },
        Cand { prio: 0, most: 3 },
        Cand { prio: 1, most: 10 },
        Cand { prio: 2, most: 10 },
    ];
    let pick = |cand, gain| Pick { cand, gain };
    // the lowest importance covers it
    assert!(sound(&c, 6, &vec![pick(0, 5), pick(1, 3)]));
    assert!(sound(&c, 3, &vec![pick(1, 3)]));
    // a more important one gives although those below could have covered it
    assert!(!sound(&c, 8, &vec![pick(2, 10)]));
    assert!(!sound(&c, 8, &vec![pick(0, 5), pick(2, 3)]));
    // those below cannot: the next importance gives too
    assert!(sound(&c, 9, &vec![pick(0, 5), pick(1, 3), pick(2, 4)]));
    // one step per candidate, a real step, enough
    assert!(!sound(&c, 6, &vec![pick(0, 3), pick(0, 3)]));
    assert!(!sound(&c, 6, &vec![pick(0, 6)]));
    assert!(!sound(&c, 6, &vec![pick(0, 5), pick(1, 0)]));
    assert!(!sound(&c, 6, &vec![pick(0, 5)]));
    assert!(!sound(&c, 6, &vec![pick(4, 1)]));
    // more than everything can give: everything gives its most
    assert!(sound(
        &c,
        100,
        &vec![pick(0, 5), pick(1, 3), pick(2, 10), pick(3, 10)]
    ));
    assert!(!sound(&c, 100, &vec![pick(0, 5), pick(1, 3), pick(2, 10)]));
    // nothing needed, nothing picked
    assert!(sound(&c, 0, &Vec::new()));

    let mut r = Rng(0xA076_1D64_78BD_642F);
    let (mut passed, mut failed) = (0, 0);
    for _ in 0..20000 {
        let n = 1 + r.below(6) as usize;
        let c: Vec<Cand> = (0..n)
            .map(|_| Cand {
                prio: r.below(3) as i32 - 1,
                most: r.below(6),
            })
            .collect();
        let need = r.below(14);
        let k: Vec<Pick> = (0..r.below(n as u64 + 1))
            .map(|_| Pick {
                cand: r.below(n as u64 + 1) as usize,
                gain: r.below(6),
            })
            .collect();
        let want = ok(&c, need, &k);
        assert_eq!(sound(&c, need, &k), want, "{c:?} {need} {k:?}");
        if want {
            passed += 1;
        } else {
            failed += 1;
        }
    }
    assert!(passed > 200 && failed > 200, "{passed} {failed}");
}

#[test]
fn a_grant_leaves_the_floor_and_the_promises() {
    let mut b = Budget::new(100);
    assert!(!b.grant(149, 50, false));
    assert!(b.grant(150, 50, false));
    assert_eq!(b.promised, 0);
    assert!(b.grant(400, 200, true));
    assert_eq!(b.promised, 200);
    // the promise is not in the free memory yet: it is counted
    assert!(!b.grant(400, 101, true));
    assert!(b.grant(400, 100, true));
    b.settle(200);
    assert_eq!(b.promised, 100);
    b.settle(500);
    assert_eq!(b.promised, 0);
    assert!(!b.grant(u64::MAX, u64::MAX, true));

    // the first measurement takes the prior's place, lower or higher
    let mut e = Estimate::new(100);
    e.observe(60);
    assert_eq!((e.bytes, e.surprise, e.seen), (60, 0, 1));
    e.observe(50);
    assert_eq!((e.bytes, e.surprise), (60, 0));
    e.observe(90);
    assert_eq!((e.bytes, e.surprise), (90, 30));
    e.observe(100);
    assert_eq!((e.bytes, e.surprise), (100, 30));
    assert_eq!(e.promise(), Some(130));
    let mut e = Estimate::new(100);
    e.observe(140);
    assert_eq!((e.bytes, e.surprise), (140, 40));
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

/// FOUND by the contracts written from SPEC alone (`blind::strict_is` against `select::ok`;
/// Verus refused it as a postcondition of `sound`), fixed 2026-12-02. SPEC §12.1,
/// "exactly": "a program steps only when every program of a lower `priority` is on the
/// rung of its ladder that sheds the most work, and that was not enough". The checked rule
/// asked only that those below *could* not have covered the need, not that they give: a
/// selection that spared the less important altogether passed. (`overload::choose` and
/// `Decoders::evict` do take the less important first; nothing checked that they do.) Now
/// the rule has both.
#[test]
fn a_selection_that_spares_the_less_important_is_not_sound() {
    let c = vec![Cand { prio: 0, most: 10 }, Cand { prio: 1, most: 100 }];
    // need 100: the more important gives it all, the less important nothing
    assert!(!sound(&c, 100, &vec![Pick { cand: 1, gain: 100 }]));
    // or less than its most
    let pick = |cand, gain| Pick { cand, gain };
    assert!(!sound(&c, 100, &vec![pick(0, 9), pick(1, 100)]));
    // with the less important at its most, the more important gives the rest
    assert!(sound(&c, 100, &vec![pick(0, 10), pick(1, 90)]));
    assert!(sound(&c, 100, &vec![pick(1, 90), pick(0, 10)]));
    // one that can give nothing is at its most
    let c = vec![Cand { prio: 0, most: 0 }, Cand { prio: 1, most: 100 }];
    assert!(sound(&c, 100, &vec![pick(1, 100)]));
}
