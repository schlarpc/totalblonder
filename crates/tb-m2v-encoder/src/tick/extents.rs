//! The encoder's memory as extents (SPEC §13.4): every batch in an extent of one size,
//! formatted for the kind of its sessions; sessions moved between batches of their kind.
//!
//! `tb_pool::extents::Pool` is the state machine (which extent is mapped, its kind, who holds
//! each slot, the move in flight), proven there. This module does what it says on the
//! device: an extent taken for a kind gets a batch of the kind's quantum of slots laid out in
//! it; a move is the copies of what a session keeps on the device from tick to tick, queued
//! on the kernel stream at the head of a tick's first plan, with the session's slot changed
//! in the same call. The tick before used the old slot, this tick and every later one use
//! the new one.
//!
//! **What a session keeps on the device** ([`Batch::kept`]): its ring of input frames, its
//! two reference pictures with their half and quarter size copies, and the motion of its
//! previous coded picture (the temporal candidate of the search). Everything else in a slot
//! is written by a tick before the tick reads it.
//!
//! **What does not move**: host memory. A frame the caller wrote into the old slot's host
//! region before the move is uploaded from there (the batch it was in is not laid out again
//! before that upload has completed: an extent is not given to another kind while a plan is
//! in flight, and the host slab of an extent is its own).
//!
//! **While the encoder is behind** (the tick before gave a picture up, was coded at reduced
//! effort, or failed) nothing is moved: a move is never worth a picture.

use tb_device::{DevBuf, HostBuf, Op, Plan};
use tb_pool::extents::{MovePlan, Place, Pool};

use super::batch::Batch;
use super::session::{Pending, Source, find};
use super::{Encoder, EncoderError, State, round_up};
use crate::config::{EncoderOptions, SessionConfig};
use crate::layout::{BatchLayout, LayoutError};
use tb_kernel_abi::Tables;

/// The extents an encoder lays its batches out in ([`Encoder::set_extents`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentSpec {
    /// The device range of the extents: `cap` extents of `ext_len` bytes one after another,
    /// beyond the base arena (`tb_device::ExtentMap`).
    pub device: DevBuf,
    /// Bytes of one extent.
    pub ext_len: u64,
    /// Bytes of the pinned host arena each extent's batch gets (its slab), taken from the
    /// host arena when the extents are set.
    pub slab_len: u64,
    /// How many extents there are, mapped or not.
    pub cap: usize,
    /// Where the slabs lie when the caller keeps their range of the host arena itself
    /// ([`Encoder::reserve_host_tail`]): the offset of the first, `cap` of them one after
    /// another. `None`: they are taken from the host arena when the extents are set.
    pub slabs: Option<u64>,
}

/// What the extents hold ([`Encoder::extent_stats`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ExtentStats {
    /// Extents there are.
    pub cap: usize,
    /// Of them, mapped.
    pub mapped: usize,
    /// Of those, holding no session (any kind may take one; it may be unmapped).
    pub spare: usize,
    /// Sessions in slots.
    pub sessions: usize,
    /// Slots of the extents that hold a session.
    pub slots: usize,
    /// Sessions moved since the encoder was made, and the bytes copied for them.
    pub moves: u64,
    /// Bytes copied on the device for moves.
    pub moved_bytes: u64,
    /// Sessions moved by the last tick, and the bytes copied for them.
    pub tick_moves: u32,
    /// Bytes copied by the last tick's moves.
    pub tick_moved_bytes: u64,
}

/// One kind: the sessions that share a batch.
#[derive(Debug)]
pub(crate) struct Kind {
    pub cfg: SessionConfig,
    /// Slots of a batch of the kind in one extent.
    pub q: u32,
    /// The batch's layout, from offset 0.
    pub lay: BatchLayout,
    /// Bytes of the host slab the batch takes (with the second set of frame regions).
    pub host_len: u64,
    /// Bytes copied to move one session.
    pub move_bytes: u64,
}

