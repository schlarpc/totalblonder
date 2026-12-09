// Help beside a field (owner's walkthrough, 2026-12-08: the help column was longer than the
// form it stood beside, and one entry covered two fields). A small "?" after a field's label;
// pressed, its entry is what the box's help column shows, in place of the box's short intro;
// pressed again, or another "?", and the column follows. The entry chosen stays across the
// redraws of the page (a field's change redraws its form).

import { esc } from './fmt.js';

/** A select's options, one to a line (owner, 2026-12-08: "use line breaks when describing
 * multiple options in a select field"). */
const opts = (list) => `<dl class="opts">${list.map(([o, d]) => `<dt>${o}</dt><dd>${d}</dd>`).join('')}</dl>`;
/** Where a program's empty field takes its value (the Defaults box is on the Line-up page). */
const DEFAULTS = '<a href="#lineup">Line-up › Defaults</a>';
const NOT_SET = `<p>Not set: uses the carrier’s setting, or the default (${DEFAULTS}).</p>`;
const NOT_SET_CARRIER = `<p>Not set: uses the default (${DEFAULTS}).</p>`;
const FORMATS = opts([
  ['1080i', '1920×1080 interlaced, 29.97 fps'],
  ['1080p', '1920×1080 progressive, 29.97 fps'],
  ['720p', '1280×720 progressive, 59.94 fps'],
  ['480i', '720×480 interlaced, 29.97 fps (SD)'],
]);
const STANDBY = '<p>What the channel shows while its live input is down: another input, or the slate (a still picture).</p>';

/** Each entry: its title and its text (HTML). Plain and short: what the field does, in the
 * words of a cable or IT admin page, not how the server does it. A key `scope.field` is the
 * field's entry in that scope (`carrier.format` on a carrier's page, `defaults.format` in the
 * Defaults box); the field's own entry elsewhere. */
