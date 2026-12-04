//! The card's memory, sans-io (SPEC §12.1, §13.4): state machines the server drives, with
//! their objectives as Verus specifications in the source. No device, no clock, no driver.
//!
//! - [`extents`]: the encoder's device memory as extents of one size, each formatted for one
//!   kind of session, and who holds each slot; taking and giving slots, and moving a session
//!   between extents as steps (reserve, copy, commit).
//! - [`select`]: the rule of every selection made under a shortage (importance is strict),
//!   as a check run on the selection.
//! - [`budget`]: what may still be taken from the driver, what is promised to decoders, and
//!   the estimate of what a decoder takes.
//! - [`ledger`]: the decoders on the card: who is let on, what is promised to each, who was
//!   told to leave (the server's `admit::Decoders` calls it).
//! - [`regions`]: the picture regions on air: who holds which, promised, held or leaving,
//!   and what they sum to in the card's account.
//! - [`blind`]: the contracts written from SPEC alone, as predicates over ghost views.
//!
//! What is here is what the server calls. A layout of regions one after another (`place`,
//! `round_up`) and a lemma on the elements of a batch's arrays were proven here until
//! 2026-12-02 and called by nothing: the encoder lays its batches out with its own cursor
//! (`BatchLayout`) and indexes them with its own arithmetic (`Batch::kept_of`), which their
//! proofs said nothing of. They are gone; that layout is known by the encoder's tests.
//!
//! The specifications (`requires`, `ensures`, `invariant`, `proof`) are Verus's. The flake
//! check `proofs/x86_64-unknown-linux-gnu/variant-verus/check` verifies this crate; the workspace's compiler builds the same files
//! with the specifications erased by Verus's macro. Nothing is assumed: no `assume`, no
//! `admit`, no `external_body`.

use vstd::prelude::*;

pub mod blind;
pub mod blind_regions;
pub mod budget;
pub mod extents;
pub mod ledger;
pub mod regions;
pub mod select;

verus! {

/// None: no session in a slot, no kind of an extent.
pub const NONE: u32 = u32::MAX;

} // verus!
#[cfg(test)]
mod tests_dyn;