#[derive(Debug)]
pub(crate) struct Extents {
    pub spec: ExtentSpec,
    /// Offset of the first slab in the host arena.
    pub host0: u64,
    pub pool: Pool,
    pub kinds: Vec<Kind>,
    /// Bytes a tick may copy for moves (0: none).
    pub budget: u64,
    /// The kind asked for a move first at the next tick.
    turn: usize,
    /// Sessions moved by the plan in flight.
    pub moved_now: Vec<u32>,
    /// Extents taken by [`Encoder::reserve_extent`].
    reserved: u32,
    pub stats: ExtentStats,
}

/// The host bytes a batch of `lay` takes, with the second set of frame regions.
pub(crate) fn host_len(lay: &BatchLayout, overlap: bool) -> u64 {
    let alt = if overlap {
        lay.h_frames.len.max(16).div_ceil(64) * 64
    } else {
        0
    };
    lay.host_bytes + alt
}

/// The quantum of the kind of `c` in extents of `ext_len` bytes with slabs of `slab_len`:
/// the most sessions whose batch fits both, and that batch's layout. A quantum of 0: one
/// session does not fit.
pub fn quantum(
    c: &SessionConfig,
    opt: &EncoderOptions,
    ext_len: u64,
    slab_len: u64,
) -> Result<(u32, Option<BatchLayout>), LayoutError> {
    let fit = |n: u32| -> Result<Option<BatchLayout>, LayoutError> {
        let cfg = SessionConfig { capacity: n, ..*c };
        let lay = BatchLayout::new(&cfg, n, opt.keep_recon)?;
        Ok((lay.dev_bytes <= ext_len && host_len(&lay, opt.overlap) <= slab_len).then_some(lay))
    };
    let Some(one) = fit(1)? else {
        return Ok((0, None));
    };
    // (a batch's size grows with its slots: the largest that fits, by bisection)
    let (mut lo, mut best, mut hi) = (1u32, one, QUANTUM_MAX + 1);
    while hi - lo > 1 {
        let mid = lo + (hi - lo) / 2;
        match fit(mid) {
            Ok(Some(l)) => (lo, best) = (mid, l),
            _ => hi = mid,
        }
    }
    Ok((lo, Some(best)))
}

/// The bytes of pinned host memory the batch of the kind of `c` takes in an extent of
/// `ext_len` bytes when only the extent bounds its quantum, and that quantum: what a slab
/// must hold for the kind to use the whole extent. `(0, 0)`: one session does not fit.
pub fn slab_bytes(
    c: &SessionConfig,
    opt: &EncoderOptions,
    ext_len: u64,
) -> Result<(u64, u32), LayoutError> {
    let (q, lay) = quantum(c, opt, ext_len, u64::MAX)?;
    Ok((lay.map_or(0, |l| host_len(&l, opt.overlap)), q))
}

/// The kinds (and the sessions) of reserved extents count down from here.
const RESERVED_KIND: u32 = u32::MAX - 1;

/// The most slots a batch is given, whatever the extent could hold.
pub const QUANTUM_MAX: u32 = 256;

impl Extents {
    /// The kind of `c`, made if it is new. `Err`: no layout, or one session does not fit an
    /// extent.
    fn kind_of(&mut self, c: &SessionConfig, opt: &EncoderOptions) -> Result<usize, EncoderError> {
        if let Some(k) = self.kinds.iter().position(|k| k.cfg.same_format(c)) {
            return Ok(k);
        }
        let (q, lay) = quantum(c, opt, self.spec.ext_len, self.spec.slab_len)?;
        let Some(lay) = lay else {
            let one = BatchLayout::new(&SessionConfig { capacity: 1, ..*c }, 1, opt.keep_recon)?;
            let (which, need, free) = if one.dev_bytes > self.spec.ext_len {
                ("device", one.dev_bytes, self.spec.ext_len)
            } else {
                ("host", host_len(&one, opt.overlap), self.spec.slab_len)
            };
            return Err(EncoderError::ArenaFull { which, need, free });
        };
        let host_len = host_len(&lay, opt.overlap);
        let move_bytes = Batch::kept_bytes(&lay);
        self.kinds.push(Kind {
            cfg: SessionConfig { capacity: q, ..*c },
            q,
            lay,
            host_len,
            move_bytes,
        });
        Ok(self.kinds.len() - 1)
    }

