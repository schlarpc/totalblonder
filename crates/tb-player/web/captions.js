// Closed captions over the picture. The worker sends each change of the chosen service's
// screen (the core decodes every CEA-608 channel and CEA-708 service with tb-captions) with
// the PTS of the picture that made it; the page shows it once the frame on screen has reached
// that time, so the captions follow the picture shown, not the time they arrived.
//
// Where the text goes (the screen's JSON is the core's, crates/tb-player/src/captions.rs):
// - The caption area is the safe-title area, the middle 80 % of the picture (CTA-708-E §8.2
//   by SMPTE RP 218; CTA-608-E places its 15 rows of 32 columns inside it).
// - CEA-608: row 1 to 15, column 0 to 31 of that grid.
// - CEA-708: each visible window at its anchor (§8.4.3 to §8.4.5): the anchor point (0 to 8,
//   Figure 13) placed at (ah, av) of the 210 by 75 grid (160 by 75 on a 4:3 picture, §8.2),
//   or at ah %, av % of the area with relative positioning; rows by columns of cells (§8.4.6),
//   a cell 1/15 of the area's height and 1/42 (16:9) or 1/32 (4:3) of its width; a window of
//   higher priority (lower number) in front (§8.4.2); kept inside the area. A window left
//   justified has each row at its columns; centered, right or full justified, each row's text
//   aligned so within the window (§8.4.9.1).
//
// How it is drawn: every span with its colors and opacities (solid, flash, translucent at
// half, transparent; CTA-708-E §8.10.5.10, CTA-608-E's semi-transparent background as
// translucent), italics, underline in the text's color (47 CFR 79.101(h)(2)), the edge type
// in the edge color (§8.5.8.2, Figure 19's conventions), the font style as a CSS family
// (§8.5.3: 1 monospaced serif, 2 proportional serif, 3 monospaced sans, 4 proportional sans,
// 5 casual, 6 cursive, 7 small capitals; 0 the default, monospaced), the pen size (SMALL and
// LARGE 32/42 and 42/32 of STANDARD, §8.5.1.2), sub- and superscript; text tag 15 ("not to be
// displayed", §8.5.9) is not drawn. A window has its fill color and opacity and its border
// (raised, depressed, uniform, shadow left or right, in the border color with the fill's
// opacity, §8.4.11). Flashing text and fills blink once a second, half on and half off
// (79.101(h)(2): "at least once per second"; CTA-708-E's FLASH alternates "transparency and
// opacity"); under prefers-reduced-motion they stay on (player.css). Not drawn: the display
// effects fade and wipe (snapped, as §9.9.6 allows), smooth scrolling.

"use strict";

const TICKS = 90000;

// CTA-708-E §8.5.3 font styles as CSS families
const FONTS = [
  null,
  '"Courier New", Courier, "Nimbus Mono PS", monospace',
  '"Times New Roman", Times, "Nimbus Roman", serif',
  '"DejaVu Sans Mono", "Lucida Console", Menlo, monospace',
  'Arial, Helvetica, "Liberation Sans", sans-serif',
  '"Comic Sans MS", "Comic Neue", fantasy',
  '"Monotype Corsiva", "URW Chancery L", "Apple Chancery", cursive',
  'Arial, Helvetica, "Liberation Sans", sans-serif',
];
// SMALL, STANDARD, LARGE (§8.5.1.2)
const SIZES = [32 / 42, 1, 42 / 32];
// SOLID, FLASH, TRANSLUCENT, TRANSPARENT
const ALPHA = [1, 1, 0.5, 0];

// "#rrggbb" with an opacity code as a CSS color
function rgba(hex, opacity) {
  const n = parseInt(hex.slice(1), 16);
  return `rgba(${(n >> 16) & 255},${(n >> 8) & 255},${n & 255},${ALPHA[opacity] ?? 1})`;
}

