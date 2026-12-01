# User guide

This guide explains how to set up and run totalblonder. It covers building, the configuration
file, every input type, channels and audio, the program guide, the modulator, monitoring and
the NixOS module.

The configuration reference is
[`crates/totalblonder/totalblonder.example.toml`](../crates/totalblonder/totalblonder.example.toml).
It lists every key with its default. The design behind each feature is in [`SPEC.md`](SPEC.md).

## Contents

1. [What you need](#1-what-you-need)
2. [Build and run](#2-build-and-run)
3. [How a configuration is organized](#3-how-a-configuration-is-organized)
4. [Channels: carriers, programs and services](#4-channels-carriers-programs-and-services)
5. [Inputs](#5-inputs)
6. [Audio](#6-audio)
7. [The program guide](#7-the-program-guide)
8. [Bit rate: the statmux](#8-bit-rate-the-statmux)
9. [The modulator](#9-the-modulator)
10. [Monitoring](#10-monitoring)
11. [NixOS](#11-nixos)
12. [Passthrough](#12-passthrough)
13. [Experiments (not for production)](#13-experiments-not-for-production)

## 1. What you need

- **A modulator that takes MPEG transport streams over IP.** totalblonder was built for the
  Blonder Tongue EQAM-420B in MPTS mode. Its output is a standard constant-rate multi-program
  transport stream (MPTS) per carrier, over UDP or RTP. Other IP-to-QAM modulators that pass
  an MPTS through unchanged should work, but only the EQAM-420B has been tested, and only it
  has a supervisor (§9).
- **A GPU for video encoding.** An NVIDIA card with CUDA, or an AMD card with HIP. The server
  encodes MPEG-2 video on the GPU. Decoding of live inputs uses the card too when it can.
  Without a GPU, the server runs only on the reference kernels (`video.device = "ref"`), which
  are for tests and are too slow for real time.
- **Linux with user namespaces**, for the decoder sandbox (§5.1).
- **Nix with flakes**, to build.
- **Cable-ready TVs** on the modulator's RF output. They tune the channels as two-part numbers
  (for example 20.1) with names and a guide.

## 2. Build and run

```sh
nix build .#totalblonder .#tb-avworker .#tb-encworker   # the server, the sandboxed decoder worker, the H.264 encoder worker
```

Copy the example configuration and edit it (§3). Then check it:

```sh
totalblonder --config my.toml --check
```

`--check` reads and validates the whole configuration and prints what is wrong, and the
warnings: keys that load but have no effect. It depends on the file alone and starts nothing.
Two additions look further:

- `--check --env` looks at what the configuration needs of this host: input, subtitle and
  schedule files, the modulator's credentials, the state file's directory, interface addresses
  and their queueing discipline, free ports, the GPU's device node, the worker binaries.
- `--check --device` logs in to the modulator (read-only where the credentials file has a
  read-only account), reads its status and RF pages, logs out, and prints what
  `reconcile = "apply"` would write there now. It writes nothing.

To run the server:

```sh
TB_AVWORKER=/path/to/tb-avworker totalblonder --config my.toml
```

`TB_AVWORKER` is needed when any program has a live input. The NixOS module sets it for you.

Other modes:

| Command | What it does |
|---|---|
| `totalblonder --config my.toml --duration 60` | Runs in real time for 60 s and stops |
| `totalblonder --config my.toml --offline 10 --out DIR` | Makes 10 s of output as fast as it can into files in `DIR`, on a virtual clock (no live inputs) |

The server stops cleanly on SIGTERM.

## 3. How a configuration is organized

A configuration is one TOML file. Unknown keys are errors, so a typo cannot be silently
ignored.

| Section | What it sets |
|---|---|
| `[output]` | The carrier rate, framing (UDP or RTP), packets per datagram, timing |
| `[[output.interface]]` | Which local interface sends which carriers (multicast interface, TTL) |
| `[video]` | The GPU: `cuda`, `hip` or `ref`; where live inputs are decoded: `decode = "device"` (the default: NVDEC with `cuda`, VA-API with `hip`) or `"host"`; with NVDEC, `decoder_share` (0.9) of its measured capacity; inputs it has no room for are decoded in software, never refused. Pictures decoded on the card stay on the card and are scaled there (`decode_pictures = "device"`, the default; `"host"` brings them through host memory); `decode_pool_mb` (256) is the most device memory each input gets for them: the server shares what the card has free between the inputs, and those that do not fit are decoded in software (it says so at start). `inputs_per_worker` (1): how many inputs share one sandboxed decoder process; more than one saves about 90 MiB of card memory and 60 MiB of host memory for each input, and a worker that crashes or is killed then interrupts every input of its group for the fraction of a second its restart takes. `input_clock` (`"follow"`): how a live input's time is matched to the output's; `"lock"` keeps an input's pictures on the output's frames and its sound within a millisecond or two of them, and moves by one frame at a time when the producer's clock has drifted that far (new: try it before relying on it) |
| `[psip]` | Table options: GPS offset, daylight-saving rule, guide length, the schedule file |
| `[[carrier]]` | One QAM carrier: its modulator input slot, destination address, programs |
| `[[carrier.program]]` | One TV channel inside a carrier: video format, rates, audio, inputs |
| `[[service]]` | A channel's identity: number, short and long name, source id |
| `[[input.rtmp]]`, `[[input.udp]]`, `[[input.srt]]`, `[[input.hls]]`, `[[input.file]]` | A live source, one array per kind: each takes only its own keys |
| `[statmux]` | Sharing a carrier's bit rate between its programs |
| `[overload]` | Stepping a program down to a smaller format when the GPU falls behind |
| `[device]` | The modulator supervisor |
| `[control]` | The address of the metrics and health API |
| `[telemetry]` | OpenTelemetry export of logs and metrics |
| `[persistence]` | Where table versions are kept across restarts |
| `[[rating_system]]` | Parental-control rating systems of your own |

## 4. Channels: carriers, programs and services

A **carrier** is one QAM channel on the cable, 38.8 Mbit/s, of which the server sends 38.6
(`[output] ts_rate`: the modulator needs the rest, `EQAM-420B.md`). On the EQAM-420B, carrier
*n* is the modulator's input slot *n* (1 to 16), and the modulator decides which RF channel
it goes out on (§9).

```toml
[[carrier]]
id = 1                                   # the modulator's input slot
destination = "udp://239.10.0.1:5000"    # where its MPTS is sent; also rtp:// or file:/path.ts
```

A **program** is one TV channel inside a carrier. A carrier holds up to six programs.

```toml
  [[carrier.program]]
  number = 1
  service = "wall"                       # a [[service]] id
  video = { format = "720p59.94", max_kbps = 12000, min_kbps = 3000 }
  audio = [ { language = "eng", layout = "stereo", kbps = 192 } ]
  live = "studio"                        # an input id
  standby = "loop"                       # shown while the live input is away
```

The video formats are 1080i and 1080p at 29.97 frames/s, 720p at 59.94 and 480i at 29.97.
Every source is scaled and fitted to the program's format. Active Format Description and bar
data tell the TV which part of the frame is picture.

**The video codec.** A program's video is MPEG-2 by default, coded on the GPU. It can be
H.264 instead:

```toml
  video = { format = "720p59.94", codec = "h264", max_kbps = 8000, preset = "veryfast", threads = 2 }
```

- H.264 is coded by libx264 in a separate sandboxed process per program (`tb-encworker`, see
  §5.1), on the CPU: about one core for a 1080i program at `veryfast` (0.82 cores measured on a
  Ryzen 7 5800X), less for 720p and 480i. Set `TB_ENCWORKER` to the binary, or put it beside
  `totalblonder` (the NixOS module does this).
- `preset` is x264's: `ultrafast`, `superfast`, `veryfast` (the default), `faster`, `fast` or
  `medium`. Slower presets look better at the same rate and need more CPU.
- `threads` (default 2) is x264's frame threads. Each adds about a frame of delay, which must
  fit in `[output] delay_ms`; the server refuses a number that does not fit.
- `max_kbps` is at most 11494 at 480i and 23239 at 1080i, 1080p and 720p: what the decoder
  model of H.264 transport streams allows at the level the format has (3.0 or 4.0).
- MPEG-2 and H.264 programs can share a carrier; the statmux divides the rate between them.
- `film = "auto"` works with H.264 as with MPEG-2: a 24 frames/s source is coded as 24
  pictures a second, and each picture tells the TV to show it for three or two fields (or
  frame periods at 720p). Film pictures are longer, so the encoder's delay takes more of
  `delay_ms`: at the default 1100 an H.264 film program at 1080i, 480i or 720p needs
  `threads = 1`; for two threads set `delay_ms = 1300`. The server says so when it loads the
  file.
- Check first that the TVs on the plant decode H.264 over clear QAM. Not all do.

Each program falls back on its own: live input, then standby input, then a generated slate
with the channel's name. When the live input comes back, the program switches back to it.

**The raster follows the live input.** A program codes its live input's own picture size
when cable allows that size for the program's format, so the picture is not scaled
(SPEC §9.4.3). At 480i: 720, 704, 640, 544, 528 or 352 × 480; at 1080i and 1080p: 1920 or
1440 × 1080; 720p is always 1280 × 720. A DVD source (720 × 480) goes out at 720 × 480,
passed or transcoded. Any other size is scaled to the format's own raster (704 × 480 at
480i), as before. A change of the input's size is a stream switch (a short freeze); the
standby input and the slate are made at the size on air. To pin the format's own raster:

```toml
video = { format = "480i", max_kbps = 6000, raster = "fixed" }   # default "source"
```

Use `fixed` on a plant that follows SCTE 54 2024 to the letter: it asks for A/53's sizes
(704 and 640 at 480 lines, no 1440 × 1080). SCTE 43, the cable MPEG-2 standard, allows all of
the above. The metrics `video_raster_width` and `video_raster_height` say the size on air.

A **service** gives a program its identity on the TV:

```toml
[[service]]
id = "wall"
name = "WALL"            # short name, at most 7 characters
long_name = "Live Wall"
channel = "20.1"         # the number the TV shows; unique across the plant
source_id = 1            # 1..=4095; unique and never reused (the guide is keyed on it)
# service_type = "parameterized"   # only for 7.1 or E-AC-3-only sound: see §6
```

`service_type` is `digital_tv` (the default: an ordinary TV channel, ATSC service type 0x02)
or `parameterized` (service type 0x07). Use `parameterized` only for a channel with 7.1 sound
or with E-AC-3 tracks and no AC-3 one (§6). Many TVs do not show such a channel at all.

**Captions.** `subtitles = "file.srt"` (SubRip or WebVTT) sends the text as CEA-608 and
CEA-708 captions. `captions = true` announces captions that the source itself carries.

The times in a subtitle file are the live input's own: a cue at 10 s appears with the picture
10 s after the input's first one, and again each time a file input plays from its start. So
the text stays with its pictures when the input starts late or stalls. Nothing is shown over
the standby input or the slate. A program without a live input counts the times from its own
start.

## 5. Inputs

Every input decodes in a sandboxed worker process (§5.1). Each input feeds one program at a
time, as its live input or its standby.

Video may be H.264, HEVC, MPEG-2, AV1 or VP9; audio AC-3, E-AC-3, AAC, MPEG audio or Opus. A
stream in another codec (DTS, TrueHD, AAC in LATM) is left out. An input with no audio the
server can decode gives a silent program, and the server logs a warning that says so.

### RTMP (push)

```toml
[[input.rtmp]]
id = "studio"
bind = "0.0.0.0:1935"
app = "live"
key = "wall"
```

The producer publishes to `rtmp://HOST:1935/live/wall`. In OBS, set the server to
`rtmp://HOST/live` and the stream key to `wall`. With ffmpeg:

```sh
ffmpeg -re -i show.mp4 -c:v libx264 -c:a aac -f flv rtmp://HOST:1935/live/wall
```

Enhanced RTMP is supported: HEVC, AV1 and VP9 video; AAC, Opus, MP3, AC-3 and E-AC-3 audio; and
several audio tracks in one stream (they reach the program's audio tracks in order).

### SRT (push)

```toml
[[input.srt]]
id = "field"
bind = "0.0.0.0:9000"
passphrase = "at least ten characters"   # optional; AES-128
buffer_ms = 200                         # how long lost packets may take to be resent
```

SRT carries MPEG-TS and recovers lost packets, so it suits Wi-Fi and internet links. Because
it carries MPEG-TS, several audio streams with their languages and captions come through as
they are. The input serves one caller at a time.

```sh
ffmpeg -re -i show.mp4 -map 0 -c:v libx264 -c:a aac -f mpegts \
  "srt://HOST:9000?passphrase=at%20least%20ten%20characters&pbkeylen=16"
```

Use `-map 0` so that ffmpeg sends every audio stream, not only the first.

### MPEG-TS over UDP or RTP (push)

```toml
[[input.udp]]
id = "encoder"
bind = "0.0.0.0:5000"
sender = "192.0.2.10"         # optional: take datagrams from this address only
```

The input accepts raw MPEG-TS datagrams and RTP, and reorders RTP. It has no loss recovery.
UDP has no connection to refuse: without `sender`, whoever can reach the port is the input.
Set it, or bind to an address only the encoder's network reaches, when other machines (the
modulator's networks among them) can reach this one.

### HLS and Low-Latency HLS (pull)

```toml
[[input.hls]]
id = "web"
url = "https://example.com/live/master.m3u8"
max_variant_kbps = 8000           # optional: the highest variant bit rate to take
```

The URL can be a multivariant playlist or a media playlist. The input takes the variant with
the highest bandwidth (within `max_variant_kbps`), plus every audio rendition of that variant. Each
rendition's `LANGUAGE` labels its audio, so a program's second audio track can take it (§6).
Segments can be MPEG-TS or fragmented MP4 (CMAF).

- **Live HLS:** the input starts three target durations behind the live edge.
  An origin that publishes slower than its own time stamps run uses that start up; when a
  segment comes too late to be handed on in time, the session ends and starts again behind
  the live edge (the program holds its picture, then shows its fallback for a few seconds).
- **Low-Latency HLS:** the input uses parts, preload hints and blocking playlist reloads, and
  starts about a second behind the live edge (`PART-HOLD-BACK`).
- **Scheduled VOD:** see below.

#### A VOD playlist as a 24/7 channel

A VOD playlist (with `EXT-X-ENDLIST`) whose segments carry `EXT-X-PROGRAM-DATE-TIME` plays on
its own schedule. This is meant for generated channels, such as "every episode ever aired",
where a program writes the playlist and decides what airs when.

- The input plays the segment whose air time is now. After a restart it rejoins at the right
  point, in the middle of an episode if need be.
- It fetches each segment at most 8 seconds before its air time, not the whole archive.
- It reads the playlist again every minute, so the generator may change or regenerate it. The
  position is kept by air time, not by segment number.
- Past the last segment, it waits and reads the playlist again.
- Separately encoded episodes joined with `EXT-X-DISCONTINUITY` play one after another without
  a break: the input moves every packet onto the air-time clock.

What the generator writes:

```
#EXTM3U
#EXT-X-TARGETDURATION:6
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-PROGRAM-DATE-TIME:2026-11-28T20:00:00Z
#EXT-X-DATERANGE:ID="ep1",CLASS="totalblonder.program",START-DATE="2026-11-28T20:00:00Z",DURATION=1320,X-TITLE="Cowboy Bebop",X-DESCRIPTION="Asteroid Blues",X-RATING="TV-14"
#EXTINF:6,
ep1/0.ts
…
#EXT-X-DISCONTINUITY
#EXT-X-PROGRAM-DATE-TIME:2026-11-28T20:22:00Z
…
#EXT-X-ENDLIST
```

The `EXT-X-DATERANGE` lines become the program guide (§7.2).

### Files

```toml
[[input.file]]
id = "loop"
path = "/srv/totalblonder/standby.ts"
```

An MPEG-TS file is played in a loop, paced by its own time stamps. This is useful as a
standby source.

### 5.1 The decoder sandbox

totalblonder does not link libav (ffmpeg's libraries) into the server. Decoding runs in a
separate worker process, `tb-avworker`, inside user, mount, PID, network, IPC and UTS
namespaces. The worker also runs under Landlock, a seccomp filter that kills it on any
unexpected system call, and resource limits. Packets and frames cross through shared memory.
If a worker crashes, it is restarted with back-off and the program falls back meanwhile.

The H.264 encoder runs the same way: libx264 is only in `tb-encworker`, one process per H.264
program, in the same sandbox. Pictures go to it and coded pictures come back through shared
memory. If it crashes, the program shows its last picture for a moment (the pictures in the
encoder are lost), and a new worker starts with a key frame. `tb-encworker` is GPL-2.0-or-later
because it links libx264; the rest is MIT.

## 6. Audio

A program has one to three audio tracks. Each is encoded to AC-3 (the default) or E-AC-3,
with loudness normalized to −24 LKFS and true peaks limited to −2 dBTP.

```toml
audio = [
  { language = "eng", layout = "auto", kbps = 384 },
  { language = "spa", layout = "stereo", kbps = 192 },
  { language = "fra", codec = "eac3", layout = "5.1", kbps = 320 },
]
```

**Codecs.**

| `codec` | What is sent | `kbps` |
|---|---|---|
| `ac3` (the default) | AC-3 (Dolby Digital) | An AC-3 rate: 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384 or 448 |
| `eac3` | E-AC-3 (Dolby Digital Plus) | Any whole number from 32 to 640; for 7.1, 64 to 1152 |

Use AC-3 unless you know your TVs decode E-AC-3. Cable TVs are only required to decode AC-3.
A TV that cannot decode E-AC-3 plays no sound on that track.

**An ordinary channel needs an AC-3 track.** On a `digital_tv` service (the default) a program
with sound must have at least one AC-3 track (ATSC A/53 Part 3 §5.1.3.1; it holds on cable
too). Put E-AC-3 tracks beside it, as in the example above. If every track is E-AC-3, the
server refuses the file and says so. To send E-AC-3 only, set
`service_type = "parameterized"` on the service ("7.1 sound" below says how); then TVs that
cannot decode E-AC-3 play no sound, and many TVs do not show the channel at all.

It is not yet known what the EQAM-420B does with E-AC-3: its hardware reads the audio of
every stream.
Try one channel first. The supervisor's Stream Info check expects the box to list an E-AC-3
stream as "Unknown"; if it lists something else, the alarm says what, and the expectation is
to be corrected.

The server refuses a rate the encoder cannot code for the layout. 640 kbit/s is the most an
E-AC-3 track may use: more costs video rate and adds nothing you would hear.

**Layouts.**

| `layout` | What is sent |
|---|---|
| `mono` | 1/0 |
| `stereo` | 2/0 (the default) |
| `5.1` | 3/2 with LFE |
| `7.1` | E-AC-3 only, on a `parameterized` service only: 3/2 with LFE plus two rear surrounds |
| `auto` | Follows the source: mono stays mono, stereo stays stereo, anything wider becomes 5.1 (7.1 for E-AC-3 on a `parameterized` service). The slate is stereo. |

With `auto`, `kbps` is the rate for 5.1; stereo uses at most 192 kbit/s and mono at most 96.
With the statmux on (§8), what an `auto` track does not use goes to video. An E-AC-3 `auto`
track works the same way, mono, stereo and 5.1 included. One difference: E-AC-3 cannot say
"up to 5.1" in the channel's tables, as AC-3 can, so when an E-AC-3 track changes its layout
the server sends a new version of the program's PMT, timed to the first frame in the new
layout. Some TVs may restart their sound for a moment when the PMT changes (not yet tried on
a TV here). The guide (EIT) always lists such a track as 5.1 (as 7.1 on a `parameterized`
service).

**7.1 sound.** The ATSC rules allow more than 5.1 channels only on a channel of service type
0x07, a "parameterized service". To make one:

```toml
[[service]]
id = "movies71"
name = "MOV71"
channel = "20.3"
source_id = 3
service_type = "parameterized"

  [[carrier.program]]
  number = 3
  service = "movies71"
  live = "studio"
  video = { format = "1080i", max_kbps = 12000 }
  audio = [
    { language = "eng", codec = "eac3", layout = "7.1", kbps = 768, name = "7.1" },
    { language = "eng", layout = "5.1", kbps = 448, name = "5.1" },
  ]
```

- `layout = "7.1"` needs `codec = "eac3"` and a `parameterized` service; the server refuses
  it otherwise and says why. `auto` E-AC-3 tracks on such a service go up to 7.1 too.
- The track is sent as E-AC-3 in two parts: a 5.1 mix of the whole program, which every E-AC-3
  decoder plays, and the extra rear channels, which only a 7.1 decoder uses. The limiter keeps
  the 5.1 mix below −2 dBTP as well as the eight channels.
- `kbps` is for both parts together: 64 to 1152. 768 is a good start. The 5.1 part gets 5/9 of
  it.
- A 7.1 source fills all eight channels. A 5.1 or stereo source is not spread out: a fixed
  7.1 track sends its rear channels silent, and an `auto` track sends the source's own layout.
- **Warning: many receivers do not tune a service type 0x07 channel.** A TV that does not know
  the service type, or does not decode a codec the channel lists, is expected to leave the
  channel out (ATSC A/71 Annex B). Most clear-QAM TVs decode only AC-3. So if the program
  matters, keep an ordinary `digital_tv` channel with the same program in AC-3 as well. An
  AC-3 track of the same language on the 7.1 channel (as above) also lets a TV that knows
  service type 0x07 but not E-AC-3 show the channel: the server then lists AC-3 as a second,
  "alternate" set in the channel map. None of this has been tried on a TV here yet.
- On a channel of service type 0x02 a 7.1 input cannot be passed through (§12): it is refused
  with rule `PT-A-BROADCAST`, and the reason says that a `parameterized` service would allow
  it.

**Second audio (SAP).** Each track takes the input's audio stream in its own language. If the
input has no stream in that language, the track carries the main audio, as a station without a
second language does. Streams without a language label fill the tracks in order.
`input_track = N` picks the input's *N*-th audio stream instead.

| Input | Where the language comes from |
|---|---|
| MPEG-TS (UDP, RTP, SRT, file, HLS TS segments) | The ISO 639 descriptor of each audio stream |
| HLS | Each audio rendition's `LANGUAGE`, or the fMP4 track's language |
| RTMP | Nothing: tracks are taken in order |

## 7. The program guide

TVs show a guide of up to 16 days. Each program's events come from one of two places. If the
program's input publishes events (an HLS input, §7.2), those win; otherwise the schedule file
is used. Without either, the guide shows the channel name in each three-hour window
(`[psip] placeholders`).

### 7.1 The schedule file

```toml
[psip]
schedule = "/var/lib/totalblonder/schedule.json"
eit_windows = 8          # how far ahead the guide reaches, in 3-hour windows (8 = 24 hours)
```

The server reads the file again every 10 seconds. If the file has an error, the server keeps
the last good version and logs why.

```json
{
  "wall": [
    { "start": "2026-11-26T20:00:00Z", "minutes": 60,
      "title": "Evening News", "description": "Local news and weather", "rating": "TV-PG" }
  ]
}
```

- Keys are service ids. `start` is RFC 3339; `minutes` or `seconds` gives the length.
- `rating` is a US TV or MPAA rating (`TV-G`, `TV-14-DLSV`, `MPAA-PG-13`, …).
- `ratings` rates the event in a rating system of your own (`[[rating_system]]`); see the
  comments in `src/schedule.rs`.
- Events must not overlap, and two events may not start in the same minute.
- The server cuts a title to 96 characters, a description to 1,000 characters and an event to
  a little over 12 days. These are limits of the guide's tables. They apply to the events of
  an HLS playlist (§7.2) too.
- A service's guide has at most 36 events in a three-hour window, and at most 4,000 characters
  of descriptions in a window. The server leaves out the events after the 36th, and the
  descriptions that do not fit. It counts both in the `tables.cycle` event
  (`guide.events_trimmed`, `guide.descriptions_trimmed`).
- A title or a description is one line of text. The server replaces each line break, tab or
  other control character with a space.

### 7.2 From an HLS playlist

An HLS input's `EXT-X-DATERANGE` spans become the guide of every program that airs it:

| Attribute | Meaning |
|---|---|
| `CLASS="totalblonder.program"` | Required. Date ranges of any other class are ignored, so a third-party stream's ad breaks or chapter marks never reach the guide. |
| `START-DATE`, and `DURATION` or `END-DATE` | When the program airs |
| `X-TITLE` | The title (required) |
| `X-DESCRIPTION` | A description |
| `X-RATING` | A US rating, as in the schedule file |
| `X-GUIDE="NO"` | Keeps the span out of the guide |

Spans shorter than a minute (bumpers, promos) are left out, and so are spans marked
`X-GUIDE="NO"`. The program before such a gap is stretched to the next one across gaps of up
to five minutes, so the guide has no holes.

### 7.3 Ratings

The PMT and the guide carry each event's rating, so a TV's parental controls work. US ratings
are limited to the combinations CTA-766 permits. `[[rating_system]]` adds a system of your own
(sent as a Rating Region Table). See the comments in the example configuration.

A program's PMT must fit one section (1,024 bytes, over several transport packets) with the
longest rating an event can have. The server checks this when it reads the configuration, and
refuses a lineup that does not fit; only a lineup with long track names and rating systems of
your own comes near it. The longest US rating takes 16 bytes. Each rating system of your own takes up to
75 bytes plus 2 for each dimension. An audio track takes 29 bytes, and 10 more plus its name
if it has one; captions take 9 bytes for the first service. If the server refuses a lineup,
use fewer audio tracks, shorter track names or fewer rating systems.

## 8. Bit rate: the statmux

Without the statmux, every program gets its `max_kbps`. With it, each carrier's video bit
rate is shared between its programs by how hard each is to encode at the moment, between each
program's `min_kbps` and `max_kbps`:

```toml
[statmux]
enabled = true
```

A program showing its slate is held at its floor. The sum of the programs' rates never
exceeds the carrier: a program's rate is lowered before another's is raised. `weight` in a
program's `video` table gives it a larger or smaller share. H.264 programs take part as
MPEG-2 ones do; their quantizer is mapped onto MPEG-2's scale, so the two codecs are compared
at about equal quality, not equal rate.

**Overload.** When the GPU cannot keep up, the lowest-priority program (`priority` in `video`;
lower numbers step down first) steps down to a smaller format (by default 480i), and steps back up after five minutes without
loss. `[overload]` sets the thresholds; `ladder` in a program sets the formats it may use.
An H.264 encoder that cannot keep up on the CPU counts the same way: pictures it had no room
for, and coded pictures that came too late, step the lowest-priority program down.

## 9. The modulator

### 9.1 Network

The EQAM-420B takes carriers 1–8 on its GIGE1 port and carriers 9–16 on GIGE2. Give each
port an address on a network of its own, and send each carrier from the matching interface:

```toml
[[output.interface]]
name = "gige1"
address = "192.0.2.1"        # this host's address on GIGE1's network
carriers = [1, 2]
multicast_ttl = 1

[[output.interface]]
name = "gige2"
address = "198.51.100.1"     # this host's address on GIGE2's network
carriers = [9]
multicast_ttl = 1
```

Multicast with TTL 1 on a network where the box is the only receiver reaches it whether or not
the switch handles IGMP.

### 9.2 Settings the box needs

Make these changes once, by hand, in the box's web interface:

1. **MPTS mode.** The box passes tables through only in MPTS mode, so channel numbers, names
   and the guide come from totalblonder.
2. **Configuration mode: Manual.** In Automatic mode, the box rebuilds its stream table from a
   flash file at boot, which this firmware does incorrectly (defect B in
   [`notes/corruption-48.md`](notes/corruption-48.md)). Manual mode avoids that.
3. **GigE addresses**, as in §9.1.

### 9.3 The supervisor

The `[device]` section turns on a supervisor that logs in to the box's web interface, reads
its configuration and status, and compares them with the configuration file.

```toml
[device]
base_url = "http://192.0.2.50"          # the box's management address
credentials_file = "/run/credentials/totalblonder/eqam"
reconcile = "report"                    # or "apply"
level_dbmv = 40

  [[device.rf_module]]                  # exactly four, as the box should be set
  module = 1
  first_channel = 2
  …
```

- **The credentials file** holds the Administrator's user name and password on two lines. A
  read-only account (the box's Guest) may follow on lines 3 and 4.
- **`report`** (the default) reads and alarms but never writes. With a read-only account in
  the file, the supervisor polls as that account, so it never logs a person out of the web
  interface.
- **`apply`** also rewrites the stream table and the RF plan when they drift from the file. It
  needs the Administrator account and writes only after it has seen Manual mode. Writes are
  rate-limited, and stop with an alarm if the same drift keeps coming back.
- **Alarms:** unreachable, not in MPTS mode, not in Manual mode, drift, reboot, an input
  absent, an RF module not locked, oversubscription, rising TS sync errors, programs that
  differ from what is sent, event-log lines that matter, and the time since the box's
  tables were last reset (`defect_d_limit_h`, defect D in
  [`notes/corruption-48.md`](notes/corruption-48.md)).

The supervisor can only send a fixed list of requests. It cannot reach the page that changes
network settings, passwords, reboots or deletes, except for one bare read of that page
(`notes/device.md`).

To keep the box's own log, point its syslog at your log store in its admin page. Logging
starts at the box's next boot.

## 10. Monitoring

**Control API** (`[control] bind`, read-only):

| Path | What |
|---|---|
| `/healthz` | `ok` |
| `/api/metrics` | Prometheus text: per carrier, program, input, audio track and the modulator |
| `/api/state` | JSON: `series`, the same values as the metrics; `passthrough`, each opted-in stream's mode and reasons (§12) |

Each audio track's series carry `carrier`, `program`, `track` and `codec` (`ac3` or `eac3`)
labels. `audio_channels` is the layout on air: 1, 2, 6 or 8 (7.1). `audio_encode_failed_total` counts frames the encoder failed on; each was sent as a
silent frame, so the sound has a gap but the stream does not.

Every encoder series (`encoder_*`) has a `service` and a `codec` label (`mpeg2`, `h264`). For
H.264 programs watch `encoder_shed_total` and `encoder_late_total` (the CPU does not keep
up), `encoder_delay_ms` (from a picture to its coded picture; it must stay well under
`delay_ms` − 600), `encoder_worker_restarts_total` and `encoder_circuit_open` (1: the worker
keeps failing and is paused).

**Built-in stream checker.** With `[output] self_check = true` (the default), an independent
checker (`tb-ts-verify`) reads every carrier's output as it is sent. Its findings appear in the
metrics and the log. The same checker runs on files:

```sh
tb-ts-verify capture.ts
```

**OpenTelemetry.** `[telemetry]` sends log lines, structured events and every metric to an
OTLP/HTTP endpoint (for example VictoriaLogs and VictoriaMetrics). [`SERVER.md`](SERVER.md)
lists the events.

## 11. NixOS

The flake provides a NixOS module:

```nix
{
  imports = [ totalblonder.nixosModules.default ];

  services.totalblonder = {
    enable = true;
    deviceCredentialsFile = "/run/secrets/eqam";   # passed as a systemd credential
    gpuVendor = "nvidia";                          # or "amd"
    telemetry.logs = "https://logs.example/insert/opentelemetry/v1/logs";
    settings = {
      video.device = "cuda";
      statmux.enabled = true;
      # … the rest of the configuration, as in the TOML file
    };
  };
}
```

`settings` is the configuration file as Nix values; `configFile` uses a file instead. The
module runs the server as a confined systemd service with access to the GPU's device nodes,
and sets `TB_AVWORKER` and `TB_ENCWORKER` (`encoderWorkerPackage`, `null` for a plant without
H.264 programs). `openFirewall` opens the ports of the configured RTMP, SRT and
MPEG-TS inputs; the control API is never opened, as it has no authentication.
`firewallInterfaces` names the interfaces those ports are opened on: set it, so that they are
not open toward the modulator's networks.

## 12. Passthrough

A program can send its live input's own video and sound on air, untouched, while they are
compliant, and go through the encoder when they are not. This is opt-in, per program and per
audio track:

```toml
[[carrier.program]]
number = 1
service = "news"
live = "studio"
video = { format = "1080i29.97", max_kbps = 15000, passthrough = true }
audio = [ { language = "eng", layout = "5.1", kbps = 384, passthrough = true } ]
```

**What passes.** Only an input in the program's own codec and format class: the `codec`,
scan, frame rate and line count of `format` (the top of the ladder), and for a track its
`codec`, at most its `kbps`, a coding mode its `layout` allows, and a stream the track's
descriptor in the PMT describes. The PMT never changes. An input in another codec or format is
always encoded, and says so once.

**What video can pass.** MPEG-2 may have any picture size cable allows for the format (SCTE 43
Table 3), so DVD video passes on a 480i program:

| `format` | MPEG-2 sizes that pass | Aspect ratios |
|---|---|---|
| `480i29.97` | 720×480, 704×480 | 4:3, 16:9 |
| | 640×480 | 4:3 (square samples or 4:3) |
| | 544×480, 528×480, 352×480 | 4:3 |
| `720p59.94` | 1280×720 | 16:9 (or square samples) |
| `1080i29.97`, `1080p29.97` | 1920×1080 | 16:9 (or square samples) |
| | 1440×1080 | 16:9 |

The scan and frame rate must be the format's (480i: interlaced, 29.97 Hz). H.264 must be the
format's own size. A picture of another size is refused with `PT-FORMAT-SIZE`, which lists
the sizes that pass. A program whose encoder follows its input's raster (the default, §4)
codes a 720×480 input at 720×480 too, so a switch does not change the size. With
`raster = "fixed"` the encoder makes 704×480; at a switch between that and a passed 720×480
the TV starts a new sequence, and some TVs show the passed picture about 2 % wider
(SPEC §9.4.1).

DVD video (from a DVD, stream-copied) passes when it is otherwise compliant: film (3:2
pulldown flags), video, open GOPs, a sequence header per GOP, chapter breaks that end and
restart the sequence, and `vbv_delay` all pass. Passthrough starts only at a closed GOP;
a DVD with few of them (some have one every minute or two) waits for one, with
`PT-ENTRY-OPEN`. These are refused, and the program is transcoded instead:

| What | Rule | Why |
|---|---|---|
| `video_format` 2 (NTSC) in the sequence display extension, as many DVD encoders write | `BC-VIDEO-FORMAT` | SCTE 43 Table 5 allows only 0 |
| DVD captions (`CC` user data) and no ATSC captions | `PT-CAPTIONS-FORM` | TVs ignore DVD captions, so they would be lost; the encoder sends them as ATSC captions when the program has `captions = true` |
| A new sequence of another size, aspect ratio or bit rate (a menu, another title) | `PT-SEQUENCE-CHANGE` | A new stream: it passes again after `hysteresis_ms` |
| Field pictures | `PT-M2V-FIELD-PICTURES` | Not supported |

**What "compliant" covers.**

| Stream | Checked | Not checked |
|---|---|---|
| MPEG-2 | Every header and every macroblock (`tb-m2v-verify`, SCTE 43 rules for cable), group length, the decoder buffer in the transport stream (T-STD) at the rate the mux will use, `vbv_delay` against the picture sizes (H.262 Annex C.3.1) | Annex C's buffer over the whole sequence (the T-STD is what governs a transport stream); field pictures are refused |
| H.264 | Headers, picture order and timing, the buffer model and the cable rules (`tb_h264::verify`, SCTE 128), profile and level against the PMT | The slice data itself (no entropy decoding) |
| AC-3, E-AC-3 | Framing, both CRCs, A/53's rules (48 kHz, bsid, rate; one substream of at most 5.1, or 7.1 on a `parameterized` service), constant rate, the descriptor; dialnorm against the loudness measured (below). Checked and passed by whole access unit (7.1: both substreams) | The dialog alone: the loudness measured is that of the whole mix |

A stream also stops passing when input is lost (a TS continuity gap), when the input stalls or
ends, when its producer's clock drifts too far from ours, and while the program shows its
standby input or the slate.

**Loudness (dialnorm).** A/53 Part 5 §5.5 says a track's dialnorm must state the loudness of
its content. Any value from 1 to 31 is legal if it is true. By default (`dialnorm =
"measured"`) the server measures it: the track's sound is decoded all the time (also while it
passes), without the stream's dynamic range control, and measured as ITU-R BS.1770-4 measures
it (the whole mix but the LFE, gated). A track passes when its dialnorm and the measure agree
within 2 dB (A/85 §6, §7.1), over at least 3 minutes of sound above the gates since dialnorm
last took its value; meanwhile it goes through the encoder, which costs nothing on air. Passing,
it is measured over its last 10 minutes and leaves when they disagree by more than 2 dB.
Silence and quiet scenes (10 dB or more below the content's level) are left out of the
measure. A change of dialnorm is new content, measured anew: the track leaves at the frame
where it changes and passes again 3 minutes later if the new value is right. The line says
the rule, what was measured, the dialnorm and the window:

```
WARN passthrough.mode ... stream=audio.1 from=passing to=transcoding cause=refused
  reason.0.rule=PT-A-LOUDNESS
  reason.0.observed="-19.6 LKFS over 600 s of the content since dialnorm became 24 (594 s of
    it above the gates)"
  reason.0.required="dialnorm 24 stating the measured loudness: -24.0 LKFS within ±2.0 dB
    (A/53-5 §5.5; A/85 §6, §7.1); BS.1770-4 gated full mix, at least 180 s gated, then over
    the last 600 s"
```

A program whose dialnorm states its dialog, with loud music or effects around it, measures
louder than its dialog and may be transcoded. If you know an input's loudness from its
originator (A/85 §7.3.5), `dialnorm = 24` passes that value only, and `dialnorm = [20, 31]` a
range, without measuring. `/api/state` shows `dialnorm`, `loudness_lkfs`, `loudness_gated_s`
and `loudness` (`pending`, `agrees`, `disagrees`) for each track.

**MPEG-2 `vbv_delay`.** `vbv_delay = "accept"` (the default) passes a coded `vbv_delay` once
it is checked, and the PMT carries an STD_descriptor that tells receivers to use the leak
method for the stream. `"strict"` passes only 0xFFFF, for receivers you do not trust to honor
that descriptor.

**Latency.** An opted-in program is `[passthrough] latency_ms` (4 s) behind its input all the
time, passing or not, so switching never moves the picture in time. Programs without passthrough
are about `delay_ms` + 1 s behind (2.1 s). `latency_ms` must be at least `delay_ms + 1000`.

**Switching.** The input passes after it has been compliant for `hysteresis_ms` (10 s). At a
switch the picture holds for a moment while the new stream starts:

| Switch | Picture held for (measured, 480i) |
|---|---|
| H.264 into passthrough | The passed stream's own start: none for a stream whose first pictures are small, up to about its buffer delay less half a second for one that fills its buffer (0.9 s for an H.264 stream without HRD parameters, which is taken as 1 s of buffer) |
| H.264 back to the encoder | Two frame periods (67 ms at 29.97 Hz), more at a low rate in 1080 lines (the first picture gets room for a worst-case picture) |
| MPEG-2 into passthrough | As H.264 |
| MPEG-2 back to the encoder | Half a second (the encoder's first picture needs its whole buffer) |

Some TVs also take a moment to start the new stream. For H.264 the random access points stay
at most 1 s (and under two pictures) apart across every switch, as SCTE 128-2 asks: the
encoder's last picture before passthrough is an IDR picture, and a switch that could not keep
that waits for a later group (`PT-SWITCH-RAP`). Sound switches at a frame boundary without a
gap. Video and each track pass on their own: the picture may pass while the sound is encoded,
and the reverse, on one timeline. A track can pass whatever the video does (also when the
video is refused or in another format).

**Lip sync of passed sound.** Passed sound is kept within ATSC IS-191's window of its pictures
as they are shown: at most 15 ms ahead of them and at most 45 ms behind (`[passthrough]
max_sound_lead_ms`, `max_sound_lag_ms`). Passed pictures are exactly on the program's
timeline; encoded ones are shown at the output's frame or field ticks, up to most of a tick
from their time, and for an input at another frame rate at several places in turn. The server
measures where its frame clock shows them (`pictures_ms` in `/api/state`: the least and the
greatest offset of the last second or two) and puts the sound in the middle of the window
against them. Passed sound moves in whole 32 ms frames, so when the pictures are shown over
more than 28 ms of offsets, some starting points cannot keep every frame in the window: the
track then waits and says so (`PT-A-SYNC`, cause `waiting`). When the timeline or the
pictures move further than the window (an input whose clock drifts far from ours), the track
goes through the encoder for 3 s and passes again in the middle (`PT-A-SYNC`). `sync_ms` and
the metrics `passthrough_sound_late_ms` and `passthrough_sound_early_ms` show where the sound
is against its pictures.

**Time stamp steps.** A looping file whose sound is longer or shorter than its pictures, and
some live sources at a splice, step the sound's time stamps with nothing missing. A step of up
to 250 ms with every frame present anchors the track again: it goes through the encoder for
3 s and passes again in the middle of the window (`PT-A-STEP`). Frames missing (a step forward
by whole frames, or input lost) or a larger jump is a gap (`PT-A-CONTINUITY`): back after the
hysteresis.

**The decoder while the video passes.** A passing program's video is not decoded (its decoder,
often the card's, is free for other inputs). When the video stops passing, the decoder takes
the last passed group and the refused one, which are still held, so the encoder has its
pictures on time; if the input ended, the program shows the last passed picture for a second (the fallback hold, not a setting)
and then the standby or the slate. `[passthrough] decode_while_passing = true` decodes a
passing input all the time instead.

**Bit rate.** A passing program's rate is what its stream needs, at most `max_kbps`. With the
statmux on, the other programs give way before it rises, and get the rate back after; the
configuration is refused when the programs that may pass, at their `max_kbps`, and the others
at their `min_kbps` do not fit the carrier. An `auto` audio track that may pass keeps its
ceiling (it does not give rate to video). A passing program is never stepped down.

**Why is this channel transcoding?** Every change is one log event, `passthrough.mode`:

```
WARN passthrough.mode service=pt carrier=1 program=1 channel=50.1 stream=video codec=mpeg2
  from=passing to=transcoding cause=refused compliant_for_ms=0 needed_ms=10000 reasons=1
  units_seen=170 units_refused=2 units_released=132 slips=0 reason.0.rule=PT-RATE-CEILING
  reason.0.source=gate reason.0.clause="SPEC §8.4 (Rmax); design decision 5"
  reason.0.observed="4.890 Mbit/s (D 458.8 ms)" reason.0.required="at most 4.000 Mbit/s"
  reason.0.group=169 reason.0.au=2541 reason.0.count=1
```

Each reason names its rule (`PT-…` for the gates' own, or the verifier's id such as
`SLICE-GAP`), the clause, what was seen and what is required, and where. A line comes when the
mode changes or a new rule joins the reasons, not for every group:

- The reasons are every rule that refused the stream since it last passed or was compliant
  for the whole hysteresis. A reason that comes and goes (a refused frame now and then) is
  said once and then counted, with the first and last group it was seen in (`group`,
  `last_group`). The line into passthrough says the reasons have cleared.
- A video stream in another format (size, scan or frame rate) is ineligible from its first
  key frame, in one line with every mismatch, and stays so, without a line per group, until
  its format changes.
- A hold of the server's (`PT-SOURCE`: the standby input or the slate is on air, or the live
  input is not on air yet; `PT-SWITCH-REFUSED`; `PT-BACKLOG`; `PT-REANCHOR`) is said when it
  ends passthrough, or once when it is what keeps a compliant stream off. A stream that waits
  at startup for its input is not news.

The same, and the holds not said, are in `/api/state` under `passthrough`, and in the metrics
(labels `service`, `codec`, `stream`; every refused unit counted by rule, also those no line
said):

| Metric | What |
|---|---|
| `passthrough_mode` | 0 ineligible, 1 transcoding, 2 passing |
| `passthrough_mode_milliseconds_total{mode}` | Time in each mode |
| `passthrough_events_total{cause}` | Events by cause (compliant: into passthrough; refused, slip, blocked, waiting, input_ended, …) |
| `passthrough_refusals_total{rule}` | Refused groups (frames) by rule id |
| `passthrough_slips_total`, `passthrough_hold_slack_ms`, `passthrough_hold_deeper_ms`, `passthrough_hold_shallower_ms` | The producer's clock against ours |
| `passthrough_sound_late_ms`, `passthrough_sound_early_ms` | Audio: how far the sound is behind (late) or ahead of (early) its pictures on air, at the last frame verified |
| `passthrough_dialnorm`, `passthrough_loudness_measured_tenths`, `passthrough_loudness_gated_seconds` | Audio: the stream's dialnorm; the loudness measured over the window as a dialnorm in tenths of a dB (241: −24.1 LKFS); the sound above the gates in the window |
| `passthrough_claim_bps`, `passthrough_granted_bps` | The passed stream's rate need and what the statmux grants |
| `passthrough_grant_waits_total`, `passthrough_grant_late_total` | Access units that waited for the grant (should stay 0) |
| `passthrough_switch_refused_total`, `passthrough_audio_missing_total` | Switches the hub could not make in time; passed audio frames that did not come in time |

The rules: `tb_passthrough::rules` (the gates' catalog), `docs/notes/m2v-conformance-rules.md`
and `docs/notes/h264-conformance-rules.md` (the verifiers').

## 13. Experiments (not for production)

The `[experiment]` table changes how video switches are made and makes switches happen on a
schedule. It is for an investigation on the real plant: which property of a video switch the
modulator objects to (SPEC §10.5: it drops about half a second of a whole carrier when a
stream reaches it late by its own reckoning). It is absent by default. When it is in the file
the server says so at start, as a warning, with every value. Do not leave it in a production
configuration.

```toml
[experiment]
services = ["dvd"]            # the services it applies to; empty or absent: every one
switch_every_s = 20           # every 20 s the program's encoder is switched to a new session
                              # of the format it is on (the step-down machinery, SPEC §12.1):
                              # a plain switch, with no passthrough and no raster change
pass_block_every_s = 30       # video passthrough is held off (PT-EXPERIMENT) ...
pass_block_for_s = 10         # ... for the first 10 s of every 30 s of process time
switch_gap = "splice"         # how a switch's new stream starts: "splice" (production: it may
                              # enter the mux only a picture's worth before its DTS) or "full"
                              # (its first access unit enters its whole D before its DTS; no
                              # picture is shown for about D)
switch_min_lead_ms = 0        # the least time the new stream's first access unit has from the
                              # first slot it may enter the mux in to its DTS (at most its D)
switch_end_code = true        # false: the outgoing stream ends without sequence_end_code
                              # (MPEG-2) or end of sequence (H.264)
switch_keep_mux_rate = false  # true: the mux keeps the old stream's delivery rate
switch_keep_buffer_delay = false # true: the mux keeps the old stream's D and Rx
switch_fill = "none"          # "repeats": an MPEG-2 switch keeps the picture cadence (below)
switch_gop_timecode = "restart" # "continue": a new MPEG-2 session's GOP time codes go on
video_pause_every_s = 30      # every 30 s the encoder's pictures are dropped ...
video_pause_ms = 200          # ... for 200 ms (1 to 5000), then a key frame (below)
```

The switch settings apply to every video switch of the programs named: into and out of
passthrough, a step of the overload governor, and the switches of `switch_every_s`. What the
gap settings do to each kind of switch:

| Switch | `switch_gap = "full"`, `switch_min_lead_ms` |
|---|---|
| Into passthrough | The encoder ends earlier, so the passed stream's first access unit may enter the mux the lead before its DTS |
| Out of passthrough, MPEG-2 | No change: the encoder's first picture already enters its whole D before its DTS |
| Out of passthrough or a step, H.264 | The new x264 session's start delay is at least the lead (all of D for `full`), and it does not start early in the passed stream's format |
| A step or `switch_every_s`, MPEG-2 | No change (as out of passthrough) |

`switch_keep_buffer_delay` makes the mux deliver the new stream as if it had the old one's
buffer: the new stream's buffer model is then not the one its encoder counted on, and the
checkers may say so. It is there to tell the change of D apart from everything else.

**`switch_fill = "repeats"`** (MPEG-2 only): no switch leaves a hole in the picture cadence.
The outgoing stream goes on with repeats of its last picture, one each frame period, and the
incoming stream's first picture follows the last repeat by one frame period, in PTS and in
DTS. A repeat is a P picture whose macroblocks all copy the picture before (the pictures the
encoder makes when it sheds or holds a picture): a few hundred bytes.

- Between two encoder sessions (a step, `switch_every_s`), and into passthrough, the outgoing
  session codes the repeats. The gap before the new stream is what it was (about D), now
  filled.
- Out of passthrough, repeats are appended to the passed stream in its own sequence and GOP
  (`tb_m2v_syntax::tail`): temporal_reference counts on, the field parity goes on, vbv_delay
  0xFFFF. A stream that ends half a frame period off the program's grid (soft telecine) gets a
  first repeat of three fields, which brings it back to the grid and to the top field the
  encoder starts with. Not possible, and the switch is made as before with a warning
  (`switch_fill: the passed stream cannot go on with repeats`), when the stream codes
  vbv_delay, has field pictures, or its parity does not meet the grid.
- The new encoder's first bytes enter the mux D before its first DTS, as always, plus the time
  the repeats still in the decoder's buffer take at its rate, so the two streams together
  never hold more than the new one alone (H.222.0 Annex K.3.3).

**`switch_gop_timecode = "continue"`**: a new MPEG-2 session's GOP time codes count the
program's frame periods from its start, as the first session's do, so successive sessions
continue each other's (`GOP-TIMECODE-CONTINUITY` is quiet). A passed stream's time codes are
its own.

**`video_pause_every_s`, `video_pause_ms`**: a gap with no stream change. Every N seconds
the program's encoder (either codec) delivers no pictures from the first I or P picture
after a point two frame periods ahead, for M ms, and goes on with a key frame, as the mux's
late-drop rule would. One line per pause: `[experiment] video pause`, with the pictures
dropped and the DTS gap.

**One line per switch.** Each video switch on the carrier is logged once its new stream's
first five access units have gone (`video switch on the carrier`; at `info` with an
`[experiment]` table, `debug` without):

| Field | What |
|---|---|
| `old_last_wall_ms`, `new_first_wall_ms` | Unix ms of the slot the old stream's last packet and the new stream's first packet were sent in |
| `old_last_pts_ms`, `old_last_dts_ms`, `old_last_pcr_ms`, `new_first_pts_ms`, `new_first_dts_ms`, `new_first_pcr_ms` | Their time stamps and the PCR at those packets (the slot's STC), ms of the 27 MHz STC |
| `old_leads_ms`, `new_leads_ms` | DTS less the PCR at the last byte, of the old stream's last five and the new stream's first five access units |
| `old_entry_leads_ms`, `new_entry_leads_ms` | DTS less the PCR at the first byte, of the same |
| `gap_dts_ms`, `gap_packets_ms` | From the old stream's last DTS to the new one's first; from the old stream's last packet to the new one's first |
| `rate_before_bps`, `rate_after_bps`, `d_before_ms`, `d_after_ms`, `rx_before_bps`, `rx_after_bps`, `not_before_ms` | The mux's parameters on each side of the switch |

The metric `video_dts_margin_min_microseconds{carrier, program}` is the least margin (DTS less
the end of delivery) of the access units sent since the gauges were last updated (every half
second).
