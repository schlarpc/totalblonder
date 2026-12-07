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
//   higher priority (lower number) in front (§8.4.2); kept inside the area.
// - White text on black, italics and underline as sent. Colors, opacity, borders, fonts and
//   sizes are not decoded by the core, so not drawn.

"use strict";

const TICKS = 90000;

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
    const line = (parent, row, col, spans) => {
      const el = document.createElement("div");
      el.className = "cc-line";
      el.style.top = `${row * cellH}px`;
      el.style.left = `${col * cellW}px`;
      el.style.height = `${cellH}px`;
      el.style.lineHeight = `${cellH}px`;
      el.style.fontSize = `${font}px`;
      for (const sp of spans) {
        const t = document.createElement("span");
        t.textContent = sp.t;
        if (sp.i) t.classList.add("cc-i");
        if (sp.u) t.classList.add("cc-u");
        el.appendChild(t);
      }
      parent.appendChild(el);
    };
    if (sc.kind === "608") {
      const g = document.createElement("div");
      g.className = "cc-window";
      g.style.left = `${area.x}px`;
      g.style.top = `${area.y}px`;
      g.style.width = `${area.w}px`;
      g.style.height = `${area.h}px`;
      for (const r of sc.rows) line(g, r.row - 1, r.col, r.spans);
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
      for (const r of w.lines) line(g, r.row, r.col, r.spans);
      box.appendChild(g);
    }
  }
}
