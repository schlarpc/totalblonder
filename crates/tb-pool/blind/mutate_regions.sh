#!/usr/bin/env bash
# Seeds one fault at a time into a copy of tb-pool (the bodies, then the contract) and runs
# Verus on it: every fault must be refused. Prints "caught" or "SURVIVED" for each.
W=$(cd "$(dirname "$0")/../../.." && pwd)
T=$(mktemp -d "${TMPDIR:-/tmp}/tb-pool-mut.XXXXXX")
run() { # name file sed-expression
  rm -rf $T/src; cp -r $W/crates/tb-pool/src $T/src
  sed -i -E "$3" $T/src/$2
  if cmp -s $T/src/$2 $W/crates/tb-pool/src/$2; then echo "$1: the fault did not apply"; return; fi
  out=$(cd $W && nix run .#verus -- --crate-type=lib --edition 2024 --crate-name tb_pool $T/src/lib.rs 2>&1 | grep "verification results")
  case "$out" in *" 0 errors"*) echo "$1: SURVIVED ($out)";; *) echo "$1: caught ($out)";; esac
}
# the bodies
run "grant forgets the regions' promises" regions.rs 's/ \+ self\.promised as u128//'
run "grant forgets what is waited for" regions.rs 's/ \+ waited\.0 as u128//'
run "grant gives a second promise to a holder" regions.rs 's/if self\.find_of\(holder, State::Promised\)\.is_some\(\) \{/if false \&\& self.find_of(holder, State::Promised).is_some() {/'
run "settle does not count the region as the server's" regions.rs 's/held: self\.held \+ x\.len\.0, next: self\.next \}/held: self.held, next: self.next }/'
run "settle leaves the promise standing" regions.rs 's/promised: self\.promised - x\.len\.0, held: self\.held \+ x\.len\.0, next/promised: self.promised, held: self.held + x.len.0, next/'
run "give_back takes a held region" regions.rs 's/self\.find\(id, State::Leaving\)/self.find(id, State::Held)/'
run "refuse takes a held region" regions.rs '/pub fn refuse/,/pub fn leave/ s/self\.find\(id, State::Promised\)/self.find(id, State::Held)/'
run "leave changes no state" regions.rs '/pub fn leave/,/pub fn give_back/ s/let rows = self\.take_rows_leaving\(holder\);/let rows = self.take_rows();/'
run "ask shrinks at any need below the region" regions.rs 's/need\.0 <= has\.0 \/ 2 \&\& less_for/need.0 <= has.0 \&\& less_for/'
run "ask shrinks at once" regions.rs 's/ \&\& less_for\.0 >= REGION_LESS//'
run "ask of an input not let on" regions.rs 's/if !allowed \|\| need\.0 == 0 \{/if need.0 == 0 {/'
run "adopt keeps the region held before" regions.rs '/pub fn adopt/,/fn take_rows_leaving/ s/let mut rows = self\.take_rows_leaving\(holder\);/let mut rows = self.take_rows();/'
run "join lets the input on" ledger.rs '/pub fn join/,$ s/allowed: false,/allowed: true,/'
run "join gives a promise" ledger.rs '/pub fn join/,$ s/promised: 0,/promised: 1,/'
# the contract, weakened or changed: the bodies as they are must then be refused where the
# clause decides something (a contract proven in one direction would accept both)
run "contract: room is strict" blind_regions.rs 's/free\.0 >= want\.0 \+ account_promised\(acct, pre\) \+ waited\.0 \+ acct\.floor\.0/free.0 > want.0 + account_promised(acct, pre) + waited.0 + acct.floor.0/'
run "contract: a second promise is granted" blind_regions.rs '/pub open spec fn grant_ok/,/^}/ s/    \&\&\& !holds\(pre, holder, StateV::Promised\)//'
run "contract: shrink needs no time" blind_regions.rs 's/2 \* need\.0 <= holding\.0 \&\& less_for\.0 >= region_less\(\)/2 * need.0 <= holding.0/'
run "contract: give_back from held" blind_regions.rs '/pub open spec fn post_give_back/,/^}/ s/StateV::Leaving/StateV::Held/g'
rm -rf $T
