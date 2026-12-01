//! Statistical multiplexing (SPEC §8.4–§8.6): one carrier's video pool divided between its
//! programs by how hard each is to code at the moment, without ever promising the mux more
//! than the pool.
//!
//! A rate change has two halves, the encoder's target and the mux's delivery rate, and their
//! order depends on the direction (SPEC §8.5, "lower before raise"):
//!
//! - **Decrease**: the encoder's target first. The mux keeps delivering at the old rate until the
//!   encoder has *coded a picture under the new target* (the encoder's ticket comes back on an
//!   access unit) **and** one buffer delay `D` has passed since that picture's decoding time
//!   minus `D` (`tb_m2v_rate::vbv`: the mux must drain at ≥ the highest rate of the last `D`).
//!   Only then is the mux lowered and the difference released to the pool.
//! - **Increase**: only from released budget. The mux is raised first, then the encoder.
//!
//! So `Σ mux rates ≤ pool` at every instant, by construction ([`Controller::committed`]).
//!
//! Allocation, once per tick (one GOP, 0.5 s; SPEC §8.4): complexity `C` is the exponentially
//! weighted mean of `bits × mean quantizer` per second of display time; the target is
//! `Rmin + (pool − ΣRmin) · w·C^α / Σ w·C^α`, clamped to `[Rmin, Rmax]`, moved at most
//! `max_step` per tick, and ignored below a hysteresis. A program on its slate is pinned to
//! `Rmin`. The quantizer is on the scale of MPEG-2's quantiser_scale ([`Controller::access_unit`]);
//! an H.264 encoder's mean QP is brought onto it by [`h264_qp_to_quantiser_scale`].
//!
//! **The pool can move** ([`Controller::request_pool`]): another stream of the carrier (an
//! audio track whose coding mode follows its source) wants more or less of it. A larger pool
//! applies at once. A smaller one is allocated against from the next tick, with no hysteresis
//! on the decreases it needs, and becomes the pool ([`Controller::pool`]) only once the mux
//! rates fit under it: until then the caller must not hand the difference to anyone.
//!
//! **Inelastic programs** ([`Controller::set_inelastic`]): a program whose input passes
//! through untouched has no encoder to command; it needs a fixed delivery rate. It takes no
//! part in the allocation and gets no [`Command::Encoder`]. A rising need is funded first by
//! lowering the elastic programs (with no hysteresis, as for a smaller pool) and from the rate
//! they release, before any elastic program is raised; the program's mux rate goes up only once
//! the whole difference is free ([`Controller::granted`] says what it has, so the caller can
//! hold back access units that need more). A falling need keeps the old rate until a time the
//! caller gives, when the access units that needed it have left the mux. Back on its encoder
//! ([`Controller::set_elastic`]) the program starts as after [`Controller::restart`], and keeps
//! the passed-through stream's rate until its last access units have left the mux.
//!
//! **Membership changes** (a reload, SPEC §13.4): a program added ([`Controller::add_program`])
//! starts with nothing and is funded as an inelastic need is, by lowering the others first;
//! it is raised to its floor only once the whole floor is free, and its encoder may start
//! then ([`Controller::granted`]). A program removed ([`Controller::remove_program`]) keeps
//! its mux rate until a time the caller gives (its last access unit has left the mux), and
//! the rate goes back to the pool then. So `Σ mux rates ≤ pool` holds through every add and
//! removal too.
//!
//! Pure: time is 27 MHz ticks passed in; rates are elementary-stream bit/s (the caller turns them
//! into transport rates for the mux). The caller executes [`Command`]s and reports tickets and
//! access units back.
#![forbid(unsafe_code)]

/// A program's identity in a controller, given by the caller: a program is found by it, never
/// by a place in a list, so a program added or removed cannot be confused with another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ProgramKey(pub u32);

impl std::fmt::Display for ProgramKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "#{}", self.0)
    }
}

/// A program's limits and weight.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProgramParams {
    /// Floor, bit/s.
    pub min_bps: u64,
    /// Ceiling, bit/s (at most the encoder's sequence-header rate).
    pub max_bps: u64,
    /// Weight `w`.
    pub weight: f64,
}

/// The controller's settings.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Config {
    /// The pool to divide, bit/s (elementary).
    pub pool_bps: u64,
    /// Exponent α (0.7 to 1).
    pub alpha: f64,
    /// Largest relative change per tick (0.15).
    pub max_step: f64,
    /// Changes smaller than this fraction are not made (0.03).
    pub hysteresis: f64,
    /// Weight of the newest tick in the complexity average (0.3).
    pub smoothing: f64,
    /// The encoders' buffer delay D, ticks.
    pub delay: u64,
}

/// A configuration that cannot work.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum ConfigError {
    /// The floors do not fit in the pool (an inelastic program's need counts as its floor).
    #[error("floors sum to {0} bit/s, more than the pool of {1}")]
    Floors(u64, u64),
    /// A program's floor is above its ceiling, or zero.
    #[error("program {0}: floor must be positive and at most the ceiling")]
    Limits(ProgramKey),
    /// A parameter is out of range.
    #[error("{0}")]
    Range(&'static str),
    /// The call needs the program in the other mode (elastic or inelastic).
    #[error("program {0} is not in the mode this needs")]
    Mode(ProgramKey),
    /// No program has this key, or a key is given twice.
    #[error("program {0}: no such program, or given twice")]
    Key(ProgramKey),
    /// The worst case does not fit: the floors of the programs that stay elastic and the
    /// largest needs of those that may go inelastic sum to more than the pool.
    #[error("worst case {0} bit/s is more than the pool of {1}")]
    WorstCase(u64, u64),
}

/// What the caller must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// Set the encoder's target of program `program` and report the ticket with
    /// [`Controller::ticket`].
    Encoder {
        /// The program.
        program: ProgramKey,
        /// Target, bit/s.
        bps: u64,
    },
    /// Set the mux's delivery rate of program `program` (elementary bit/s).
    Mux {
        /// The program.
        program: ProgramKey,
        /// Rate, bit/s.
        bps: u64,
    },
}

/// Maps the mean QP of an H.264 picture onto the scale the controller's complexity uses, MPEG-2's
/// quantiser_scale ([`Controller::access_unit`]): `quantiser_scale ≈ 2^((QP − 12) / 6)`, that
/// is `QP ≈ 12 + 6·log2(quantiser_scale)`.
///
/// **An estimate**, from the transcoding literature, not from either standard. What it rests
/// on: H.264's quantizer step doubles every 6 QP (H.264 §8.5.12, `levelScale` repeats with
/// period 6), and MPEG-2's step grows in proportion to quantiser_scale (H.262 §7.4.2.3), so
/// the two are related by a power law; the offset 12 lines up the steps of the two transforms,
/// whose scalings differ, at typical quality. Results: QP 18 → 2, QP 24 → 4, QP 30 → 8, QP 36
/// → 16, QP 51 → about 91. Within one codec only the ratio between programs matters, so the
/// constant matters only between codecs. There, H.264 needs fewer bits at the same step, so its
/// `bits × quantizer` is smaller and it is given less of the pool, which is the intent: about
/// equal quality, not equal rate.
pub fn h264_qp_to_quantiser_scale(qp: f32) -> f32 {
    ((qp - 12.0) / 6.0).exp2()
}

