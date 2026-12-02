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
//!   Only then is the mux lowered and the difference released to the pool. A lowering ends in
//!   one of two ways: with that evidence, or taken back when the caller says the encoder was
//!   not given the rate ([`Controller::refused`]); the mux rate moves only in the first.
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
//! **A new stream** ([`Controller::restart`]: a step to another format, a reload's switch): the
//! old stream's last access units are still in the mux, at the rate the program has. A new
//! rate below it (a lower ceiling) is counted only from a time the caller gives, when they
//! have left; until then the difference is nobody's.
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
    /// [`Controller::ticket`], or, if the encoder was not given the rate, say so with
    /// [`Controller::refused`].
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
    // (in 128 bits: any rates add up)
    let worst: u128 = params
        .iter()
        .zip(inelastic_max)
        .map(|(p, m)| u128::from(p.min_bps.max(m.unwrap_or(0))))
        .sum();
    if worst > u128::from(pool_bps) {
        return Err(ConfigError::WorstCase(
            u64::try_from(worst).unwrap_or(u64::MAX),
            pool_bps,
        ));
    }
    Ok(())
}

mod core;
mod policy;

use crate::core::{Core, Limits, Mode};
use crate::policy::Soft;

fn valid(params: &ProgramParams) -> bool {
    params.min_bps > 0
        && params.min_bps <= params.max_bps
        && !params.weight.is_nan()
        && params.weight > 0.0
}

fn limits(params: &ProgramParams) -> Limits {
    Limits {
        min_bps: params.min_bps,
        max_bps: params.max_bps,
    }
}

/// One carrier's controller: the rates and their order ([`core`], whole numbers only), and
/// the allocation that proposes them ([`policy`]).
#[derive(Debug, Clone)]
pub struct Controller {
    cfg: Config,
    core: Core,
    /// What the allocation keeps of each program of `core`, by key.
    soft: Vec<(ProgramKey, Soft)>,
}