    /// The kind of `c`, if a session of it was ever opened.
    fn known(&self, c: &SessionConfig) -> Option<usize> {
        self.kinds.iter().position(|k| k.cfg.same_format(c))
    }

    fn counts(&self) -> ExtentStats {
        let mut s = self.stats;
        s.cap = self.pool.cap();
        (s.mapped, s.spare, s.sessions, s.slots) = (0, 0, 0, 0);
        for (i, x) in self.pool.ext.iter().enumerate() {
            if !x.mapped {
                continue;
            }
            s.mapped += 1;
            let used = x
                .slots
                .iter()
                .filter(|v| v.sess != tb_pool::NONE && !v.arriving)
                .count();
            if self.pool.is_spare(i) {
                s.spare += 1;
            } else if (x.kind as usize) < self.kinds.len() {
                // (not a reserved extent: its one slot is no session)
                s.sessions += used;
                s.slots += x.slots.len();
            }
        }
        s
    }
}

impl Batch {
    /// What the session in slot `idx` keeps on the device from tick to tick: the frames of
    /// its ring, its two reference pictures (luma, chroma, the half and quarter size luma),
    /// and the motion of its previous coded picture.
    pub(crate) fn kept(&self, idx: usize) -> Vec<DevBuf> {
        Self::kept_of(&self.lay, idx)
    }

    fn kept_of(l: &BatchLayout, idx: usize) -> Vec<DevBuf> {
        let b = &l.bufs;
        let n = u64::from(l.geo.n.unsigned_abs());
        let ysz = u64::from(l.geo.w.unsigned_abs()) * u64::from(l.geo.h.unsigned_abs());
        let csz = ysz / 4;
        let nmb = u64::from(l.geo.nmb.unsigned_abs());
        let idx = idx as u64;
        let mut v = Vec::with_capacity(crate::layout::RING as usize + 11);
        for ring in 0..u64::from(crate::layout::RING) {
            v.push(DevBuf::new(
                b.ring_y.off + (ring * n + idx) * b.ring_stride,
                b.ring_stride,
            ));
        }
        for r in 0..2u64 {
            let at = r * n + idx;
            v.push(DevBuf::new(b.ref_y.off + at * ysz, ysz));
            v.push(DevBuf::new(b.ref_u.off + at * csz, csz));
            v.push(DevBuf::new(b.ref_v.off + at * csz, csz));
            v.push(DevBuf::new(b.ref_y1.off + at * (ysz / 4), ysz / 4));
            v.push(DevBuf::new(b.ref_y2.off + at * (ysz / 16), ysz / 16));
        }
        let info = size_of::<tb_kernel_abi::MbInfo>() as u64 * nmb;
        v.push(DevBuf::new(l.d_info.off + idx * info, info));
        v
    }

    /// Bytes of [`Batch::kept`] for one session of a batch laid out as `l`.
    pub(crate) fn kept_bytes(l: &BatchLayout) -> u64 {
        Self::kept_of(l, 0).iter().map(|b| b.len).sum()
    }
}

