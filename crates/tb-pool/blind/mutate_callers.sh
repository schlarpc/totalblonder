#!/usr/bin/env bash
# Faults seeded in the caller of the verified table (admit::Air), one at a time; the server's
# unit tests of admit must refuse each. The file is restored after each.
cd "$(dirname "$0")/../../.."
F=crates/totalblonder/src/admit.rs
cp $F "${TMPDIR:-/tmp}/tb-admit.rs.orig"
run() {
  cp "${TMPDIR:-/tmp}/tb-admit.rs.orig" $F
  sed -i -E "$2" $F
  if cmp -s $F "${TMPDIR:-/tmp}/tb-admit.rs.orig"; then echo "$1: the fault did not apply"; return; fi
  out=$(nix develop -c cargo test -p totalblonder --lib admit:: 2>&1 | grep -E "test result|error\[" | head -1)
  case "$out" in *"0 failed"*) echo "$1: SURVIVED ($out)";; *) echo "$1: caught ($out)";; esac
}
run "an input that is gone keeps its region" 's/let allowed = x\.allowed \&\& !x\.leaving \&\& !vacant\(h\);/let allowed = x.allowed \&\& !x.leaving;/'
run "what a session waits for is not counted" 's/^                Bytes\(waited\),$/                Bytes(0),/'
run "the time of needing less is never started anew" 's/\(false, _\) => None,/(false, since) => since,/'
run "a refusal is taken as made" 's/        if !made \{/        if false \&\& !made {/'
run "an input not let on asks" 's/^                allowed,$/                true,/'
run "the largest region is not applied" 's/Bytes\(self\.most\),/Bytes(u64::MAX),/'
run "a leaving region is offered again after it was sent" 's/ \&\& !self\.going\.contains\(\&r\.id\.0\)//'
cp "${TMPDIR:-/tmp}/tb-admit.rs.orig" $F
