// The review before Apply (ui/lineup.js), owner's walkthrough, 2026-12-08: "apply is grayed
// out? oh you need to check before apply ok. that's weird" and "the plan results make no sense
// to me". Run: node --test crates/totalblonder/ui-tests/*.test.mjs (the flake's `ui-js`).
//
// The clauses checked:
// - Apply is offered by a review that planned exactly the pending changes, and by nothing
//   else: a change after the review, a refused review, no review.
// - The report leads with what viewers see; a carrier made anew is on the air; changes that do
//   nothing on air are one line; the server's bookkeeping lines are not shown.

import test from "node:test";
import assert from "node:assert/strict";

const element = () => ({ innerHTML: "", textContent: "", hidden: false, disabled: false, value: "", dataset: {}, style: {},
  classList: { add() {}, remove() {}, toggle() {}, contains: () => false }, addEventListener() {}, querySelector: () => null,
  querySelectorAll: () => [], contains: () => false, setAttribute() {}, removeAttribute() {}, focus() {} });
globalThis.document = { getElementById: element, addEventListener() {}, activeElement: null, querySelector: () => null, querySelectorAll: () => [] };
globalThis.window = globalThis;
globalThis.addEventListener = () => {};
globalThis.location = { hash: "" };
globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };

const L = await import("../ui/lineup.js");

test("Apply is offered by a review of exactly the pending changes, and by nothing else", () => {
  const st = (o) => L.reviewState({ review: { outcome: "planned" }, busy: false, n: 1, checked: "a", sig: "a", ...o });
  assert.equal(st({}), "ready");
  assert.equal(st({ review: null }), "none");
  assert.equal(st({ sig: "b" }), "stale", "a change after the review");
  assert.equal(st({ n: 0 }), "stale", "the changes cancelled");
  assert.equal(st({ review: { outcome: "refused" } }), "refused");
  assert.equal(st({ review: { outcome: "invalid" } }), "refused");
  assert.equal(st({ busy: true }), "busy");
});

// The owner's review, 2026-12-08: carrier 1's format, which both its programs set for
// themselves, changed 480i → 720p. The dry run is `unchanged` (nothing on air) with the key;
// the box said "Nothing changes" and offered no Apply, so the edit could never be saved.
test("a line-up change with nothing on air is ready to apply, and says nothing goes off the air", () => {
  const change = { path: ["carrier", "1", "video", "format"], key: "carrier[].video.format", change: "added", impact: "nothing on air; no program uses this carrier setting now" };
  const answer = (report) => ({ ok: true, status: 200, body: { report: { actions: [], notes: [], ...report } } });
  const unchanged = answer({ result: "unchanged", changes: [change] });
  assert.equal(L.reviewOutcome(unchanged), "planned");
  assert.equal(L.reviewState({ review: { outcome: L.reviewOutcome(unchanged) }, busy: false, n: 1, checked: "a", sig: "a" }), "ready");
  assert.equal(L.outcomeWord(unchanged.body.report, "Review", false), "Ready to apply");
  assert.equal(L.outcomeWord(unchanged.body.report, "Apply", true), "Saved");
  const items = L.onAir([change]);
  assert.equal(items.length, 1, items.join("\n"));
  assert.match(items[0], /^<span>Nothing goes off the air\.<\/span>.*Carrier 1: Format/);
  // a review that changes nothing offers no Apply; a refused one neither
  const nothing = answer({ result: "unchanged", changes: [] });
  assert.equal(L.reviewState({ review: { outcome: L.reviewOutcome(nothing) }, busy: false, n: 1, checked: null, sig: "a" }), "refused");
  assert.equal(L.reviewOutcome({ ok: false, status: 409, body: { report: { result: "refused", changes: [change] } } }), "refused");
  assert.equal(L.reviewOutcome({ ok: true, body: { report: { result: "planned", changes: [] } } }), "planned");
});

test("the report says what viewers see first, a carrier made anew among it", () => {
  const items = L.onAir([
    { path: ["modulator_plan", "rf_module", "3", "modulation"], key: "modulator_plan.rf_module[].modulation", change: "added", impact: "that RF module's four carriers drop for a moment while the modulator changes them" },
    { path: ["carrier", "9"], key: "carrier[]", change: "changed", impact: "that carrier's channels are off the air for about 5 s" },
    { path: ["defaults", "video", "max_kbps"], key: "defaults.video.max_kbps", change: "changed", impact: "nothing on air" },
    { path: ["modulator_plan", "mode"], key: "modulator_plan.mode", change: "changed", impact: "nothing on air" },
  ]);
  assert.equal(items.length, 3, items.join("\n"));
  assert.match(items[0], /RF module 3: modulation/);
  assert.match(items[1], /Carrier 9: restarted.*off the air/);
  assert.match(items[2], /No effect on air: .*Maximum bitrate.*Modulator: mode/);
  // nothing with an effect: said first, plainly
  const calm = L.onAir([{ path: ["modulator_plan", "mode"], key: "modulator_plan.mode", change: "changed", impact: "nothing on air" }]);
  assert.match(calm[0], /^<span>Nothing goes off the air\.<\/span>/);
});

test("the report's actions are in the operator's words, without the server's bookkeeping", () => {
  const lines = L.actionWords([
    "step 1 of 2: (carrier 9 is made anew in a later step)",
    "step 1 of 2: carrier 9: taken off",
    "step 1 of 2: tables (names, guide, ratings)",
    "step 1 of 2: modulator supervisor: restarts with the new settings",
    "step 2 of 2: carrier 9: added, TSID 265",
    "step 2 of 2: modulator plan",
    "modulator: the supervisor at http://192.0.2.50 in apply mode",
    "modulator (apply mode): stream table write, where the box differs: slot 1: stream UDP://239.10.0.1:5000, name TB1",
    "modulator (apply mode): stream table write, where the box differs: slots 3, 4: cleared",
    "modulator (apply mode): RF plan write, where the box differs: level 38 dBmV, carriers on slots 1",
    "modulator: Stream Info checked against the new programs",
  ]);
  assert.deepEqual(lines, [
    "Step 1: Carrier 9: taken off",
    "Step 1: Channel names, guide and ratings updated",
    "Step 2: Carrier 9: added, TSID 265",
    "Modulator slots that differ from the plan: slot 1 239.10.0.1:5000 (TB1); slots 3, 4: cleared",
    "Modulator RF settings that differ from the plan: level 38 dBmV, carriers on slots 1",
  ]);
  // one step: no step said
  assert.deepEqual(L.actionWords(["step 1 of 1: inputs"]), ["Inputs updated"]);
});
