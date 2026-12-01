//! Stable identities of what a reload adds, removes or moves (SPEC §13.4): programs, carriers
//! and audio tracks. Every message between threads, every call into the mux and the statmux,
//! and every table of per-program state names a program by its [`ProgramId`], a carrier by
//! its [`CarrierId`] and a track by its [`TrackId`], never by a place in a list. A place
//! changes when a program before it goes; an identity does not, and the types keep the two
//! from being mixed up.

use std::fmt;

/// One program on one carrier, from when it starts to when it ends: given once and never
/// again within a process. A program a reload moves to another carrier, or gives another
/// program number, is a new program with a new id (its service keeps its channel and
/// `source_id`); one it leaves where it is keeps its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProgramId(u32);

impl ProgramId {
    /// The id `n` (the configuration gives 1, 2, … in the file's order; a reload gives new
    /// programs the ids after the largest given, [`IdAlloc`]).
    pub const fn new(n: u32) -> Self {
        ProgramId(n)
    }

    /// Its number.
    pub const fn get(self) -> u32 {
        self.0
    }

    /// Its key in its carrier's mux.
    pub const fn mux(self) -> tb_mux::ProgramKey {
        tb_mux::ProgramKey(self.0)
    }

    /// Its key in its carrier's statmux controller.
    pub const fn statmux(self) -> tb_statmux::ProgramKey {
        tb_statmux::ProgramKey(self.0)
    }
}

impl fmt::Display for ProgramId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// A carrier: its configured id, 1 to 16 (the modulator's input slot).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize)]
#[serde(transparent)]
pub struct CarrierId(u8);

impl CarrierId {
    /// The carrier with id `n`.
    pub const fn new(n: u8) -> Self {
        CarrierId(n)
    }

    /// Its number.
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl fmt::Display for CarrierId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// An audio track: its program and its PID, which is its identity on air (PMT PID + 4 + its
/// place in the program's list, SPEC §7.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrackId {
    /// Its program.
    pub program: ProgramId,
    /// Its PID.
    pub pid: tb_ts::Pid,
}

/// A live input while the server runs (`[[input.*]]`, SPEC §9): given when the input
/// first appears and never again within a process. A reload keeps it for an input that
/// keeps its `id` and its kind, also when its address changes (its socket and decoder are
/// made anew then, `crate::inputs`); an input removed and added again is a new input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct InputId(u32);

impl InputId {
    /// Its number.
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for InputId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "input#{}", self.0)
    }
}

/// Gives input ids ([`InputId`]): the input with a configured `id` and kind keeps its id
/// from one plan to the next; any other takes one never given before.
#[derive(Debug, Clone, Default)]
pub struct InputIds {
    next: u32,
    /// Each input's configured id and kind, and its id.
    known: Vec<(String, &'static str, InputId)>,
}

impl InputIds {
    /// The ids of `inputs` (a plan's): kept for the inputs it had, new for the others;
    /// inputs gone are forgotten.
    pub fn carry(&mut self, inputs: &[crate::config::InputPlan]) -> Vec<(String, InputId)> {
        let mut known = Vec::with_capacity(inputs.len());
        for i in inputs {
            let id = match self
                .known
                .iter()
                .find(|(s, k, _)| s == i.id() && *k == i.kind())
            {
                Some((_, _, id)) => *id,
                None => {
                    self.next += 1;
                    InputId(self.next)
                }
            };
            known.push((i.id().to_owned(), i.kind(), id));
        }
        self.known = known;
        self.known
            .iter()
            .map(|(s, _, id)| (s.clone(), *id))
            .collect()
    }
}

/// Gives program ids: after every id a plan holds, never one given before.
#[derive(Debug, Clone, Default)]
pub struct IdAlloc {
    next: u32,
}

impl IdAlloc {
    /// The ids after every id of `plant`.
    pub fn after(plant: &crate::config::Plant) -> Self {
        IdAlloc {
            next: plant
                .carriers
                .iter()
                .flat_map(|c| &c.programs)
                .map(|p| p.id.get() + 1)
                .max()
                .unwrap_or(1),
        }
    }

    /// A new id.
    pub fn take(&mut self) -> ProgramId {
        let id = ProgramId(self.next);
        self.next += 1;
        id
    }
}

/// Gives the programs of `new` (a plan just loaded, its ids 1, 2, … by place) their ids as
/// the running plan `old` has them: a program on the same carrier with the same service and
/// program number keeps its id; any other (added, moved, renumbered) takes a new one from
/// `alloc`.
pub fn carry(old: &crate::config::Plant, new: &mut crate::config::Plant, alloc: &mut IdAlloc) {
    for c in &mut new.carriers {
        let before = old.carriers.iter().find(|o| o.id == c.id);
        for p in &mut c.programs {
            p.id = before
                .and_then(|o| {
                    o.programs
                        .iter()
                        .find(|q| q.service == p.service && q.psip.number == p.psip.number)
                })
                .map_or_else(|| alloc.take(), |q| q.id);
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use super::*;

    /// A program that stays keeps its id; an added one, and one moved to another carrier,
    /// take ids never given before, even after the program they replace is gone.
    #[test]
    fn ids_follow_programs_not_places() {
        let two = |a: &str, b: &str| {
            crate::config::tests::plant(
                "",
                &[
                    &format!("video = {{ format = \"480i\", max_kbps = 4000 }}{a}"),
                    &format!("video = {{ format = \"480i\", max_kbps = 4000 }}{b}"),
                ],
                "",
            )
        };
        let old = crate::config::load(&two("", "")).unwrap();
        let ids: Vec<u32> = old.carriers[0]
            .programs
            .iter()
            .map(|p| p.id.get())
            .collect();
        assert_eq!(ids, vec![1, 2]);
        let mut alloc = IdAlloc::after(&old);
        let mut same = crate::config::load(&two("", "")).unwrap();
        carry(&old, &mut same, &mut alloc);
        assert_eq!(same, old);
        // the first program renumbered: a new program; the second keeps its id
        let mut renumbered =
            crate::config::load(&two("", "").replacen("number = 1", "number = 3", 1)).unwrap();
        carry(&old, &mut renumbered, &mut alloc);
        let p = &renumbered.carriers[0].programs;
        assert_eq!((p[0].id.get(), p[1].id.get()), (3, 2));
        let mut again = crate::config::load(&two("", "")).unwrap();
        carry(&renumbered, &mut again, &mut alloc);
        assert_eq!(again.carriers[0].programs[0].id.get(), 4);
    }
}