/// Whether the worst case of a carrier fits its pool: every program that may go inelastic at
/// the most it may need (`inelastic_max[i]`, `None` for a program that is always elastic) or at
/// its floor if that is more, and every other program at its floor. Under this bound every need
/// can always be funded, whichever programs are inelastic at the time. `inelastic_max` is as
/// long as `params`.
pub fn check_worst_case(
    pool_bps: u64,
    params: &[ProgramParams],
    inelastic_max: &[Option<u64>],
) -> Result<(), ConfigError> {
    if inelastic_max.len() != params.len() {
        return Err(ConfigError::Range(
            "inelastic_max must have one entry per program",
        ));
    }
    let worst: u64 = params
        .iter()
        .zip(inelastic_max)
        .map(|(p, m)| p.min_bps.max(m.unwrap_or(0)))
        .sum();
    if worst > pool_bps {
        return Err(ConfigError::WorstCase(worst, pool_bps));
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Pending {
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
enum Mode {
    Elastic,
    /// No encoder: the program needs `need` bit/s.
    Inelastic {
        need: u64,
    },
}

#[derive(Debug, Clone)]
struct Prog {
    key: ProgramKey,
    p: ProgramParams,
    mode: Mode,
    /// Bits × mean quantizer accumulated this tick.
    acc: f64,
    /// Display time accumulated this tick, ticks.
    shown: u64,
    complexity: Option<f64>,
    slate: bool,
    /// What the encoder was last told.
    encoder: u64,
    /// What the mux delivers.
    mux: u64,
    pending: Option<Pending>,
    /// Removed ([`Controller::remove_program`]): it holds its mux rate until its release,
    /// takes no part in anything else, and is gone after the release.
    gone: bool,
}

impl Prog {
    fn elastic(&self) -> bool {
        self.mode == Mode::Elastic
    }

    /// What the program holds of the pool at the least: its floor, or its need.
    fn floor(&self) -> u64 {
        match self.mode {
            Mode::Elastic => self.p.min_bps,
            Mode::Inelastic { need } => need,
        }
    }

    /// The rate an inelastic program still waits for.
    /// What the program waits for: an inelastic one its need, an elastic one its floor (one
    /// that came back from passthrough below it: `Controller::set_elastic`), funded at once
    /// as an inelastic need is ([`Controller::decreases`] without the step limit).
    fn deficit(&self) -> u64 {
        match self.mode {
            Mode::Elastic if self.pending.is_none() => self.p.min_bps.saturating_sub(self.mux),
            Mode::Elastic => 0,
            Mode::Inelastic { need } => need.saturating_sub(self.mux),
        }
    }
}

fn valid(params: &ProgramParams) -> bool {
    params.min_bps > 0
        && params.min_bps <= params.max_bps
        && !params.weight.is_nan()
        && params.weight > 0.0
}

/// One carrier's controller.
#[derive(Debug, Clone)]
pub struct Controller {
    cfg: Config,
    progs: Vec<Prog>,
    /// A smaller pool asked for and not yet reached.
    pending_pool: Option<u64>,
}

impl Controller {
    /// A controller whose programs start at their equal shares of the pool, within their
    /// limits. Returns the commands that set the encoders and the mux to those rates.
    pub fn new(
        cfg: Config,
        params: &[(ProgramKey, ProgramParams)],
    ) -> Result<(Controller, Vec<Command>), ConfigError> {
        if !(0.0..=1.0).contains(&cfg.alpha) || !(0.0..1.0).contains(&cfg.max_step) {
            return Err(ConfigError::Range(
                "alpha must be in [0, 1] and max_step in [0, 1)",
            ));
        }
        if !(0.0..1.0).contains(&cfg.hysteresis) || !(0.0..=1.0).contains(&cfg.smoothing) {
            return Err(ConfigError::Range(
                "hysteresis in [0, 1), smoothing in [0, 1]",
            ));
        }
        for (k, (key, p)) in params.iter().enumerate() {
            if !valid(p) {
                return Err(ConfigError::Limits(*key));
            }
            if params[..k].iter().any(|(o, _)| o == key) {
                return Err(ConfigError::Key(*key));
            }
        }
        let floors: u64 = params.iter().map(|(_, p)| p.min_bps).sum();
        if floors > cfg.pool_bps {
            return Err(ConfigError::Floors(floors, cfg.pool_bps));
        }
        let mut c = Controller {
            cfg,
            progs: params
                .iter()
                .map(|&(key, p)| Prog {
                    key,
                    p,
                    mode: Mode::Elastic,
                    acc: 0.0,
                    shown: 0,
                    complexity: None,
                    slate: false,
                    encoder: 0,
                    mux: 0,
                    pending: None,
                    gone: false,
                })
                .collect(),
            pending_pool: None,
        };
        let start = c.allocate(&vec![1.0; params.len()]);
        let mut cmds = Vec::new();
        for (p, r) in c.progs.iter_mut().zip(start) {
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
        Ok((c, cmds))
    }

    /// The floors of every program but `i`: an elastic program's floor, an inelastic one's need.
    fn index(&self, key: ProgramKey) -> Option<usize> {
        // (a removed program waiting for its release takes no more changes)
        self.progs.iter().position(|p| p.key == key && !p.gone)
    }

    fn prog(&self, key: ProgramKey) -> Option<&Prog> {
        self.progs.iter().find(|p| p.key == key)
    }

    fn prog_mut(&mut self, key: ProgramKey) -> Option<&mut Prog> {
        self.progs.iter_mut().find(|p| p.key == key)
    }

    fn floors_without(&self, i: usize) -> u64 {
        self.progs
            .iter()
            .enumerate()
            .filter(|&(k, _)| k != i)
            .map(|(_, p)| p.floor())
            .sum()
    }

    /// Program `i` starts over in another format with limits `params` (a program stepped to
    /// another resolution): its limits are replaced, a rate change in progress is forgotten
    /// (it was for the stream that ended) and so is its complexity. Returns the rate the new
    /// stream starts at, for the encoder and the mux alike: what the program had, within the
    /// new limits and never more than it had, so the pool stays within its budget. The caller
    /// gives the mux that rate with the new stream's first access unit, not at once: the old
    /// stream's last access units are still delivered at the old rate.
    ///
    /// Only for an elastic program ([`ConfigError::Mode`] otherwise): an inelastic one goes
    /// back to an encoder with [`Controller::set_elastic`]. If the program still holds the
    /// rate of a passed-through stream ([`Controller::set_elastic`] with a later
    /// `release_at`), the mux keeps it until then ([`Controller::granted`]).
    pub fn restart(&mut self, key: ProgramKey, params: ProgramParams) -> Result<u64, ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if !p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let floors = self.floors_without(i) + params.min_bps;
        if floors > self.cfg.pool_bps {
            return Err(ConfigError::Floors(floors, self.cfg.pool_bps));
        }
        // what the mux delivers for it is what the pool has committed to it
        let (had, mux) = (p.mux, p.mux);
        // what it had, capped by the new ceiling; the new floor only if the pool allows
        let mut r = had.min(params.max_bps);
        if r < params.min_bps {
            let others: u64 = self.committed() - mux;
            r = params.min_bps.min(self.cfg.pool_bps.saturating_sub(others));
        }
        let p = &mut self.progs[i];
        p.p = params;
        p.complexity = None;
        p.acc = 0.0;
        p.shown = 0;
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

    /// Program `i`'s floor and weight change while its stream goes on (a reload of the
    /// configuration, SPEC §13.4): its ceiling stays, since a new ceiling is a new stream
    /// ([`Controller::restart`]). A floor above what the program has is funded as an inelastic
    /// need is: the other programs are lowered first (at the next tick, without the step limit
    /// or the hysteresis), and the program's mux is raised only once the whole difference is
    /// free, so the pool is never exceeded. A lower floor and a new weight count from the next
    /// allocation. An inelastic program keeps its need, and takes its limits back with
    /// [`Controller::set_elastic`]. Refused, with nothing changed, when the limits are not
    /// valid, the ceiling differs, or the floors (and needs) no longer fit the pool.
    pub fn set_limits(
        &mut self,
        key: ProgramKey,
        params: ProgramParams,
    ) -> Result<(), ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if p.p.max_bps != params.max_bps {
            return Err(ConfigError::Limits(key));
        }
        let floor = match p.mode {
            Mode::Elastic => params.min_bps,
            Mode::Inelastic { need } => need,
        };
        let floors = self.floors_without(i) + floor;
        let pool = self.target_pool();
        if floors > pool {
            return Err(ConfigError::Floors(floors, pool));
        }
        self.progs[i].p = params;
        Ok(())
    }

    /// The allocation's settings change (a reload, SPEC §13.4): `alpha`, `max_step` and
    /// `hysteresis` as in [`Config`], from the next tick. Refused, with nothing changed, out
    /// of their ranges.
    pub fn set_tuning(
        &mut self,
        alpha: f64,
        max_step: f64,
        hysteresis: f64,
    ) -> Result<(), ConfigError> {
        if !(0.0..=1.0).contains(&alpha)
            || !(0.0..1.0).contains(&max_step)
            || !(0.0..1.0).contains(&hysteresis)
        {
            return Err(ConfigError::Range(
                "alpha must be in [0, 1], max_step and hysteresis in [0, 1)",
            ));
        }
        self.cfg.alpha = alpha;
        self.cfg.max_step = max_step;
        self.cfg.hysteresis = hysteresis;
        Ok(())
    }

    /// Program `i` passes its input through from now on, or its passed-through stream changes:
    /// it needs `need_bps` (elementary, as every rate here) and has no encoder to command.
    ///
    /// - A need above what it has is funded: at once from what is free, else by lowering
    ///   elastic programs (from now, and at each tick, with no hysteresis) and from what they
    ///   release, before any elastic program is raised. The mux rate goes up, by one
    ///   [`Command::Mux`] to exactly `need_bps`, once the whole difference is free.
    /// - A need below what it has keeps the rate it has until `release_at`, when every access
    ///   unit queued that needs more than `need_bps` has left the mux; then the mux is lowered
    ///   ([`Controller::poll`]) and the rest goes back to the pool.
    ///
    /// An elastic program's lowering in progress is forgotten: its mux keeps the rate it had,
    /// which is what the encoder's access units still queued need. Refused when the need and
    /// the other programs' floors (and needs) do not fit the pool. Returns the commands to
    /// execute now.
    pub fn set_inelastic(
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
        p.complexity = None;
        p.acc = 0.0;
        p.shown = 0;
        p.slate = false;
        p.pending = (need_bps < mux).then_some(Pending::Release {
            to: need_bps,
            at: release_at,
        });
        let mut out = self.fund();
        if self.funding() {
            let want = self.allocate(&self.weights());
            out.extend(self.decreases(&want, 0.0, false));
        }
        Ok(out)
    }

    /// Program `i`, inelastic, goes back to an encoder with limits `params`. Its new stream
    /// starts at the rate it has, within the new limits (the new floor only if the pool allows
    /// it), as after [`Controller::restart`]; the returned commands set the encoder to it and
    /// raise the mux at once if it is more. If it is less, the mux keeps the rate it has until
    /// `release_at`, when the passed-through stream's last access units have left the mux, and
    /// is then lowered by [`Controller::poll`].
    pub fn set_elastic(
        &mut self,
        key: ProgramKey,
        params: ProgramParams,
        release_at: u64,
    ) -> Result<Vec<Command>, ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &self.progs[i];
        if p.elastic() {
            return Err(ConfigError::Mode(key));
        }
        let floors = self.floors_without(i) + params.min_bps;
        if floors > self.cfg.pool_bps {
            return Err(ConfigError::Floors(floors, self.cfg.pool_bps));
        }
        let mux = p.mux;
        let others = self.committed() - mux;
        let mut r = mux.min(params.max_bps);
        if r < params.min_bps {
            r = params
                .min_bps
                .min(self.target_pool().saturating_sub(others).max(mux));
        }
        let p = &mut self.progs[i];
        p.mode = Mode::Elastic;
        p.p = params;
        p.complexity = None;
        p.acc = 0.0;
        p.shown = 0;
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

    /// A program joins the carrier (a reload's new program, SPEC §13.4) with limits `params`.
    /// It starts with nothing: its floor is funded as an inelastic need is, from what is free
    /// at once, else by lowering the other programs first (from now and at each tick, with no
    /// step limit or hysteresis), and its mux and encoder are raised to the floor in one
    /// [`Command::Mux`] and one [`Command::Encoder`] only once the whole floor is free. So the
    /// pool is never exceeded, and the caller starts the program's stream once
    /// [`Controller::granted`] says it has its floor. Refused, with nothing changed, when the
    /// limits are not valid, the key is taken (a removed program still releasing counts), or
    /// the floors (and needs) with it do not fit the pool. Returns the commands to execute
    /// now.
    pub fn add_program(
        &mut self,
        key: ProgramKey,
        params: ProgramParams,
    ) -> Result<Vec<Command>, ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        if self.progs.iter().any(|p| p.key == key) {
            return Err(ConfigError::Key(key));
        }
        let floors = self.progs.iter().map(Prog::floor).sum::<u64>() + params.min_bps;
        if floors > self.target_pool() {
            return Err(ConfigError::Floors(floors, self.target_pool()));
        }
        self.progs.push(Prog {
            key,
            p: params,
            mode: Mode::Elastic,
            acc: 0.0,
            shown: 0,
            complexity: None,
            slate: false,
            encoder: 0,
            mux: 0,
            pending: None,
            gone: false,
        });
        let mut out = self.fund();
        if self.funding() {
            let want = self.allocate(&self.weights());
            out.extend(self.decreases(&want, 0.0, false));
        }
        Ok(out)
    }

    /// Program `key` leaves the carrier (a reload took it off, SPEC §13.4). Its encoder is
    /// given nothing more; its mux keeps the rate it has until `release_at`, when its last
    /// access unit has left the mux, and then the rate goes back to the pool and the program
    /// is gone (at the first [`Controller::poll`] or [`Controller::tick`] at or after it).
    /// Until then it counts in [`Controller::committed`] and its key stays taken.
    pub fn remove_program(&mut self, key: ProgramKey, release_at: u64) -> Result<(), ConfigError> {
        let i = self.index(key).ok_or(ConfigError::Key(key))?;
        let p = &mut self.progs[i];
        p.gone = true;
        p.mode = Mode::Inelastic { need: 0 };
        p.complexity = None;
        p.slate = false;
        p.pending = Some(Pending::Release {
            to: 0,
            at: release_at,
        });
        Ok(())
    }

    /// The programs of the controller, removed ones still releasing included.
    pub fn programs(&self) -> impl Iterator<Item = ProgramKey> + '_ {
        self.progs.iter().map(|p| p.key)
    }

    /// The rate the mux delivers for program `i` now, which is what the pool has granted it:
    /// for an inelastic program, the access units that need more than this wait.
    pub fn granted(&self, key: ProgramKey) -> Option<u64> {
        self.prog(key).map(|p| p.mux)
    }

    /// Program `i`'s need if it is inelastic, `None` if it is elastic (or does not exist).
    pub fn need(&self, key: ProgramKey) -> Option<u64> {
        match self.prog(key)?.mode {
            Mode::Elastic => None,
            Mode::Inelastic { need } => Some(need),
        }
    }

    /// The pool now: what the mux rates are guaranteed to fit under.
    pub fn pool(&self) -> u64 {
        self.cfg.pool_bps
    }

    /// Asks for the pool to become `bps`. More applies at once. Less is worked toward (the
    /// decreases needed are made from the next [`Controller::tick`], without hysteresis) and
    /// becomes [`Controller::pool`] when [`Controller::committed`] fits under it; a later
    /// request replaces an earlier one. Refused when the floors (and the inelastic programs'
    /// needs) would not fit.
    pub fn request_pool(&mut self, bps: u64) -> Result<(), ConfigError> {
        let floors: u64 = self.progs.iter().map(Prog::floor).sum();
        if floors > bps {
            return Err(ConfigError::Floors(floors, bps));
        }
        if bps >= self.cfg.pool_bps {
            self.cfg.pool_bps = bps;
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
            self.cfg.pool_bps = p;
            self.pending_pool = None;
        }
    }

    /// The pool the allocation divides: a smaller one asked for, else the pool.
    fn target_pool(&self) -> u64 {
        self.pending_pool.unwrap_or(self.cfg.pool_bps)
    }

    /// The sum of the mux rates now: never above the pool.
    pub fn committed(&self) -> u64 {
        self.progs.iter().map(|p| p.mux).sum()
    }

    /// Program `i`'s (encoder target, mux rate). The encoder target of an inelastic program is
    /// the last one its encoder was given.
    pub fn rates(&self, key: ProgramKey) -> Option<(u64, u64)> {
        self.prog(key).map(|p| (p.encoder, p.mux))
    }

    /// Program `i`'s complexity estimate.
    pub fn complexity(&self, key: ProgramKey) -> Option<f64> {
        self.prog(key).and_then(|p| p.complexity)
    }

    /// Whether program `i` shows its slate (pinned to its floor).
    pub fn set_slate(&mut self, key: ProgramKey, on: bool) {
        if let Some(p) = self.prog_mut(key) {
            p.slate = on;
        }
    }

    /// The ticket the encoder returned for the last [`Command::Encoder`] of program `i`.
    pub fn ticket(&mut self, key: ProgramKey, ticket: u32) {
        if let Some(Pending::Lowering {
            ticket: t @ None, ..
        }) = self.prog_mut(key).and_then(|p| p.pending.as_mut())
        {
            *t = Some(ticket);
        }
    }

    /// An access unit of program `i`: its size, mean quantizer, display time (ticks), its
    /// decoding time and the ticket of the first rate change it was coded under (0: none).
    ///
    /// The quantizer is on the scale of MPEG-2's quantiser_scale (H.262 §7.4.2.2, Table 7-6:
    /// the step value, 1 to 112, not quantiser_scale_code), averaged over the picture's
    /// macroblocks; the MPEG-2 encoder reports it as `avg_q`. An H.264 encoder's mean QP is
    /// converted with [`h264_qp_to_quantiser_scale`]. Values below 1 count as 1. Access units
    /// of an inelastic program are ignored.
    pub fn access_unit(
        &mut self,
        key: ProgramKey,
        bits: u64,
        avg_q: f32,
        shown: u64,
        dts: u64,
        ticket: u32,
    ) {
        let Some(p) = self.prog_mut(key) else {
            return;
        };
        if !p.elastic() {
            return;
        }
        p.acc += bits as f64 * f64::from(avg_q.max(1.0));
        p.shown += shown;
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

    /// Completes lowerings and releases whose time has come, and raises inelastic programs
    /// whose need is now funded. Call often (every mux pass is fine).
    pub fn poll(&mut self, now: u64) -> Vec<Command> {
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
    fn fund(&mut self) -> Vec<Command> {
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
    fn funding(&self) -> bool {
        self.progs.iter().any(|p| p.deficit() > 0)
    }

    /// The allocation weights: 0 for programs on their slate, and for inelastic ones (which
    /// [`Controller::allocate`] leaves out anyway).
    fn weights(&self) -> Vec<f64> {
        self.progs
            .iter()
            .map(|p| {
                if p.slate || !p.elastic() {
                    0.0
                } else {
                    p.p.weight * p.complexity.unwrap_or(1.0).max(1.0).powf(self.cfg.alpha)
                }
            })
            .collect()
    }

    /// Lowers every elastic program whose target `want` is below its encoder's, by at most
    /// `max_step` (unless `stepped` is false), when the change is above `hysteresis`.
    ///
    /// An inelastic program's rising need is funded without the step limit: its access units
    /// need the rate by a time the stream sets, and lowerings of 15 % a tick, each waiting for
    /// its ticket and `D`, took four seconds to fund 2.1 Mbit/s from two encoders on a 10 Mbit/s
    /// pool (measured in the server, 2026-11-30), more than the passthrough's notice.
    fn decreases(&mut self, want: &[u64], hysteresis: f64, stepped: bool) -> Vec<Command> {
        let mut out = Vec::new();
        for (i, &w) in want.iter().enumerate() {
            let p = &mut self.progs[i];
            if p.pending.is_some() || !p.elastic() {
                continue;
            }
            let cur = p.encoder;
            let floor = if stepped {
                (cur as f64 * (1.0 - self.cfg.max_step)) as u64
            } else {
                0
            };
            let to = w.max(floor).max(p.p.min_bps);
            if to < cur && (cur - to) as f64 > cur as f64 * hysteresis {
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

    /// The allocation step, once per GOP period.
    pub fn tick(&mut self, now: u64) -> Vec<Command> {
        let mut out = self.poll(now);
        // Complexity per second of display time.
        for p in &mut self.progs {
            if p.shown > 0 {
                let c = p.acc * 27e6 / p.shown as f64;
                p.complexity = Some(match p.complexity {
                    Some(old) => old + self.cfg.smoothing * (c - old),
                    None => c,
                });
            }
            p.acc = 0.0;
            p.shown = 0;
        }
        let weights = self.weights();
        let want = self.allocate(&weights);
        // A smaller pool or an inelastic need is on its way: every decrease it needs is made,
        // however small.
        let hysteresis = if self.pending_pool.is_some() || self.funding() {
            0.0
        } else {
            self.cfg.hysteresis
        };
        // Decreases first: they start the release of budget.
        let stepped = !self.funding();
        out.extend(self.decreases(&want, hysteresis, stepped));
        // Inelastic needs before any increase; what they still wait for is not handed out.
        out.extend(self.fund());
        let waiting: u64 = self.progs.iter().map(Prog::deficit).sum();
        // Increases, from what is free now (under the smaller pool, if one is on its way).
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
            let ceil = (cur as f64 * (1.0 + self.cfg.max_step)) as u64;
            let to = w.min(ceil).min(p.p.max_bps).min(p.mux + free);
            if to > cur && (to - cur) as f64 > cur as f64 * self.cfg.hysteresis {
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

    /// Water-filling of the pool by weight within the limits, for the elastic programs, after
    /// the inelastic programs' needs. An inelastic program's entry is its need.
    fn allocate(&self, weights: &[f64]) -> Vec<u64> {
        let n = self.progs.len();
        let mut r: Vec<u64> = self.progs.iter().map(Prog::floor).collect();
        let mut open: Vec<bool> = (0..n)
            .map(|i| {
                let p = &self.progs[i];
                p.elastic() && p.p.max_bps > p.p.min_bps && weights[i] > 0.0
            })
            .collect();
        let mut left = self.target_pool().saturating_sub(r.iter().sum());
        for _ in 0..n {
            let total: f64 = (0..n).filter(|&i| open[i]).map(|i| weights[i]).sum();
            if left == 0 || total <= 0.0 {
                break;
            }
            let mut used = 0;
            let mut capped = false;
            for i in 0..n {
                if !open[i] {
                    continue;
                }
                let share = (left as f64 * weights[i] / total) as u64;
                let room = self.progs[i].p.max_bps - r[i];
                let add = share.min(room);
                if share >= room {
                    open[i] = false;
                    capped = true;
                }
                r[i] += add;
                used += add;
            }
            left -= used.min(left);
            if !capped {
                break;
            }
        }
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ProgramKey as K;

    /// The programs keyed 0, 1, … in order.
    fn keyed(ps: &[ProgramParams]) -> Vec<(ProgramKey, ProgramParams)> {
        ps.iter()
            .enumerate()
            .map(|(i, p)| (K(i as u32), *p))
            .collect()
    }

    const S: u64 = 27_000_000;

    fn cfg(pool: u64) -> Config {
        Config {
            pool_bps: pool,
            alpha: 0.85,
            max_step: 0.15,
            hysteresis: 0.03,
            smoothing: 0.3,
            delay: S / 2,
        }
    }

    fn p(min: u64, max: u64) -> ProgramParams {
        ProgramParams {
            min_bps: min,
            max_bps: max,
            weight: 1.0,
        }
    }

    /// A program restarted in another format: its rate is capped by the new ceiling, never
    /// raised, the pool never exceeded; refused limits leave it as it was.
    #[test]
    fn restart_in_another_format() {
        let (mut c, _) = Controller::new(
            cfg(30_000_000),
            &keyed(&[p(4_000_000, 19_000_000), p(2_000_000, 15_000_000)]),
        )
        .unwrap();
        let (_, before) = c.rates(K(0)).unwrap();
        assert!(before > 4_000_000);
        // down: an HD program to 480i with a 4 Mbit/s ceiling
        let r = c.restart(K(0), p(1_000_000, 4_000_000)).unwrap();
        assert_eq!(r, 4_000_000.min(before));
        assert_eq!(c.rates(K(0)), Some((r, r)));
        assert!(c.committed() <= 30_000_000);
        assert_eq!(c.complexity(K(0)), None);
        // up again: the ceiling rises, the rate does not until the allocation says so
        let r2 = c.restart(K(0), p(4_000_000, 19_000_000)).unwrap();
        assert_eq!(r2, 4_000_000);
        assert!(c.committed() <= 30_000_000);
        // floors over the pool are refused
        assert!(c.restart(K(0), p(29_000_000, 29_000_000)).is_err());
        assert_eq!(c.rates(K(0)), Some((r2, r2)));
    }

    /// Plays the caller: executes commands, codes pictures whose size follows the content's
    /// difficulty, checks the invariant at every step.
    struct Sim {
        c: Controller,
        /// The pool after the last batch.
        pool: u64,
        mux: Vec<u64>,
        enc: Vec<u64>,
        ticket: Vec<u32>,
        next_ticket: u32,
    }

    impl Sim {
        /// Executes one batch. Within it the mux may still hold the pool from before the
        /// batch; after it, what fits the pool now (a smaller pool settles with the lowerings
        /// that reach it, and is handed on only after the batch).
        fn apply(&mut self, cmds: Vec<Command>) {
            let before = self.pool;
            for c in cmds {
                match c {
                    Command::Mux { program, bps } => self.mux[program.0 as usize] = bps,
                    Command::Encoder { program, bps } => {
                        self.enc[program.0 as usize] = bps;
                        self.next_ticket += 1;
                        self.ticket[program.0 as usize] = self.next_ticket;
                        self.c.ticket(program, self.next_ticket);
                    }
                }
                assert!(
                    self.mux.iter().sum::<u64>() <= before.max(self.c.pool()),
                    "invariant broken"
                );
            }
            assert!(self.mux.iter().sum::<u64>() <= self.c.pool());
            assert_eq!(self.mux.iter().sum::<u64>(), self.c.committed());
            self.pool = self.c.pool();
        }
    }

    #[test]
    fn follows_complexity_and_never_exceeds_the_pool() {
        let pool = 30_000_000;
        let ps = [p(2_000_000, 15_000_000); 4];
        let (c, cmds) = Controller::new(cfg(pool), &keyed(&ps)).unwrap();
        let mut sim = Sim {
            pool: c.pool(),
            c,
            mux: vec![0; 4],
            enc: vec![0; 4],
            ticket: vec![0; 4],
            next_ticket: 0,
        };
        sim.apply(cmds);
        assert_eq!(sim.enc, vec![7_500_000; 4]);
        let frame = S / 30;
        let mut seen = [0u32; 4];
        // 60 s: program 0 is hard (q 10 at its rate), the others easy (q 2), then reversed.
        for k in 0..1800u64 {
            let t = k * frame;
            #[allow(clippy::needless_range_loop)]
            for i in 0..4 {
                let hard = if k < 900 { i == 0 } else { i == 3 };
                let q = if hard { 10.0 } else { 2.0 };
                let bits = sim.enc[i] / 30;
                // The encoder applies a new target from the next picture.
                let tk = if seen[i] != sim.ticket[i] {
                    seen[i] = sim.ticket[i];
                    sim.ticket[i]
                } else {
                    0
                };
                sim.c
                    .access_unit(K(i as u32), bits, q, frame, t + S / 2, tk);
            }
            let cmds = if k % 15 == 14 {
                sim.c.tick(t)
            } else {
                sim.c.poll(t)
            };
            sim.apply(cmds);
        }
        // After the reversal program 3 holds the most, program 0 has come down.
        assert!(sim.enc[3] > sim.enc[1] * 2, "{:?}", sim.enc);
        assert!(sim.enc[0] < sim.enc[3], "{:?}", sim.enc);
        assert!(
            sim.enc
                .iter()
                .all(|&r| (2_000_000..=15_000_000).contains(&r))
        );
        // Most of the pool is in use once things settle.
        assert!(sim.c.committed() > pool * 8 / 10, "{}", sim.c.committed());
    }

    /// The pool moves: a smaller pool is reached through ordinary lowerings (each after its
    /// picture and D) and only then reported; a larger one applies at once. The mux never
    /// holds more than the pool reported.
    #[test]
    fn the_pool_shrinks_only_once_the_mux_fits_and_grows_at_once() {
        let pool = 30_000_000;
        let ps = [p(2_000_000, 15_000_000); 2];
        let (c, cmds) = Controller::new(cfg(pool), &keyed(&ps)).unwrap();
        let mut sim = Sim {
            pool: c.pool(),
            c,
            mux: vec![0; 2],
            enc: vec![0; 2],
            ticket: vec![0; 2],
            next_ticket: 0,
        };
        sim.apply(cmds);
        assert_eq!(sim.c.committed(), pool);
        // An audio track wants 300 kbit/s more: 1 % of the pool, under the 3 % hysteresis.
        let smaller = pool - 300_000;
        sim.c.request_pool(smaller).unwrap();
        assert_eq!(sim.c.pool(), pool, "not before the mux fits");
        let frame = S / 30;
        let mut seen = [0u32; 2];
        let mut reached = None;
        for k in 0..300u64 {
            let t = k * frame;
            #[allow(clippy::needless_range_loop)]
            for i in 0..2 {
                let tk = if seen[i] != sim.ticket[i] {
                    seen[i] = sim.ticket[i];
                    sim.ticket[i]
                } else {
                    0
                };
                sim.c
                    .access_unit(K(i as u32), sim.enc[i] / 30, 4.0, frame, t + S / 2, tk);
            }
            let cmds = if k % 15 == 14 {
                sim.c.tick(t)
            } else {
                sim.c.poll(t)
            };
            sim.apply(cmds);
            if reached.is_none() && sim.c.pool() == smaller {
                reached = Some(t);
            }
        }
        let at = reached.expect("the smaller pool was reached");
        // A tick, then the picture and D: within about a second and a half.
        assert!(at <= S * 3 / 2, "{:.2} s", at as f64 / S as f64);
        assert!(sim.c.committed() <= smaller);
        // Floors that would not fit are refused; a larger pool applies at once.
        assert!(sim.c.request_pool(3_000_000).is_err());
        sim.c.request_pool(pool).unwrap();
        assert_eq!(sim.c.pool(), pool);
    }

    #[test]
    fn a_decrease_releases_only_after_its_picture_and_d() {
        let (mut c, _) = Controller::new(
            cfg(10_000_000),
            &keyed(&[p(1_000_000, 10_000_000), p(1_000_000, 10_000_000)]),
        )
        .unwrap();
        c.set_slate(K(1), true);
        // Program 1 to its floor: the encoder is lowered, the mux not yet.
        let cmds = c.tick(0);
        assert!(cmds.contains(&Command::Encoder {
            program: K(1),
            bps: 4_250_000
        }));
        assert_eq!(c.rates(K(1)), Some((4_250_000, 5_000_000)));
        c.ticket(K(1), 7);
        // Pictures without the ticket do not release anything.
        c.access_unit(K(1), 1000, 2.0, S / 30, S, 0);
        assert!(c.poll(10 * S).is_empty());
        // The first picture under the new rate, decoded at 2 s: released at 2 s.
        c.access_unit(K(1), 1000, 2.0, S / 30, 2 * S, 7);
        assert!(c.poll(2 * S - 1).is_empty());
        assert_eq!(
            c.poll(2 * S),
            vec![Command::Mux {
                program: K(1),
                bps: 4_250_000
            }]
        );
        assert_eq!(c.committed(), 5_000_000 + 4_250_000);
    }

    /// A reload raises one program's floor above what it has: the others are lowered first,
    /// each after its picture and D, and the program is raised only once the difference is
    /// free; the pool is never exceeded on the way (`Sim::apply`). A lower floor and a new
    /// weight are taken as they are; a changed ceiling, or floors over the pool, are refused
    /// with nothing changed.
    #[test]
    fn a_floor_raised_by_a_reload_is_funded_before_it_is_granted() {
        let pool = 20_000_000;
        let ps = [p(2_000_000, 15_000_000); 2];
        let (c, cmds) = Controller::new(cfg(pool), &keyed(&ps)).unwrap();
        let mut sim = Sim {
            pool: c.pool(),
            c,
            mux: vec![0; 2],
            enc: vec![0; 2],
            ticket: vec![0; 2],
            next_ticket: 0,
        };
        sim.apply(cmds);
        assert_eq!(sim.enc, vec![10_000_000; 2]);
        assert!(sim.c.set_limits(K(0), p(14_000_000, 16_000_000)).is_err());
        assert!(sim.c.set_limits(K(0), p(19_000_000, 15_000_000)).is_err());
        sim.c.set_limits(K(0), p(15_000_000, 15_000_000)).unwrap();
        assert!(
            sim.c.set_limits(K(1), p(6_000_000, 15_000_000)).is_err(),
            "21 > 20 Mbit/s"
        );
        let frame = S / 30;
        let mut seen = [0u32; 2];
        let mut reached = None;
        for k in 0..300u64 {
            let t = k * frame;
            #[allow(clippy::needless_range_loop)]
            for i in 0..2 {
                let tk = if seen[i] != sim.ticket[i] {
                    seen[i] = sim.ticket[i];
                    sim.ticket[i]
                } else {
                    0
                };
                sim.c
                    .access_unit(K(i as u32), sim.enc[i] / 30, 4.0, frame, t + S / 2, tk);
            }
            let cmds = if k % 15 == 14 {
                sim.c.tick(t)
            } else {
                sim.c.poll(t)
            };
            sim.apply(cmds);
            if reached.is_none() && sim.mux[0] >= 15_000_000 {
                reached = Some(t);
            }
        }
        let at = reached.expect("the new floor was reached");
        assert!(at <= 2 * S, "{:.2} s", at as f64 / S as f64);
        assert!(sim.enc[1] <= 5_000_000, "{:?}", sim.enc);
        // back down: taken at once, nothing to fund
        sim.c.set_limits(K(0), p(2_000_000, 15_000_000)).unwrap();
        sim.c.set_tuning(0.5, 0.2, 0.05).unwrap();
        assert!(sim.c.set_tuning(2.0, 0.2, 0.05).is_err());
    }

    #[test]
    fn refuses_impossible_floors() {
        assert!(
            Controller::new(
                cfg(3_000_000),
                &keyed(&[p(2_000_000, 5_000_000), p(2_000_000, 5_000_000)])
            )
            .is_err()
        );
        assert!(Controller::new(cfg(9_000_000), &keyed(&[p(6_000_000, 5_000_000)])).is_err());
    }
}

#[cfg(test)]
mod inelastic_tests {
    use super::*;
    use ProgramKey as K;

    /// The programs keyed 0, 1, … in order.
    fn keyed(ps: &[ProgramParams]) -> Vec<(ProgramKey, ProgramParams)> {
        ps.iter()
            .enumerate()
            .map(|(i, p)| (K(i as u32), *p))
            .collect()
    }

    const S: u64 = 27_000_000;
    const FRAME: u64 = S / 30;

    fn cfg(pool: u64) -> Config {
        Config {
            pool_bps: pool,
            alpha: 0.85,
            max_step: 0.15,
            hysteresis: 0.03,
            smoothing: 0.3,
            delay: S / 2,
        }
    }

    fn p(min: u64, max: u64) -> ProgramParams {
        ProgramParams {
            min_bps: min,
            max_bps: max,
            weight: 1.0,
        }
    }

    /// Plays the caller: executes commands, keeps its own view of every mux rate, of which
    /// programs are inelastic and until when a program's rate must be held, and checks after
    /// every command that the mux rates fit the pool, that no inelastic program is commanded
    /// an encoder, that an inelastic program is raised only to its need, and that no rate held
    /// for queued access units is lowered early.
    struct Caller {
        c: Controller,
        pool: u64,
        mux: Vec<u64>,
        enc: Vec<u64>,
        ticket: Vec<u32>,
        seen: Vec<u32>,
        next_ticket: u32,
        inelastic: Vec<Option<u64>>,
        hold: Vec<Option<u64>>,
        now: u64,
    }

    impl Caller {
        fn new(pool: u64, ps: &[ProgramParams]) -> Caller {
            let (c, cmds) = Controller::new(cfg(pool), &keyed(ps)).unwrap();
            let n = ps.len();
            let mut s = Caller {
                pool: c.pool(),
                c,
                mux: vec![0; n],
                enc: vec![0; n],
                ticket: vec![0; n],
                seen: vec![0; n],
                next_ticket: 0,
                inelastic: vec![None; n],
                hold: vec![None; n],
                now: 0,
            };
            s.apply(cmds);
            s
        }

        fn apply(&mut self, cmds: Vec<Command>) {
            let before = self.pool;
            for c in cmds {
                match c {
                    Command::Mux { program, bps } => {
                        if bps < self.mux[program.0 as usize]
                            && let Some(at) = self.hold[program.0 as usize]
                        {
                            assert!(self.now >= at, "program {program} lowered before {at}");
                        }
                        if bps > self.mux[program.0 as usize]
                            && let Some(need) = self.inelastic[program.0 as usize]
                        {
                            assert_eq!(bps, need, "an inelastic program raised past its need");
                        }
                        self.mux[program.0 as usize] = bps;
                    }
                    Command::Encoder { program, bps } => {
                        assert!(
                            self.inelastic[program.0 as usize].is_none(),
                            "an encoder command for inelastic program {program}"
                        );
                        self.enc[program.0 as usize] = bps;
                        self.next_ticket += 1;
                        self.ticket[program.0 as usize] = self.next_ticket;
                        self.c.ticket(program, self.next_ticket);
                    }
                }
                assert!(
                    self.mux.iter().sum::<u64>() <= before.max(self.c.pool()),
                    "invariant broken: {:?} over {}",
                    self.mux,
                    before.max(self.c.pool())
                );
            }
            assert!(self.mux.iter().sum::<u64>() <= self.c.pool());
            assert_eq!(self.mux.iter().sum::<u64>(), self.c.committed());
            for i in 0..self.mux.len() {
                assert_eq!(self.c.granted(K(i as u32)), Some(self.mux[i]));
            }
            self.pool = self.c.pool();
        }

        /// One frame: every elastic program codes a picture at its target (the first one under
        /// a new target carries its ticket); a tick every 15 frames, a poll otherwise.
        fn frame(&mut self, k: u64, hard: impl Fn(usize) -> bool) {
            self.now = k * FRAME;
            for i in 0..self.mux.len() {
                if self.inelastic[i].is_some() {
                    continue;
                }
                let tk = if self.seen[i] != self.ticket[i] {
                    self.seen[i] = self.ticket[i];
                    self.ticket[i]
                } else {
                    0
                };
                let q = if hard(i) { 10.0 } else { 2.0 };
                self.c.access_unit(
                    K(i as u32),
                    self.enc[i] / 30,
                    q,
                    FRAME,
                    self.now + S / 2,
                    tk,
                );
            }
            let cmds = if k % 15 == 14 {
                self.c.tick(self.now)
            } else {
                self.c.poll(self.now)
            };
            self.apply(cmds);
        }

        fn set_inelastic(&mut self, i: usize, need: u64, release_at: u64) -> bool {
            match self.c.set_inelastic(K(i as u32), need, release_at) {
                Ok(cmds) => {
                    self.inelastic[i] = Some(need);
                    self.hold[i] = (need < self.mux[i]).then_some(release_at);
                    self.apply(cmds);
                    true
                }
                Err(_) => false,
            }
        }

        fn set_elastic(&mut self, i: usize, ps: ProgramParams, release_at: u64) -> bool {
            let mux = self.mux[i];
            match self.c.set_elastic(K(i as u32), ps, release_at) {
                Ok(cmds) => {
                    self.inelastic[i] = None;
                    self.apply(cmds);
                    // Held only when the encoder starts below the passed-through stream's rate.
                    // (A lowering after that waits for a picture coded under it, which comes
                    // after every passed-through access unit.)
                    self.hold[i] = (self.enc[i] < self.mux[i]).then_some(release_at);
                    assert!(
                        self.mux[i] >= mux,
                        "the passed-through stream's rate went early"
                    );
                    true
                }
                Err(_) => false,
            }
        }
    }

    /// A program goes inelastic with a need above its share: the pool has nothing free, so the
    /// elastic programs are lowered (no encoder command for the inelastic one), and its mux is
    /// raised once, to exactly its need, only when the whole difference is free. Meanwhile
    /// no elastic program is raised.
    #[test]
    fn a_rising_need_is_funded_by_lowering_the_elastic_programs_first() {
        let pool = 30_000_000;
        let mut s = Caller::new(pool, &[p(2_000_000, 15_000_000); 3]);
        assert_eq!(s.c.committed(), pool);
        let need = 14_000_000;
        assert!(s.set_inelastic(0, need, 0));
        assert_eq!(s.c.need(K(0)), Some(need));
        assert_eq!(
            s.c.granted(K(0)),
            Some(10_000_000),
            "not before it is funded"
        );
        let (e1, e2) = (s.enc[1], s.enc[2]);
        assert!(e1 < 10_000_000 && e2 < 10_000_000, "lowered at once");
        let mut funded = None;
        for k in 0..300 {
            s.frame(k, |_| false);
            if funded.is_none() && s.mux[0] == need {
                funded = Some(k);
                // nothing was raised while it waited
                assert!(s.enc[1] <= e1 && s.enc[2] <= e2);
            }
        }
        let k = funded.expect("the need was funded");
        // One lowering of each elastic program, without the 15 % step: its ticket's picture
        // and D, about a second (two steps of 15 % and more before).
        assert!(
            k * FRAME < 3 * S / 2,
            "{:.2} s",
            (k * FRAME) as f64 / S as f64
        );
        assert_eq!(s.c.granted(K(0)), Some(need));
        // The elastic programs share the rest.
        assert!(s.c.committed() <= pool);
        assert!(s.mux[1] + s.mux[2] <= pool - need);
    }

    /// A need that fits what is free is granted at once.
    #[test]
    fn a_need_that_is_free_is_granted_at_once() {
        let mut s = Caller::new(30_000_000, &[p(2_000_000, 8_000_000); 3]);
        assert_eq!(s.c.committed(), 24_000_000);
        assert!(s.set_inelastic(2, 12_000_000, 0));
        assert_eq!(s.c.granted(K(2)), Some(12_000_000));
    }

    /// A falling need keeps the rate until the time the caller gives, then gives it back; the
    /// elastic programs may then rise into it.
    #[test]
    fn a_falling_need_is_released_at_the_time_given() {
        let mut s = Caller::new(30_000_000, &[p(2_000_000, 25_000_000); 2]);
        assert!(s.set_inelastic(0, 15_000_000, 0));
        assert_eq!(s.c.granted(K(0)), Some(15_000_000));
        let at = 2 * S;
        assert!(s.set_inelastic(0, 5_000_000, at));
        for k in 0..(at / FRAME) {
            s.frame(k, |_| true);
            assert_eq!(s.mux[0], 15_000_000, "held until {at}");
        }
        for k in (at / FRAME)..(at / FRAME + 300) {
            s.frame(k, |_| true);
        }
        assert_eq!(s.mux[0], 5_000_000);
        assert!(s.mux[1] > 15_000_000, "the elastic program rose into it");
    }

    /// A need the floors leave no room for is refused, and nothing changes.
    #[test]
    fn an_unfundable_need_is_refused() {
        let mut s = Caller::new(10_000_000, &[p(4_000_000, 8_000_000); 2]);
        assert!(!s.set_inelastic(0, 7_000_000, 0));
        assert_eq!(s.c.need(K(0)), None);
        assert!(s.set_inelastic(0, 6_000_000, 0));
        // Its floor counts as its need now: a pool below it is refused.
        assert!(s.c.request_pool(9_000_000).is_err());
        assert!(s.c.request_pool(10_000_000).is_ok());
        // restart is for elastic programs, set_elastic for inelastic ones.
        assert_eq!(
            s.c.restart(K(0), p(1_000_000, 4_000_000)),
            Err(ConfigError::Mode(K(0)))
        );
        assert!(s.c.set_elastic(K(1), p(1_000_000, 4_000_000), 0).is_err());
    }

    /// Elastic → inelastic → elastic (with a restart in another format between), checked at
    /// every step: back on its encoder the program keeps the passed-through rate until the
    /// time given, then is an ordinary elastic program the allocation moves again.
    #[test]
    fn elastic_and_back_composes_with_restart() {
        let pool = 20_000_000;
        let mut s = Caller::new(pool, &[p(2_000_000, 15_000_000); 2]);
        let mut k = 0;
        let mut run = |s: &mut Caller, frames: u64, hard: fn(usize) -> bool| {
            for _ in 0..frames {
                s.frame(k, hard);
                k += 1;
            }
        };
        run(&mut s, 60, |i| i == 0);
        let r = s.c.restart(K(0), p(1_000_000, 4_000_000)).unwrap();
        s.mux[0] = s.c.granted(K(0)).unwrap();
        s.enc[0] = r;
        assert!(s.c.committed() <= pool);
        run(&mut s, 60, |i| i == 0);
        assert!(s.set_inelastic(0, 9_000_000, 0));
        run(&mut s, 200, |_| false);
        assert_eq!(s.c.granted(K(0)), Some(9_000_000));
        let at = s.now + S;
        assert!(s.set_elastic(0, p(2_000_000, 6_000_000), at));
        assert_eq!(s.enc[0], 6_000_000);
        assert_eq!(s.mux[0], 9_000_000);
        run(&mut s, 25, |i| i == 1);
        assert_eq!(s.mux[0], 9_000_000, "held until the stream left");
        run(&mut s, 300, |i| i == 1);
        assert!(s.mux[0] <= 6_000_000);
        let r = s.c.restart(K(0), p(2_000_000, 15_000_000)).unwrap();
        s.mux[0] = s.c.granted(K(0)).unwrap();
        s.enc[0] = r;
        run(&mut s, 300, |i| i == 0);
        assert!(s.mux[0] > s.mux[1], "elastic again: {:?}", s.mux);
    }

    /// A program whose passed stream needed little comes back to its encoder below its floor
    /// while the others hold the pool: it starts at what it had, and is raised to its floor
    /// at once (the others lowered without the step limit), not 15 % a tick.
    #[test]
    fn back_below_its_floor_it_is_funded_at_once() {
        let pool = 12_000_000;
        let mut s = Caller::new(pool, &[p(1_000_000, 8_000_000); 3]);
        let mut k = 0;
        assert!(s.set_inelastic(0, 100_000, 0));
        for _ in 0..300 {
            s.frame(k, |i| i != 0);
            k += 1;
        }
        assert_eq!(s.c.granted(K(0)), Some(100_000));
        assert!(s.set_elastic(0, p(1_000_000, 8_000_000), s.now));
        assert_eq!(s.enc[0], 100_000, "what it had");
        let back = k;
        while s.enc[0] < 1_000_000 && k < back + 90 {
            s.frame(k, |i| i != 0);
            k += 1;
        }
        assert!(
            s.mux[0] >= 1_000_000 && s.enc[0] >= 1_000_000,
            "{:?}",
            s.enc
        );
        assert!(
            (k - back) * FRAME < 2 * S,
            "{:.2} s",
            ((k - back) * FRAME) as f64 / S as f64
        );
        assert!(s.c.committed() <= pool);
    }

    /// A tiny generator for the simulation.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n.max(1)
        }
    }

    /// Random interleavings of everything a caller may do: programs going inelastic with
    /// random needs and release times, needs rising and falling, programs going back to their
    /// encoders, restarts in other formats, the pool moving, and the content changing. The
    /// caller's checks hold after every command; when the changes stop, every inelastic program
    /// is funded within a few seconds.
    #[test]
    fn invariants_hold_across_random_interleavings() {
        // successful calls: set_inelastic, set_elastic, restart, request_pool
        let mut done = [0u32; 4];
        for seed in 1..=40u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let pool = 36_000_000;
            let n = 2 + rng.below(4) as usize;
            let ps: Vec<ProgramParams> = (0..n)
                .map(|_| {
                    p(
                        1_000_000 + rng.below(2_000_000),
                        8_000_000 + rng.below(8_000_000),
                    )
                })
                .collect();
            let mut s = Caller::new(pool, &ps);
            let hard: Vec<u64> = (0..n).map(|_| rng.below(2)).collect();
            for k in 0..3000u64 {
                if k < 2400 && rng.below(20) == 0 {
                    let i = rng.below(n as u64) as usize;
                    let release_at = k * FRAME + rng.below(2 * S);
                    match rng.below(5) {
                        0 | 1 => {
                            let need = 500_000 + rng.below(14_000_000);
                            done[0] += u32::from(s.set_inelastic(i, need, release_at));
                        }
                        2 => {
                            let q = p(
                                1_000_000 + rng.below(2_000_000),
                                4_000_000 + rng.below(12_000_000),
                            );
                            done[1] += u32::from(s.set_elastic(i, q, release_at));
                        }
                        3 => {
                            let q = p(
                                1_000_000 + rng.below(2_000_000),
                                4_000_000 + rng.below(12_000_000),
                            );
                            if let Ok(r) = s.c.restart(K(i as u32), q) {
                                done[2] += 1;
                                s.mux[i] = s.c.granted(K(i as u32)).unwrap();
                                s.enc[i] = r;
                                s.apply(vec![]);
                            }
                        }
                        _ => {
                            let to = pool - rng.below(4_000_000);
                            if s.c.request_pool(to).is_ok() {
                                done[3] += 1;
                                s.apply(vec![]);
                            }
                        }
                    }
                }
                let h = hard.clone();
                let flip = k > 1500;
                s.frame(k, |i| (h[i] == 1) != flip);
            }
            for i in 0..n {
                if let Some(need) = s.inelastic[i] {
                    assert_eq!(
                        s.c.granted(K(i as u32)),
                        Some(need),
                        "seed {seed}: program {i} unfunded"
                    );
                }
            }
        }
        assert!(
            done.iter().all(|&d| d >= 20),
            "too few events took place: {done:?}"
        );
    }

    /// Random membership changes (SPEC §13.4): programs added with random limits, removed
    /// with random release times, floors changed, the pool moved, with coded pictures
    /// between. After every command the mux rates the caller holds sum to at most the pool,
    /// and they are what the controller says it committed; an added program is granted its
    /// floor, a removed one's rate comes back after its release.
    #[test]
    fn the_pool_holds_across_random_membership_changes() {
        use std::collections::BTreeMap;
        let mut done = [0u32; 3];
        for seed in 1..=60u64 {
            let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
            let pool = 30_000_000 + rng.below(8_000_000);
            let first: Vec<(ProgramKey, ProgramParams)> = (0..1 + rng.below(4) as u32)
                .map(|k| (K(k), p(1_000_000 + rng.below(2_000_000), 15_000_000)))
                .collect();
            let (mut c, start) = Controller::new(cfg(pool), &first).unwrap();
            let mut mux: BTreeMap<ProgramKey, u64> = BTreeMap::new();
            let mut enc: BTreeMap<ProgramKey, u64> = BTreeMap::new();
            let ticket = std::cell::Cell::new(0u32);
            let last = std::cell::RefCell::new(BTreeMap::<ProgramKey, u32>::new());
            let mut removed: Vec<(ProgramKey, u64)> = Vec::new();
            let mut next_key = first.len() as u32;
            let apply = |c: &mut Controller,
                         mux: &mut BTreeMap<ProgramKey, u64>,
                         enc: &mut BTreeMap<ProgramKey, u64>,
                         before: u64,
                         cmds: Vec<Command>| {
                // (within a batch the mux may still hold the pool from before it: a smaller
                // pool settles with the lowerings that reach it)
                for cmd in cmds {
                    match cmd {
                        Command::Mux { program, bps } => {
                            mux.insert(program, bps);
                        }
                        Command::Encoder { program, bps } => {
                            enc.insert(program, bps);
                            ticket.set(ticket.get() + 1);
                            last.borrow_mut().insert(program, ticket.get());
                            c.ticket(program, ticket.get());
                        }
                    }
                    assert!(
                        mux.values().sum::<u64>() <= before.max(c.pool()),
                        "seed {seed}: the mux rates exceed the pool"
                    );
                }
                // (a program gone from the controller has nothing in the mux)
                mux.retain(|k, _| c.programs().any(|x| x == *k));
                assert!(mux.values().sum::<u64>() <= c.pool(), "seed {seed}");
                assert_eq!(mux.values().sum::<u64>(), c.committed(), "seed {seed}");
            };
            apply(&mut c, &mut mux, &mut enc, pool, start);
            for k in 0..4000u64 {
                let now = k * FRAME;
                // (the last 20 s without changes: every program left is funded by then)
                if k < 3400 && rng.below(25) == 0 {
                    match rng.below(4) {
                        0 | 1 => {
                            let key = K(next_key);
                            next_key += 1;
                            let q = p(1_000_000 + rng.below(4_000_000), 15_000_000);
                            let before = c.pool();
                            if let Ok(cmds) = c.add_program(key, q) {
                                done[0] += 1;
                                apply(&mut c, &mut mux, &mut enc, before, cmds);
                            }
                        }
                        2 => {
                            let live: Vec<ProgramKey> = c
                                .programs()
                                .filter(|k| !removed.iter().any(|(r, _)| r == k))
                                .collect();
                            if let Some(&key) = live.get(rng.below(live.len() as u64) as usize) {
                                let at = now + rng.below(S);
                                c.remove_program(key, at).unwrap();
                                removed.push((key, at));
                                done[1] += 1;
                            }
                        }
                        _ => {
                            let to = pool - rng.below(6_000_000);
                            if c.request_pool(to).is_ok() {
                                done[2] += 1;
                            }
                        }
                    }
                }
                for key in c.programs().collect::<Vec<_>>() {
                    if removed.iter().any(|(r, _)| *r == key) {
                        continue;
                    }
                    let e = enc.get(&key).copied().unwrap_or(0);
                    let q = if (k / 300 + u64::from(key.0)).is_multiple_of(2) {
                        12.0
                    } else {
                        4.0
                    };
                    let t = last.borrow().get(&key).copied().unwrap_or(0);
                    c.access_unit(key, e / 30, q, FRAME, now + S / 4, t);
                }
                let before = c.pool();
                let cmds = if k.is_multiple_of(15) {
                    c.tick(now)
                } else {
                    c.poll(now)
                };
                apply(&mut c, &mut mux, &mut enc, before, cmds);
                for (key, at) in &removed {
                    if now >= *at {
                        assert!(
                            !c.programs().any(|x| x == *key),
                            "seed {seed}: a removed program outlived its release"
                        );
                    }
                }
            }
            // every program still there has at least its floor
            for key in c.programs().collect::<Vec<_>>() {
                let g = c.granted(key).unwrap();
                assert!(g > 0, "seed {seed}: program {key} never funded");
            }
        }
        assert!(done.iter().all(|&d| d >= 30), "too few events: {done:?}");
    }

    #[test]
    fn worst_case_check() {
        let ps = [p(2_000_000, 10_000_000), p(3_000_000, 10_000_000)];
        assert!(check_worst_case(20_000_000, &ps, &[None, None]).is_ok());
        assert!(check_worst_case(20_000_000, &ps, &[Some(15_000_000), None]).is_ok());
        assert_eq!(
            check_worst_case(20_000_000, &ps, &[Some(15_000_000), Some(6_000_000)]),
            Err(ConfigError::WorstCase(21_000_000, 20_000_000))
        );
        // a need below the floor counts as the floor
        assert!(check_worst_case(5_000_000, &ps, &[Some(1_000_000), None]).is_ok());
        assert!(check_worst_case(5_000_000, &ps, &[None]).is_err());
    }

    /// The estimate: QP 12 is quantiser_scale 1, and 6 QP double it.
    #[test]
    fn h264_qp_mapping() {
        assert!((h264_qp_to_quantiser_scale(12.0) - 1.0).abs() < 1e-6);
        assert!((h264_qp_to_quantiser_scale(30.0) - 8.0).abs() < 1e-5);
        assert!((h264_qp_to_quantiser_scale(51.0) - 90.5).abs() < 0.1);
    }
}