export const HELP = {
  // a program
  virtual_channel: ['Virtual channel', '<p>The channel number viewers tune, as major.minor, for example 20.1.</p>'],
  short_name: ['Short name', '<p>The channel name in the TV guide and on the channel banner. Up to 7 characters.</p>'],
  long_name: ['Long name', '<p>The full channel name. Some TVs show it in the guide.</p>'],
  number: ['Program number', '<p>The program’s number on its carrier, 1 to 6. Set when the program is added.</p>'],
  source_id: ['Source ID', '<p>The number the program guide uses for this channel. Must be unique across all channels. Set when the program is added.</p>'],
  carrier: ['Carrier', '<p>The carrier this channel is sent on. Moving a channel to another carrier takes it off the air for a moment; Review shows the effect before you apply.</p>'],
  format: ['Format', `<p>The output resolution and frame rate.</p>${FORMATS}${NOT_SET}`],
  codec: ['Codec', `${opts([
    ['MPEG-2', 'Plays on every cable TV and set-top box.'],
    ['H.264', 'About half the bitrate of MPEG-2 for the same quality. Some older TVs cannot play it.'],
  ])}${NOT_SET}`],
  max_kbps: ['Maximum bitrate', `<p>The highest video bitrate for this channel, in Mb/s.</p>${NOT_SET}`],
  min_kbps: ['Minimum bitrate', '<p>The lowest video bitrate this channel gets when its carrier is full, in Mb/s. Used only when the statmux is on.</p><p>Not set: a quarter of the maximum bitrate, and at least 1 Mb/s.</p>'],
  weight: ['Weight', '<p>This channel’s share of its carrier’s bitrate, between its minimum and maximum bitrate, compared with the other channels on the carrier. A channel with weight 2 gets about twice the bitrate of one with weight 1 for the same picture. Used only when the statmux is on.</p><p>Not set: 1.</p>'],
  raster: ['Raster', `<p>The picture size.</p>${opts([
    ['Input', 'Keeps the input’s picture size when cable allows it, so the picture is not scaled.'],
    ['Format', 'Always scales to the format’s standard size, for example 704×480 at 480i.'],
  ])}`],
  aspect: ['Aspect', `<p>The picture shape at 480i.</p>${opts([
    ['Input', 'Keeps the input’s shape, 4:3 or 16:9.'],
    ['4:3', 'Always 4:3. A 16:9 input is letterboxed.'],
    ['16:9', 'Always 16:9. A 4:3 input is pillarboxed.'],
  ])}`],
  passthrough: ['Passthrough', opts([
    ['On', 'Sends the input’s video and audio without re-encoding, when they fit the format and the maximum bitrate.'],
    ['Off', 'Always re-encodes.'],
  ])],
  live_input: ['Live input', '<p>The input this channel shows. Add inputs on the <a href="#inputs">Inputs</a> page.</p>'],
  standby_input: ['Standby input', `${STANDBY}${NOT_SET}`],
  captions_from: ['Captions', opts([
    ['Automatic', 'The input’s closed captions; if it has none, its subtitles.'],
    ['Input captions', 'The input’s closed captions only.'],
    ['Input subtitles', 'The input’s subtitles only, sent as captions. A file input’s subtitle files are its subtitles: add them on the <a href="#inputs">Inputs</a> page.'],
    ['None', 'No captions.'],
  ])],
  captions_services: ['Caption services', '<p>One to six caption services, each in a language: a three-letter code, for example <code>eng</code> or <code>spa</code>. Each uses the input’s subtitle track in its language, or the track number in Track. The first goes out on CC1, the second on CC3, the others on digital captions only. TVs list them by language.</p><p>Not set: one, <code>eng</code>.</p>'],
  audio: ['Audio', '<p>Up to three audio tracks, each picked from the input by language. As input: the input’s main audio, in its own channel layout.</p>'],
  // a carrier's page: what its programs use when they do not set it
  'carrier.format': ['Format', `<p>The output resolution and frame rate of the carrier’s programs that do not set their own.</p>${FORMATS}${NOT_SET_CARRIER}`],
  'carrier.max_kbps': ['Maximum bitrate', `<p>The highest video bitrate of the carrier’s programs that do not set their own, in Mb/s.</p>${NOT_SET_CARRIER}`],
  'carrier.standby_input': ['Standby input', `${STANDBY}<p>For the carrier’s programs that do not set their own.</p>${NOT_SET_CARRIER}`],
  // the Defaults box: what a program uses when neither it nor its carrier sets it
  'defaults.format': ['Format', `<p>The output resolution and frame rate of programs that do not set their own and whose carrier does not.</p>${FORMATS}<p>Not set: 480i.</p>`],
  'defaults.max_kbps': ['Maximum bitrate', '<p>The highest video bitrate of programs that do not set their own and whose carrier does not, in Mb/s.</p><p>Not set: 4 Mb/s at 480i, 10 Mb/s at 720p, 15 Mb/s at 1080i and 1080p.</p>'],
  'defaults.standby_input': ['Standby input', `${STANDBY}<p>For programs that do not set their own and whose carrier does not.</p><p>Not set: the slate.</p>`],
  // every input
  decode: ['Decode', opts([
    ['GPU', 'Inputs are decoded on the GPU. When the GPU is full, the extra inputs are decoded on the CPU.'],
    ['CPU', 'Every input is decoded on the CPU.'],
  ])],
  clock: ['Clock', opts([
    ['Follow', 'Each input runs on the sender’s clock.'],
    ['Lock', 'Each input’s video and audio are locked to the output’s frame timing. New: test it before you rely on it.'],
  ])],
  srt_buffer_ms: ['SRT latency', '<p>How long SRT inputs wait for lost packets to be sent again, in milliseconds. A higher value copes with a worse network link but adds that much delay.</p><p>If the sender sets a higher latency, the higher value is used.</p>'],
  // an input
  bind: ['Address', '<p>The IP address and port to listen on, for example <code>0.0.0.0:5004</code>, or a multicast group and port.</p>'],
  sender: ['Sender', '<p>Accepts packets from this source address only. Empty: from any address.</p>'],
  app: ['Application', '<p>The RTMP application name the encoder publishes to: the part of the URL after the port.</p>'],
  url: ['URL', '<p>The HLS playlist URL: a master playlist or a media playlist.</p>'],
  max_variant_kbps: ['Max variant bitrate', '<p>The highest-bitrate variant to use from a master playlist, in Mb/s. Empty: the highest available.</p>'],
  path: ['Path', '<p>MPEG-TS, MKV/WebM or MP4/MOV, played in a loop.</p>'],
  speed: ['Speed', '<p>Film plays a 25 frames/s file made from film at its true speed, 23.976 frames/s: about 4 % slower. The picture then moves smoothly. The sound is slowed with it and keeps its pitch. Subtitles move with it. For an HLS input, the playlist’s schedule and guide stretch with it; this works only for a VOD playlist.</p><p>Use it only for film. Video shot at 25 frames/s plays too slowly. Normal: the input plays at its own speed.</p>'],
  subtitles: ['Subtitles', '<p>SRT, WebVTT, ASS, SCC or MCC files made for this file, each with its language. Channels with this input live use them as the input’s first subtitle tracks. Their times must match this file.</p>'],
  publish_rtmp: ['Publish URL', '<p>Set the encoder to publish to this URL. In OBS, Server is the URL up to the application name, and Stream Key is the rest.</p>'],
  publish_srt: ['Publish URL', '<p>Set the encoder to connect to this URL in caller mode. It includes the stream ID and the passphrase. One sender at a time: a new connection replaces the current one.</p>'],
  key: ['Stream key', '<p>New key replaces the key at once. An encoder still using the old key is disconnected.</p>'],
  // a carrier
  carrier_id: ['Carrier', '<p>Carrier N is sent on modulator slot N, 1 to 16. Set when the carrier is added.</p>'],
  rf_channel: ['RF', '<p>The cable channel the carrier is on, from the modulator plan (<a href="#modulator">Modulator</a> page).</p>'],
  tsid: ['TSID', '<p>Transport stream ID: identifies the carrier’s stream to receivers. Must be unique for each carrier.</p><p>Not set: 256 plus the carrier number, shown in gray. The default is fine unless another headend on the same cable uses it.</p>'],
  destination: ['Destination', '<p>Where the carrier’s stream is sent: <code>udp://GROUP:PORT</code> or <code>rtp://GROUP:PORT</code>.</p><p>Carrier N reaches the modulator’s slot N on this multicast group, and the supervisor sets the slot to it. The suggested <code>udp://239.10.0.N:5000</code> is the usual choice.</p>'],
  port: ['Port', '<p>The modulator data port the carrier’s stream goes to: GIGE1 for carriers 1 to 8, GIGE2 for 9 to 16. Set by the carrier number.</p>'],
  // the modulator
  level_dbmv: ['Output level', '<p>The RF output level of every carrier, in dBmV, 28 to 41.</p>'],
  first_rf_channel: ['First RF channel', '<p>The cable channel number of the module’s first slot. Its four slots use that channel and the next three.</p>'],
  modulation: ['Modulation', opts([
    ['QAM-256', 'About 38.8 Mb/s per carrier. The usual choice.'],
    ['QAM-64', 'About 27 Mb/s per carrier. More robust on poor cable.'],
  ])],
  channel_plan: ['Channel plan', `<p>The US cable frequency plan the channel numbers use.</p>${opts([
    ['STD', 'Standard. What most TVs scan.'],
    ['HRC', 'Harmonically related carriers: an older plan with shifted frequencies. Use it only if your receivers expect it.'],
    ['IRC', 'Incrementally related carriers: an older plan with shifted frequencies. Use it only if your receivers expect it.'],
  ])}`],
  pause: ['Pause for box admin', '<p>Stops the supervisor from writing to the modulator and from logging in as its admin for 30 minutes, so you can use the modulator’s own web page as admin: it allows one admin login at a time. The supervisor goes on reading the modulator as Guest (without a Guest account it stops reading too). To only look at the modulator, log in there as Guest: no pause is needed. The supervisor resumes on its own.</p>'],
};

/** The entry of field `f` in `scope` (`carrier`, `defaults`): its own there, else the field's. */
export const helpKey = (scope, f) => (HELP[`${scope}.${f}`] ? `${scope}.${f}` : f);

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
    // (the box it stands in: a table's "?" above the box's form, as on Carriers, too)
    const scope = a.closest('.box') ?? a.closest('.form') ?? a.parentElement;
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
