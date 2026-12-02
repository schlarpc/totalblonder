# totalblonder: instructions for Claude

## Formalization: rules of engagement

These rules come from two rounds of experiments on 2026-12-02. Thirteen bugs were known to be
in the tree. Specifications written beside the code found none of them; contracts written
blind and checked against the real bodies found ten and about ten more. Follow the rules
whenever you add or change a Verus specification, a checker, or a test that states what the
code must do.

### What to formalize

1. **Transcribe the source of truth, not the function.** A contract states a sentence of a
   standard (H.222.0, H.262, A/53, A/65, SCTE 54) or of `docs/SPEC.md`. Cite the clause beside
   it. A postcondition that restates the body proves a wrong design faithfully.
2. **State it over what the plant does.** Say what the mux is delivering, what the encoder is
   producing, who holds which bytes of the card. Do not state it only over the component's
   own fields: every component in the experiments kept its own invariant and broke the
   plant's.
3. **State both directions of every decision.** Say when a check must accept as well as when
   it must refuse, and when a counter must not move as well as when it must. A check proven
   in one direction also verifies `false`.
4. **Use the standard's units and scope.** Whole 188-byte packets where the standard counts
   packets. A buffer per program where the standard says per program. A bound for any number
   of programs and any value the configuration accepts.
5. **Write holdings as a ledger.** Each promise, grant or slot has a holder; the holdings sum
   to the account; each is settled once, by its holder. Arithmetic on a total cannot see a
   promise that leaks.

### How to write it

6. **Write the contract before you read the body.** Phase 1 reads only the standards, SPEC
   and the public surface: doc comments, type definitions, function signatures. Extract
   those with a script that prints nothing else, and check its output for leaks. No bodies,
   no existing specs, no tests, no callers, no `docs/STATUS.md`, no git history. Commit the
   contract before phase 2. Say in the commit what leaked.
7. **Put the contract on the real function and make Verus check the real body.** A separate
   model, a wrapper or a property test does not replace this. Use them in addition.
8. **Hold the contract's line in phase 2.** When the code fails a clause, decide whether the
   standard or the code is right, and write down which, with the clause. Do not restate a
   contract "as the code behaves" because the code, its comment and its test agree with each
   other. Both bugs that the second round saw and still missed were lost this way.
9. **Classify every failure.** It is a bug, a precondition the callers must supply, an error
   in the contract, or a limit of Verus. Nothing is left as "does not verify".
10. **Follow every `requires` to the callers.** A precondition that no caller enforces is
    where the bug lives. Read the unverified code that calls the verified code (the server,
    the encoder) and show that it supplies the precondition, or pin the violation with a test.
11. **A finding is a failing test.** A refusal by Verus is not a counterexample. Write the
    smallest input that shows the fault through the public API and commit it `#[ignore]`d
    with the clause it breaks. Remove the `#[ignore]` in the commit that fixes it.
12. **Do not fix while you formalize.** A formalization commit changes no behavior. A fix is
    its own commit, with the test that it turns on.

### Where the boundary goes

13. **Verify the bookkeeping, not only the arithmetic beside it.** If the unverified driver
    keeps the ledger, move the ledger into the verified crate behind the blind contract. The
    code that Verus checks must be the code that the server runs.
14. **Keep judgment and safety apart.** Floating point may propose (targets, weights, steps).
    A core of whole numbers holds the bounds, and is safe whatever the proposal is. Deny
    floats in that module (`#![deny(clippy::float_arithmetic, clippy::float_cmp)]`).
    `tb-statmux` (`core.rs` and `policy.rs`) and `tb-m2v-rate` (`vbv.rs` and `approx.rs`) are
    the pattern.
15. **A rewrite for Verus is a refactor, and is proven as one.** Iterator chains, closures
    and `retain` become loops in place. Run the old body against the new one on random
    inputs and compare every result and the whole state. Commit that test. For the encoder,
    `crates/tb-golden/vectors/generate.sh --check` must report no difference; a changed
    `*.sha256` is a changed decision and needs its own explanation.
16. **Where Verus cannot reach, use an independent checker.** The mux scheduler and the
    floating-point rate control are not verified. For such code write a checker from the
    standards, apart from the code, and feed it the real component's output for generated
    inputs. The checker must see more than the wire: what was pushed, `not_before`, the rate
    granted. This is also the guard against rule 8: a checker that never saw the code's
    reasoning does not accept it.

### How to keep it honest

17. **Report objectives, not counts.** "N verified" says little. Say which objective is
    proven, from which step contracts, under which preconditions, and what is not proven
    (liveness, the callers, the float part).
18. **No orphan theorems.** A lemma that no executable function's contract uses proves
    nothing about the server. Wire it in or delete it. The same holds for a verified function
    with no production caller.
19. **Mutate at three levels.** Seed faults in the verified code, in the specification
    (weaken or drop a clause and see what still verifies), and in the callers (run the
    server's tests). Survivors at the caller level show that the boundary is in the wrong
    place.
20. **No `assume`, `admit` or `external_body`.** List what is trusted: vstd's specifications,
    Verus and Z3, the erasure of the `verus!` macro.
21. **Units are types at a public boundary.** No proof can see MiB passed as bytes when both
    are `u64`.
22. **A vague sentence in SPEC is a finding.** Record it with the contract, and correct SPEC
    in the commit that settles what the sentence means.

### Mechanics

- A verified crate has `[package.metadata.verus]` in its `Cargo.toml` and is listed in
  `variants.verus.packages` in `nix/rust.nix`. The flake check is
  `proofs/x86_64-unknown-linux-gnu/variant-verus/check`.
- `nix run .#verus -- --crate-type=lib --edition 2024 --crate-name NAME FILE` runs the
  verifier on one file in seconds. A crate with dependencies needs the flake check.
- The blind contracts are in `crates/*/contracts/blind.rs` (`crates/tb-pool/src/blind.rs` for
  the card's memory), each with its extraction script and its list of vague places.
- When you delegate a blind phase to a subagent, give it the allowed sources and nothing
  that names the answer. A hint in the brief makes the result a confirmation, not a
  discovery.