impl Encoder {
    /// Lays the encoder's batches out in extents (SPEC §13.4), before the first session: a
    /// batch is the one batch of an extent, a session takes a slot `tb_pool::extents::Pool`
    /// grants, and sessions are moved between the batches of their kind
    /// ([`Encoder::set_move_budget`]). The extents' host slabs are taken from the host arena
    /// here. No extent is mapped yet: [`Encoder::extent_map`].
    pub fn set_extents(&mut self, spec: ExtentSpec) -> Result<(), EncoderError> {
        self.between_ticks()?;
        if self.ext.is_some() || !self.batches.is_empty() {
            return Err(EncoderError::State(
                "the extents are set once, before the first session",
            ));
        }
        let need = (spec.cap as u64).checked_mul(spec.ext_len);
        if spec.ext_len == 0
            || spec.device.off < self.arenas.device
            || need.is_none_or(|n| n > spec.device.len)
        {
            return Err(EncoderError::Config(
                "the extents' range is not beyond the base arena, or too short for them",
            ));
        }
        let slabs = (spec.cap as u64)
            .checked_mul(spec.slab_len)
            .ok_or(EncoderError::Config(
                "the extents' host slabs are too large",
            ))?;
        let full = |need, free| EncoderError::ArenaFull {
            which: "host",
            need,
            free,
        };
        let tables_len = round_up(size_of::<Tables>() as u64, 64);
        if self.h_tables.is_none() {
            let off = self
                .host_alloc
                .take(tables_len)
                .ok_or_else(|| full(tables_len, self.host_alloc.free_bytes()))?;
            self.h_tables = Some(HostBuf::new(off, size_of::<Tables>() as u64));
        }
        let host0 = match spec.slabs {
            // (the caller's own range: it must lie in the arena)
            Some(off) => {
                if off.checked_add(slabs).is_none_or(|e| e > self.arenas.host) {
                    return Err(EncoderError::Config(
                        "the extents' host slabs lie beyond the host arena",
                    ));
                }
                off
            }
            None if slabs == 0 => 0,
            None => self
                .host_alloc
                .take(slabs)
                .ok_or_else(|| full(slabs, self.host_alloc.free_bytes()))?,
        };
        self.ext = Some(Extents {
            spec,
            host0,
            pool: Pool::new(spec.cap),
            kinds: Vec::new(),
            budget: 0,
            turn: 0,
            moved_now: Vec::new(),
            reserved: 0,
            stats: ExtentStats::default(),
        });
        Ok(())
    }

    /// Extent `k`'s memory exists now (the adapter adopted it). `false`: no such extent, or
    /// it was mapped.
    pub fn extent_map(&mut self, k: usize) -> bool {
        self.state == State::Idle && self.ext.as_mut().is_some_and(|x| x.pool.map(k))
    }

    /// Gives extent `k` up, so that its memory can go back to the driver: only an extent
    /// that holds no session, between ticks. `false`: not such an extent; nothing changes.
    pub fn extent_unmap(&mut self, k: usize) -> bool {
        if self.state != State::Idle {
            return false;
        }
        let Some(x) = self.ext.as_mut() else {
            return false;
        };
        if !x.pool.unmap(k) {
            return false;
        }
        if let Some(bi) = self.batches.iter().position(|b| b.extent == Some(k)) {
            let b = self.batches.remove(bi);
            self.gold.drop_batch(b.dev_block);
        }
        true
    }

    /// A mapped extent that holds no session (the highest): the one to give up first.
    pub fn spare_extent(&self) -> Option<usize> {
        let x = self.ext.as_ref()?;
        (0..x.pool.cap()).rev().find(|&k| x.pool.is_spare(k))
    }

    /// An extent that is not mapped (the lowest): the one to map next.
    pub fn unmapped_extent(&self) -> Option<usize> {
        let x = self.ext.as_ref()?;
        x.pool.ext.iter().position(|e| !e.mapped)
    }

    /// The device range of extent `k`.
    pub fn extent_range(&self, k: usize) -> Option<DevBuf> {
        let x = self.ext.as_ref()?;
        if k >= x.spec.cap {
            return None;
        }
        let (off, _) = tb_pool::extents::extent_range(x.spec.device.off, x.spec.ext_len, k as u64)?;
        Some(DevBuf::new(off, x.spec.ext_len))
    }

    /// The host slab of extent `k`: the pinned host memory its batch lies in.
    pub fn extent_slab(&self, k: usize) -> Option<HostBuf> {
        let x = self.ext.as_ref()?;
        if k >= x.spec.cap || x.spec.slab_len == 0 {
            return None;
        }
        let (off, _) = tb_pool::extents::extent_range(x.host0, x.spec.slab_len, k as u64)?;
        Some(HostBuf::new(off, x.spec.slab_len))
    }

