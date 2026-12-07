// Formatting.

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
