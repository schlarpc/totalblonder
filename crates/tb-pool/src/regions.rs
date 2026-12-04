//! The picture regions of one card on air (SPEC §13.4, "Picture regions on air"): who holds
//! which region, in which state, and what they sum to. The server's hub drives it once a
//! second (`admit`), the memory thread makes and frees what it decides.
//!
//! The public surface (types, doc comments, signatures) was committed before any body or
//! specification, and the contract in `blind_regions` was written from it and from SPEC by
//! a reader who saw nothing else.

use crate::budget::Budget;
use crate::ledger::Ticks;
use vstd::prelude::*;

verus! {

/// Bytes of the card's memory. A type of its own where the regions are called: a region's
/// steps take bytes beside indices, identifiers and times.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bytes(pub u64);

/// An input, by its index in the decoders' ledger (`ledger::Ledger::inputs`): a region's
/// holder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder(pub usize);

/// A region's name, given once and to no other region of this table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegionId(pub u32);

/// A region's state (SPEC §13.4, "Picture regions on air", 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Granted: a promise in the card's account. The memory thread is making it, or has made
    /// it and no read of the free memory taken after that is in yet.
    Promised,
    /// The server's, and its holder's decoder may write pictures into it.
    Held,
    /// The server's still; it goes back to the driver when no picture in it is held.
    Leaving,
}

/// One region.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Region {
    /// Its name.
    pub id: RegionId,
    /// The input that holds it.
    pub holder: Holder,
    /// Its size.
    pub len: Bytes,
    /// Its state.
    pub state: State,
}

/// A megabyte (2^20 bytes): regions are whole ones.
pub const MIB: u64 = 1 << 20;

/// For how long an input's need must have been at most half of its region before it asks
/// for a smaller one: 60 s, in 27 MHz ticks.
pub const REGION_LESS: u64 = 60 * 27_000_000;

/// The regions of one card.
#[derive(Debug)]
pub struct Regions {
    /// Every region that is promised, held or leaving, in the order they were granted.
    pub rows: Vec<Region>,
    /// What the promised regions sum to, bytes: the regions' part of the account's promises.
    pub promised: u64,
    /// What the held and the leaving regions sum to, bytes: what the server counts as its
    /// regions.
    pub held: u64,
    /// The next name.
    pub next: u32,
}

/// What an input asks for (SPEC §13.4, "Picture regions on air", 1 and 5): the size of the
/// region it asks for, or zero bytes when it asks for none.
///
/// `allowed`: the input is let onto the card. `need`: what its decoded pictures need
/// (`admit::region_need`; zero while it has decoded none). `most`: the largest region the
/// configuration allows (`[tuning.decode] decode_pool_mib`). `has`: the region it holds
/// (zero: none). `less_for`: for how long, without a break, its need has been at most half
/// of the region it holds.
pub fn ask(allowed: bool, need: Bytes, most: Bytes, has: Bytes, less_for: Ticks) -> Bytes {
    let _ = (allowed, need, most, has, less_for);
    Bytes(0)
}

impl Regions {
    /// No region.
    pub fn new() -> Regions {
        Regions { rows: Vec::new(), promised: 0, held: 0, next: 0 }
    }

    /// A region of `len` bytes that the server made before the first tick for `holder`
    /// (SPEC §13.4, "Picture regions on air", 7): held from now. `None`: the table cannot
    /// name or count it, and nothing changed.
    pub fn adopt(&mut self, holder: Holder, len: Bytes) -> Option<RegionId> {
        let _ = (holder, len);
        None
    }

    /// `holder` asks for a region of `want` bytes, with `free` bytes just read as free,
    /// `account` the card's account as the decoders' ledger has it (its floor, and what is
    /// promised to decoders), and `waited` what a session's extent waits for (SPEC §13.4,
    /// "Picture regions on air", 2 and 3). Granted: the region's name, the region promised
    /// to `holder`. Not granted: `None`, and nothing changed.
    pub fn grant(
        &mut self,
        account: &Budget,
        waited: Bytes,
        free: Bytes,
        holder: Holder,
        want: Bytes,
    ) -> Option<RegionId> {
        let _ = (account, waited, free, holder, want);
        None
    }

    /// The memory thread has made the promised region `id`, and a read of the free memory
    /// taken after that is in: its promise ends, it is held, and the region its holder held
    /// until now is leaving (SPEC §13.4, "Picture regions on air", 3 and 4). Returns `true`
    /// and the region that is leaving by this, if any. `false` (and `None`): `id` is not a
    /// promised region, and nothing changed.
    pub fn settle(&mut self, id: RegionId) -> (bool, Option<RegionId>) {
        let _ = id;
        (false, None)
    }

    /// The driver refused to make the promised region `id`: its promise ends and nothing is
    /// held (SPEC §13.4, "Picture regions on air", 3). `false`: `id` is not a promised
    /// region, and nothing changed.
    pub fn refuse(&mut self, id: RegionId) -> bool {
        let _ = id;
        false
    }

    /// `holder` is gone or is told to leave the card: the region it holds is leaving (SPEC
    /// §13.4, "Picture regions on air", 5). Returns that region, if it held one. A region
    /// promised to it stays promised until it is settled or refused.
    pub fn leave(&mut self, holder: Holder) -> Option<RegionId> {
        let _ = holder;
        None
    }

    /// The leaving region `id` has gone back to the driver, no picture in it being held,
    /// and a read of the free memory taken after that is in: it is no longer the server's
    /// (SPEC §13.4, "Picture regions on air", 5). `false`: `id` is not a leaving region,
    /// and nothing changed.
    pub fn give_back(&mut self, id: RegionId) -> bool {
        let _ = id;
        false
    }

    /// The region `holder` holds (not one promised to it, not one that is leaving).
    pub fn of(&self, holder: Holder) -> Option<Region> {
        let _ = holder;
        None
    }

    /// Whether a region is promised to `holder`.
    pub fn asking(&self, holder: Holder) -> bool {
        let _ = holder;
        false
    }
}

} // verus!

impl Default for Regions {
    fn default() -> Self {
        Self::new()
    }
}