    /// What the extents hold. `None`: the encoder has no extents.
    pub fn extent_stats(&self) -> Option<ExtentStats> {
        self.ext.as_ref().map(Extents::counts)
    }

    /// With extents: whether a session of `c` would be placed now ([`Encoder::open`]): a
    /// free slot in an extent of its kind, or a mapped extent that holds nothing. This is
    /// the predicate `open` decides by (`tb_pool::extents::has_room`, proven the same).
    /// Without extents: `true` (the arenas are asked when the session opens).
    pub fn has_room(&self, c: &SessionConfig) -> bool {
        let Some(x) = self.ext.as_ref() else {
            return true;
        };
        match x.known(c) {
            Some(k) => x.pool.can_take(k as u32),
            // (a kind no session was opened of has no extent: it needs one that holds nothing)
            None => (0..x.pool.cap()).any(|k| x.pool.is_spare(k)),
        }
    }

    /// With extents: whether a session of `c` opened now would go into a free slot of an
    /// extent its kind already has, taking no further extent.
    pub fn has_slot(&self, c: &SessionConfig) -> bool {
        let Some(x) = self.ext.as_ref() else {
            return true;
        };
        x.known(c).is_some_and(|k| {
            x.pool
                .ext
                .iter()
                .any(|e| e.kind == k as u32 && e.slots.iter().any(|s| s.sess == tb_pool::NONE))
        })
    }

    /// Takes a whole mapped extent that holds nothing out of the sessions' hands, for the
    /// caller's own use (the picture converter's tables and planes, the H.264 programs'
    /// pictures on the card): its device range. No batch is laid out there and no session
    /// is moved into it, until it is given back ([`Encoder::release_extent`]).
    /// `None`: no extents, or no mapped extent holds nothing.
    pub fn reserve_extent(&mut self) -> Option<DevBuf> {
        if self.state != State::Idle {
            return None;
        }
        let x = self.ext.as_mut()?;
        x.reserved += 1;
        // (a kind and a session of its own, which no session's are: kinds count up from 0
        // and sessions from 0, and neither reaches these)
        let place = x
            .pool
            .take(RESERVED_KIND - x.reserved, 1, RESERVED_KIND - x.reserved)?;
        if let Some(bi) = self
            .batches
            .iter()
            .position(|b| b.extent == Some(place.ext))
        {
            let b = self.batches.remove(bi);
            self.gold.drop_batch(b.dev_block);
        }
        self.extent_range(place.ext)
    }

    /// Gives back an extent taken with [`Encoder::reserve_extent`] (named by its device
    /// range): it holds nothing again, for the next session of any kind or for the driver.
    /// The caller uses none of it any more. `false`: not such an extent, or not between
    /// ticks; nothing changes.
    pub fn release_extent(&mut self, range: DevBuf) -> bool {
        if self.state != State::Idle {
            return false;
        }
        let Some(x) = self.ext.as_mut() else {
            return false;
        };
        let Some(k) = (0..x.spec.cap).find(|&k| {
            tb_pool::extents::extent_range(x.spec.device.off, x.spec.ext_len, k as u64)
                .is_some_and(|r| r.0 == range.off)
        }) else {
            return false;
        };
        // (a reserved extent: one slot, whose kind and holder are the same number, one of
        // those `reserve_extent` counted down from `RESERVED_KIND`)
        let Some((kind, sess)) = x
            .pool
            .ext
            .get(k)
            .filter(|e| e.mapped && e.slots.len() == 1)
            .map(|e| (e.kind, e.slots[0].sess))
        else {
            return false;
        };
        if kind != sess || kind >= RESERVED_KIND || kind < RESERVED_KIND - x.reserved {
            return false;
        }
        x.pool.give(Place { ext: k, slot: 0 }, sess)
    }