impl Controller {
    /// A controller whose programs start at their equal shares of the pool, within their
    /// limits. Returns the commands that set the encoders and the mux to those rates. Limits
    /// of any size are taken or refused, never added up past 64 bits, and the starting rates
    /// are within the limits and the pool whatever the allocation's floating point makes of
    /// them (`core::Core::start`).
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
        let lim: Vec<(ProgramKey, Limits)> = params.iter().map(|(k, p)| (*k, limits(p))).collect();
        let mut c = Controller {
            cfg,
            core: Core::new(cfg.pool_bps, &lim)?,
            soft: params
                .iter()
                .map(|(k, p)| (*k, Soft::new(p.weight)))
                .collect(),
        };
        let start = policy::allocate(&c.core, &vec![1.0; params.len()]);
        let cmds = c.core.start(start);
        Ok((c, cmds))
    }

    fn soft_mut(&mut self, key: ProgramKey) -> Option<&mut Soft> {
        self.soft
            .iter_mut()
            .find(|(k, _)| *k == key)
            .map(|(_, s)| s)
    }

    /// The allocation weights: 0 for programs on their slate, and for inelastic ones (which
    /// the allocation leaves out anyway).
    fn weights(&self) -> Vec<f64> {
        self.core
            .progs
            .iter()
            .map(|p| match self.soft.iter().find(|(k, _)| *k == p.key) {
                Some((_, s)) if p.elastic() => s.share(self.cfg.alpha),
                _ => 0.0,
            })
            .collect()
    }

    /// While a program waits for rate: the others are lowered toward the allocation, without
    /// the step limit or the hysteresis.
    fn lower_for_funding(&mut self) -> Vec<Command> {
        if !self.core.funding() {
            return Vec::new();
        }
        let want = policy::allocate(&self.core, &self.weights());
        self.core.decreases(&want, &self.cfg, true, false)
    }

    /// Program `i` starts over in another format with limits `params` (a program stepped to
    /// another resolution): its limits are replaced, a rate change in progress is forgotten
    /// (it was for the stream that ended) and so is its complexity. Returns the rate the new
    /// stream's encoder starts at: what the mux delivers for the program, within the new
    /// limits. That is never more than it had, but for a program that has less than its new
    /// floor, which gets the floor at once if the pool has it free (else what is free, and
    /// the rest as an inelastic need is funded).
    ///
    /// The mux: the old stream's last access units are still delivered at the rate the
    /// program has. So a rate below it (a lower ceiling) is not counted at once: the mux
    /// keeps what it has until `release_at`, when the old stream's last access unit that
    /// needs it has left the mux, and is then lowered to the new stream's rate by
    /// [`Controller::poll`] and the difference goes back to the pool. Until then the
    /// allocation leaves the program alone. The new stream takes what the controller has for
    /// the mux ([`Controller::granted`]) with its first access unit.
    ///
    /// Only for an elastic program ([`ConfigError::Mode`] otherwise): an inelastic one goes
    /// back to an encoder with [`Controller::set_elastic`]. If the program still holds the
    /// rate of a passed-through stream ([`Controller::set_elastic`] with a later
    /// `release_at`), the mux keeps it until the later of the two times. Refused, with
    /// nothing changed, when the limits are not valid or the floors (and needs) with the new
    /// one do not fit the pool, or the smaller pool asked for if one is on its way
    /// ([`Controller::request_pool`]).
    ///
    /// A step the caller cannot make after all (the new encoder does not open) is taken back
    /// by a second call with the old limits: the old stream goes on at the rate returned,
    /// which is what the mux has, so nothing is lowered.
    pub fn restart(
        &mut self,
        key: ProgramKey,
        params: ProgramParams,
        release_at: u64,
    ) -> Result<u64, ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        let r = self.core.restart(key, limits(&params), release_at)?;
        if let Some(s) = self.soft_mut(key) {
            s.weight = params.weight;
            s.forget();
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
        self.core.set_limits(key, limits(&params))?;
        if let Some(s) = self.soft_mut(key) {
            s.weight = params.weight;
        }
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
        let mut out = self.core.set_inelastic(key, need_bps, release_at)?;
        if let Some(s) = self.soft_mut(key) {
            s.forget();
            s.slate = false;
        }
        out.extend(self.lower_for_funding());
        Ok(out)
    }

    /// Program `i`, inelastic, goes back to an encoder with limits `params`. Its new stream
    /// starts at the rate it has, within the new limits (the new floor only if the pool allows
    /// it), as after [`Controller::restart`]; the returned commands set the encoder to it and
    /// raise the mux at once if it is more. If it is less, the mux keeps the rate it has until
    /// `release_at`, when the passed-through stream's last access units have left the mux, and
    /// is then lowered by [`Controller::poll`]. Refused, with nothing changed, when the limits
    /// are not valid or the floors (and needs) with the new one do not fit the pool, or the
    /// smaller pool asked for if one is on its way ([`Controller::request_pool`]).
    pub fn set_elastic(
        &mut self,
        key: ProgramKey,
        params: ProgramParams,
        release_at: u64,
    ) -> Result<Vec<Command>, ConfigError> {
        if !valid(&params) {
            return Err(ConfigError::Limits(key));
        }
        let out = self.core.set_elastic(key, limits(&params), release_at)?;
        if let Some(s) = self.soft_mut(key) {
            s.weight = params.weight;
            s.forget();
        }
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
        let mut out = self.core.add_program(key, limits(&params))?;
        self.soft.push((key, Soft::new(params.weight)));
        out.extend(self.lower_for_funding());
        Ok(out)
    }

    /// Program `key` leaves the carrier (a reload took it off, SPEC §13.4). Its encoder is
    /// given nothing more; its mux keeps the rate it has until `release_at`, when its last
    /// access unit has left the mux, and then the rate goes back to the pool and the program
    /// is gone (at the first [`Controller::poll`] or [`Controller::tick`] at or after it).
    /// Until then it counts in [`Controller::committed`] and its key stays taken.
    pub fn remove_program(&mut self, key: ProgramKey, release_at: u64) -> Result<(), ConfigError> {
        self.core.remove_program(key, release_at)?;
        if let Some(s) = self.soft_mut(key) {
            s.complexity = None;
            s.slate = false;
        }
        Ok(())
    }

    /// The programs of the controller, removed ones still releasing included.
    pub fn programs(&self) -> impl Iterator<Item = ProgramKey> + '_ {
        self.core.progs.iter().map(|p| p.key)
    }

    /// The rate the mux delivers for program `i` now, which is what the pool has granted it:
    /// for an inelastic program, the access units that need more than this wait.
    pub fn granted(&self, key: ProgramKey) -> Option<u64> {
        self.core.prog(key).map(|p| p.mux)
    }

    /// Program `i`'s need if it is inelastic, `None` if it is elastic (or does not exist).
    pub fn need(&self, key: ProgramKey) -> Option<u64> {
        match self.core.prog(key)?.mode {
            Mode::Elastic => None,
            Mode::Inelastic { need } => Some(need),
        }
    }

    /// The pool now: what the mux rates are guaranteed to fit under.
    pub fn pool(&self) -> u64 {
        self.core.pool_bps
    }

    /// Asks for the pool to become `bps`. More applies at once. Less is worked toward (the
    /// decreases needed are made from the next [`Controller::tick`], without hysteresis) and
    /// becomes [`Controller::pool`] when [`Controller::committed`] fits under it; a later
    /// request replaces an earlier one. Refused when the floors (and the inelastic programs'
    /// needs) would not fit.
    pub fn request_pool(&mut self, bps: u64) -> Result<(), ConfigError> {
        self.core.request_pool(bps)
    }

    /// The sum of the mux rates now: never above the pool.
    pub fn committed(&self) -> u64 {
        self.core.committed()
    }

    /// Program `i`'s (encoder target, mux rate). The encoder target of an inelastic program is
    /// the last one its encoder was given.
    pub fn rates(&self, key: ProgramKey) -> Option<(u64, u64)> {
        self.core.prog(key).map(|p| (p.encoder, p.mux))
    }

    /// Program `i`'s complexity estimate.
    pub fn complexity(&self, key: ProgramKey) -> Option<f64> {
        self.core.prog(key)?;
        self.soft
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, s)| s.complexity)
    }

    /// Whether program `i` shows its slate (pinned to its floor).
    pub fn set_slate(&mut self, key: ProgramKey, on: bool) {
        if let Some(s) = self.soft_mut(key) {
            s.slate = on;
        }
    }

    /// The ticket the encoder of program `key` returned when it was given the rate `bps`, as
    /// a [`Command::Encoder`] said. A lowering to `bps` that waits for its ticket has it
    /// now, and completes on the first access unit that carries it
    /// ([`Controller::access_unit`]). A ticket for any other rate changes nothing: a rate
    /// the caller sets by itself (a program's encoder starting at what it was granted) is
    /// not the lowering's, and the access units coded under it are no evidence for it.
    pub fn ticket(&mut self, key: ProgramKey, bps: u64, ticket: u32) {
        self.core.ticket(key, bps, ticket);
    }

    /// The last [`Command::Encoder`] of program `key` was not executed: its encoder refused
    /// the rate, or the program has no encoder yet. A lowering that waits for its ticket is
    /// taken back: the encoder is counted at the rate it had (what the mux delivers), nothing
    /// is pending, and the allocation may move the program again (and will ask again if it
    /// still wants it lower). The mux rate does not change: it is lowered only on the
    /// encoder's evidence. Anything else is left as it is (a raise the encoder refused leaves
    /// the mux above the encoder, which is safe).
    ///
    /// Every [`Command::Encoder`] is answered by this or by [`Controller::ticket`]: a
    /// lowering answered by neither waits for good, and the program with it.
    pub fn refused(&mut self, key: ProgramKey) {
        self.core.refused(key);
    }

    /// An access unit of program `i`: its size, mean quantizer, display time (ticks), its
    /// decoding time and the ticket of the rate change it is the first to be coded under (else
    /// one that matches no change in progress, 0 where the encoder gives none). A lowering
    /// completes on exactly its ticket: where an encoder's access units carry the newest
    /// ticket at their submission, its wrapper reports the first one with the lowering's
    /// ticket or a newer one as the lowering's (SPEC §8.6).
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
        if !self.core.prog(key).is_some_and(|p| p.elastic()) {
            return;
        }
        if let Some(s) = self.soft_mut(key) {
            s.acc += bits as f64 * f64::from(avg_q.max(1.0));
            s.shown += shown;
        }
        self.core.access_unit(key, dts, ticket);
    }

    /// Completes lowerings and releases whose time has come, and raises inelastic programs
    /// whose need is now funded. Call often (every mux pass is fine).
    pub fn poll(&mut self, now: u64) -> Vec<Command> {
        let out = self.core.poll(now);
        // (a removed program whose release has come is gone)
        let core = &self.core;
        self.soft.retain(|(k, _)| core.prog(*k).is_some());
        out
    }

    /// The allocation step, once per GOP period.
    pub fn tick(&mut self, now: u64) -> Vec<Command> {
        let mut out = self.poll(now);
        // Complexity per second of display time.
        for (_, s) in &mut self.soft {
            s.close_tick(self.cfg.smoothing);
        }
        let want = policy::allocate(&self.core, &self.weights());
        // A smaller pool or an inelastic need is on its way: every decrease it needs is made,
        // however small.
        let any = self.core.pending_pool.is_some() || self.core.funding();
        // Decreases first: they start the release of budget.
        let stepped = !self.core.funding();
        out.extend(self.core.decreases(&want, &self.cfg, any, stepped));
        // Inelastic needs before any increase; what they still wait for is not handed out.
        out.extend(self.core.fund());
        // Increases, from what is free now (under the smaller pool, if one is on its way).
        out.extend(self.core.increases(&want, &self.cfg));
        out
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

    /// A program restarted in another format: its encoder's rate is capped by the new
    /// ceiling, never raised, the pool never exceeded; the mux keeps the old stream's rate
    /// until the time given; refused limits leave it as it was.
    ///
    /// (Until F1 was fixed this test asserted the fault: `rates == (r, r)` right after the
    /// call, the mux counted down while the old stream was still delivered at `before`.)
    #[test]
    fn restart_in_another_format() {
        let (mut c, _) = Controller::new(
            cfg(30_000_000),
            &keyed(&[p(4_000_000, 19_000_000), p(2_000_000, 15_000_000)]),
        )
        .unwrap();
        let (_, before) = c.rates(K(0)).unwrap();
        assert!(before > 4_000_000);
        let committed = c.committed();
        // down: an HD program to 480i with a 4 Mbit/s ceiling; its last access unit leaves
        // the mux at 1 s
        let r = c.restart(K(0), p(1_000_000, 4_000_000), S).unwrap();
        assert_eq!(r, 4_000_000.min(before));
        assert_eq!(
            c.rates(K(0)),
            Some((r, before)),
            "the old stream's rate is held"
        );
        assert_eq!(c.committed(), committed, "nothing is free yet");
        assert_eq!(c.complexity(K(0)), None);
        assert!(c.poll(S - 1).is_empty());
        assert_eq!(
            c.poll(S),
            vec![Command::Mux {
                program: K(0),
                bps: r
            }]
        );
        assert_eq!(c.rates(K(0)), Some((r, r)));
        assert_eq!(c.committed(), committed - (before - r));
        // up again: the ceiling rises, the rate does not until the allocation says so
        let r2 = c.restart(K(0), p(4_000_000, 19_000_000), 2 * S).unwrap();
        assert_eq!(r2, 4_000_000);
        assert_eq!(c.rates(K(0)), Some((r2, r2)));
        assert!(c.committed() <= 30_000_000);
        // floors over the pool are refused
        assert!(c.restart(K(0), p(29_000_000, 29_000_000), 3 * S).is_err());
        assert_eq!(c.rates(K(0)), Some((r2, r2)));
    }

    /// A restart while the rate of a passed-through stream is still held (`set_elastic`
    /// with a later release): the mux keeps it until the later of the two times.
    #[test]
    fn a_restart_keeps_the_later_of_two_releases() {
        for (pass_until, old_until) in [(3 * S, 2 * S), (2 * S, 3 * S)] {
            let (mut c, _) = Controller::new(
                cfg(30_000_000),
                &keyed(&[p(2_000_000, 15_000_000), p(2_000_000, 15_000_000)]),
            )
            .unwrap();
            c.set_inelastic(K(0), 12_000_000, 0).unwrap();
            c.poll(0);
            // back on an encoder with a ceiling of 8, then at once a step to one of 4
            c.set_elastic(K(0), p(2_000_000, 8_000_000), pass_until)
                .unwrap();
            assert_eq!(c.rates(K(0)), Some((8_000_000, 12_000_000)));
            let r = c.restart(K(0), p(1_000_000, 4_000_000), old_until).unwrap();
            assert_eq!(c.rates(K(0)), Some((r, 12_000_000)));
            assert!(c.poll(3 * S - 1).is_empty());
            assert_eq!(c.granted(K(0)), Some(12_000_000));
            c.poll(3 * S);
            assert_eq!(c.rates(K(0)), Some((4_000_000, 4_000_000)));
        }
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
                        self.c.ticket(program, bps, self.next_ticket);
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
        // (a ticket for another rate is not the lowering's)
        c.ticket(K(1), 5_000_000, 6);
        c.access_unit(K(1), 1000, 2.0, S / 30, S / 2, 6);
        assert!(c.poll(10 * S).is_empty());
        c.ticket(K(1), 4_250_000, 7);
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
                        self.c.ticket(program, bps, self.next_ticket);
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

        /// A new stream: its encoder at the rate returned; the mux as the controller has it
        /// (the old stream's rate, held until `release_at`, if the new one is lower).
        fn restart(&mut self, i: usize, ps: ProgramParams, release_at: u64) -> bool {
            let mux = self.mux[i];
            match self.c.restart(K(i as u32), ps, release_at) {
                Ok(r) => {
                    self.enc[i] = r;
                    let g = self.c.granted(K(i as u32)).unwrap();
                    assert!(g >= mux, "a restart freed rate the old stream still holds");
                    // Held only when the new stream starts below what the mux has (a release
                    // pending from before may be the later one). Else nothing is pending, and a
                    // lowering after it waits for a picture of the new stream.
                    self.hold[i] =
                        (r < g).then(|| self.hold[i].map_or(release_at, |h| h.max(release_at)));
                    self.mux[i] = g;
                    self.apply(vec![]);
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
            s.c.restart(K(0), p(1_000_000, 4_000_000), 0),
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
        let at = s.now + S;
        assert!(s.restart(0, p(1_000_000, 4_000_000), at));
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
        let at = s.now + S;
        assert!(s.restart(0, p(2_000_000, 15_000_000), at));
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
                            done[2] += u32::from(s.restart(i, q, release_at));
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
                            c.ticket(program, bps, ticket.get());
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

/// What the contracts written blind from SPEC §8.4 to §8.6 (`contracts/blind.rs`) found when
/// Verus checked `core.rs` against them. Each test states an objective over the plant (what
/// the mux delivers and the encoders produce, as the server executes the commands), fails on
/// the code as it was, and stays `#[ignore]`d until the commit that fixes what it shows.
#[cfg(test)]
mod blind_contract_tests {
    use super::*;
    use ProgramKey as K;

    const S: u64 = 27_000_000;
    const M: u64 = 1_000_000;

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

    /// The plant as the server drives it (`totalblonder::video::run_commands`): a command
    /// for a program that has no session is dropped; an encoder's ticket is reported as soon
    /// as it is set, and a rate it was not given is reported as refused; every access unit
    /// carries its encoder's newest ticket.
    struct Plant {
        c: Controller,
        /// What the mux delivers each program's stream at.
        mux: Vec<u64>,
        /// What each encoder was told last; `None`: the program has no session (yet).
        enc: Vec<Option<u64>>,
        /// The encoder refuses every rate (`tb_encoder_client::RateError::Fixed`, a worker
        /// that is gone).
        fixed: Vec<bool>,
        /// A rate the encoder was not given is dropped without a word, as the server did
        /// until P3 was fixed.
        silent: bool,
        ticket: Vec<u32>,
        now: u64,
        frames: u64,
    }

    impl Plant {
        fn new(c: Controller, n: usize) -> Plant {
            Plant {
                c,
                mux: vec![0; n],
                enc: vec![Some(0); n],
                fixed: vec![false; n],
                silent: false,
                ticket: vec![0; n],
                now: 0,
                frames: 0,
            }
        }

        fn run(&mut self, cmds: Vec<Command>) {
            for c in cmds {
                match c {
                    Command::Mux { program, bps } => {
                        if self.enc[program.0 as usize].is_some() {
                            self.mux[program.0 as usize] = bps;
                        }
                    }
                    Command::Encoder { program, bps } => self.set_rate(program, bps),
                }
            }
        }

        /// `ProgramEncoder::set_rate` and `Controller::ticket`, as `run_commands` does.
        fn set_rate(&mut self, program: ProgramKey, bps: u64) {
            let i = program.0 as usize;
            match self.enc[i].as_mut() {
                Some(e) if !self.fixed[i] => {
                    *e = bps;
                    self.ticket[i] += 1;
                    self.c.ticket(program, bps, self.ticket[i]);
                }
                _ if self.silent => {}
                _ => self.c.refused(program),
            }
        }

        /// One frame period of 30 Hz: every encoder's access unit (decoded D from now),
        /// then the statmux (a tick every half second, else a poll).
        fn frame(&mut self) {
            let frame = S / 30;
            for i in 0..self.enc.len() {
                if let Some(e) = self.enc[i] {
                    self.c.access_unit(
                        K(i as u32),
                        e / 30,
                        4.0,
                        frame,
                        self.now + S / 2,
                        self.ticket[i],
                    );
                }
            }
            self.frames += 1;
            let cmds = if self.frames.is_multiple_of(15) {
                self.c.tick(self.now)
            } else {
                self.c.poll(self.now)
            };
            self.run(cmds);
            self.now += frame;
        }
    }

    /// F1 (`Core::restart`; `restart_holds` of the blind contract; found by Verus refusing
    /// `final.mux >= old.mux` on the body). The mux is never asked for more than the pool,
    /// through a restart too. A program that steps to a format with a ceiling below what it
    /// has: the controller counts the new rate at once, the old stream's last access units
    /// are delivered at the old rate until the new stream's first one, a second or more
    /// later (`Controller::restart`'s doc; `video.rs`: `ctl.restart` at the decision,
    /// `mux_ts` read with the first access unit). The next tick handed the difference out.
    ///
    /// Fixed: `restart` takes the time the old stream's last access unit has left the mux,
    /// and keeps the rate until then as a pending release.
    #[test]
    fn a_restart_under_a_lower_ceiling_frees_nothing_before_the_new_stream() {
        let pool = 20 * M;
        let (c, cmds) = Controller::new(
            cfg(pool),
            &[(K(0), p(2 * M, 15 * M)), (K(1), p(2 * M, 15 * M))],
        )
        .unwrap();
        let mut pl = Plant::new(c, 2);
        pl.run(cmds);
        assert_eq!(pl.mux, [10 * M, 10 * M]);
        // Program 0 steps down to a format whose ceiling is 4 Mbit/s.
        let r = pl.c.restart(K(0), p(M, 4 * M), S).unwrap();
        assert_eq!(r, 4 * M);
        pl.enc[0] = Some(r);
        // Its old stream goes on at 10 Mbit/s in the mux (`pl.mux[0]` is not touched) for the
        // second the switch takes. The statmux runs meanwhile.
        for _ in 0..30 {
            pl.frame();
            let asked: u64 = pl.mux.iter().sum();
            assert!(
                asked <= pl.c.pool(),
                "{:.2} s after the restart the mux is asked for {asked} bit/s of a pool of {} \
                 (the controller counts {})",
                pl.now as f64 / S as f64,
                pl.c.pool(),
                pl.c.committed(),
            );
        }
        // Then the old stream has left: the mux is lowered by a command, and the rate is the
        // pool's again.
        assert_eq!(pl.mux[0], 10 * M);
        pl.frame();
        assert_eq!(pl.mux[0], 4 * M);
        for _ in 0..60 {
            pl.frame();
            assert!(pl.mux.iter().sum::<u64>() <= pl.c.pool());
        }
        assert!(pl.mux[1] > 10 * M, "the other program rose into it");
    }

    /// F1 again, on a step that is refused (found reading the callers after F1). When the
    /// new session cannot be opened (`video.rs`), `restart` is called a second time with the
    /// old limits, to give the rate back. The first call has already counted the program at
    /// the new ceiling, so the second returns that; the old encoder is set to it with no
    /// lowering in the controller, and the program's next grant brings the mux down to it at
    /// once: a lowering with no ticket, no picture and no D, while the access units coded at
    /// the rate it had are still queued (SPEC §8.5 "Decrease").
    ///
    /// Fixed with F1: the first call keeps the mux rate, so the second returns it and the
    /// old encoder goes on at the rate it had.
    #[test]
    fn a_refused_step_lowers_the_mux_only_on_the_encoders_evidence() {
        let pool = 20 * M;
        let (c, cmds) = Controller::new(
            cfg(pool),
            &[(K(0), p(2 * M, 15 * M)), (K(1), p(2 * M, 15 * M))],
        )
        .unwrap();
        let mut pl = Plant::new(c, 2);
        pl.run(cmds);
        for _ in 0..5 {
            pl.frame();
        }
        // the step down to a 4 Mbit/s format, refused, and the rate given back
        let at = pl.now + S;
        pl.c.restart(K(0), p(M, 4 * M), at).unwrap();
        let r = pl.c.restart(K(0), p(2 * M, 15 * M), at).unwrap();
        assert_eq!(r, 10 * M, "the rate it had");
        // (`encs[i].set_rate(&mut cx, r)`: the old encoder, which goes on)
        pl.enc[0] = Some(r);
        let told = pl.now;
        for _ in 0..30 {
            pl.frame();
            // the first picture under a lower rate is decoded D after the encoder was told
            assert!(
                pl.mux[0] >= 10 * M || pl.now >= told + S / 2,
                "{:.2} s after the encoder was told {r}, the mux is brought down from 10 Mbit/s \
                 to {}",
                (pl.now - told) as f64 / S as f64,
                pl.mux[0],
            );
        }
    }

    /// F2 (`Core::restart`; I-G of the blind contract; found by Verus refusing `core_inv` at
    /// the end of the body). A pool that was asked for and accepted is reached. `restart`
    /// checks the new floor against the pool, not against the smaller pool on its way (as
    /// `set_limits`, `set_inelastic`, `add_program` and `request_pool` do), so it accepts a
    /// floor with which the smaller pool can never be reached: whoever waits for it (an
    /// audio track's wider mode, `video.rs` `flex.step`) waits for good.
    ///
    /// Fixed: checked against the pool on its way; this restart is refused.
    #[test]
    fn a_floor_accepted_while_the_pool_shrinks_fits_the_smaller_pool() {
        let pool = 10 * M;
        let (c, cmds) = Controller::new(
            cfg(pool),
            &[(K(0), p(2 * M, 10 * M)), (K(1), p(2 * M, 10 * M))],
        )
        .unwrap();
        let mut pl = Plant::new(c, 2);
        pl.run(cmds);
        // floors 4 Mbit/s: a pool of 6 is accepted, and worked toward
        pl.c.request_pool(6 * M).unwrap();
        assert_eq!(pl.c.pool(), pool);
        // program 1 restarts in a format whose floor is 5 Mbit/s: 7 Mbit/s of floors
        let r = pl.c.restart(K(1), p(5 * M, 10 * M), 0);
        if let Ok(r) = r {
            pl.enc[1] = Some(r);
        }
        for _ in 0..30 * 30 {
            pl.frame();
        }
        assert!(
            r.is_err() || pl.c.pool() == 6 * M,
            "the restart was accepted ({r:?}) and 30 s later the pool asked for is not reached: \
             pool {}, committed {}",
            pl.c.pool(),
            pl.c.committed(),
        );
    }

    /// F2 again, through `Core::set_elastic` (the same check against the pool; found by
    /// Verus refusing `fund`'s precondition `core_inv` in the body). Every accepted floor is
    /// reached. Here the smaller pool IS reached, below the floors, and the program that
    /// came back from passthrough stays under its floor for good, with rate left over that
    /// nobody may take.
    ///
    /// Fixed: checked against the pool on its way; this `set_elastic` is refused.
    #[test]
    fn a_floor_accepted_by_set_elastic_while_the_pool_shrinks_is_reached() {
        let pool = 10 * M;
        let (c, cmds) = Controller::new(
            cfg(pool),
            &[(K(0), p(2 * M, 10 * M)), (K(1), p(2 * M, 10 * M))],
        )
        .unwrap();
        let mut pl = Plant::new(c, 2);
        pl.run(cmds);
        // program 1 passes its input through at 2 Mbit/s
        let cmds = pl.c.set_inelastic(K(1), 2 * M, 0).unwrap();
        pl.enc[1] = None;
        pl.run(cmds);
        for _ in 0..5 * 30 {
            pl.frame();
        }
        pl.c.request_pool(6 * M).unwrap();
        // back on an encoder, in a format whose floor is 5 Mbit/s
        let now = pl.now;
        let r = pl.c.set_elastic(K(1), p(5 * M, 10 * M), now);
        if let Ok(cmds) = &r {
            pl.enc[1] = Some(0);
            pl.run(cmds.clone());
        }
        for _ in 0..30 * 30 {
            pl.frame();
        }
        assert!(
            r.is_err() || pl.c.granted(K(1)).unwrap() >= 5 * M,
            "set_elastic was accepted and 30 s later the program has {} bit/s of its floor of \
             {}: pool {}, committed {}",
            pl.c.granted(K(1)).unwrap(),
            5 * M,
            pl.c.pool(),
            pl.c.committed(),
        );
    }

    /// P1 (an unmet precondition of `Core::ticket`: "the ticket is the one of the LAST
    /// `Command::Encoder` of the program"; found reading the callers against the blind
    /// contract's part for them). The mux delivers at least what the encoder was told. A
    /// program a reload adds has no session while it waits in the hub (its table slot; its
    /// session refused and tried again in a second), and `run_commands` drops the commands
    /// for it (`video.rs`, `session_of(..) else continue`). When it joins, the hub sets its
    /// encoder to `granted` (the MUX rate) and reports that ticket. If the controller lowered
    /// the program meanwhile, the ticket lands on that lowering: the first access unit,
    /// coded at the mux rate, completes it, and the mux goes below the encoder.
    ///
    /// Fixed: a ticket is reported with the rate the encoder was given, and is a lowering's
    /// only if that is the lowering's rate. (The hub also starts a joining encoder at the
    /// rate the controller has for it, and since P3 no lowering is left waiting there.)
    #[test]
    fn a_program_joining_is_delivered_at_the_rate_its_encoder_was_given() {
        let pool = 14 * M;
        let (c, cmds) = Controller::new(cfg(pool), &[(K(0), p(2 * M, 10 * M))]).unwrap();
        let mut pl = Plant::new(c, 2);
        pl.enc[1] = None;
        // (the server as it was when this was found: since P3 it reports a dropped rate,
        // and the lowering below would be taken back. The controller must hold without.)
        pl.silent = true;
        pl.run(cmds);
        assert_eq!(pl.mux[0], 10 * M);
        // A reload adds program 1; its floor is free, so it is funded at once. Its commands
        // are dropped: no session.
        let cmds = pl.c.add_program(K(1), p(2 * M, 10 * M)).unwrap();
        pl.run(cmds);
        assert_eq!(pl.c.granted(K(1)), Some(2 * M));
        // It waits three seconds for its start. The allocation raises it meanwhile (program
        // 0 is at its ceiling and the pool has room).
        for _ in 0..3 * 30 {
            pl.frame();
        }
        let (e0, m0) = pl.c.rates(K(1)).unwrap();
        assert!(e0 > 2 * M && e0 == m0, "scenario: raised while joining");
        // An audio track asks for a wider mode: the pool is to shrink, and the next tick
        // lowers program 1's encoder. The command is dropped.
        pl.c.request_pool(pool - 3 * M / 2).unwrap();
        for _ in 0..15 {
            pl.frame();
        }
        let (e1, m1) = pl.c.rates(K(1)).unwrap();
        assert!(
            e1 < m1,
            "scenario: a lowering in flight at the join ({e1}, {m1})"
        );
        // The join (`video.rs`: `enc.set_rate(g)` with `g = ctl.granted(key)`, then
        // `ctl.ticket(key, tk)`; the mux starts the program at `g`).
        let g = pl.c.granted(K(1)).unwrap();
        pl.enc[1] = Some(0);
        pl.mux[1] = g;
        pl.set_rate(K(1), g);
        for _ in 0..30 {
            pl.frame();
            let (enc, mux) = (pl.enc[1].unwrap(), pl.mux[1]);
            assert!(
                mux >= enc,
                "{:.2} s: the mux delivers program 1 at {mux} bit/s, its encoder was told {enc} \
                 (the controller has {:?})",
                pl.now as f64 / S as f64,
                pl.c.rates(K(1)),
            );
        }
    }

    /// P3 (the callers' part of `Core::ticket` in the blind contract, "the ticket of the last
    /// `Command::Encoder` is reported", which no caller can always keep; found reading
    /// `run_commands` against it, no test until now). Nothing stalls (T5): every pending
    /// change ends. A lowering waits for its ticket, and the server has none to report when
    /// `set_rate` fails (`tb_encoder_client::RateError::Fixed`, a worker that is gone) or
    /// the program has no session: it logs and goes on. The lowering then waits for good,
    /// and with it the program: the allocation leaves a program with a change in flight
    /// alone, so it is never raised or lowered again.
    ///
    /// Fixed: the server says so (`Controller::refused`), and the lowering is taken back.
    #[test]
    fn a_lowering_the_encoder_refuses_does_not_hold_the_program_for_good() {
        let pool = 20 * M;
        let (c, cmds) = Controller::new(
            cfg(pool),
            &[(K(0), p(2 * M, 15 * M)), (K(1), p(2 * M, 15 * M))],
        )
        .unwrap();
        let mut pl = Plant::new(c, 2);
        pl.run(cmds);
        assert_eq!(pl.mux, [10 * M, 10 * M]);
        // Program 0's encoder refuses rates from here. It shows its slate for two seconds:
        // the allocation lowers it toward its floor, and the encoder refuses.
        pl.fixed[0] = true;
        pl.c.set_slate(K(0), true);
        for _ in 0..60 {
            pl.frame();
        }
        assert_eq!(
            pl.mux[0],
            10 * M,
            "not lowered without the encoder's evidence"
        );
        // Then program 1 shows its slate, for ten seconds: it is lowered to its floor, and
        // what it gives up is free for program 0.
        pl.c.set_slate(K(0), false);
        pl.c.set_slate(K(1), true);
        for _ in 0..300 {
            pl.frame();
        }
        assert!(pl.mux[1] < 10 * M, "scenario: program 1 gave rate up");
        assert!(
            pl.mux[0] > 10 * M,
            "ten seconds after program 1 gave up {} bit/s, program 0 still has {} in the mux: \
             the controller has {:?} for it, a change that never ends",
            10 * M - pl.mux[1],
            pl.mux[0],
            pl.c.rates(K(0)),
        );
    }

    /// P2 (a precondition of `Core::new` Verus needed: the floors add up within 64 bits).
    /// Limits that cannot work are refused. The server's configuration cannot hold such
    /// limits, so only the crate's public API is exposed.
    ///
    /// Fixed: a sum past 64 bits is more than any pool, and refused as that.
    #[test]
    fn floors_past_64_bits_are_refused() {
        let r = std::panic::catch_unwind(|| {
            Controller::new(
                cfg(10 * M),
                &[(K(0), p(u64::MAX, u64::MAX)), (K(1), p(2, 2))],
            )
            .map(|(c, _)| c.committed())
        });
        assert!(
            matches!(r, Ok(Err(ConfigError::Floors(..)))),
            "floors of 2^64 + 1 bit/s in a pool of 10 Mbit/s: {r:?}"
        );
    }

    /// P2 in the calls that take one more floor or need (the precondition `pool + floor <=
    /// u64::MAX` of `restart`, `set_limits`, `set_inelastic`, `set_elastic` and
    /// `add_program`, which `Controller` did not supply: the same `+`). Written with the fix:
    /// before it each of the five calls wrapped, or panicked in a debug build.
    #[test]
    fn a_floor_or_need_past_64_bits_is_refused() {
        let big = u64::MAX - M;
        let r = std::panic::catch_unwind(|| {
            let (mut c, _) = Controller::new(
                cfg(10 * M),
                &[(K(0), p(2 * M, u64::MAX)), (K(1), p(2 * M, u64::MAX))],
            )
            .unwrap();
            c.set_inelastic(K(1), 2 * M, 0).unwrap();
            [
                c.add_program(K(2), p(big, u64::MAX)).is_err(),
                c.set_limits(K(0), p(big, u64::MAX)).is_err(),
                c.set_inelastic(K(0), big, 0).is_err(),
                c.restart(K(0), p(big, u64::MAX), 0).is_err(),
                c.set_elastic(K(1), p(big, u64::MAX), 0).is_err(),
            ]
        });
        assert!(
            matches!(r, Ok([true, true, true, true, true])),
            "a floor of 2^64 - 1000000 bit/s beside one of 2 Mbit/s in a pool of 10 Mbit/s: {r:?}"
        );
        // the worst case of a carrier is summed the same way
        let r = std::panic::catch_unwind(|| {
            check_worst_case(
                10 * M,
                &[p(2 * M, u64::MAX), p(2 * M, u64::MAX)],
                &[Some(big), None],
            )
        });
        assert!(matches!(r, Ok(Err(ConfigError::WorstCase(..)))), "{r:?}");
    }

    /// P2, the other half (a precondition of `Core::start` Verus needed: the starting rates
    /// fit the pool). `start` takes them from the allocation's floating point without
    /// holding the pool around them (the module's first paragraph says it does). Above 2^53
    /// bit/s the allocation's shares round up.
    ///
    /// Fixed: `start` holds the limits and the pool around whatever it is given.
    #[test]
    fn the_starting_rates_fit_any_pool() {
        let pool = (1u64 << 53) + 3 + 2;
        let (c, _) = Controller::new(
            cfg(pool),
            &[(K(0), p(1, u64::MAX / 4)), (K(1), p(1, u64::MAX / 4))],
        )
        .unwrap();
        assert!(
            c.committed() <= c.pool(),
            "committed {} of a pool of {}",
            c.committed(),
            c.pool()
        );
        // and rates that fit are taken as the allocation gave them
        let (c, _) = Controller::new(
            cfg(30 * M),
            &[(K(0), p(2 * M, 8 * M)), (K(1), p(2 * M, 15 * M))],
        )
        .unwrap();
        assert_eq!(c.rates(K(0)), Some((8 * M, 8 * M)));
        assert_eq!(c.rates(K(1)), Some((15 * M, 15 * M)));
    }
}
