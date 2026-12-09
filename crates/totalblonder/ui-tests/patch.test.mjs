// What the line-up editor sends (ui/lineup.js `patch()`): one JSON Patch over the lineup,
// whose paths must name what the lineup has. Run: node --test crates/totalblonder/ui-tests
// (the flake's check `ui-js`).
//
// The clauses checked:
// - SPEC §13.5.2: a path segment after an array of tables names an element by its id where
//   the elements have one, else by its place, from 1 (`audio`, `rf_module`).
// - GUIDE §4 (Captions): a program's captions are one table,
//   `captions = { from, services = [ { language, input_track } ] }`, inherited key by key as
//   `video` is, `services` a whole list of one to six; it names no file.
// - GUIDE §5 (Files): a subtitle file is its file input's, `subtitles = [ { path, language } ]`,
//   a list replaced whole.

import test from "node:test";
import assert from "node:assert/strict";

// lineup.js and the modules it imports reach for the page only when they draw.
// (an element that takes whatever is drawn into it)
const element = () => ({ innerHTML: "", textContent: "", hidden: false, disabled: false, value: "", dataset: {}, style: {},
  classList: { add() {}, remove() {}, toggle() {}, contains: () => false }, addEventListener() {}, querySelector: () => null,
  querySelectorAll: () => [], contains: () => false, setAttribute() {}, removeAttribute() {}, focus() {} });
globalThis.document = { getElementById: element, addEventListener() {}, activeElement: null, querySelector: () => null, querySelectorAll: () => [] };
globalThis.window = globalThis;
globalThis.addEventListener = () => {};
globalThis.location = { hash: "" };
globalThis.localStorage = { getItem: () => null, setItem() {}, removeItem() {} };
globalThis.sessionStorage = globalThis.localStorage;

const L = await import("../ui/lineup.js");
const { S, pk, patch } = L;

function reset(lineup) {
  S.lineup = structuredClone(lineup);
  S.drafts = new Map();
  S.added = { input: new Map(), carrier: new Set(), program: new Map() };
  S.removed = { input: new Set(), carrier: new Set(), program: new Set() };
  S.checked = null;
}

const PLANT = {
  carrier: [{ id: 1, destination: "udp://239.10.0.1:5000", program: [{ number: 1, id: "news", short_name: "NEWS", virtual_channel: "20.1" }] }],
  input: { file: [{ id: "f", path: "/srv/a.ts" }] },
};

/** No key of a program's own table is one of the editor's names for a captions field. */
function noFlatCaptions(ops) {
  for (const o of ops) {
    const keys = [o.path.split("/").pop(), ...(o.value && typeof o.value === "object" ? Object.keys(o.value) : [])];
    for (const k of keys) assert.ok(!/^captions_/.test(k), `${o.op} ${o.path} names ${k}: ${JSON.stringify(o)}`);
  }
}

test("an existing program's captions are set in its captions table (GUIDE §4)", () => {
  reset(PLANT);
  S.drafts.set(pk("news", "captions_from"), "input_subtitles");
  S.drafts.set(pk("news", "captions_services"), JSON.stringify([{ language: "eng" }]));
  const { ops } = patch();
  noFlatCaptions(ops);
  assert.deepEqual(ops, [{ op: "add", path: "/carrier/1/program/news/captions", value: { from: "input_subtitles", services: [{ language: "eng" }] } }]);
});

test("a new program's captions are set in its captions table (GUIDE §4)", () => {
  reset(PLANT);
  const err = L.addProgram("1", "movies");
  assert.equal(err, null);
  S.drafts.set(pk("movies", "live_input"), "f");
  S.drafts.set(pk("movies", "captions_from"), "input_subtitles");
  S.drafts.set(pk("movies", "captions_services"), JSON.stringify([{ language: "spa" }]));
  const { ops } = patch();
  noFlatCaptions(ops);
  const add = ops.find((o) => o.op === "add" && o.path === "/carrier/1/program/movies");
  assert.ok(add, JSON.stringify(ops));
  assert.deepEqual(add.value.captions, { from: "input_subtitles", services: [{ language: "spa" }] });
});

