// Help beside a field (owner's walkthrough, 2026-12-08: the help column was longer than the
// form it stood beside, and one entry covered two fields). A small "?" after a field's label;
// pressed, its entry is what the box's help column shows, in place of the box's short intro;
// pressed again, or another "?", and the column follows. The entry chosen stays across the
// redraws of the page (a field's change redraws its form).

import { esc } from './fmt.js';

/** Each entry: its title and its text (HTML). Literal and short; what the field does, not how
 * the server does it. */
export const HELP = {
  // a program
  virtual_channel: ['Virtual channel', '<p>The number viewers tune, as major.minor: 20.1.</p>'],
  short_name: ['Short name', '<p>Up to 7 characters. Receivers show it in the guide.</p>'],
  long_name: ['Long name', '<p>The full name, for the receivers that show one.</p>'],
  number: ['Program number', '<p>The program’s place on its carrier, 1 to 6. Chosen when the program is added.</p>'],
  source_id: ['Source id', '<p>The guide’s number for this channel, one per program on the plant. Chosen when the program is added.</p>'],
  carrier: ['Carrier', '<p>The carrier the program is sent on. A move takes the program off the air for a moment; Review says what viewers see.</p>'],
  format: ['Format', '<p>The picture’s lines and frame rate. Empty: the carrier’s format, else the plant’s default.</p>'],
  codec: ['Codec', '<p>H.264 needs about half the rate of MPEG-2; some older TVs cannot show it.</p>'],
  max_kbps: ['Max rate', '<p>The most the program’s video gets, in Mb/s.</p>'],
  min_kbps: ['Floor rate', '<p>The least the program’s video gets when its carrier is busy, in Mb/s. Used only with the statmux on.</p>'],
  weight: ['Weight', '<p>The program’s share of what is left on its carrier after every floor rate, against the other programs there: a weight of 2 gets twice what 1 gets. Used only with the statmux on.</p>'],
  raster: ['Raster', '<p>Input: the picture keeps the input’s size. Format: it is scaled to the format’s size.</p>'],
  aspect: ['Aspect', '<p>Input: the picture keeps the input’s shape. 4:3 or 16:9: bars are added to make that shape.</p>'],
  passthrough: ['Passthrough', '<p>On: the input’s video and audio go out as they come, not coded again, while they fit the format and the rate. Off: always coded here.</p>'],
  live_input: ['Live input', '<p>The input the program shows. Add inputs on the <a href="#inputs">Inputs</a> page.</p>'],
  standby_input: ['Standby input', '<p>What the program shows while its live input is away: another input, or the slate (a still picture).</p>'],
  captions_from: ['Captions', '<p>Automatic: the input’s captions, else its subtitles. Input captions, Input subtitles: that one only. File: a captions file. None: no captions.</p>'],
  captions_file: ['Captions file', '<p>An SRT, WebVTT, SCC or MCC file.</p>'],
  captions_language: ['Captions language', '<p>Three letters, as <code>eng</code> or <code>spa</code>. Receivers list the captions by it.</p>'],
  audio: ['Audio', '<p>Up to three tracks, each taken from the input by its language. As input: the input’s main sound, in its own layout.</p>'],
  // every input
  decode: ['Decode', '<p>GPU: inputs are decoded on the card; an input the card has no room for is decoded in software. CPU: every input is decoded in software.</p>'],
  clock: ['Clock', '<p>Follow: each input’s time follows the sender’s clock, by an estimate. Lock: each input’s pictures are locked to the output’s frames, and its sound to them. Lock is new: try it before you rely on it.</p>'],
  srt_buffer_ms: ['SRT receive buffer', '<p>How long every SRT input waits for lost packets to be sent again (SRT calls it latency). More rides out a worse link; the picture is that much later. A sender may ask for more.</p>'],
  // an input
  bind: ['Address', '<p>The address and port to listen on, as <code>0.0.0.0:5004</code>, or a multicast group and port.</p>'],
  sender: ['Sender', '<p>Takes datagrams from this address only. Empty: from any.</p>'],
  app: ['Application', '<p>The RTMP application the sender publishes to.</p>'],
  url: ['URL', '<p>The HLS playlist: a multivariant or a media playlist.</p>'],
  max_variant_kbps: ['Max variant', '<p>The highest variant to take, by its rate. Empty: the highest there is.</p>'],
  path: ['Path', '<p>An MPEG-TS, Matroska or MP4 file, played in a loop.</p>'],
  publish_rtmp: ['Publish URL', '<p>Set the sender to publish to this URL. In OBS, Server is the URL up to the application, and Stream Key is the rest.</p>'],
  publish_srt: ['Publish URL', '<p>Set the sender to call this URL (caller mode). It carries the stream id and the passphrase. One sender at a time: a new one replaces the one before.</p>'],
  key: ['Key', '<p>New key makes another one at once. A sender still using the old key is disconnected.</p>'],
  // a carrier
  carrier_id: ['Carrier', '<p>Carrier N is the modulator’s slot N, 1 to 16. Chosen when the carrier is added.</p>'],
  tsid: ['TSID', '<p>The carrier’s transport stream id, by which receivers tell carriers apart; one per carrier on the plant. Empty: 256 plus the carrier’s number.</p>'],
  destination: ['Destination', '<p>Where the carrier’s stream is sent: <code>udp://GROUP:PORT</code> or <code>rtp://GROUP:PORT</code>. The modulator takes carrier N in slot N from its multicast group: the supervisor writes the group into the slot. The suggested <code>udp://239.10.0.N:5000</code> is right for the modulator.</p>'],
  // the modulator
  level_dbmv: ['Output level', '<p>The RF level of every carrier, in dBmV, 28 to 41.</p>'],
  first_rf_channel: ['First RF channel', '<p>The cable channel number of the module’s first slot. Its four slots take that channel and the next three.</p>'],
  modulation: ['Modulation', '<p>QAM-256: about 38.8 Mb/s per carrier, the usual. QAM-64: about 26.97 Mb/s, more robust on a poor cable.</p>'],
  channel_plan: ['Channel plan', '<p>The US cable frequency plan the channel numbers map to. STD: the standard plan, what most TVs scan. HRC and IRC: older plans, offset in frequency; use them only if the receivers expect them.</p>'],
  sup_mode: ['Mode', '<p>Report: the supervisor reads the box and compares it with the plan, and raises drift alarms, but writes nothing. Use it to bring up a box whose settings you do not know. Apply: it writes what differs.</p>'],
  pause: ['Pause for box admin', '<p>Stops the supervisor’s reads and writes for 30 minutes, so a person can use the box’s own web page: the box allows one admin session, and the supervisor’s logins would log that person out. It resumes by itself.</p>'],
};

