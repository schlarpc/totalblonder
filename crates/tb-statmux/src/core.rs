//! The controller's state and its steps, in whole numbers only: what the mux is promised, what
//! each encoder was told, and the order the two change in.
//!
//! Nothing here computes with floating point (the module denies it). Where a step needs a
//! judgment the allocation makes with it (how far a rate may move in one tick, whether a
//! change is worth making, what each program should have), it asks a [`Policy`] or is given
//! the targets as bit/s, and holds its own bounds around whatever comes back: a floor, a
//! ceiling, what is free of the pool. So what this module guarantees does not depend on the
//! policy's arithmetic.
#![deny(clippy::float_arithmetic, clippy::float_cmp)]

use crate::{Command, ConfigError, ProgramKey};

/// A program's floor and ceiling, bit/s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Limits {
    pub(crate) min_bps: u64,
    pub(crate) max_bps: u64,
}

impl Limits {
    /// A positive floor at most the ceiling.
    pub(crate) fn valid(&self) -> bool {
        self.min_bps > 0 && self.min_bps <= self.max_bps
    }
}

/// The allocation's judgments the steps ask for.
pub(crate) trait Policy {
    /// The lowest rate one step down from `cur` may reach.
    fn step_down(&self, cur: u64) -> u64;
    /// The highest rate one step up from `cur` may reach.
    fn step_up(&self, cur: u64) -> u64;
    /// Whether a change of `change` from `cur` is worth making.
    fn worth(&self, cur: u64, change: u64) -> bool;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pending {
    /// Lowering to `to`: waiting for the ticket, then for its picture, then for `D`.
    Lowering {
        to: u64,
        ticket: Option<u32>,
        release_at: Option<u64>,
    },
    /// The mux goes down to `to` at `at`: the access units that need the rate it has now
    /// leave the mux by then (a fallen need, or a passed-through stream ending).
    Release { to: u64, at: u64 },
}

/// Whether a program has an encoder the controller commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    Elastic,
    /// No encoder: the program needs `need` bit/s.
    Inelastic {
        need: u64,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct Prog {
    pub(crate) key: ProgramKey,
    pub(crate) limits: Limits,
    pub(crate) mode: Mode,
    /// What the encoder was last told.
    pub(crate) encoder: u64,
    /// What the mux delivers.
    pub(crate) mux: u64,
    pub(crate) pending: Option<Pending>,
    /// Removed ([`Core::remove_program`]): it holds its mux rate until its release, takes no
    /// part in anything else, and is gone after the release.
    pub(crate) gone: bool,
}

impl Prog {
    pub(crate) fn elastic(&self) -> bool {
        self.mode == Mode::Elastic
    }

    /// What the program holds of the pool at the least: its floor, or its need.
    pub(crate) fn floor(&self) -> u64 {
        match self.mode {
            Mode::Elastic => self.limits.min_bps,
            Mode::Inelastic { need } => need,
        }
    }

    /// What the program waits for: an inelastic one its need, an elastic one its floor (one
    /// that came back from passthrough below it: [`Core::set_elastic`]), funded at once as an
    /// inelastic need is ([`Core::decreases`] without the step limit).
    fn deficit(&self) -> u64 {
        match self.mode {
            Mode::Elastic if self.pending.is_none() => self.limits.min_bps.saturating_sub(self.mux),
            Mode::Elastic => 0,
            Mode::Inelastic { need } => need.saturating_sub(self.mux),
        }
    }
}

/// One carrier's rates.
#[derive(Debug, Clone)]
pub(crate) struct Core {
    /// The pool, bit/s (elementary).
    pub(crate) pool_bps: u64,
    pub(crate) progs: Vec<Prog>,
    /// A smaller pool asked for and not yet reached.
    pub(crate) pending_pool: Option<u64>,
}

impl Core {
    /// The programs of `limits` with no rate yet ([`Core::start`]). Refused when a key is
    /// given twice, limits are not valid, or the floors do not fit the pool.
    pub(crate) fn new(pool_bps: u64, limits: &[(ProgramKey, Limits)]) -> Result<Core, ConfigError> {
        for (k, (key, l)) in limits.iter().enumerate() {
            if !l.valid() {
                return Err(ConfigError::Limits(*key));
            }
            if limits[..k].iter().any(|(o, _)| o == key) {
                return Err(ConfigError::Key(*key));
            }
        }
        let floors: u64 = limits.iter().map(|(_, l)| l.min_bps).sum();
        if floors > pool_bps {
            return Err(ConfigError::Floors(floors, pool_bps));
        }
        Ok(Core {
            pool_bps,
            progs: limits
                .iter()
                .map(|&(key, limits)| Prog {
                    key,
                    limits,
                    mode: Mode::Elastic,
                    encoder: 0,
                    mux: 0,
                    pending: None,
                    gone: false,
                })
                .collect(),
            pending_pool: None,
        })
    }

    /// The programs start at `rates` (one each, in order): the commands that set the encoders
    /// and the mux to them.
    pub(crate) fn start(&mut self, rates: Vec<u64>) -> Vec<Command> {
        let mut cmds = Vec::new();
        for (p, r) in self.progs.iter_mut().zip(rates) {
            p.encoder = r;
            p.mux = r;
            cmds.push(Command::Mux {
                program: p.key,
                bps: r,
            });
            cmds.push(Command::Encoder {
                program: p.key,
                bps: r,
            });
        }
        cmds
    }

    pub(crate) fn index(&self, key: ProgramKey) -> Option<usize> {
        // (a removed program waiting for its release takes no more changes)
        self.progs.iter().position(|p| p.key == key && !p.gone)
    }

    pub(crate) fn prog(&self, key: ProgramKey) -> Option<&Prog> {
        self.progs.iter().find(|p| p.key == key)
    }

    fn prog_mut(&mut self, key: ProgramKey) -> Option<&mut Prog> {
        self.progs.iter_mut().find(|p| p.key == key)
    }

    /// The floors of every program but `i`: an elastic program's floor, an inelastic one's need.
    fn floors_without(&self, i: usize) -> u64 {
        self.progs
            .iter()
            .enumerate()
            .filter(|&(k, _)| k != i)
            .map(|(_, p)| p.floor())
            .sum()
    }

    /// [`crate::Controller::restart`], the rates' part.
    pub(crate) fn restart(&mut self, key: ProgramKey, limits: Limits) -> Result<u64, ConfigError> {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if !p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let floors = self.floors_without(i) + limits.min_bps;
        if floors > self.pool_bps {
            return Err(ConfigError::Floors(floors, self.pool_bps));
        }
        // what the mux delivers for it is what the pool has committed to it
        let (had, mux) = (p.mux, p.mux);
        // what it had, capped by the new ceiling; the new floor only if the pool allows
        let mut r = had.min(limits.max_bps);
        if r < limits.min_bps {
            let others: u64 = self.committed() - mux;
            r = limits.min_bps.min(self.pool_bps.saturating_sub(others));
        }
        let p = &mut self.progs[i];
        p.limits = limits;
        p.encoder = r;
        match p.pending {
            // A passed-through stream's last access units still need the rate it has: the
            // release keeps its time and goes down to the new stream's rate.
            Some(Pending::Release { at, .. }) if r < mux => {
                p.pending = Some(Pending::Release { to: r, at });
            }
            _ => {
                p.pending = None;
                p.mux = r;
            }
        }
        Ok(r)
    }

    /// [`crate::Controller::set_limits`], the rates' part.
    pub(crate) fn set_limits(
        &mut self,
        key: ProgramKey,
        limits: Limits,
    ) -> Result<(), ConfigError> {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if p.limits.max_bps != limits.max_bps {
            return Err(ConfigError::Limits(key));
        }
        let floor = match p.mode {
            Mode::Elastic => limits.min_bps,
            Mode::Inelastic { need } => need,
        };
        let floors = self.floors_without(i) + floor;
        let pool = self.target_pool();
        if floors > pool {
            return Err(ConfigError::Floors(floors, pool));
        }
        self.progs[i].limits = limits;
        Ok(())
    }

    /// [`crate::Controller::set_inelastic`] up to the funding of the need: the program is
    /// inelastic from here, and what is free goes to those that wait. The caller then lowers
    /// the others while [`Core::funding`].
    pub(crate) fn set_inelastic(
        &mut self,
        key: ProgramKey,
        need_bps: u64,
        release_at: u64,
    ) -> Result<Vec<Command>, ConfigError> {
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if need_bps == 0 {
            return Err(ConfigError::Range("an inelastic need must be positive"));
        }
        let floors = self.floors_without(i) + need_bps;
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        let mux = p.mux;
        let p = &mut self.progs[i];
        p.mode = Mode::Inelastic { need: need_bps };
        p.pending = (need_bps < mux).then_some(Pending::Release {
            to: need_bps,
            at: release_at,
        });
        Ok(self.fund())
    }

    /// [`crate::Controller::set_elastic`], the rates' part.
    pub(crate) fn set_elastic(
        &mut self,
        key: ProgramKey,
        limits: Limits,
        release_at: u64,
    ) -> Result<Vec<Command>, ConfigError> {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let floors = self.floors_without(i) + limits.min_bps;
        if floors > self.pool_bps {
            return Err(ConfigError::Floors(floors, self.pool_bps));
        }
        let mux = p.mux;
        let others = self.committed() - mux;
        let mut r = mux.min(limits.max_bps);
        if r < limits.min_bps {
            r = limits
                .min_bps
                .min(self.target_pool().saturating_sub(others).max(mux));
        }
        let p = &mut self.progs[i];
        p.mode = Mode::Elastic;
        p.limits = limits;
        p.encoder = r;
        p.pending = None;
        let mut out = Vec::new();
        if r > mux {
            p.mux = r;
            out.push(Command::Mux {
                program: self.progs[i].key,
                bps: r,
            });
        } else if r < mux {
            p.pending = Some(Pending::Release {
                to: r,
                at: release_at,
            });
        }
        out.push(Command::Encoder {
            program: self.progs[i].key,
            bps: r,
        });
        // what is now free goes first to any inelastic program still waiting
        out.extend(self.fund());
        Ok(out)
    }

    /// [`crate::Controller::add_program`] up to the funding of the floor (as
    /// [`Core::set_inelastic`]).
    pub(crate) fn add_program(
        &mut self,
        key: ProgramKey,
        limits: Limits,
    ) -> Result<Vec<Command>, ConfigError> {
        if !limits.valid() {
            return Err(ConfigError::Limits(key));
        }
        if self.progs.iter().any(|p| p.key == key) {
            return Err(ConfigError::Key(key));
        }
        let floors = self.progs.iter().map(Prog::floor).sum::<u64>() + limits.min_bps;
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        self.progs.push(Prog {
            key,
            limits,
            mode: Mode::Elastic,
            encoder: 0,
            mux: 0,
            pending: None,
            gone: false,
        });
        Ok(self.fund())
    }

    /// [`crate::Controller::remove_program`], the rates' part.
    pub(crate) fn remove_program(
        &mut self,
        key: ProgramKey,
        release_at: u64,
    ) -> Result<(), ConfigError> {
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &mut self.progs[i];
        p.gone = true;
        p.mode = Mode::Inelastic { need: 0 };
        p.pending = Some(Pending::Release {
            to: 0,
            at: release_at,
        });
        Ok(())
    }

    /// [`crate::Controller::request_pool`].
    pub(crate) fn request_pool(&mut self, bps: u64) -> Result<(), ConfigError> {
        let floors: u64 = self.progs.iter().map(Prog::floor).sum();
        if floors > bps {
            return Err(ConfigError::Floors(floors, bps));
        }
        if bps >= self.pool_bps {
            self.pool_bps = bps;
            self.pending_pool = None;
        } else {
            self.pending_pool = Some(bps);
            self.settle();
        }
        Ok(())
    }

    /// A smaller pool asked for becomes the pool once the mux rates fit under it.
    fn settle(&mut self) {
        if let Some(p) = self.pending_pool
            && self.committed() <= p
        {
            self.pool_bps = p;
            self.pending_pool = None;
        }
    }

    /// The pool the allocation divides: a smaller one asked for, else the pool.
    pub(crate) fn target_pool(&self) -> u64 {
        self.pending_pool.unwrap_or(self.pool_bps)
    }

    /// The sum of the mux rates now: never above the pool.
    pub(crate) fn committed(&self) -> u64 {
        self.progs.iter().map(|p| p.mux).sum()
    }

    /// [`crate::Controller::ticket`].
    pub(crate) fn ticket(&mut self, key: ProgramKey, ticket: u32) {
        if let Some(Pending::Lowering {
            ticket: t @ None, ..
        }) = self.prog_mut(key).and_then(|p| p.pending.as_mut())
        {
            *t = Some(ticket);
        }
    }

    /// An access unit of an elastic program `key`, decoded at `dts`, coded under the rate
    /// change of `ticket`: a lowering that waited for it has its release time.
    pub(crate) fn access_unit(&mut self, key: ProgramKey, dts: u64, ticket: u32) {
        let Some(p) = self.prog_mut(key) else {
            return;
        };
        if let Some(Pending::Lowering {
            ticket: Some(t),
            release_at: r @ None,
            ..
        }) = p.pending.as_mut()
            && ticket == *t
        {
            // The picture entered the mux queue at dts − D under the new rate; the old rate is
            // owed for D after that (the encoder's model, `tb_m2v_rate::vbv`): until dts.
            *r = Some(dts);
        }
    }

    /// [`crate::Controller::poll`].
    pub(crate) fn poll(&mut self, now: u64) -> Vec<Command> {
        let mut out = Vec::new();
        for p in self.progs.iter_mut() {
            let to = match p.pending {
                Some(Pending::Lowering {
                    to,
                    release_at: Some(at),
                    ..
                }) if now >= at => to,
                Some(Pending::Release { to, at }) if now >= at => to,
                _ => continue,
            };
            p.mux = to;
            p.pending = None;
            out.push(Command::Mux {
                program: p.key,
                bps: to,
            });
        }
        // (a removed program whose release has come is gone)
        self.progs.retain(|p| !(p.gone && p.pending.is_none()));
        out.extend(self.fund());
        self.settle();
        out
    }

    /// Raises every inelastic program whose whole deficit is free, in program order.
    pub(crate) fn fund(&mut self) -> Vec<Command> {
        let mut out = Vec::new();
        let mut free = self.target_pool().saturating_sub(self.committed());
        for p in self.progs.iter_mut() {
            let d = p.deficit();
            if d > 0 && d <= free {
                free -= d;
                p.mux += d;
                out.push(Command::Mux {
                    program: p.key,
                    bps: p.mux,
                });
                // an elastic program's encoder follows its mux up (raise after the mux)
                if p.elastic() && p.encoder < p.mux {
                    p.encoder = p.mux;
                    out.push(Command::Encoder {
                        program: p.key,
                        bps: p.encoder,
                    });
                }
            }
        }
        out
    }

    /// Some inelastic program waits for rate.
    pub(crate) fn funding(&self) -> bool {
        self.progs.iter().any(|p| p.deficit() > 0)
    }

    /// Lowers every elastic program whose target `want` is below its encoder's, by at most a
    /// step of `policy` (unless `stepped` is false), when the change is worth making by it
    /// (any change is when `any` is true).
    ///
    /// An inelastic program's rising need is funded without the step limit: its access units
    /// need the rate by a time the stream sets, and lowerings of 15 % a tick, each waiting for
    /// its ticket and `D`, took four seconds to fund 2.1 Mbit/s from two encoders on a 10 Mbit/s
    /// pool (measured in the server, 2026-11-30), more than the passthrough's notice.
    pub(crate) fn decreases(
        &mut self,
        want: &[u64],
        policy: &dyn Policy,
        any: bool,
        stepped: bool,
    ) -> Vec<Command> {
        let mut out = Vec::new();
        for (i, &w) in want.iter().enumerate() {
            let p = &mut self.progs[i];
            if p.pending.is_some() || !p.elastic() {
                continue;
            }
            let cur = p.encoder;
            let floor = if stepped { policy.step_down(cur) } else { 0 };
            let to = w.max(floor).max(p.limits.min_bps);
            if to < cur && (any || policy.worth(cur, cur - to)) {
                p.encoder = to;
                p.pending = Some(Pending::Lowering {
                    to,
                    ticket: None,
                    release_at: None,
                });
                out.push(Command::Encoder {
                    program: p.key,
                    bps: to,
                });
            }
        }
        out
    }

    /// Raises every elastic program whose target `want` is above its encoder's, by at most a
    /// step of `policy` and when the change is worth making by it, from what is free now
    /// (under the smaller pool, if one is on its way) less what the programs that wait for
    /// rate still need. The mux first, then the encoder.
    pub(crate) fn increases(&mut self, want: &[u64], policy: &dyn Policy) -> Vec<Command> {
        let mut out = Vec::new();
        let waiting: u64 = self.progs.iter().map(Prog::deficit).sum();
        let mut free = self
            .target_pool()
            .saturating_sub(self.committed())
            .saturating_sub(waiting);
        for (i, &w) in want.iter().enumerate() {
            let p = &mut self.progs[i];
            if p.pending.is_some() || !p.elastic() || free == 0 {
                continue;
            }
            let cur = p.encoder;
            let ceil = policy.step_up(cur);
            let to = w.min(ceil).min(p.limits.max_bps).min(p.mux + free);
            if to > cur && policy.worth(cur, to - cur) {
                free -= to - p.mux.min(to);
                p.mux = p.mux.max(to);
                p.encoder = to;
                out.push(Command::Mux {
                    program: p.key,
                    bps: p.mux,
                });
                out.push(Command::Encoder {
                    program: p.key,
                    bps: to,
                });
            }
        }
        out
    }
}
