//! The program-table patch (SPEC §10.4): keeping `mux_sync`'s table from overrunning its
//! memory.
//!
//! The firmware's `mux_sync` rebuilds a table of each stream's programs every 30 seconds and
//! clears only the first few bytes of it first (`count * 4` instead of `count * 0x908`). Each
//! streaming program's entries are appended again on every pass, so its write position moves
//! on by 8 bytes per elementary stream per pass, through the rest of the table and then past
//! its end into memory that is not the table's; the unit has no memory protection
//! (docs/notes/corruption-48.md §2a; §9 has it on the live unit).
//!
//! The patch is one instruction of the running `mux_sync`, changed in RAM so that each pass
//! clears the whole table ([`OLD_WORD`] to [`NEW_WORD`]; corruption-48 §10). Nothing on the
//! unit's flash or in its files changes and no process is stopped, so the patch is gone when
//! the unit boots or `mux_sync` is started again, and has to be put back.
//!
//! This module is the decisions, without I/O, as the rest of the crate:
//!
//! * [`Run`]: one visit to the unit over telnet and FTP, as a step machine: every guard, the
//!   look at the instruction, the write if it is due, the cleanup. Its module lists the
//!   guards.
//! * [`Operation`], [`Wire`]: what a run asks the adapter to do. The set is closed (the
//!   table in `ops.rs`): no value of these types carries a command or a path from outside.
//! * [`Patcher`]: when a visit is due and what its [`Report`] means for the next
//!   (`schedule.rs` has the rules).
//!
//! The controller (`crate::controller`) joins the patcher to the supervisor: the supervisor
//! says when the unit is reached and when it has booted, and learns when the table is known
//! to be cleared.

mod ops;
mod run;
mod schedule;
mod sha256;
mod tool;

#[cfg(test)]
mod tests;

pub use ops::{LinkFailure, Operation, Reply, Wire};
pub use run::{Failure, Intent, Refusal, Report, Run, Verdict, Written};
pub use schedule::{
    ALARM_AFTER_FAILURES, BOOT_SETTLE, CONFIRM_DELAY, CONFIRM_TRIES, DEFAULT_CHECK_INTERVAL,
    FIRST_RETRY, PatchConfig, PatchEvent, Patcher, RunResult, TablePatchMetrics, Trouble,
    TroubleReason,
};
pub use tool::{NEW_WORD, OLD_WORD, TableReading};