    /// The slots a batch of the kind of `c` has in one extent of this encoder (0: one session
    /// does not fit an extent). `None`: the encoder has no extents.
    pub fn quantum_of(&self, c: &SessionConfig) -> Option<Result<u32, EncoderError>> {
        let x = self.ext.as_ref()?;
        Some(
            quantum(c, &self.opt, x.spec.ext_len, x.spec.slab_len)
                .map(|(q, _)| q)
                .map_err(EncoderError::from),
        )
    }

    /// The bytes a tick may copy on the device to move sessions between batches of their
    /// kind (0: nothing is moved). A tick that moves at all moves at least one session.
    pub fn set_move_budget(&mut self, bytes: u64) {
        if let Some(x) = self.ext.as_mut() {
            x.budget = bytes;
        }
    }

    /// With extents: a slot for session `sess` of `c`, and its batch (made in the extent if
    /// the extent was taken for the kind just now). Returns the batch's index and the place.
    pub(super) fn ext_take(
        &mut self,
        c: &SessionConfig,
        sess: u32,
    ) -> Result<(usize, Place), EncoderError> {
        let opt = self.opt;
        let x = self.ext.as_mut().ok_or(EncoderError::State("no extents"))?;
        let kind = x.kind_of(c, &opt)?;
        let k = &x.kinds[kind];
        let place = x
            .pool
            .take(kind as u32, k.q as usize, sess)
            .ok_or(EncoderError::PoolFull { w: c.w, h: c.h })?;
        let bi = match self
            .batches
            .iter()
            .position(|b| b.extent == Some(place.ext))
        {
            Some(bi) if self.batches[bi].kind == kind => bi,
            other => {
                // where the extent and its host slab lie: the arithmetic that is proven to
                // keep two extents apart (`tb_pool::extents::extent_range`)
                let at = |base: u64, len: u64| {
                    tb_pool::extents::extent_range(base, len, place.ext as u64).map(|r| r.0)
                };
                let (Some(dev_off), Some(host_off)) = (
                    at(x.spec.device.off, x.spec.ext_len),
                    at(x.host0, x.spec.slab_len),
                ) else {
                    x.pool.give(place, sess);
                    return Err(EncoderError::State("an extent lies beyond the arena"));
                };
                // (the extent held nothing: the batch that lay in it, of another kind, goes)
                if let Some(bi) = other {
                    let b = self.batches.remove(bi);
                    self.gold.drop_batch(b.dev_block);
                }
                let alt = opt
                    .overlap
                    .then(|| HostBuf::new(host_off + k.lay.host_bytes, k.lay.h_frames.len));
                let id = self.next_batch;
                self.next_batch += 1;
                let mut b = Batch::new(
                    id,
                    &k.cfg,
                    k.lay.at(dev_off, host_off),
                    (dev_off, k.lay.dev_bytes),
                    (host_off, k.host_len),
                    alt,
                    (opt.xf_blocks, opt.sad),
                );
                b.extent = Some(place.ext);
                b.kind = kind;
                self.batches.push(b);
                let bi = self.batches.len() - 1;
                self.gold_batch(bi);
                bi
            }
        };
        // (the pool and the batch agree: a slot it grants holds no session)
        if self.batches[bi]
            .sess
            .get(place.slot)
            .is_none_or(Option::is_some)
        {
            if let Some(x) = self.ext.as_mut() {
                x.pool.give(place, sess);
            }
            return Err(EncoderError::State("the extent's slot holds a session"));
        }
        Ok((bi, place))
    }

    /// With extents: the session's slot goes back.
    pub(super) fn ext_give(&mut self, place: Place, sess: u32) {
        if let Some(x) = self.ext.as_mut() {
            x.pool.give(place, sess);
        }
    }

