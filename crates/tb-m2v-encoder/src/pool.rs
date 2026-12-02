//! The encoder's memory as a pool laid out once (SPEC §13.4): every batch at a place fixed
//! before the first session opens, every session in a slot the pool's ledger grants.
//!
//! What a batch is decides the pool's shape. A batch holds `capacity` sessions of one format
//! and is one block of the device arena and one of the host arena, laid out as arrays over
//! its sessions (`layout::BatchLayout`): a session's memory is not a range that could be
//! given to a session of another format, and the kernels run once per batch, so sessions of
//! a format belong in one batch. So:
//!
//! - a **class** is the batch of one format with a fixed number of slots, and a session of
//!   the format takes a slot of it. An owner (a program) entitled in the class has a slot
//!   nobody else gets (`tb_pool::Class`), which is what makes a step to a format of its
//!   ladder impossible to refuse; the slots beyond the entitled ones are shared (a second
//!   session of a program during a switch within the format, a program a reload adds);
//! - a **flexible region** holds one batch of one session of any format that fits it, for
//!   the formats no class was planned for (a raster a program follows its input to). A
//!   request for one may be refused.
//!
//! [`PoolPlan::new`] places the classes' batches and the flexible regions with
//! `tb_pool::place` and gives the arena sizes they need; the same plan, handed to
//! [`crate::Encoder::set_pool`], is where the encoder puts them. Nothing is laid out by
//! search afterwards, so nothing fragments: a class's slots are equal, and a flexible region
//! is whole or empty.

use tb_device::{ArenaSizes, HostBuf};
use tb_kernel_abi::Tables;
use tb_pool::Class;

use crate::config::{EncoderOptions, SessionConfig};
use crate::layout::{BatchLayout, LayoutError};

/// The owner of sessions opened without one ([`crate::Encoder::open`]): never entitled, it
/// takes shared slots only.
pub const ANONYMOUS: u32 = u32::MAX - 1;

/// Regions start on a multiple of this (a page; the buffers inside a batch keep their own
/// alignment from the batch's start).
const ALIGN: u64 = 4096;

/// What a pool is made for.
#[derive(Debug, Clone, Default)]
pub struct PoolSpec {
    /// The classes: a session configuration of the format (its `capacity` is not read) and
    /// how many slots the class has. Two entries of one format are one class with the sum.
    pub classes: Vec<(SessionConfig, u32)>,
    /// The flexible regions: how many regions large enough for one session of this
    /// configuration.
    pub flex: Vec<(SessionConfig, u32)>,
}

/// Whether sessions of two configurations go in one batch (`Batch::matches`).
pub fn same_batch(a: &SessionConfig, b: &SessionConfig) -> bool {
    a.w == b.w
        && a.h == b.h
        && a.fps_n == b.fps_n
        && a.fps_d == b.fps_d
        && a.interlaced == b.interlaced
        && (a.interlaced && a.field_pred) == (b.interlaced && b.field_pred)
        && a.range2 == b.range2
        && a.tpred == b.tpred
}

/// One class as placed.
#[derive(Debug, Clone)]
pub(crate) struct ClassPlan {
    pub cfg: SessionConfig,
    pub lay: BatchLayout,
    /// Offset and length in the device arena.
    pub dev: (u64, u64),
    /// Offset and length in the host arena (with the second set of frame regions).
    pub host: (u64, u64),
}

/// The flexible regions of one size as placed.
#[derive(Debug, Clone)]
pub(crate) struct FlexPlan {
    pub dev_len: u64,
    pub host_len: u64,
    /// Device and host offsets, by region.
    pub at: Vec<(u64, u64)>,
}

/// A pool placed: where every class's batch and every flexible region lies.
#[derive(Debug, Clone)]
pub struct PoolPlan {
    pub(crate) classes: Vec<ClassPlan>,
    /// Ascending by size.
    pub(crate) flex: Vec<FlexPlan>,
    pub(crate) tables: HostBuf,
    sizes: ArenaSizes,
    /// What the plan was made with (the layouts depend on them).
    keep_recon: bool,
    overlap: bool,
}