test("a program's caption services are one list in its captions table, replaced whole (GUIDE §4)", () => {
  const two = [{ language: "eng" }, { language: "spa", input_track: 3 }];
  reset({ ...PLANT, carrier: [{ ...PLANT.carrier[0], program: [{ ...PLANT.carrier[0].program[0], captions: { from: "auto", services: [{ language: "eng" }] } }] }] });
  S.drafts.set(pk("news", "captions_services"), JSON.stringify(two));
  assert.deepEqual(patch().ops, [{ op: "replace", path: "/carrier/1/program/news/captions/services", value: two }]);
  // back to what it inherits: the list removed, the table kept
  S.drafts.set(pk("news", "captions_services"), "");
  assert.deepEqual(patch().ops, [{ op: "remove", path: "/carrier/1/program/news/captions/services" }]);
});

test("the program's form lists its caption services, each with what it goes out on (GUIDE §4)", () => {
  reset({ ...PLANT, carrier: [{ ...PLANT.carrier[0], program: [{ ...PLANT.carrier[0].program[0], captions: { services: [{ language: "eng" }, { language: "spa", input_track: 3 }, { language: "fra" }] } }] }] });
  const html = L.programFormHtml("news");
  assert.ok(/data-cap-k="language"[^>]*value="eng"/.test(html), html);
  assert.ok(/data-cap-k="language"[^>]*value="spa"/.test(html), html);
  assert.ok(/data-cap-k="input_track"[^>]*value="3"/.test(html), html);
  for (const on of ["CC1, service 1", "CC3, service 2", "service 3"]) assert.ok(html.includes(on), on);
  assert.ok(html.includes("data-cap-add"), "fewer than six: one more may be added");
  assert.ok(!html.includes('data-f="captions_language"'), "no language of the whole table");
  // none set: what it inherits, English by default
  reset(PLANT);
  assert.ok(/<span class="dim">eng \(from the default\)<\/span>/.test(L.programFormHtml("news")), L.programFormHtml("news"));
});

test("a program's captions offer no file: the From choices are the loader's (GUIDE §4)", () => {
  reset(PLANT);
  const html = L.programFormHtml("news");
  assert.ok(html.includes('data-f="captions_from"'), html);
  assert.ok(!/value="file"/.test(html), "a From choice of a file");
  assert.ok(!html.includes("captions_file"), "a captions file field");
});

test("a file input's subtitle files are sent as its list, each path and language (GUIDE §5)", () => {
  reset(PLANT);
  S.drafts.set(L.ik("f", "subtitles"), JSON.stringify([{ path: "/srv/a.en.srt", language: "eng" }, { path: "/srv/a.es.srt" }]));
  assert.deepEqual(patch().ops, [
    { op: "add", path: "/input/file/f/subtitles", value: [{ path: "/srv/a.en.srt", language: "eng" }, { path: "/srv/a.es.srt" }] },
  ]);
  // a list it has: replaced whole; none left: removed
  reset({ ...PLANT, input: { file: [{ id: "f", path: "/srv/a.ts", subtitles: [{ path: "/srv/a.en.srt" }] }] } });
  S.drafts.set(L.ik("f", "subtitles"), JSON.stringify([{ path: "/srv/b.en.srt", language: "eng" }]));
  assert.deepEqual(patch().ops, [{ op: "replace", path: "/input/file/f/subtitles", value: [{ path: "/srv/b.en.srt", language: "eng" }] }]);
  S.drafts.set(L.ik("f", "subtitles"), "");
  assert.deepEqual(patch().ops, [{ op: "remove", path: "/input/file/f/subtitles" }]);
  // a new file input with its subtitle file
  reset(PLANT);
  assert.equal(L.addInput("file", "g"), null);
  S.drafts.set(L.ik("g", "path"), "/srv/g.mkv");
  S.drafts.set(L.ik("g", "subtitles"), JSON.stringify([{ path: "/srv/g.srt", language: "spa" }]));
  assert.deepEqual(patch().ops, [
    { op: "add", path: "/input/file/g", value: { id: "g", path: "/srv/g.mkv", subtitles: [{ path: "/srv/g.srt", language: "spa" }] } },
  ]);
});

test("the file input's form edits its subtitle files with path fields as its own path's (GUIDE §5)", () => {
  reset({ ...PLANT, input: { file: [{ id: "f", path: "/srv/a.ts", subtitles: [{ path: "/srv/a.en.srt", language: "eng" }] }] } });
  const html = L.inputFormHtml("f");
  // the input's own path, and each subtitle file's: a text field with the path placeholder
  assert.ok(/id="pf-path"[^>]*spellcheck="false"/.test(html), html);
  assert.ok(/data-sub-k="path"[^>]*spellcheck="false"[^>]*value="\/srv\/a.en.srt"/.test(html), html);
  assert.ok(/data-sub-k="language"[^>]*value="eng"/.test(html), html);
  assert.ok(html.includes("data-sub-add"), html);
});