    /// The moves of this tick, queued at the head of its first plan: for each kind in turn,
    /// the move `Pool::plan_move` gives, until the tick's budget is spent or no kind has
    /// one.
    pub(super) fn run_moves(&mut self, plan: &mut Plan) {
        let behind = self.behind;
        let recording = self.gold.on() || self.opt.keep_recon;
        let Some(x) = self.ext.as_mut() else {
            return;
        };
        x.moved_now.clear();
        (x.stats.tick_moves, x.stats.tick_moved_bytes) = (0, 0);
        // (the golden records and the kept reconstruction name slots: they stay)
        if x.budget == 0 || behind || recording || x.kinds.is_empty() {
            return;
        }
        let nk = x.kinds.len();
        let (mut spent, mut tidy) = (0u64, 0usize);
        while tidy < nk {
            let kind = x.turn % nk;
            let MovePlan::Move(from, to) = x.pool.plan_move(kind as u32) else {
                x.turn = x.turn.wrapping_add(1);
                tidy += 1;
                continue;
            };
            let cost = x.kinds[kind].move_bytes;
            if spent > 0 && spent.saturating_add(cost) > x.budget {
                break;
            }
            let (Some(src), Some(dst)) = (
                self.batches.iter().position(|b| b.extent == Some(from.ext)),
                self.batches.iter().position(|b| b.extent == Some(to.ext)),
            ) else {
                break;
            };
            let Some(si) = self.batches[src]
                .sess
                .get(from.slot)
                .copied()
                .flatten()
                .and_then(|id| find(&self.sessions, id))
            else {
                break;
            };
            if self.batches[dst]
                .sess
                .get(to.slot)
                .is_none_or(Option::is_some)
                || !x.pool.begin_move(from, to)
            {
                break;
            }
            // the copies, then the session is the destination's: one step between two ticks
            for (s, d) in self.batches[src]
                .kept(from.slot)
                .into_iter()
                .zip(self.batches[dst].kept(to.slot))
            {
                plan.main(Op::Copy { dst: d, src: s });
            }
            x.pool.note_copied();
            if x.pool.commit().is_none() {
                x.pool.abort();
                break;
            }
            let se = &mut self.sessions[si];
            // a frame waiting in the old slot's host region is uploaded from there
            if let Some(Pending {
                slot,
                src: Source::Host { alt },
            }) = se.up
            {
                se.up = Some(Pending {
                    slot,
                    src: Source::HostAt {
                        off: self.batches[src].host_frame(from.slot, alt).off,
                    },
                });
            }
            // the frames' ticks count in the new batch's steps
            let (was, now) = (self.batches[src].nstep, self.batches[dst].nstep);
            let shift = |t: u64| t.saturating_sub(was).saturating_add(now);
            for f in se.gop.pending.iter_mut().chain(se.gop.coded.iter_mut()) {
                f.avail_step = shift(f.avail_step);
            }
            se.last_avail = shift(se.last_avail);
            se.batch = self.batches[dst].id;
            se.slot = to.slot;
            se.place = Some(to);
            let id = se.id;
            self.batches[src].sess[from.slot] = None;
            self.batches[src].used = self.batches[src].used.saturating_sub(1);
            self.batches[dst].sess[to.slot] = Some(id);
            self.batches[dst].used += 1;
            self.batches[dst].idle_steps = 0;
            x.moved_now.push(id);
            spent += cost;
            x.stats.moves += 1;
            x.stats.moved_bytes += cost;
            x.stats.tick_moves += 1;
            x.stats.tick_moved_bytes += cost;
            tidy = 0;
        }
    }

    /// The plan that carried this tick's moves completed (`ok`) or failed: what a failed
    /// plan copied is not known, so the sessions it moved start again with a key frame, as
    /// after a lost device.
    pub(super) fn moves_done(&mut self, ok: bool) {
        let Some(x) = self.ext.as_mut() else {
            return;
        };
        if !ok {
            for id in &x.moved_now {
                if let Some(si) = find(&self.sessions, *id) {
                    let s = &mut self.sessions[si];
                    s.bad_slots = 0xff;
                    if s.have_ref {
                        s.need_key = true;
                        s.gop.rekey = true;
                    }
                }
            }
        }
        x.moved_now.clear();
    }
}