/// Why a pool cannot be planned.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum PoolError {
    /// A configuration has no layout.
    #[error(transparent)]
    Layout(#[from] LayoutError),
    /// The sizes do not fit in 64 bits.
    #[error("the pool's size does not fit in 64 bits")]
    TooLarge,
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

impl PoolPlan {
    /// Places the pool of `spec` for an encoder with options `opt`.
    pub fn new(opt: &EncoderOptions, spec: &PoolSpec) -> Result<PoolPlan, PoolError> {
        let mut merged: Vec<(SessionConfig, u32)> = Vec::new();
        for (c, n) in spec.classes.iter().filter(|(_, n)| *n > 0) {
            match merged.iter_mut().find(|(m, _)| same_batch(m, c)) {
                Some((_, k)) => *k = k.saturating_add(*n),
                None => merged.push((*c, *n)),
            }
        }
        let mut lays = Vec::with_capacity(merged.len());
        for (c, n) in &merged {
            let cfg = SessionConfig { capacity: *n, ..*c };
            lays.push((cfg, BatchLayout::new(&cfg, *n, opt.keep_recon)?));
        }
        // flexible regions: one size per distinct need, ascending
        let mut sizes: Vec<(u64, u64, u32)> = Vec::new();
        for (c, n) in spec.flex.iter().filter(|(_, n)| *n > 0) {
            let lay = BatchLayout::new(c, 1, opt.keep_recon)?;
            let (d, h) = (lay.dev_bytes, host_len(&lay, opt.overlap));
            match sizes.iter_mut().find(|(sd, sh, _)| *sd == d && *sh == h) {
                Some((_, _, k)) => *k = k.saturating_add(*n),
                None => sizes.push((d, h, *n)),
            }
        }
        sizes.sort_unstable();
        // The regions of each arena, in one order: (the tables,) the classes, the flexible
        // regions. `tb_pool::place` proves they do not overlap and that its end holds them.
        let tables_len = (size_of::<Tables>() as u64).div_ceil(64) * 64;
        let mut dev_lens: Vec<u64> = lays.iter().map(|(_, l)| l.dev_bytes).collect();
        let mut host_lens: Vec<u64> = vec![tables_len];
        host_lens.extend(lays.iter().map(|(_, l)| host_len(l, opt.overlap)));
        for (d, h, n) in &sizes {
            for _ in 0..*n {
                dev_lens.push(*d);
                host_lens.push(*h);
            }
        }
        let (dev_at, dev_end) = tb_pool::place(0, &dev_lens, ALIGN).ok_or(PoolError::TooLarge)?;
        let (host_at, host_end) =
            tb_pool::place(0, &host_lens, ALIGN).ok_or(PoolError::TooLarge)?;
        let mut dev_at = dev_at.into_iter().zip(dev_lens);
        let mut host_at = host_at.into_iter().zip(host_lens);
        let tables = host_at
            .next()
            .map(|(off, _)| HostBuf::new(off, size_of::<Tables>() as u64))
            .ok_or(PoolError::TooLarge)?;
        let mut classes = Vec::with_capacity(lays.len());
        for (cfg, lay) in lays {
            let (dev, host) = dev_at
                .next()
                .zip(host_at.next())
                .ok_or(PoolError::TooLarge)?;
            classes.push(ClassPlan {
                cfg,
                lay,
                dev,
                host,
            });
        }
        let mut flex = Vec::with_capacity(sizes.len());
        for (dev_len, host_len, n) in sizes {
            let mut at = Vec::with_capacity(n as usize);
            for _ in 0..n {
                let (d, h) = dev_at
                    .next()
                    .zip(host_at.next())
                    .ok_or(PoolError::TooLarge)?;
                at.push((d.0, h.0));
            }
            flex.push(FlexPlan {
                dev_len,
                host_len,
                at,
            });
        }
        Ok(PoolPlan {
            classes,
            flex,
            tables,
            sizes: ArenaSizes {
                device: dev_end,
                host: host_end,
            },
            keep_recon: opt.keep_recon,
            overlap: opt.overlap,
        })
    }

    /// The bytes of each arena the pool takes, from offset 0: an arena for it is at least
    /// this large, and what is beyond is the caller's ([`crate::Encoder::reserve_device`]).
    pub fn sizes(&self) -> ArenaSizes {
        self.sizes
    }

    /// The classes: a configuration of each and its slots.
    pub fn classes(&self) -> impl Iterator<Item = (&SessionConfig, u32)> {
        self.classes.iter().map(|c| (&c.cfg, c.cfg.capacity))
    }

    /// How many flexible regions the plan has.
    pub fn flex_regions(&self) -> usize {
        self.flex.iter().map(|f| f.at.len()).sum()
    }

    /// Whether the plan was made with these options' layouts.
    pub(crate) fn made_for(&self, opt: &EncoderOptions) -> bool {
        self.keep_recon == opt.keep_recon && self.overlap == opt.overlap
    }
}

/// The pool of a running encoder: its plan and who holds what.
pub(crate) struct Pool {
    pub plan: PoolPlan,
    /// The ledgers: one per class, then one per size of flexible region.
    pub ledgers: Vec<Class>,
}

impl std::fmt::Debug for Pool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let slots: Vec<Slots> = self.ledgers.iter().map(Slots::of).collect();
        f.debug_struct("Pool")
            .field("sizes", &self.plan.sizes)
            .field("slots", &slots)
            .finish()
    }
}

/// Where a session's slot is: the ledger, the slot in it, and the owner that holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Held {
    pub ledger: usize,
    pub slot: usize,
    pub owner: u32,
}

impl Pool {
    pub fn new(plan: PoolPlan) -> Pool {
        let ledgers = plan
            .classes
            .iter()
            .map(|c| Class::new(c.cfg.capacity as usize))
            .chain(plan.flex.iter().map(|f| Class::new(f.at.len())))
            .collect();
        Pool { plan, ledgers }
    }

    /// The class of a configuration, if one was planned for its format.
    pub fn class_of(&self, c: &SessionConfig) -> Option<usize> {
        self.plan.classes.iter().position(|k| same_batch(&k.cfg, c))
    }

    /// Gives a slot back.
    pub fn give(&mut self, h: Held) {
        if let Some(l) = self.ledgers.get_mut(h.ledger)
            && h.slot < l.len()
            && l.holder(h.slot) == h.owner
        {
            l.give(h.owner, h.slot);
        }
    }
}

/// What the pool has for a format: [`crate::Encoder::pool_slots`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slots {
    /// Slots of the format's class.
    pub total: u32,
    /// Of them, held by a session.
    pub held: u32,
    /// Slots that are an owner's own (entitled).
    pub homes: u32,
    /// Shared slots that are free.
    pub shared_free: u32,
}

impl Slots {
    pub(crate) fn of(l: &Class) -> Slots {
        let n = |f: &dyn Fn(&tb_pool::Slot) -> bool| l.slots.iter().filter(|s| f(s)).count() as u32;
        Slots {
            total: l.len() as u32,
            held: n(&|s| s.held != tb_pool::NONE),
            homes: n(&|s| s.home != tb_pool::NONE),
            shared_free: n(&|s| s.home == tb_pool::NONE && s.held == tb_pool::NONE),
        }
    }
}
