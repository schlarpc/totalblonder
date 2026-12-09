// Formatting.

export const esc = (s) => String(s ?? '').replace(/[&<>"']/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
export const mbps = (bps, d = 2) => (bps == null ? '—' : (bps / 1e6).toFixed(d));
export const pct = (x, d = 0) => (x == null ? '—' : `${(x * 100).toFixed(d)} %`);
export const clock = (ms) => {
  const t = new Date(ms);
  const p = (n) => String(n).padStart(2, '0');
  return `${p(t.getHours())}:${p(t.getMinutes())}:${p(t.getSeconds())}`;
};
/** A time in UTC, ISO 8601, for a timestamp's hover (`2026-12-08T23:35:39Z`). */
export const iso = (ms) => new Date(ms).toISOString().replace(/\.\d{3}Z$/, 'Z');
/**
 * A state word as every page shows it (owner, 2026-12-08: "'delivering' now looks very silly
 * next to BOLD AND COLOR TAGGED 'away'"): every state in the same weight and size; a fault
 * (`level` `warn` or `bad`) in its color with its lamp, a normal state plain.
 */
export const stateWord = (word, level = '') => (level
  ? `<span class="is-${level}"><span class="sq ${level === 'bad' ? 'r' : 'a'}" aria-hidden="true"></span>${esc(word)}</span>`
  : esc(word));
export const duration = (s) => {
  if (s == null) return '—';
  if (s < 120) return `${s} s`;
  if (s < 7200) return `${Math.round(s / 60)} min`;
  if (s < 172800) return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
  return `${Math.floor(s / 86400)} d ${Math.floor((s % 86400) / 3600)} h`;
};
/**
 * A program's captions as sent (the live document's `captions`, its language, and the
 * setting): the source in a word, "none" when captions are set and none are sent, or "off".
 */
export const captionsWord = (p) => {
  const lang = p.captions_language ? ` (${p.captions_language})` : '';
  switch (p.captions) {
    case 'input': return `input${lang}`;
    case 'input_subtitles': return `subtitles${lang}`;
    case 'file': return `file${lang}`;
    default: return p.captions_from === 'off' ? 'off' : 'none';
  }
};
