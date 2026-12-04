#!/usr/bin/env bash
# What the blind phase of the picture regions' contract may read (CLAUDE.md, rule 6), and
# nothing else: SPEC §13.4 from "The driver, off the tick" to the end of "Picture regions on
# air"; the conventions and the unit types of the existing contract file (its header and
# section A, not its predicates); and the public surface (doc comments, type definitions,
# signature lines) of the regions' table, the budget and the decoders' ledger, printed by
# extract_api.py. No bodies, no specifications, no tests, no callers.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../../.." && pwd)
echo "=================== docs/SPEC.md, section 13.4 (part) ==================="
awk '/^  \*The driver, off the tick\.\*/ {on=1} /^  \*The fault of 2026-12-03, and the rule above\.\*/ {on=0} on' "$root/docs/SPEC.md"
echo "=================== crates/tb-pool/src/blind.rs: conventions and units only ==================="
awk '/^\/\/ B\. The budget/ {exit} {print}' "$root/crates/tb-pool/src/blind.rs" | sed '$d'
for f in regions budget ledger; do
  echo "=================== crates/tb-pool/src/$f.rs: public surface ==================="
  python3 "$here/extract_api.py" "$root/crates/tb-pool/src/$f.rs"
done