// the text-shadow of an edge type (§8.5.8.2) in color c
function edge(type, c) {
  const d = "0.06em";
  switch (type) {
    case 1: return `-${d} -${d} 0 ${c}`;                         // raised
    case 2: return `${d} ${d} 0 ${c}`;                           // depressed
    case 3: return [`-${d} 0`, `${d} 0`, `0 -${d}`, `0 ${d}`,
      `-${d} -${d}`, `${d} -${d}`, `-${d} ${d}`, `${d} ${d}`]
      .map((o) => `${o} 0 ${c}`).join(",");                     // uniform
    case 4: return `-0.1em 0.1em 0 ${c}`;                       // left drop shadow
    case 5: return `0.1em 0.1em 0 ${c}`;                        // right drop shadow
    default: return "";
  }
}

// a span element of the screen's JSON
function span(sp) {
  const t = document.createElement("span");
  t.textContent = sp.t;
  if (sp.i) t.classList.add("cc-i");
  if (sp.u) t.classList.add("cc-u");
  const s = t.style;
  const fo = sp.fo ?? 0, bo = sp.bo ?? 0;
  if (sp.fg) s.color = rgba(sp.fg, fo);
  if (sp.bg) s.backgroundColor = rgba(sp.bg, bo);
  if (fo === 1) t.classList.add("cc-flash");
  if (bo === 1) t.classList.add("cc-flash-bg");
  // the edge has the foreground's opacity (§8.10.5.10)
  if (sp.edge) s.textShadow = edge(sp.edge, rgba(sp.ec ?? "#000000", fo));
  if (sp.font && FONTS[sp.font]) s.fontFamily = FONTS[sp.font];
  if (sp.font === 7) s.fontVariant = "small-caps";
  if (sp.size !== undefined && sp.size !== 1) s.fontSize = `${SIZES[sp.size] ?? 1}em`;
  if (sp.off === 0) s.verticalAlign = "sub";
  if (sp.off === 2) s.verticalAlign = "super";
  if (sp.tag === 15) s.visibility = "hidden";
  return t;
}

export class Captions {
  constructor(box) {
    this.box = box;          // the overlay, a sibling of the canvas
    this.queue = [];         // {pts, screen} in arrival (display) order
    this.generation = -1;
    this.screen = null;      // what is drawn
    this.dar = 16 / 9;
  }

  // a change from the worker
  update(m) {
    if (m.generation < this.generation) return;
    if (m.generation > this.generation) {
      // a new choice: what was queued for the one before is not shown
      this.generation = m.generation;
      this.queue = [];
    }
    if (m.pts < 0) this.show(m.screen);
    else this.queue.push({ pts: m.pts, screen: m.screen });
    // (a page that does not show frames keeps the last few)
    if (this.queue.length > 300) this.queue.splice(0, this.queue.length - 300);
  }

  // the frame shown now has time `pts`: what is due is drawn
  at(pts) {
    let due = null;
    while (this.queue.length) {
      const d = this.queue[0].pts - pts;
      // (more than 10 s ahead or behind: from before a jump of the timestamps)
      if (d > 0.5 && d < 10 * TICKS) break;
      due = this.queue.shift().screen;
    }
    if (due) this.show(due);
  }

  clear() {
    this.queue = [];
    this.generation = -1;
    this.show(null);
  }

  show(screen) {
    this.screen = screen;
    this.draw();
  }

  // the overlay over the canvas, at its size and place; then the text
  place(canvas, dar) {
    this.dar = dar || this.dar;
    const c = canvas.getBoundingClientRect();
    const p = this.box.offsetParent?.getBoundingClientRect() ?? { left: 0, top: 0 };
    const s = this.box.style;
    const set = (k, v) => {
      if (s[k] !== v) s[k] = v;
    };
    set("left", `${c.left - p.left}px`);
    set("top", `${c.top - p.top}px`);
    set("width", `${c.width}px`);
    set("height", `${c.height}px`);
    const size = `${c.width}x${c.height}`;
    if (size !== this.size) {
      this.size = size;
      this.draw();
    }
  }

