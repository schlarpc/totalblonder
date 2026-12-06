// Formatting and the LED ladders.

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
export const mbps = (bps, d = 2) => (bps == null ? '—' : (bps / 1e6).toFixed(d));
export const pct = (x, d = 0) => (x == null ? '—' : `${(x * 100).toFixed(d)} %`);
export const clock = (ms) => {
  const t = new Date(ms);
  const p = (n) => String(n).padStart(2, '0');
  return `${p(t.getHours())}:${p(t.getMinutes())}:${p(t.getSeconds())}`;
};
export const duration = (s) => {
  if (s == null) return '—';
  if (s < 120) return `${s} s`;
  if (s < 7200) return `${Math.round(s / 60)} min`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`;
};
export const reducedMotion = () => matchMedia('(prefers-reduced-motion: reduce)').matches;

/** Makes `n` segments in `el`, segment `mark` (if any) marked; returns them. */
export function ladder(el, n, mark) {
  el.textContent = '';
  const segs = [];
  for (let i = 0; i < n; i++) {
    const s = document.createElement('i');
    if (mark != null && i === mark) s.classList.add('mark');
    el.appendChild(s);
    segs.push(s);
  }
  return segs;
}

/** Lights the first `frac` of `segs`; `cls(i, n)` gives each lit segment's color class. */
export function light(segs, frac, cls) {
  const lit = frac == null ? 0 : Math.round(Math.max(0, Math.min(1, frac)) * segs.length);
  segs.forEach((s, i) => {
    s.classList.toggle('on', i < lit);
    if (cls) {
      s.classList.remove('z-ok', 'z-warn', 'z-bad');
      s.classList.add(cls(i, segs.length));
    }
  });
}

/** Green, then amber from 80 %, red from `bad` (85 % by default: a tick is late there). */
export const zone = (bad = 0.85) => (i, n) => (i / n >= bad ? 'z-bad' : i / n >= 0.8 ? 'z-warn' : 'z-ok');

/** Moves a mark to segment `k` (or none). */
export function mark(segs, k) {
  segs.forEach((s, i) => s.classList.toggle('mark', i === k));
}