test("a file input's speed (film mode) is a choice in its form and a key of its own (GUIDE §5)", () => {
  reset(PLANT);
  const html = L.inputFormHtml("f");
  assert.ok(/<select id="pf-speed" data-f="speed">/.test(html), html);
  assert.ok(html.includes('value="film"'), html);
  S.drafts.set(L.ik("f", "speed"), "film");
  assert.deepEqual(patch().ops, [{ op: "add", path: "/input/file/f/speed", value: "film" }]);
  // a ratio the file set is offered as it is, and Normal takes the key away
  reset({ ...PLANT, input: { file: [{ id: "f", path: "/srv/a.ts", speed: "24/25" }] } });
  assert.ok(L.inputFormHtml("f").includes('value="24/25" selected'), "the ratio, chosen");
  S.drafts.set(L.ik("f", "speed"), "");
  assert.deepEqual(patch().ops, [{ op: "remove", path: "/input/file/f/speed" }]);
});

const WITH_PLAN = {
  ...PLANT,
  modulator_plan: {
    mode: "apply",
    level_dbmv: 38,
    rf_module: [{ first_rf_channel: 30 }, { first_rf_channel: 40 }, { first_rf_channel: 50, modulation: "64b" }, { first_rf_channel: 60 }],
  },
};

test("a change of the modulator's plan names each RF module by its place from 1 (SPEC §13.5.2)", () => {
  reset(WITH_PLAN);
  L.stagePlan({ level_dbmv: 36, rf: [30, 44, 50, 60], mods: [{ modulation: "256b", channel_plan: "std" }, { modulation: "256b", channel_plan: "std" }, { modulation: "64b", channel_plan: "std" }, { modulation: "256b", channel_plan: "std" }] });
  const { ops } = patch();
  const places = ops.filter((o) => o.path.startsWith("/modulator_plan/rf_module/")).map((o) => Number(o.path.split("/")[3]));
  assert.ok(places.length > 0, JSON.stringify(ops));
  for (const n of places) assert.ok(n >= 1 && n <= 4, `rf_module/${n}: ${JSON.stringify(ops)}`);
  assert.ok(ops.some((o) => o.op === "replace" && o.path === "/modulator_plan/rf_module/2/first_rf_channel" && o.value === 44), JSON.stringify(ops));
  assert.ok(ops.some((o) => o.op === "replace" && o.path === "/modulator_plan/level_dbmv" && o.value === 36), JSON.stringify(ops));
  // module 3 keeps its QAM-64: nothing removes or changes it
  assert.ok(!ops.some((o) => o.path === "/modulator_plan/rf_module/3/modulation"), JSON.stringify(ops));
});

test("an unchanged plan sends nothing for the modulator", () => {
  reset(WITH_PLAN);
  L.stagePlan({ level_dbmv: 38, rf: [30, 40, 50, 60], mods: [{ modulation: "256b", channel_plan: "std" }, { modulation: "256b", channel_plan: "std" }, { modulation: "64b", channel_plan: "std" }, { modulation: "256b", channel_plan: "std" }] });
  assert.deepEqual(patch().ops, []);
});

// GUIDE §4 (raster, aspect: keys of the video table) and §12 (passthrough: true or false on
// the program). Walkthrough 2026-12-08, F9: the program's page could set none of them.
test("a program's raster, aspect and passthrough are sent as the lineup keeps them", () => {
  reset(PLANT);
  S.drafts.set(pk("news", "raster"), "format");
  S.drafts.set(pk("news", "aspect"), "4:3");
  S.drafts.set(pk("news", "passthrough"), "true");
  const { ops } = patch();
  assert.deepEqual(ops, [
    { op: "add", path: "/carrier/1/program/news/passthrough", value: true },
    { op: "add", path: "/carrier/1/program/news/video", value: { raster: "format", aspect: "4:3" } },
  ]);
  reset({ ...PLANT, carrier: [{ ...PLANT.carrier[0], program: [{ ...PLANT.carrier[0].program[0], passthrough: true, video: { format: "480i", aspect: "16:9" } }] }] });
  S.drafts.set(pk("news", "passthrough"), "false");
  S.drafts.set(pk("news", "aspect"), "");
  assert.deepEqual(patch().ops, [
    { op: "replace", path: "/carrier/1/program/news/passthrough", value: false },
    { op: "remove", path: "/carrier/1/program/news/video/aspect" },
  ]);
});