  draw() {
    const box = this.box;
    box.replaceChildren();
    const sc = this.screen;
    if (!sc || (sc.kind !== "608" && sc.kind !== "708")) return;
    const W = box.clientWidth, H = box.clientHeight;
    if (!W || !H) return;
    const area = { x: W * 0.1, y: H * 0.1, w: W * 0.8, h: H * 0.8 };
    const wide = this.dar > 1.5;
    const cellH = area.h / 15;
    const cellW = sc.kind === "608" ? area.w / 32 : area.w / (wide ? 42 : 32);
    const font = Math.min(cellH * 0.85, cellW / 0.6);
    // each character as wide as its cell, so that a row ends where its last column does
    // (a monospaced character is about 0.6 em)
    const spacing = `${Math.max(0, cellW - font * 0.6)}px`;
    // a row: at its column (left justified), or aligned across the window's width
    const line = (parent, row, col, spans, justify, width) => {
      const el = document.createElement("div");
      el.className = "cc-line";
      el.style.top = `${row * cellH}px`;
      el.style.height = `${cellH}px`;
      el.style.lineHeight = `${cellH}px`;
      el.style.fontSize = `${font}px`;
      el.style.letterSpacing = spacing;
      if (!justify) {
        el.style.left = `${col * cellW}px`;
      } else {
        el.style.left = "0px";
        el.style.width = `${width}px`;
        el.classList.add(["", "cc-right", "cc-center", "cc-full"][justify]);
      }
      for (const sp of spans) el.appendChild(span(sp));
      parent.appendChild(el);
    };
    if (sc.kind === "608") {
      const g = document.createElement("div");
      g.className = "cc-window";
      g.style.left = `${area.x}px`;
      g.style.top = `${area.y}px`;
      g.style.width = `${area.w}px`;
      g.style.height = `${area.h}px`;
      for (const r of sc.rows) line(g, r.row - 1, r.col, r.spans, 0, 0);
      box.appendChild(g);
      return;
    }
    for (const w of sc.windows) {
      const ww = w.cols * cellW, wh = w.rows * cellH;
      const ax = w.relative ? (w.ah / 100) * area.w : (w.ah / (wide ? 209 : 159)) * area.w;
      const ay = w.relative ? (w.av / 100) * area.h : (w.av / 74) * area.h;
      const fx = [0, 0.5, 1][w.anchor % 3], fy = [0, 0.5, 1][Math.floor(w.anchor / 3)] ?? 1;
      const left = Math.max(0, Math.min(area.w - ww, ax - fx * ww));
      const top = Math.max(0, Math.min(area.h - wh, ay - fy * wh));
      const g = document.createElement("div");
      g.className = "cc-window";
      g.style.left = `${area.x + left}px`;
      g.style.top = `${area.y + top}px`;
      g.style.width = `${ww}px`;
      g.style.height = `${wh}px`;
      g.style.zIndex = String(8 - w.priority);
      const fo = w.fo ?? 3;
      if (w.fill) g.style.backgroundColor = rgba(w.fill, fo);
      if (fo === 1) g.classList.add("cc-flash-bg");
      const bc = rgba(w.bc ?? "#000000", fo);
      const bw = `${Math.max(1, cellH * 0.08)}px`;
      switch (w.border) {
        case 1: g.style.border = `${bw} outset ${bc}`; break;
        case 2: g.style.border = `${bw} inset ${bc}`; break;
        case 3: g.style.border = `${bw} solid ${bc}`; break;
        case 4: g.style.boxShadow = `-${bw} ${bw} 0 ${bc}`; break;
        case 5: g.style.boxShadow = `${bw} ${bw} 0 ${bc}`; break;
      }
      for (const r of w.lines) line(g, r.row, r.col, r.spans, w.justify ?? 0, ww);
      box.appendChild(g);
    }
  }
}