/** The key whose entry is shown, wherever its "?" is (null: each box's intro). */
let current = null;

/** The "?" after a field's label (empty when the field has no entry). */
export function q(key) {
  const e = HELP[key];
  if (!e) return '';
  return `<button type="button" class="hq" data-help="${esc(key)}" aria-label="Help: ${esc(e[0])}" aria-expanded="false">?</button>`;
}

/** A box's help column: its intro, and the entry chosen in its place. */
export function aside(intro) {
  return `<aside class="help" aria-label="Help"><div class="help-intro">${intro}</div><div class="help-entry" aria-live="polite" hidden></div></aside>`;
}

/** Shows, in each help column under `root`, the chosen entry where its "?" is in that box. */
export function refresh(root = document) {
  for (const a of root.querySelectorAll('aside.help')) {
    const scope = a.closest('.form') ?? a.parentElement;
    const btn = current ? scope.querySelector(`.hq[data-help="${current}"]`) : null;
    for (const b of scope.querySelectorAll('.hq')) {
      const on = b === btn;
      if (b.getAttribute('aria-expanded') !== String(on)) b.setAttribute('aria-expanded', String(on));
    }
    const intro = a.querySelector('.help-intro');
    const entry = a.querySelector('.help-entry');
    if (!intro || !entry) continue;
    intro.hidden = !!btn;
    entry.hidden = !btn;
    const html = btn ? `<h4>${esc(HELP[current][0])}</h4>${HELP[current][1]}` : '';
    if (entry.innerHTML !== html) entry.innerHTML = html;
  }
}

/** A "?" pressed: its entry, or the intro again. */
export function bind() {
  document.addEventListener('click', (e) => {
    const b = e.target.closest?.('.hq');
    if (!b) return;
    e.preventDefault();
    current = current === b.dataset.help ? null : b.dataset.help;
    refresh();
  });
}

/** For the tests: the entry chosen. */
export const chosen = () => current;
