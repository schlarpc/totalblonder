// The options of the pages' selects (ui/lineup.js): owner's walkthrough, 2026-12-08, "all inputs
// decode / clock have their first option available twice (this seems like a recurring
// pattern)". Run: node --test crates/totalblonder/ui-tests/*.test.mjs (the flake's `ui-js`).
//
// The clauses checked:
// - A setting that inherits from nothing (every input's decode and clock) lists each value
//   once, the one in force chosen; choosing the one in force again stages nothing.
// - A setting that inherits (a program's from its carrier, then the plant's defaults) has an
//   empty option that says what it takes and where from, then each value once: no two options
//   read the same.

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
const { S, pk } = L;

/** The options of a select's HTML: [value, label, selected]. */
function options(html) {
  return [...html.matchAll(/<option value="([^"]*)"( selected)?>([^<]*)<\/option>/g)].map((m) => [m[1], m[3], !!m[2]]);
}

function reset(lineup) {
  S.lineup = structuredClone(lineup);
  S.drafts = new Map();
  S.added = { input: new Map(), carrier: new Set(), program: new Map() };
  S.removed = { input: new Set(), carrier: new Set(), program: new Set() };
  S.checked = null;
  S.live = null;
}

const PLANT = {
  carrier: [
    { id: 1, destination: "udp://239.10.0.1:5000", program: [{ number: 1, id: "news", short_name: "NEWS", virtual_channel: "20.1" }] },
    { id: 2, destination: "udp://239.10.0.2:5000", video: { format: "720p" }, program: [{ number: 1, id: "game", short_name: "GAME", virtual_channel: "21.1" }] },
  ],
  input: { file: [{ id: "f", path: "/srv/a.ts" }] },
};

test("a plant-wide setting lists each value once, the one in force chosen", () => {
  reset(PLANT);
  const o = options(L.plainOptions([["gpu", "GPU"], ["cpu", "CPU"]], "gpu"));
  assert.deepEqual(o, [["gpu", "GPU", true], ["cpu", "CPU", false]]);
  // the lineup sets none: choosing the default stages nothing; the other value is a change
  L.stage("inputs", null, "decode", "gpu");
  assert.equal(L.pending().length, 0);
  L.stage("inputs", null, "decode", "cpu");
  assert.deepEqual(L.pending().map((x) => [x.field, x.to]), [["decode", "cpu"]]);
  L.stage("inputs", null, "decode", "gpu");
  assert.equal(L.pending().length, 0, "back to the one in force: nothing staged");
});

test("an inherited setting's empty option says where its value comes from, and no option repeats", () => {
  reset(PLANT);
  assert.equal(L.inheritedFrom("game", "format"), "from carrier 2");
  assert.equal(L.inheritedFrom("news", "format"), "default");
  S.lineup.defaults = { video: { format: "1080i" } };
  assert.equal(L.inheritedFrom("news", "format"), "from defaults");
  const o = options(L.inheritOptions("", "Off", "default", [["true", "On"], ["false", "Off"]]));
  assert.deepEqual(o, [["", "Off (default)", true], ["true", "On", false], ["false", "Off", false]]);
  const labels = o.map(([, l]) => l);
  assert.equal(new Set(labels).size, labels.length, `labels repeat: ${labels}`);
  // a value set on the program is chosen, the empty one still says what it would take
  const set = options(L.inheritOptions("480i", "720p", "from carrier 2", L.FORMATS.map((f) => [f, f])));
  assert.deepEqual(set[0], ["", "720p (from carrier 2)", false]);
  assert.equal(set.filter(([, , s]) => s).map(([v]) => v).join(), "480i");
  assert.equal(set.filter(([v]) => v === "").length, 1);
});

test("a program with tracks of its own goes back to what it inherits", () => {
  reset(PLANT);
  S.drafts.set(pk("news", "audio"), JSON.stringify([{ language: "spa" }]));
  const e = L.programs().find((x) => x.p.id === "news");
  assert.equal(L.audioOf(e.c, e.p).from, "program");
  assert.equal(L.audioInherited(e.c, e.p).from, "the input");
});
