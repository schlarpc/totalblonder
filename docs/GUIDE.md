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
4. [Channels: carriers and programs](#4-channels-carriers-and-programs)
5. [Inputs](#5-inputs); [frame rates and film mode](#53-frame-rates)
6. [Audio](#6-audio)
7. [The program guide](#7-the-program-guide)
8. [Bit rate: the statmux](#8-bit-rate-the-statmux)
9. [The modulator](#9-the-modulator)
10. [Monitoring](#10-monitoring)
11. [NixOS](#11-nixos)
12. [Passthrough](#12-passthrough)
13. [Experiments (not for production)](#13-experiments-not-for-production)
14. [Operator cheat sheet](#14-operator-cheat-sheet)
15. [Reloading the configuration](#15-reloading-the-configuration); [the lineup through the control API](#151-changing-the-lineup-through-the-control-api)

## 1. What you need

- **A modulator that takes MPEG transport streams over IP.** totalblonder was built for the
  Blonder Tongue EQAM-420B in MPTS mode. Its output is a standard constant-rate multi-program
  transport stream (MPTS) per carrier, over UDP or RTP. Other IP-to-QAM modulators that pass
  an MPTS through unchanged should work, but only the EQAM-420B has been tested, and only it
  has a supervisor (§9).
- **A GPU for video encoding.** An NVIDIA card with CUDA, or an AMD card with HIP. The server
  encodes MPEG-2 video on the GPU. Decoding of live inputs uses the card too when it can.
  The server finds the card on the host by itself. Without a GPU, it runs only on the
  reference kernels (`[tuning.gpu] kind = "ref"`), which are for tests and are too slow for
  real time.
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

`--check` reads and validates the whole configuration and starts nothing. §3 explains what it
prints, and the additions `--env`, `--device` and `--explain`.

To run the server:

```sh
TB_AVWORKER=/path/to/tb-avworker totalblonder --config my.toml
```

`TB_AVWORKER` is needed when any program has an input, a file (`[[input.file]]`) as much as a
stream: every input is decoded by that worker. It is the `tb-avworker` the build above made:
`$(nix build --print-out-paths .#tb-avworker)/bin/tb-avworker`, or `./result*/bin/tb-avworker`
after the `nix build` above; without
`TB_AVWORKER` the server looks for `tb-avworker` beside its own binary. If neither is there,
`--check --env` fails ("decoder worker: no decoder worker: set TB_AVWORKER …") and so does
the start. The NixOS module sets it for you.

**Not on NixOS.** The same build runs on other Linux distributions with nothing to set up.
The server finds the GPU's libraries itself:

- NVIDIA: the driver's libraries in `/usr/lib/x86_64-linux-gnu` (Debian, Ubuntu), `/usr/lib64`
  (Fedora, RHEL), `/usr/lib` (Arch) or `/usr/lib/wsl/lib` (WSL).
- AMD: ROCm 6.2 or later for encoding, in `/opt/rocm/lib` (AMD's packages) or one of the
  directories above, with the libraries ROCm needs from the distribution (`libnuma`, `libelf`,
  `libdrm`). Decoding on the card uses the Mesa VA-API driver that comes with the build, not
  the system's.

If the libraries are elsewhere, name the directory:

```sh
TB_DRIVER_LIB_DIR=/path/to/libs totalblonder --config my.toml
```

**Where the lineup is kept off NixOS.** Either keep everything in one file, as above (the
control API then reads the lineup but changes nothing), or give the lineup a file of its own
that the server writes for the control API (§3.1): in `my.toml`, `[lineup] file` at a path
the server's user may write, and a `seed` to start from if you like.

**Real-time scheduling off NixOS.** The threads that keep the stream's time (the sender, the
muxes, the video hub, audio) ask for `SCHED_FIFO`, priorities 20 to 40, so the decoders
cannot make them wake late. The NixOS unit allows it (`LimitRTPRIO=50`). Elsewhere give it
the same way: `LimitRTPRIO=50` in a systemd unit, or `ulimit -r 50` in the shell that starts
the server, where the hard limit allows (`rtprio` in `/etc/security/limits.conf`). Without
it the server runs all the same, says so once in its log ("no real-time scheduling …"), and
under a decoding load its datagrams go out late: gaps on the wire, a "stream has gaps"
alarm. `totalblonder --check --env` says which it has.

**Stopping off NixOS.** Stop the server with SIGTERM or SIGINT to the server alone, or to its
whole group: it ends its encoder and decoder workers itself and each carrier with its
streams, and the workers ignore those signals. In a systemd unit of your own set
`KillMode=mixed`, as the NixOS unit does, so whatever is left once the server has exited is
killed.

Do not put the system's library directory on `LD_LIBRARY_PATH` yourself: its C library
replaces the server's and the server does not start. `totalblonder --bench` prints where the
libraries came from on its first line.

In a container (Docker, Podman), give it the GPU's device nodes (`/dev/nvidia*`, or
`/dev/kfd` and `/dev/dri`). Decoding on the card also needs the container's `/proc` without
hidden paths, because the decoder's sandbox mounts a `/proc` of its own: Podman
`--security-opt unmask=ALL`, Docker `--security-opt systempaths=unconfined`. Without it, live
inputs are decoded on the CPU.

Other modes:

| Command | What it does |
|---|---|
| `totalblonder --config my.toml --duration 60` | Runs in real time for 60 s and stops |
| `totalblonder --config my.toml --offline 10 --out DIR` | Makes 10 s of output as fast as it can into files in `DIR`, on a virtual clock (no live inputs) |
| `totalblonder --bench [--mix 1x1080i,4x480i]... [--gpu auto\|cuda\|hip\|ref] [--seconds 10]` | For a new card. No configuration: says what the encoders and the decoder run on (card, driver; x264; NVDEC, VA-API or software), then for each unit (`[COUNTx]FORMAT[/h264]`, comma-separated; 1080i, 720p, 480i, a mixed unit and 720p H.264 when none is named) adds units until the server no longer keeps up with real time or a run fails, and prints the most units that kept up, with their pictures/s and macroblocks/s and what the next count did. Offline on synthetic pictures, so an upper bound; decoding is not measured. Up to 96 programs, the most a server takes |

The server stops cleanly on SIGTERM.

## 3. How a configuration is organized

A configuration is one TOML file. The smallest one that runs is a carrier with one program:

```toml
[[carrier]]
id = 1                                  # the modulator's input slot, 1 to 16
destination = "udp://239.10.0.1:5000"   # where the carrier's transport stream goes

  [[carrier.program]]
  number = 1                            # the program's number in the carrier, 1 to 6
  id = "news"                           # your name for it: in logs, metrics, the schedule file
  short_name = "NEWS"                   # the name the TV shows, at most 7 characters
  virtual_channel = "20.1"              # the number the TV shows
  source_id = 1                         # the key of the channel's guide, 1 to 4095
  video = { format = "720p", max_kbps = 10000 }
```

Every other key has a default. This program has no input, so it shows a slate: a generated
picture with the channel's name. §4 adds inputs, sound and more programs.

**The sections.** The tables an operator sets come first. The `[tuning.*]` tables come last.

| Section | What it sets |
|---|---|
| `[defaults]` | What every program inherits: `video`, `audio`, `standby_input`, `captions`, `passthrough`, `importance` (below) |
| `[[carrier]]` | One QAM carrier: its modulator input slot, destination address, TSID, interface (§4) |
| `[[carrier.program]]` | One TV channel inside a carrier: its identity, inputs, video, audio and captions (§4) |
| `[input]` | Where live inputs are decoded (`decode`), and how their clock is matched to the output's (`clock`) (§5) |
| `[[input.rtmp]]`, `[[input.udp]]`, `[[input.srt]]`, `[[input.hls]]`, `[[input.file]]` | A source, one array per kind: each takes only its own keys (§5) |
| `[output]` | `delay_ms`, the time from a frame's capture deadline to its presentation; `self_check` (§10) |
| `[[output.interface]]` | A local address that carriers leave from, and the modulator port it reaches (§9.1) |
| `[guide]` | The schedule file, how far ahead the guide reaches, daylight saving time (§7) |
| `[gpu]` | Which card (`index`) |
| `[statmux]` | Sharing a carrier's bit rate between its programs (§8) |
| `[overload]` | Stepping a program down to a smaller format when the GPU falls behind (§8) |
| `[control]` | The server's one listener: the API, the web UI, the guide, viewing; the API's token (§10) |
| `[tuner]` | Viewing, the virtual tuner: watch a channel in a browser, on the control API's listener (§10) |
| `[state]` | The state file: table versions and the source ids given out, kept across restarts |
| `[telemetry]` | OpenTelemetry export of logs and metrics (§10) |
| `[modulator]`, `[modulator_plan]`, `[[modulator_plan.rf_module]]` | The modulator supervisor (§9.3) |
| `[[rating_system]]` | Parental-control rating systems of your own (§7.3) |
| `[input_secrets]` | The inputs' credentials by input id: an RTMP stream key, an SRT passphrase (§5) |
| `[lineup]` | Where the lineup is kept: one file, or a file of its own that the control API writes (§3.1) |
| `[listen]` | Where inputs listen: the one RTMP listener (`rtmp`, default `0.0.0.0:1935`), the one SRT listener (`srt`, default `0.0.0.0:9000`), and the ports UDP inputs may take, one each (`udp_ports`; default: any) (§5) |
| `[tuning.output]`, `[tuning.gpu]`, `[tuning.decode]`, `[tuning.statmux]`, `[tuning.overload]`, `[tuning.passthrough]`, `[tuning.guide]`, `[tuning.telemetry]`, `[tuning.modulator]` | Internal tuning, restated standards and values measured on one machine. Every key has a default. Change one only for a reason you can measure. |

The example configuration,
[`totalblonder.example.toml`](../crates/totalblonder/totalblonder.example.toml), has every
key with its default.

**What a program inherits.** Six keys may be set in `[defaults]`, in a `[[carrier]]` or in a
`[[carrier.program]]`: `video`, `audio`, `standby_input`, `captions`, `passthrough` and
`importance`. A program takes the nearest value: its own, then its carrier's, then
`[defaults]`. A table (`video`, `captions`) is inherited key by key. A list (`audio`) is
replaced as a whole.

```toml
[defaults]
video = { format = "480i", max_kbps = 4000 }
audio = [ { language = "eng" } ]

[[carrier]]
id = 1
destination = "udp://239.10.0.1:5000"
video = { format = "1080i" }             # this carrier's programs: 1080i, at 4000 kbit/s

  [[carrier.program]]
  number = 1
  id = "movies"
  short_name = "MOVIES"
  virtual_channel = "20.1"
  source_id = 1
  video = { max_kbps = 15000 }                            # 1080i, at 15000 kbit/s
  audio = [ { language = "eng" }, { language = "spa" } ]  # replaces the list of [defaults]
```

**Units are in the key names.** `_ms` is milliseconds, `_s` seconds, `_h` hours, `_kbps`
kilobits per second, `_bps` bits per second, `_mib` mebibytes, `_dbmv` dBmV. `_share` is a
fraction from 0 to 1: 0.02 is 2 %.

**Errors.** An unknown key is an error, so a typo cannot be silently ignored. Every error
names the full key path, the program's id (as `service`), and the line and column of the
value. It also says what is legal:

```
totalblonder: my.toml: carrier.1.program.1.audio[1].rate_kbps (service "news", line 12, column 45): 200 is not an AC-3 rate up to 448 (A/52 Table 5.18): 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448
```

When the value is inherited, the key says where it is set, for example
`carrier.1.program.2.video.format (set in [defaults])`. When a carrier's programs do not fit
its rate, the error shows the carrier's budget line by line.

**Checking a configuration.** `--check` reads and validates the whole file. It prints the
errors, and warnings for keys that load but have no effect (for example a `[tuning.statmux]`
key while the statmux is off). It depends on the file alone and starts nothing. Three
additions go with it:

- `--check --explain` prints the plan the file gives: every value, where it came from (set,
  default, or derived, and why), and each carrier's budget: its rate, the null floor, each
  program's audio and video, the tables, and what is left. `GET /api/config` on the control
  API (§10) gives the same plan, as JSON, for the server that runs.
- `--check --env` looks at what the configuration needs of this host: input, subtitle and
  schedule files, the modulator's credentials, the state file's directory and the source ids
  in it, interface addresses and their queueing discipline, free ports, the GPU's device
  node, the worker binaries.
- `--check --device` logs in to the modulator, reads its status and RF pages, logs out, and
  prints which account polls and which writes, and what the supervisor would write there
  (§9.3). With the program-table patch on
  it also looks at the patch, over telnet and FTP, and says whether the server would write it
  (§9.4). It writes nothing.

### 3.1 One file, or a host file and a lineup file

The configuration can be one file, as above, or two:

- **The host file** (the one `--config` names) says what the machine is and how it is reached:
  `[output]`, `[control]`, `[tuner]`, `[state]`, `[telemetry]`, `[gpu]`, `[tuning.*]`,
  `[modulator]`, `[input_secrets]`, `[listen]` and `[lineup]`. The server never writes it.
- **The lineup file** says what goes on the air: `[[carrier]]` and their programs,
  `[defaults]`, `[input]` and the inputs, `[guide]`, `[statmux]`, `[overload]`,
  `[[rating_system]]` and `[modulator_plan]`. The server writes it when the control API
  changes the lineup (§15.1). You may edit it too, and reload.

```toml
# the host file
[lineup]
file = "/var/lib/totalblonder/lineup.toml"   # the server writes it: its user must be able to
seed = "/etc/totalblonder/lineup-seed.toml"  # copied to `file` when `file` does not exist
file_dirs = ["/srv/totalblonder"]            # the only directories the lineup's paths may name

[listen]
rtmp = "0.0.0.0:1935"                        # the one RTMP listener, every RTMP input's
srt = "0.0.0.0:9000"                         # the one SRT listener, every SRT input's
udp_ports = [5004, 5005]                     # the ports UDP inputs may take, one each
```

Each key is in one of the two files only: a lineup table in the host file, or any other table
in the lineup file, is an error that says which file it belongs in. An error in the lineup
file names that file and its own line.

**The fences.** Whoever reaches the control API can change the lineup, so the host file
bounds what the lineup can make the server do. A path in the lineup file (a file input and its
subtitle files, the schedule file, a carrier's `file:` destination) must be inside a directory
of `file_dirs`; with none given, the lineup file names no path. With `[listen]`, an input may
listen only on a port listed there (on NixOS, the ports the firewall opens). Credentials are
never in the lineup: an input's stream key or passphrase is the server's own (it makes one
when the change that adds the input is first checked, before it is applied, and keeps it in
`input-secrets.toml` beside the lineup file), or
the host file's `[input_secrets]`, which wins. The API says the server's (`GET
/api/inputs/ID/publish`) and makes a new one (`POST /api/inputs/ID/key`); it never says or
sets the host file's.

**The seed.** When the lineup file does not exist, the server uses the seed, and copies it to
the file at a start or at a reload that is accepted; a reload that is refused or invalid
leaves the file missing, and its report says so (`--check` reads the seed and writes
nothing). Once the lineup file exists,
the seed is not read for the lineup; when it differs from the lineup in use, the reload's
report says so. To take a new seed, `PUT` it to the API (§15.1), or remove the lineup file and
reload.

## 4. Channels: carriers and programs

A **carrier** is one QAM channel on the cable, 38.8 Mbit/s, of which the server sends 38.6.
The modulator needs the rest for packets of its own (`EQAM-420B.md`). The rate is derived from
the RF module's modulation: its payload less 0.54 %, which is 38.6 Mbit/s at 256-QAM Annex B
and 26.8 Mbit/s at 64-QAM Annex B (`[tuning.output] carrier_rate_bps` sets another). On the
EQAM-420B, carrier *n* is the modulator's input slot *n* (1 to 16), and the modulator decides
which RF channel it goes out on (§9).

```toml
[[carrier]]
id = 1                                   # the modulator's input slot
destination = "udp://239.10.0.1:5000"    # where its MPTS is sent; also rtp:// or file:/path.ts
                                         # (a file grows by the carrier's rate: about 4.8 MB/s,
                                         # 17 GB an hour, at 256-QAM's 38.6 Mbit/s)
# tsid = 0x0101                          # the transport stream id (default: 0x0100 + id)
```

`udp://` sends raw MPEG-TS datagrams, and `rtp://` sends them in RTP. `file:` writes the
carrier to a file. The modulator supervisor (§9.3) leaves a `file:` carrier's slot alone.

A **program** is one TV channel inside a carrier. A carrier holds up to six programs.

```toml
  [[carrier.program]]
  number = 1                     # 1 to 6; the PIDs follow from it
  id = "wall"                    # the program's id: logs, metrics, the schedule file
  short_name = "WALL"            # the name the TV shows, at most 7 characters
  long_name = "Live Wall"        # optional: a longer name, for TVs that show one
  virtual_channel = "20.1"       # the number the TV shows; unique across the plant
  source_id = 1                  # 1 to 4095; unique, and never given to another program
  live_input = "studio"          # an input id (§5)
  standby_input = "loop"         # an input shown while the live input is away
  video = { format = "720p", max_kbps = 12000, min_kbps = 3000 }
  audio = [ { language = "eng", layout = "stereo", rate_kbps = 192 } ]
```

**The program's identity.** `id` is your name for the program. It is unique across the
plant, and logs, metrics and the schedule file (§7.1) use it. `short_name`, `long_name`,
`virtual_channel` and `source_id` are what the TV sees. The `source_id` is the key that
receivers keep the guide by. So a `source_id` once given to a program is never given to
another: the state file (`[state]`) records which program had it, and the server refuses to
start when a `source_id` is now another program's. `--check --env` says so too.

`service_type` is `digital_tv` (the default: an ordinary TV channel, ATSC service type 0x02)
or `parameterized` (service type 0x07). Use `parameterized` only for a channel with 7.1 sound
or with E-AC-3 tracks and no AC-3 one (§6). Many TVs do not show such a channel at all.

**The video format.** `format` is `"1080i"` or `"1080p"` (29.97 frames/s), `"720p"` (59.94)
or `"480i"` (29.97). Every source is scaled and fitted to the program's format. Active Format
Description and bar data tell the TV which part of the frame is picture. `max_kbps` is the
program's highest video rate. `min_kbps` and `weight` are the statmux's (§8). Set at no level
(the program, its carrier, `[defaults]`), a program is 480i at 4000 kbit/s (720p: 10000;
1080: 15000).

**The video codec.** A program's video is MPEG-2 by default, coded on the GPU. It can be
H.264 instead:

```toml
  video = { format = "720p", codec = "h264", max_kbps = 8000, preset = "veryfast", threads = 2 }
```

- H.264 is coded by libx264 in a separate sandboxed process per program (`tb-encworker`, see
  §5.1), on the CPU: about one core for a 1080i program at `veryfast` (0.82 cores measured on a
  Ryzen 7 5800X), less for 720p and 480i. Set `TB_ENCWORKER` to the binary, or put it beside
  `totalblonder` (the NixOS module does this).
- `preset` is x264's: `ultrafast`, `superfast`, `veryfast` (the default), `faster`, `fast` or
  `medium`. Slower presets look better at the same rate and need more CPU. Every preset makes
  High profile, as cable requires (at `ultrafast` the server adds x264's 8x8 transform for it).
- `threads` is x264's frame threads, 1 or 2. Each adds about a frame of delay, which must fit
  in `[output] delay_ms`. By default the server takes the most that fit, two at most. It
  refuses a number that does not fit.
- `max_kbps` is at most 11494 at 480i and 23239 at 1080i, 1080p and 720p: what the decoder
  model of H.264 transport streams allows at the level the format has (3.0 or 4.0).
- MPEG-2 and H.264 programs can share a carrier; the statmux divides the rate between them.
- `film = true` works with H.264 as with MPEG-2: a 24 frames/s source is coded as 24
  pictures a second (a 25 frames/s source as 25), and each picture tells the TV to show it
  for three or two fields (or frame periods at 720p; §5.3). Check this on your TVs first.
  Film pictures are longer, so the
  encoder's delay takes more of `delay_ms`: at the default 1100 an H.264 film program at
  1080i, 480i or 720p has room for one thread only. For two threads set `delay_ms = 1300`.
  The server says so when it loads the file.
- Check first that the TVs on the plant decode H.264 over clear QAM. Not all do.

Each program falls back on its own: live input, then standby input, then the slate. When the
live input comes back, the program switches back to it. A plant often sets `standby_input`
once, in `[defaults]`.

**The raster follows the live input.** A program codes its live input's own picture size
when cable allows that size for the program's format, so the picture is not scaled. At 480i: 720, 704, 640, 544, 528 or 352 × 480; at 1080i and 1080p: 1920 or
1440 × 1080; 720p is always 1280 × 720. A DVD source (720 × 480) goes out at 720 × 480,
passed or transcoded. Any other size is scaled to the format's own raster (704 × 480 at
480i). A change of the input's size is a stream switch (a short freeze); the standby input
and the slate are made at the size on air. To pin the format's own raster:

```toml
video = { format = "480i", max_kbps = 6000, raster = "format" }   # default "input"
```

Use `"format"` on a plant that follows SCTE 54 2024 to the letter: it asks for A/53's sizes
(704 and 640 at 480 lines, no 1440 × 1080). SCTE 43, the cable MPEG-2 standard, allows all of
the above. The metrics `video_raster_width` and `video_raster_height` say the size on air.

**A 480-line picture is 4:3 or 16:9, as the live input is.** A 480i program codes its frames
at its live input's display aspect: a 16:9 input (a widescreen DVD, an HD source on a 480i
program) makes a 16:9 frame that uses all 480 lines; a 4:3 input makes a 4:3 frame. The same holds for the 480i rung an HD program steps down to. When the input's
aspect changes, the program switches streams (a short freeze), as for a change of size. The
standby input and the slate are shown in the frame on air, with bars where their shape
differs. Without a live input the frame is 4:3. To fix the aspect:

```toml
video = { format = "480i", max_kbps = 6000, aspect = "16:9" }   # or "4:3"; default "input"
```

With `"4:3"` a 16:9 input is letterboxed; with `"16:9"` a 4:3 input is pillarboxed. Cable has
a 16:9 frame at 720 × 480 and 704 × 480 only. A 16:9 input of another 480-line width (640,
544, 528, 352) is scaled to 704 × 480 and coded as 16:9. Programs of 720 and 1080 lines are
always 16:9; there the key only decides their 480i rung. The metric `video_aspect_wide` is 1
while the frame on air is 16:9 and 0 while it is 4:3.

**Captions.** `captions` says where a program's captions come from (`from`) and which caption
services it has (`services`):

```toml
captions = { from = "auto", services = [ { language = "spa" } ] }  # the default, in Spanish
captions = { from = "input" }                                      # the input's own captions
captions = { from = "input_subtitles", services = [ { language = "spa" } ] }   # Spanish subtitles
captions = { from = "input_subtitles", services = [ { input_track = 2 } ] }    # its 2nd track
captions = { from = "input_subtitles", services = [ { language = "eng" }, { language = "spa" } ] }
captions = { from = "off" }                                        # none
```

- `from = "auto"` (the default): the server decides, all the time, while the program runs:
  - if the live input's pictures carry captions (CEA-608 or CEA-708), they are passed;
  - otherwise, if the live input has text subtitle tracks, the services are made from them
    (as with `input_subtitles`);
  - otherwise, no captions.

  The input "carries captions" once its pictures have had caption text in two frames within
  a second (the empty caption data that encoders send in every frame does not count). It
  stops carrying them after 30 seconds without caption data of any kind, or after 5 minutes
  of only the empty data. So a pause in the dialogue, or a caption encoder that sends only
  with its captions, does not switch the source back and forth.
- `from = "off"`: no captions.
- `from = "input"`: the captions that the live input itself carries (CEA-608 and CEA-708 in
  its video), while it carries them (as `auto` says it).

Whatever the source, captions are only sent from the live input. Over the standby input or
the slate there are none.

**A change of caption source happens in the running stream**, with no freeze or black: when
`auto` decides, when the input's captions start or stop, and when a reload changes
`captions`. First, what the old source put on the screen is cleared (CEA-608 erase commands;
CEA-708 windows deleted). Then the program's tables say the new caption services (the PMT
and the guide). Then the new source starts. A TV that shows captions shows the new ones with
no action by the viewer, as it does when a channel's captions begin; a few TVs pick up a new
caption service only when the viewer selects captions again. The Status page and the Watch
page say the caption source a program sends; "none" means captions are set and the input
has none to give (not an alarm).
- `from = "input_subtitles"`: each service made from a text subtitle track of the live input.
  The program must have a `live_input`.

`services` is a list of one to six caption services (default: one, `{ language = "eng" }`),
inherited as a whole list. Each has:
- `language`: an ISO 639-2 code (default `eng`). The service takes the input's first text
  subtitle track in this language, and the PMT and the guide announce the service in it.
- `input_track = N` (optional): takes the input's *N*-th text subtitle track instead,
  whatever its language.

Each service's place in the list says what it goes out on:

| Service | CEA-608 | CEA-708 |
|---|---|---|
| 1st | CC1 | service 1 |
| 2nd | CC3 | service 2 |
| 3rd to 6th | — | services 3 to 6 |

CC1 and CC3 are the two CEA-608 channels meant for captions in time with the sound: CC1 the
primary language, CC3 (on the second field) "usually used for second language captions"
(CTA-608-E §4.1). Each has a field's whole bandwidth, one character pair a frame. CC2 and CC4
share those fields and are meant for captions out of time with the sound, so a third
language has no CEA-608 channel: TVs that read only CEA-608 show the first two. CEA-708 has
six standard services (CTA-708-E §6.1); TVs offer them as CS1 to CS6. All services share the
caption channel's 9600 bit/s, which subtitles use a small part of.

A program with one service takes the input's first text track when none is in its language
or number (and logs it). With several services, a service whose track the input does not
have is left out (and its place is kept: the Spanish of `[eng, spa]` stays on CC3 and service
2 when the input has no English track). Two services may not name the same track.

The PMT and the guide (the caption service descriptor) list one CEA-608 entry, whichever
channels the CEA-608 data has (the CEA-608 data itself names its channels, CTA-708-E §4.5;
its language field "has no meaning", A/65 §6.9.2), and each CEA-708 service in its language.
With `from = "input"` (or `auto` passing the input's own), `services` gives the languages
the input's own CEA-708 services are announced in, by number (service 2 in the second
language, and so on; the first where the list is shorter).

A program sends either the input's own captions or the services it makes, never both at
once: `auto` takes the input's own while its pictures carry captions.

A live input's text subtitle tracks are, in order:
- its **subtitle files**, when it is a file input (§5, "Files": `subtitles`): SubRip, WebVTT
  or ASS/SSA files, told by their content, not their names;
- then the text subtitle tracks inside it: SubRip, WebVTT and ASS/SSA tracks in Matroska
  (`.mkv`, `.webm`), and `mov_text` (3GPP timed text) and WebVTT tracks in MP4. An MPEG-TS
  input carries no text subtitles that the server reads.

So a subtitle file in a service's `language` is taken before a track inside the file, and
`input_track = 1` is the first subtitle file. **Bitmap subtitles are not read**: PGS (Blu-ray), VobSub (DVD)
and DVB subtitles are pictures, and captions are text. A file input logs each bitmap track it
leaves out, and a program whose input has no text subtitle track logs that it has no
captions.

Of ASS, the styles' colors, italics, underline, alignment and margins are kept, and the
override tags for color, italics, underline, alignment, `\pos` and `\r`; drawings, karaoke
timing and animation (`\t`, `\move`, `\fad`) are dropped, and the server logs how many events
had them. Fonts, sizes, outlines, shadows and rotation have no counterpart in captions.

A subtitle file may also be caption bytes already: an SCC file (Scenarist, CEA-608 byte
pairs) or an MCC file (MacCaption, CEA-708 caption data with its CEA-608). These are sent as
they are, not laid out again: SCC on CC1, MCC on whatever services it carries (CC1, CC3,
CEA-708 service 1 and others). Since they carry their own channels, only a program with one
service may take one (the server refuses a list of several that names it). Their time codes count frames at 29.97 Hz (SCC; a `;` before
the frames is drop-frame, which reads as the clock) or at MCC's `Time Code Rate`.

The times in a subtitle file are the live input's own: a cue at 10 s appears with the picture
10 s after the input's first one, and again each time the file input plays from its start. So
the text stays with its pictures when the input starts late or stalls. This is why a subtitle
file belongs to a file input: its times match that media only. Nothing is shown over the
standby input or the slate. A subtitle track's cues are on the same clock: each is shown with
the picture of its time in the input.

## 5. Inputs

Every input decodes in a sandboxed worker process (§5.1). There is one array per kind of
input, and each takes only its own keys. Input ids are unique across all kinds. A program
names an input by its id, as its `live_input` or its `standby_input`. A file input may feed
several programs: each reads the file on its own. A network input (RTMP, SRT, UDP, HLS) may
feed several programs too: one socket and one decode for all of them, and each program has its
own timeline, fallback chain and audio tracks on it (each track takes the input's stream in
its own language). Two things are refused: one program taking the same network input as its
live and its standby input, and a network input shared with a program that passes its input
through (§12; give that program an input of its own). A network input decodes every audio
stream it carries, so that another program can be attached to it by a reload without
disturbing the programs it feeds.

Inputs change with a reload (§15): add, remove or re-address an input, give a program
another `live_input` or `standby_input`, attach a second program to a running input. A
program whose input changes goes down its fallback chain (a freeze of about a second, then
its standby input or the slate) and comes back up on the new input once that has run cleanly
for 3 seconds. Programs whose inputs do not change are not touched.

Video may be H.264, HEVC, MPEG-2, AV1 or VP9; audio AC-3, E-AC-3, AAC, MPEG audio or Opus. A
stream in another codec (DTS, TrueHD, AAC in LATM) is left out. An input with no audio the
server can decode gives a silent program, and the server logs a warning that says so.

RTMP and SRT inputs have no address of their own: the server has one RTMP listener and one SRT
listener (the host file's `[listen] rtmp` and `srt`, `0.0.0.0:1935` and `0.0.0.0:9000` by
default), each started while an input of its kind runs. The RTMP listener tells its inputs apart
by application and stream key, the SRT listener by stream id, which is the input's id. So adding
one is never a firewall change. Each UDP input takes a port of its own among the host's
`[listen] udp_ports`.

### RTMP (push)

```toml
[[input.rtmp]]
id = "studio"
app = "live"

[input_secrets]
studio = "wall"   # the stream key, by the input's id
```

The stream key is a credential, so it is kept apart from the input. When the lineup has its
own file (§15.1), the server makes a key for an RTMP input that has none and keeps it beside
the lineup file. It makes it when the change that adds the input is first reviewed (a dry
run), so the review and the input's page show the full address to publish to before you
apply, and Apply keeps that key. A key made for an input that is never applied is dropped
at the next review without it, or at the next reload or start. The web UI's Inputs page
shows the address with the key, and New key. To choose the key yourself, put it in the host file's `[input_secrets]` under the input's
id, as above: it wins, and the API neither says nor sets it. In the single-file mode an RTMP
input with no key there is refused. Two RTMP inputs may not have the same application and
key. The producer publishes to `rtmp://HOST:1935/live/wall`. In OBS, set the server to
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

[input_secrets]
field = "at least ten characters"       # optional: the passphrase (AES-128), 10 to 79 characters
```

The caller names the input by its stream id, the input's id: a caller with no stream id, or
one no SRT input has, is refused. `[input] srt_buffer_ms` (default 200, 20 to 5000) is SRT's
receive buffer, which SRT calls "latency", for every SRT input (it is the listener's; a caller
may ask for more).

SRT carries MPEG-TS and recovers lost packets, so it suits Wi-Fi and internet links. Because
it carries MPEG-TS, several audio streams with their languages and captions come through as
they are. The input serves one caller at a time: a new caller with its stream id replaces the
one before.

```sh
ffmpeg -re -i show.mp4 -map 0 -c:v libx264 -c:a aac -f mpegts \
  "srt://HOST:9000?streamid=field&passphrase=at%20least%20ten%20characters&pbkeylen=16"
```

Use `-map 0` so that ffmpeg sends every audio stream, not only the first.

### MPEG-TS over UDP or RTP (push)

```toml
[[input.udp]]
id = "encoder"
bind = "0.0.0.0:5004"          # a port of the host's [listen] udp_ports, no other input's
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

[[input.file]]
id = "movie"
path = "/srv/films/show.mkv"
subtitles = [ { path = "/srv/films/show.en.srt", language = "eng" } ]
```

A file is played in a loop, paced by its own time stamps. This is useful as a standby source,
and one file may be the standby input of every program. The file may be MPEG-TS, Matroska
(`.mkv`, `.webm`) or MP4 (`.mp4`, `.mov`, `.m4v`); the server tells them by their first
bytes, not by the name. Matroska and MP4 are read by the server itself, in Rust: H.264, HEVC,
MPEG-2 video, AV1 and VP9; AAC, AC-3, E-AC-3, MPEG audio and Opus; and their text subtitle
tracks, which a program may caption ("Captions" in §4). Other tracks are left out and logged.
`subtitles` gives the file's subtitle files: SubRip, WebVTT, ASS/SSA, SCC or MCC, each with
its `language` (ISO 639-2; optional). They are the input's first text subtitle tracks, before
those inside the file, and a program whose live input it is captions them as any text track
(§4, "Captions"). Their times are the file's own, so they line up only with this file.
Like every input its pictures and sound are decoded by the decoder worker (`TB_AVWORKER`,
§2). With a lineup file (§3.1) the path must
be inside a directory of the host file's `[lineup] file_dirs` (none by default), and so must
its subtitle files:

```toml
# the host file
[lineup]
file = "/var/lib/totalblonder/lineup.toml"
file_dirs = ["/srv/totalblonder"]
```

### 5.1 The decoder sandbox

totalblonder does not link libav (ffmpeg's libraries) into the server. Decoding runs in a
separate worker process, `tb-avworker`, inside user, mount, PID, network, IPC and UTS
namespaces. The worker also runs under Landlock, a seccomp filter that kills it on any
unexpected system call, and resource limits. Packets and frames cross through shared memory.
If a worker crashes, it is restarted with back-off and the program falls back meanwhile.

A worker that decodes on the card mounts a `/proc` of its own PID namespace (CUDA names its
threads through `/proc/self/task`). The kernel allows that in a user namespace only when
nothing is mounted over any part of the `/proc` the server sees. A systemd unit must therefore
not use `ProtectKernelTunables`, `ProtectKernelLogs` or `ProtectHostname`; each of them mounts
over part of `/proc`. With them, every worker ends before it starts ("the worker ended before
its Hello"), and the kernel logs `VFS: Mount too revealing`. The NixOS module leaves the three
off when the unit has the card, and shuts `syslog(2)` with a system-call filter instead. A
container needs the same: a `/proc` with no hidden paths (podman `--security-opt unmask=ALL`).

The H.264 encoder runs the same way: libx264 is only in `tb-encworker`, one process per H.264
program, in the same sandbox. Pictures go to it and coded pictures come back through shared
memory. If it crashes, the program shows its last picture for a moment (the pictures in the
encoder are lost), and a new worker starts with a key frame. `tb-encworker` is GPL-2.0-or-later
because it links libx264; the rest is MIT.

### 5.2 Where inputs are decoded

`[input]` holds two settings for every live input:

```toml
[input]
decode = "gpu"      # or "cpu"
clock = "follow"    # or "lock"
```

- `decode = "gpu"` (the default) decodes live inputs' video on the card: NVDEC on an NVIDIA
  card, VA-API on an AMD card. An input the card has no room for, by what is measured, is
  decoded in software on the CPU. An input is never refused. `"cpu"` decodes every input in
  software.
- `clock` says how a live input's time is matched to the output's. `"follow"` (the default)
  follows the producer's clock by an estimate. `"lock"` keeps an input's pictures on the
  output's frames, and its sound within a millisecond or two of them. It moves by one frame
  at a time when the producer's clock has drifted that far. `"lock"` is new: try it before
  you rely on it.

`[tuning.decode]` has the finer settings. Pictures decoded on the card stay on the card and
are scaled there.

- `decode_pool_mib` (256): the most card memory each input gets for its pictures. The server
  gives each what the inputs' pictures needed in the last run (64 MiB the first time), and
  puts as many inputs' decoders on the card as its free memory holds, by what decoders were
  measured to take (kept in the state file). Those that do not fit are decoded in software,
  the server says so at start, and they are moved onto the card when it has room.
- `inputs_per_worker` (1): how many inputs share one sandboxed decoder process. More than one
  saves about 90 MiB of card memory and 60 MiB of host memory for each input. But a worker
  that crashes or is killed then interrupts every input of its group, for the fraction of a
  second its restart takes.
- `ready_workers` (4): how many decoder workers the server keeps ready ahead of the inputs
  that will need them (0 to 64; 0: none). Starting a worker is the costly part: on an NVIDIA
  card, while a worker opens its device the card serves the running programs late for
  about 25 ms, which can make their pictures late. A ready worker has done that already. A
  program with an input that a reload adds, and a decoder whose worker crashed, take a ready
  worker and have it at once. Set it to the most inputs you add in one reload, and at least
  to the workers that may fail together. Each ready worker holds about 90 MiB of an NVIDIA
  card (none with VA-API) and about 95 MiB of host memory; if the card runs short of memory,
  ready workers are given up before any input leaves the card. It changes by a reload. It
  has no effect with `inputs_per_worker` above 1.
- `spare_cpu_cores` (a quarter of the host's cores, 2 at least): the cores kept idle. An input
  moves to software decoding only while more cores than this are idle. A reload changes it;
  no input moves because of the change itself.

**When the pool of ready workers is low.** The server makes ready workers one at a time, and
only while the running programs have room for it: every tick of the last four seconds must
have had time to spare for what a worker's start adds (2 ms and 1 ms for each input, 25 ms
at most). A plant with a 59.94 Hz program (720p) has that room only with a few inputs; a
plant without one has it up to about twenty inputs. A larger plant fills its pool at start
and does not refill it while it is on air. You then see `decoder_ready_workers` below
`decoder_ready_workers_wanted`, `decoder_ready_refill_waiting` at 1, and every 30 s the log
line "decoder workers: the pool is low and its refill waits". Nothing is wrong on air. While
the refill waits, an input that finds no ready worker starts one itself: that start can make
a running program's picture late. `totalblonder --reload --dry-run` says how many of a
reload's inputs take a ready worker. To add more inputs than the pool holds
without that cost, add them in several reloads, each no larger than
`decoder_ready_workers`, or start the server again with a larger `ready_workers`: at a
start the server makes a worker for every input and for the pool before it goes on air,
which makes the start about a tenth of a second longer for each.

### 5.3 Frame rates

Every program has a fixed frame rate: 29.97 frames a second at 480i, 1080i and 1080p, 59.94 at
720p. An interlaced program (480i, 1080i) shows 59.94 fields a second: each frame is two
fields, shown one after the other. An input can have another rate: 23.976 (film), 24, 25
(European TV, many DVDs), 30, 50 or 60. The server converts the rate for you. You set nothing
for this.

**How the conversion works.** The server shows each picture of the input for a whole number of
fields (or of frames at 720p and 1080p). The numbers follow from the two rates. For a 25
frames/s input on 480i that is 2.4 fields a picture on average, so the pictures are shown for 2
and 3 fields in turn. Film at 23.976 is shown for 3 and 2 fields: this is the usual 3:2
pulldown. No picture is shown twice in a row, and none is left out. An interlaced input at 50
fields a second is converted field by field: each of its fields is shown once or twice.

What you can still see:

- A 25 frames/s input moves a little less smoothly than film does at 23.976, because its
  pictures are shown for 2 and 3 fields in an irregular order. For film on a 25 frames/s
  file, use film mode (below).
- At 1080p (29.97 frames, no fields) a 25 frames/s input has one picture in five shown for
  two frames. That cannot be avoided at that format. Use 1080i if it matters.
- A producer whose clock is off moves the pattern by one field now and then: at 100 parts per
  million, about every three minutes. You do not see it. With `[input] clock = "lock"` (§5.2)
  this does not happen.

**The flags (`film = true`).** With `film = true` on a program (§4), a picture shown for 3
fields is sent once, with a flag that tells the TV to show its first field again. This saves
bit rate and looks better. It applies to inputs at 23.976, 24, 25 and 29.97 frames a second.
Without `film = true`, the server builds each frame from the fields itself, as before. Check
the flags on your TVs first.

**Film mode (`speed`).** Many 25 frames/s files are films. A film was shot at 24 frames a
second and was run 4 % fast to make 25. Film mode plays such a file at its true speed:

```toml
[[input.file]]
id = "movie"
path = "/srv/films/movie.mkv"
speed = "film"
```

- `speed = "film"` plays the file at 23.976 frames a second instead of 25. A film of 100
  minutes then takes 104 minutes 18 seconds.
- The picture moves as film does on US TV: 3:2 pulldown, and with `film = true` the flags.
- The sound is slowed with the picture and keeps its pitch. Voices sound as they should.
- Subtitles, the file's own and its subtitle files, move with the picture.
- You can give another speed as a ratio, for example `speed = "24/25"`. It must be between
  `1/2` and `2`.
- Use film mode only for films. Video that was shot at 25 frames a second plays too slowly.
  The server cannot tell the two apart.

Film mode works for file inputs and for HLS VOD playlists (`[[input.hls]]` with `speed`). For
a scheduled VOD playlist (§5, "A VOD playlist as a 24/7 channel"), the schedule stretches
with the media: what the playlist dates one hour after its first `EXT-X-PROGRAM-DATE-TIME`
airs 1 hour 2.5 minutes after it. The guide from its `EXT-X-DATERANGE` lines moves and
lengthens the same way. Keep the first date of the playlist fixed, so that air times stay
where they are. A live HLS playlist cannot be slowed: the server says so in the log once a
minute and does not play it. RTMP, SRT and UDP inputs do not take `speed`: the server refuses
the configuration. A program that passes its input through (§12) cannot use an input with a
speed.

## 6. Audio

A program has one to three audio tracks. Each is encoded to AC-3 (the default) or E-AC-3,
with loudness normalized to −24 LKFS and true peaks limited to −2 dBTP. With no `audio` set
for the program, its carrier or `[defaults]`, a program's tracks follow its live input: one
track for each audio stream the input carries (up to three), each in the stream's language
(English when it has none) and its channel layout, changing on air when the input adds or
drops a stream (a viewer's TV sees the new track list within a second or two). Without the
statmux (§8) a track beyond the first takes what its carrier's rate has left; a carrier
without room carries the first streams that fit and raises an alarm naming the rest. A program on
its standby input or the slate keeps the tracks its live input gave it: their number and
languages. Each track's channel layout is the source's on air (layout `auto`): a 5.1 standby
input is sent in 5.1, the slate in stereo, and the track's AC-3 descriptor in the PMT changes
with it at that frame, as broadcast does between programs and ads. Set a track's `layout` to
hold it. `audio = []` makes a
program without sound. Set `audio` to fix the tracks: languages to announce whatever the
input carries, a fixed layout, E-AC-3.

```toml
audio = [
  { language = "eng", layout = "auto", rate_kbps = 384 },
  { language = "spa", layout = "stereo", rate_kbps = 192 },
  { language = "fra", codec = "eac3", layout = "5.1", rate_kbps = 320, label = "Français" },
]
```

`language` is an ISO 639-2 code (default `eng`). `label` is an optional name for the track
in the channel's tables. Without `rate_kbps` a track takes the rate of its layout: 96 kbit/s
for mono, 192 for stereo, 384 for 5.1 and 768 for 7.1. An `auto` track takes 384, or 768
where it can reach 7.1.

**Codecs.**

| `codec` | What is sent | `rate_kbps` |
|---|---|---|
| `ac3` (the default) | AC-3 (Dolby Digital) | An AC-3 rate: 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384 or 448 |
| `eac3` | E-AC-3 (Dolby Digital Plus) | Any whole number from 32 to 640; for 7.1, 64 to 1152 |

Use AC-3 unless you know your TVs decode E-AC-3. Cable TVs are only required to decode AC-3.
A TV that cannot decode E-AC-3 plays no sound on that track.

**An ordinary channel needs an AC-3 track.** On a `digital_tv` program (the default) a program
with sound must have at least one AC-3 track (ATSC A/53 Part 3 §5.1.3.1; it holds on cable
too). Put E-AC-3 tracks beside it, as in the example above. If every track is E-AC-3, the
server refuses the file and says so. To send E-AC-3 only, set
`service_type = "parameterized"` on the program ("7.1 sound" below says how); then TVs that
cannot decode E-AC-3 play no sound, and many TVs do not show the channel at all.

It is not known what the EQAM-420B does with E-AC-3: its hardware reads the audio of every
stream. Try one channel first. The supervisor's Stream Info check expects the box to list an
E-AC-3 stream as "Unknown"; if it lists something else, the alarm says what.

The server refuses a rate the encoder cannot code for the layout. 640 kbit/s is the most an
E-AC-3 track may use: more costs video rate and adds nothing you would hear.

**Layouts.**

| `layout` | What is sent |
|---|---|
| `mono` | 1/0 |
| `stereo` | 2/0 (the default) |
| `5.1` | 3/2 with LFE |
| `7.1` | E-AC-3 only, on a `parameterized` program only: 3/2 with LFE plus two rear surrounds |
| `auto` | Follows the source: mono stays mono, stereo stays stereo, anything wider becomes 5.1 (7.1 for E-AC-3 on a `parameterized` program). The slate is stereo. |

With `auto`, `rate_kbps` is the rate for 5.1; stereo uses at most 192 kbit/s and mono at most 96.
With the statmux on (§8), what an `auto` track does not use goes to video. An E-AC-3 `auto`
track works the same way, mono, stereo and 5.1 included. One difference: E-AC-3 cannot say
"up to 5.1" in the channel's tables, as AC-3 can, so when an E-AC-3 track changes its layout
the server sends a new version of the program's PMT, timed to the first frame in the new
layout. Some TVs may restart their sound for a moment when the PMT changes (untested). The
guide (EIT) always lists such a track as 5.1 (as 7.1 on a `parameterized`
program).

**7.1 sound.** The ATSC rules allow more than 5.1 channels only on a channel of service type
0x07, a "parameterized service". To make one:

```toml
  [[carrier.program]]
  number = 3
  id = "movies71"
  short_name = "MOV71"
  virtual_channel = "20.3"
  source_id = 3
  service_type = "parameterized"
  live_input = "studio"
  video = { format = "1080i", max_kbps = 12000 }
  audio = [
    { language = "eng", codec = "eac3", layout = "7.1", rate_kbps = 768, label = "7.1" },
    { language = "eng", layout = "5.1", rate_kbps = 448, label = "5.1" },
  ]
```

- `layout = "7.1"` needs `codec = "eac3"` and a `parameterized` program; the server refuses
  it otherwise and says why. `auto` E-AC-3 tracks on such a program go up to 7.1 too.
- The track is sent as E-AC-3 in two parts: a 5.1 mix of the whole program, which every E-AC-3
  decoder plays, and the extra rear channels, which only a 7.1 decoder uses. The limiter keeps
  the 5.1 mix below −2 dBTP as well as the eight channels.
- `rate_kbps` is for both parts together: 64 to 1152. 768 (the default) is a good start. The
  5.1 part gets 5/9 of it.
- A 7.1 source fills all eight channels. A 5.1 or stereo source is not spread out: a fixed
  7.1 track sends its rear channels silent, and an `auto` track sends the source's own layout.
- **Warning: many receivers do not tune a service type 0x07 channel.** A TV that does not know
  the service type, or does not decode a codec the channel lists, is expected to leave the
  channel out (ATSC A/71 Annex B). Most clear-QAM TVs decode only AC-3. So if the program
  matters, keep an ordinary `digital_tv` channel with the same program in AC-3 as well. Both
  channels take the same input, decoded once (§5):

  ```toml
  [[carrier.program]]
  number = 4
  id = "movies"
  short_name = "MOVIES"
  virtual_channel = "20.4"
  source_id = 4
  live_input = "studio"        # the same input as movies71
  video = { format = "1080i", max_kbps = 12000 }
  audio = [ { language = "eng", layout = "5.1", rate_kbps = 448 } ]
  ```

  Neither program may pass the input through (§12) while they share it. An
  AC-3 track of the same language on the 7.1 channel (as above) also lets a TV that knows
  service type 0x07 but not E-AC-3 show the channel: the server then lists AC-3 as a second,
  "alternate" set in the channel map. None of this has been tried on a TV.
- On a channel of service type 0x02 a 7.1 input cannot be passed through (§12): it is refused
  with rule `PT-A-BROADCAST`, and the reason says that a `parameterized` program would allow
  it.

**Second audio (SAP).** Each track takes the input's audio stream in its own language. If the
input has no stream in that language, the track carries the main audio, as a station without a
second language does. The server logs this, and the gauge `audio_tracks_on_main_audio` (per
input) counts such tracks. Streams without a language label fill the tracks in order.
`input_track = N` picks the input's *N*-th audio stream instead.

| Input | Where the language comes from |
|---|---|
| MPEG-TS (UDP, RTP, SRT, file, HLS TS segments) | The ISO 639 descriptor of each audio stream |
| HLS | Each audio rendition's `LANGUAGE`, or the fMP4 track's language |
| RTMP | Nothing: tracks are taken in order |

## 7. The program guide

TVs show a guide of up to 16 days, and the server serves the same guide as XMLTV for Plex
and other DVRs (§7.4). Each program's events come from one of two places. If the
program's input publishes events (an HLS input, §7.2), those win; otherwise the schedule file
is used. Without either, the guide shows the channel name in each three-hour window
(`[tuning.guide] placeholders`).

### 7.1 The schedule file

```toml
[guide]
schedule_file = "/var/lib/totalblonder/schedule.json"
length_h = 24            # how far ahead the guide reaches: a multiple of 3, up to 384
daylight_saving = "us"   # the US daylight saving time rule (the default), or "off"
```

The server reads the file again every 10 seconds. If the file has an error, the server keeps
the last good version and logs why. A reload changes `length_h` and `daylight_saving` (the
next STT, within a second, has the new rule).

`[tuning.guide]` has the details of the guide's tables that receivers differ on:
`ett_unique_extension`, `service_location` and `placeholders`. The example configuration says
what each does. GPS time less UTC (A/65 §6.1) is 18 seconds, as it has been since 2017.

```json
{
  "wall": [
    { "start": "2026-11-26T20:00:00Z", "minutes": 60,
      "title": "Evening News", "description": "Local news and weather", "rating": "TV-PG" }
  ]
}
```

- Keys are program ids (`id` in `[[carrier.program]]`). `start` is RFC 3339; `minutes` or `seconds` gives the length.
- Optional details: `subtitle` (the episode's own title), `season` and `episode` (whole
  numbers from 1), `categories` (a list such as `["Series", "Animation"]`, the main one
  first; Plex treats `Movie`, `Series`, `News` and `Sports` specially), `date` (when it was
  made or first shown: `YYYY`, `YYYY-MM` or `YYYY-MM-DD`), `new` (`true`: a first showing,
  `false`: a repeat) and `image` (an `http` or `https` URL). All of them reach the XMLTV guide
  (§7.4). TVs show the season, the episode and the subtitle at the start of the description
  (`S2 E5 · Pilot: …`), and the categories as genres (A/65's list: `Movie`, `News`,
  `Sports`, `Comedy`, `Drama`, `Sci-Fi`, `Children`, …, and `Animation`, `Kids`, `Science
  Fiction`; a category not in the list reaches XMLTV only). When no category is one of the
  general ones (Education, Entertainment, Movie, News, Religious, Sports, Other), the server
  adds one for TVs: Sports for a sport, News for news, Entertainment otherwise. The TV guide's
  tables have no field for the date, the first showing or the image. A key of the
  wrong kind (`"season": "2"`), a season or an episode of 0, a date that does not exist or an
  image that is not an `http` URL is an error in the file.
- `rating` is a US TV or MPAA rating (`TV-G`, `TV-14-DLSV`, `MPAA-PG-13`, …).
- `ratings` rates the event in a rating system of your own (`[[rating_system]]`); see the
  comments in `src/schedule.rs`.
- Events must not overlap, and two events may not start in the same minute.
- On TVs, the server cuts a title to 96 characters, a description to 1,000 characters and an
  event to a little over 12 days. These are limits of the guide's tables. They apply to the
  events of an HLS playlist (§7.2) too. The XMLTV guide (§7.4) keeps up to 400 characters of
  a title and 8,000 of a description, and the whole length.
- A title must have text.
- A program's guide has at most 36 events in a three-hour window, and at most 4,000 characters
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
| `X-SUBTITLE`, `X-SEASON`, `X-EPISODE`, `X-DATE`, `X-IMAGE` | As `subtitle`, `season`, `episode`, `date`, `image` in the schedule file |
| `X-CATEGORY` | Categories separated by commas (`"Series,Animation"`) |
| `X-NEW` | `YES` for a first showing, `NO` for a repeat |
| `X-GUIDE="NO"` | Keeps the span out of the guide |

Spans shorter than a minute (bumpers, promos) are left out, and so are spans marked
`X-GUIDE="NO"`. A span with a bad `X-RATING`, number, `X-NEW`, `X-DATE` or `X-IMAGE` is left
out, with a warning in the log. The program before such a gap is stretched to the next one across gaps of up
to five minutes, so the guide has no holes.

### 7.3 Ratings

The PMT and the guide carry each event's rating, so a TV's parental controls work. US ratings
are limited to the combinations CTA-766 permits. `[[rating_system]]` adds a system of your own
(sent as a Rating Region Table). See the comments in the example configuration.

A program's PMT must fit one section (1,024 bytes, over several transport packets) with the
longest rating an event can have. The server checks this when it reads the configuration, and
refuses a lineup that does not fit; only a lineup with long track labels and rating systems of
your own comes near it. The longest US rating takes 16 bytes. Each rating system of your own takes up to
75 bytes plus 2 for each dimension. An audio track takes 29 bytes, and 10 more plus its
`label` if it has one; captions take 9 bytes for the first caption service. If the server
refuses a lineup, use fewer audio tracks, shorter labels or fewer rating systems.

### 7.4 The guide for Plex and other DVRs (XMLTV)

A DVR that tunes the carriers with an HDHomeRun (Plex, Jellyfin, Emby, Channels) cannot read
the guide in the signal. It looks for listings on the Internet, which do not know these
channels. Give it the server's guide as an XMLTV document instead:

```
GET http://<control API>/guide.xml
```

The document is the guide the TVs have, made from the same events at the same moment: the
schedule file's and the HLS inputs' events, the placeholders where a window has none, and the
details the TVs cannot show (the episode's title, season and episode, categories, date,
first showing or repeat, image). The text is whole: a title up to 400 characters, a
description up to 8,000. It also has every event after the TVs' last window (`length_h`).
The server makes it again on each request from the guide of the last table rebuild (every
10 s). Channels that are hidden from the guide are left out.

Each channel's `id` is its program id; its names are `20.1 NEWS`, `20.1`, `NEWS` and the
long name. Plex matches them to the HDHomeRun's channels by number.

The server's one listener (`[control] bind`, `0.0.0.0:8090` by default) serves the guide to
anyone who reaches it, by its address or by any name, with no token (§10).

In Plex: **Settings → Live TV & DVR → Set up Plex DVR**. Choose the HDHomeRun. When Plex asks
for a guide, choose **Have an XMLTV guide on your server? Click here to use that instead**,
enter `http://<server>:8090/guide.xml`, and check that each channel is matched to itself.
Plex reads the guide again on its own schedule; **Refresh Guide** in the DVR's settings
reads it at once.

## 8. Bit rate: the statmux

Each carrier's video bit rate is shared between its programs by how hard each is to encode at
the moment, between each program's `min_kbps` and `max_kbps`. This is the statmux, and it is
on unless the lineup turns it off:

```toml
[statmux]
enabled = false   # every program at its max_kbps; the ceilings must fit the carrier
```

A program showing its slate is held at its floor. The sum of the programs' rates never
exceeds the carrier: a program's rate is lowered before another's is raised. `weight` in a
program's `video` table gives it a larger or smaller share. H.264 programs take part as
MPEG-2 ones do; their quantizer is mapped onto MPEG-2's scale, so the two codecs are compared
at about equal quality, not equal rate.

`min_kbps` defaults to a quarter of `max_kbps`, and 1000 at least. `weight` defaults to 1.0.
With the statmux off, the server warns about a `min_kbps` or `weight` you set, because they
have no effect. `[tuning.statmux]` holds the statmux's own tuning: `alpha` (the complexity
exponent), `max_step_share` (the largest change of a program's share in one step) and
`min_change_share` (the smallest change it makes).

**Overload.** When the GPU cannot keep up, programs step down to a smaller format (by
default 480i): as many as it takes to shed the work that does not fit, one switch after
another. Programs of the lowest `importance` go first; a higher `importance` is kept longer
(the default is 0). Among programs of one importance, those go first that lose the least
picture: a program fed by a 480-line input loses nothing at 480i, so it steps before a
program fed in HD. A busy decoder sheds the lowest-importance program first too. A step
that loses picture is made when 2 % of the pictures are lost; a step that loses none is
made for less, when something is lost in at least half of the last ten seconds. One late
tick now and then steps nothing. After `recover_s` (300 s) in which the GPU has had room for one, a program steps
back up, one every `recover_s`, those that lost picture first; they stop where the room
ends.

```toml
[overload]
enabled = true      # (the default)
recover_s = 300

[[carrier]]
id = 1
destination = "udp://239.10.0.1:5000"

  [[carrier.program]]
  number = 1
  id = "wall"
  short_name = "WALL"
  virtual_channel = "20.1"
  source_id = 1
  importance = 1                                               # kept longer than importance 0
  video = { format = "1080i", max_kbps = 15000, ladder = ["720p", "480i"] }
```

`ladder` in a program's `video` sets the formats it may step down to, each smaller than the one
before. `[]` means none. Without it a program has a default ladder: each rung is the next
format that takes at least a fifth less work than the one above. That is 480i under 1080i,
1080p and 720p. With `[overload] ladder_1440 = true` a 1080-line program first steps to
1440×1080 (a quarter less work, the same height) and then to 480i; this raster is legal on
cable, but check it on your TVs before you turn it on. A ladder may also name `"1080i1440"`
or `"1080p1440"` itself. A program that follows its input's raster never codes a wider
picture than its rung: on the 1440×1080 rung an HD input is coded at 1440. `[tuning.overload]` sets when steps are made and how many:
`window_s` (10), the window over which the pictures given up are counted; `threshold_share`
(0.02), the share of them at which programs step down; and `headroom_share` (0.1): a
decision sheds the work that did not fit and this share of the work that did. Raise it if
the log shows one round of steps followed by another. An H.264 encoder that cannot keep up
on the CPU counts the same way: pictures it had no room for, and coded pictures that came
too late, step programs down.

## 9. The modulator

### 9.1 Network

The EQAM-420B takes carriers 1–8 on its GIGE1 port and carriers 9–16 on GIGE2. Give each
port an address on a network of its own. Then name this host's address on each network, and
the port it reaches:

```toml
[[output.interface]]
address = "192.0.2.1"        # this host's address on GIGE1's network
modulator_port = 1           # carriers 1-8 leave here
multicast_ttl = 1

[[output.interface]]
address = "198.51.100.1"     # this host's address on GIGE2's network
modulator_port = 2           # carriers 9-16 leave here
multicast_ttl = 1
```

Each carrier leaves on the interface of its modulator port: the box takes slot *N* only on
its own port, so the slot decides. With only one interface, every carrier uses it, and
`modulator_port` may be left out. With several interfaces, a carrier whose port has none is
an error. Each interface has its own pacer
thread. A reload changes an interface's `multicast_ttl` on the sockets that send; its
address, port and the list of interfaces need a restart.

Multicast with TTL 1 on a network where the box is the only receiver reaches it whether or not
the switch handles IGMP.

**A carrier's destination.** Carrier *N* is the box's slot *N*: give it a multicast group of
its own and a port, for example `udp://239.10.0.N:5000` (on the Carriers page, or
`destination` in the lineup). The supervisor writes that group and port into the slot's
stream table (§9.3), and the carrier leaves on the interface of the slot's port (above). Any
group in 239.0.0.0/8 that nothing else on those networks uses will do; `rtp://` works too.

### 9.2 Settings the box needs

Make these changes once, by hand, in the box's web interface:

1. **MPTS mode.** The box passes tables through only in MPTS mode, so channel numbers, names
   and the guide come from totalblonder.
2. **Configuration mode: Manual.** In Automatic mode, the box rebuilds its stream table from a
   flash file at boot, which this firmware does incorrectly (defect B in
   [`notes/corruption-48.md`](notes/corruption-48.md)). Manual mode avoids that.
3. **GigE addresses**, as in §9.1.

### 9.3 The supervisor

The `[modulator]` table turns on a supervisor that logs in to the box's web interface, reads
its configuration and status, and compares them with the configuration file. `[modulator]`
says how the box is reached (a host key); `[modulator_plan]` says what the box should hold
and how the supervisor makes it so (part of the lineup, which the control API changes, §15.1).

**The box is this server's, all of it.** totalblonder is authoritative and the box follows
it. Whatever the box holds in its stream table and its RF plan, the supervisor writes it back
to the plan. Nothing on the box is "someone else's": a stream another person or another
server put in a slot is cleared or written over. The few settings it does not write are the
ones that would cut it off from the box (its addresses, its passwords): see "What it never
writes" below.

```toml
[modulator]
enabled = true
url = "http://192.0.2.50"                # the box's management address
credentials_file = "/run/credentials/totalblonder.service/eqam"

[modulator_plan]
level_dbmv = 40                          # the output level, 28 to 41

  [[modulator_plan.rf_module]]                # exactly four, modules 1 to 4 in order
  first_rf_channel = 2
  modulation = "256b"                    # "256b" (the default) or "64b"
  channel_plan = "std"                   # "std" (the default), "hrc" or "irc"

  [[modulator_plan.rf_module]]
  first_rf_channel = 6

  [[modulator_plan.rf_module]]
  first_rf_channel = 10

  [[modulator_plan.rf_module]]
  first_rf_channel = 14
```

With `enabled = true`, `url` and `credentials_file` are required. The `[modulator_plan]` is
the lineup's: a new install has none, and until it has one the server reads nothing from the
box and writes nothing to it (`--check` warns so; the Modulator page says so). Give it on the
web UI's Modulator page (output level, the first RF channel of each module) and
apply it on the Line-up page: the supervisor starts with it, without a restart. A plan needs
`level_dbmv` and the four RF modules. Each RF module is a block of four carriers in a row: module 1 sends slots 1–4,
module 2 slots 5–8, and so on. `carriers_on` turns a module's four carriers on or off. By
default a carrier is on where the file configures a carrier sent to the network for its slot,
and off everywhere else. A carrier's rate follows its module's `modulation` (§4).

- **The credentials file** holds the Administrator's user name and password on lines 1 and
  2, and the read-only account (the box's Guest) on lines 3 and 4. Give both: the supervisor
  reads the box as Guest and logs in as the Administrator only to write (see "Logins"
  below). The Administrator's lines are also the login for the program-table patch (§9.4),
  which uses telnet and FTP.
- **It always writes back** whatever differs, and only when the box's admin page, read just
  before the write, shows Manual mode. There is no dry-run mode: to see what it would write
  to a box, run `--check --device` (below) first; to hold its writes, pause it (below). A
  lineup that still sets `[modulator_plan] mode` is refused, with the key named as removed.

**What it writes.** The whole stream table and the whole RF plan:

- **Every input slot, 1 to 16.** The slot of each carrier sent to the network (`udp://` or
  `rtp://`) gets its URL and the name `TB1` … `TB16` (by slot). Every other slot (a `file:`
  carrier's, a slot no carrier names) is cleared: no URL, no name, whatever it held. Pro:Idiom
  is off in every slot.
- **The RF plan**, in every module: the first channel, the QAM mode, the channel plan, each
  carrier on or off, the output level, and the CW test carrier off.

**What it never writes.** The box's own network addresses (the control port and both GigE
ports), its gateway and masks, the Administrator and Guest passwords, the configuration mode,
the TS mode (MPTS), the clock, syslog and IGMP settings, the EAS settings, and the actions
(reboot, flush, delete). These are set by hand, once; a mistake in them could lock the server
out of the box.

**Guards.** A write is checked before and after:

- It waits until two status polls in a row (a minute) show the same difference.
- It reads the form, checks every field is the one it expects, posts every field, and reads
  the form and the status page back. A write that does not read back, or that fails after it
  has posted, stops every write of the supervisor with the alarm `WritesHalted` and an error
  in the log (`device write FAILED`). It is not tried again until you resume the writes (below),
  or the supervisor starts again (a restart of the server, or a reload of `[modulator]`).
- At most one reconcile in 10 minutes and three a day. A difference that comes back after
  three writes stops writes too: something else is changing the box.
- Nothing is written while the box is not in MPTS mode, or unless the admin page, read by
  the write itself as the Administrator, shows Manual mode.

**Halted writes.** `/healthz` says `degraded: the modulator's writes are halted: …`, and the
web UI raises the major alarm "Modulator writes halted". The Modulator page (under
Output in the web UI's menu) shows why, each value the write meant beside what the box read back, and
a **Resume writes** button. From a shell, see why:

```sh
curl -H "$AUTH" -s http://127.0.0.1:8090/api/state | jq .modulator_writes
```

`halted` gives the form (`statusedit` or `qamconfig`), the error, and each value the write
meant (`expected`) beside what the box read back (`observed`). Find out what changed on the
box (a person at its web UI, another server, a firmware fault), put it right, then resume:

```sh
curl -H "$AUTH" -X POST http://127.0.0.1:8090/api/modulator/writes/resume
```

The supervisor writes again at once, within its limits (one write in 10 minutes, three a
day), and halts again if the box still does not take the write. The pause's
`/api/modulator/resume` does not lift a halt.

Run `totalblonder --config my.toml --check --device` before you point a server at a box. It
reads the box (with the read-only account when there is one, and logs out), says which
account polls and which writes, prints what the supervisor would write there, value by value,
and writes nothing. To start a server at a box whose state you do not know, pause the
supervisor as soon as it is up and read its drift alarm before you let it go on.

- **Alarms:** unreachable, not in MPTS mode, not in Manual mode, drift, writes halted, a
  write aborted, a write waiting for the admin session, reboot, an input absent, an RF module
  not locked, oversubscription, rising TS sync errors, programs that differ from what is
  sent, event-log lines that matter, no login left, and the two alarms of the program table
  (§9.4).
- **Polling:** `[tuning.modulator] status_interval_s` (30, 10 to 3600) is how often the
  status page is read.

The supervisor can only send a fixed list of requests. It cannot reach the page that changes
network settings, passwords, reboots or deletes, except for one bare read of that page
(`notes/device.md`).

**Logins.** The box admits one Administrator session (a second login ends the first) and
four Guest sessions; a login holds its place until it is logged out or has been idle for 15
minutes.

- The supervisor reads the box in one Guest session, kept while it runs and logged out when
  it stops.
- It logs in as the Administrator only to write, and once an hour to check that the box is
  in Manual mode. Each time it logs in, reads the admin page, writes if a write is due and
  the page shows Manual, and logs out: a few seconds.
- If you are logged in as the Administrator, the hourly check leaves you alone. A write
  waits 15 minutes, with the alarm "Modulator write waiting for the admin session", then
  logs you out and writes. Pause the supervisor (below) to keep the session longer.
- Without lines 3 and 4 in the credentials file the supervisor reads and writes as the
  Administrator and holds that session all the time, as older versions did, and logs a
  warning at start.

`--check --device` and the helper scripts each take one more login: log out after the
scripts (`tools/eqam_logout.sh`).

To keep the box's own log, point its syslog at your log store in its admin page. Logging
starts at the box's next boot.

**Using the box's web UI.** Log in as Guest to look: the supervisor does not get in your way.
To change something as the Administrator, pause the supervisor first, so that no write
logs you out or writes over your change, and let it go on when you are done (it goes on by
itself after the time asked for):

```sh
curl -H "$AUTH" -X POST 'http://127.0.0.1:8090/api/modulator/pause?minutes=30'   # 1 to 1440; 30 by default
curl -H "$AUTH" -X POST http://127.0.0.1:8090/api/modulator/resume
```

While it is paused the supervisor does not write and does not log in as the Administrator;
it goes on reading the box as Guest (without a read-only account it stops reading too).
`device_paused` is 1 and `/healthz` says `degraded` with the time left. What you change by
hand in the stream table or the RF plan is written back to the plan once the supervisor goes
on: change the plan (the lineup) to keep it.

**Changing the supervisor's settings.** `[modulator]`, `[modulator_plan]` and `[tuning.modulator]` change by a
reload (§15): the supervisor logs out and starts again with the new settings. No carrier is
touched. A pause in force holds for the new supervisor.

### 9.4 The program table and its patch

The box's firmware has a defect that the server repairs in the box's memory. A program of
the box, `mux_sync`, keeps a table of the programs in each stream. Every 30 seconds it builds
the table again, but it clears only the first few bytes first. So the table grows. With two
programs on a carrier it overruns its memory after about 86 hours, and the box then writes
over other memory
([`notes/corruption-48.md`](notes/corruption-48.md) §2a and §9).

The repair is a patch of one instruction in the running `mux_sync`, so that it clears the
whole table. The patch is in RAM only: nothing in the box's flash or files changes, and no
program of the box is stopped. A reboot of the box, or a restart of `mux_sync`, removes the
patch. The server puts it back.

```toml
[modulator.program_table]
patch = true              # keep the patch in the box (the default)
check_interval_min = 360  # how often the patch is checked: 5 to 720
alarm_after_h = 24        # alarm when the table was not known cleared for this long; 0: no alarm
```

- **When.** The server checks the patch when the supervisor starts, at once when the box has
  rebooted (it waits until the box has been up for 2 minutes), and every
  `check_interval_min`. Each check first looks: where the patch is in place, it writes
  nothing. Where it is missing, it writes one word, and looks again 75 seconds later to see
  that the table is now cleared.
- **A pause holds it** as it holds the writes of the web forms.
- **Guards.** The server writes only to a box with firmware 1.1.13, with exactly the
  `mux_sync` binary of that firmware, loaded as expected, and with the expected instructions
  around the one it changes. If any of these does not hold, it writes nothing, raises the
  alarm `TablePatchTrouble` once with the reason, and tries again one check interval later.
  If the box does not answer, it tries again after 1 minute, then 2, 4 and so on.
- **The account.** The check uses telnet and FTP on the box (ports 23 and 21 of the address in
  `url`), with the Administrator account of lines 1 and 2 of the credentials file. The box
  has one Administrator password for its web interface, telnet and FTP. This is so even when
  the supervisor polls the web interface with the read-only account of lines 3 and 4.
- **Telnet and FTP are clear text.** At each check the Administrator's password crosses the
  network between the server and the box's control port unencrypted, as it does when you use
  the box's web interface. Keep that network private: a direct cable or a VLAN of its own,
  with no other hosts on it. The server does not log the password, print it or put it in a
  metric.
- **What the server can send.** A fixed list: ten telnet command lines and three file
  transfers. It cannot stop or start a program on the box, reboot
  it, or write a file other than its own small tool in `/tmp`, which it removes after each
  check.
- **To turn it off:** `patch = false`, by a reload (§15). The server then does not use telnet
  or FTP. A patch that is already in the box stays until the box's next boot.

Watch these:

| Metric or alarm | What |
|---|---|
| `device_table_patch_in_place` | 1: the last check found the patch and a cleared table, and the box has not rebooted since. 0: not so, or not yet. No value: not checked yet, or the patch is turned off |
| `device_table_patch_seconds_since_check` | Time since a check last found the patch in place |
| `device_table_patch_writes_total`, `device_table_patch_seconds_since_write` | Writes by this server since it started, and the time since the last one. Each write is one `warn` line in the log (`device write: program-table patch: …`) |
| `device_table_patch_runs_total{result}` | Checks, by result: `in_place`, `written`, `refused` (a guard did not hold), `failed` |
| `device_table_patch_trouble{reason}` | 1 for the reason that stands now: `firmware`, `binary`, `address_map`, `context`, `site_word`, `login`, `link`, `process`, `not_effective` and others |
| `device_seconds_since_table_reset` | How long the table can have gone without being cleared: since the box's boot, or since the last good check. With the patch in place it stays under the check interval |
| Alarm `TablePatchTrouble` (in the web UI: "Modulator program-table patch not working") | The patch is not known to be in place and working, with the reason. A guard that does not hold raises it at once; a box that does not answer, from the second failed check |
| Alarm `ProgramTableUncleared` (in the web UI: "Modulator program table not cleared") | `device_seconds_since_table_reset` is past `alarm_after_h`. With `TablePatchTrouble` it means: the table is growing and the server cannot stop it. Find the reason. A reboot of the box starts the table anew, and takes every carrier off the air while the box boots |

`totalblonder --check --device` says whether the patch is in place and whether the server
would write it. It only looks.

To work on the patch by hand, or to take it out again, use `tools/tablepatch/apply.py`
(`check`, `dry-run`, `apply`, `revert`).

## 10. Monitoring

**Control API** (`[control]`: `enabled`, default true; `bind`, default `0.0.0.0:8090`, the
server's one listener). The web UI, the guide, `/healthz` and viewing are open to anyone who
reaches the listener. The API needs a token (below). The read-only routes:

| Path | What |
|---|---|
| `/healthz` | `ok`; `degraded: ` and why: while an experiment is set (§13), a program is forced, the modulator's supervisor is paused, the files on disk are not what runs, or no decoder worker can be started (below) |
| `/api/metrics` | Prometheus text: per carrier, program, input, audio track and the modulator |
| `/api/state` | JSON: `series`, the same values as the metrics; `passthrough`, each opted-in stream's mode and reasons (§12) |
| `/api/config` | JSON: the plan the server runs, as `--check --explain` prints it (§3) |
| `/api/live` | JSON: the plant now, made twice a second: per carrier its rates, statmux pool and null share; per program its rates, source (`live`, `standby`, `slate`), force and format; per input whether it delivers; the GPU's ticks; `/healthz`'s reasons; the alarms |
| `/api/alarms`, `/api/events?since=N` | JSON: the alarms, and the last 512 events (below) |
| `/api/modulator` | JSON: the modulator's 16 slots as the plan wants them and as the box showed them, the drift, a pause and its time left, why a write is held back (§9.3) |

**The API's token.** Every path under `/api/` except `GET /api/channels` and `GET
/api/auth`, and every request that is not a `GET` or a `HEAD`, needs the API's token in an
`Authorization: Bearer` header. Without it, or with a wrong one, the answer is 401
"unauthorized". The token is the text of a file that the server makes at its first start
(32 random bytes, 43 characters, readable by the server's user only):

| Where the server runs | The token file | Read it with |
|---|---|---|
| NixOS (the module) | `/var/lib/totalblonder/api-token` | `sudo cat /var/lib/totalblonder/api-token` |
| By hand, as your user | `$XDG_CONFIG_HOME/totalblonder/api-token`, else `~/.config/totalblonder/api-token` | `cat ~/.config/totalblonder/api-token` |

`[control] token_file` names another file. To use your own token, write it in the file
before the server starts (one line, no spaces). To make a new token, delete the file and
restart the server: the old token stops working. An empty file stops the server at start,
with the path in the error. The server logs the file's path, never the token.
`GET /api/auth` gives the path without a token (the web UI shows it at sign-in).

From a shell, put the header in a variable once:

```sh
AUTH="Authorization: Bearer $(sudo cat /var/lib/totalblonder/api-token)"   # on nixark
AUTH="Authorization: Bearer $(cat ~/.config/totalblonder/api-token)"       # a dev machine
curl -H "$AUTH" http://127.0.0.1:8090/api/state
```

The curl commands in this guide use `$AUTH`. What needs no token: `/` and the web UI's
files (`/ui/`), `/guide.xml`, `/healthz`, and viewing (`/api/channels`, `/stream/<id>`,
`/player/`). Prometheus scrapes `/api/metrics` with the token: give it
`authorization: { credentials_file: /var/lib/totalblonder/api-token }`, or copy the token
where it can read it.

**Alarms.** The server raises an alarm when a program airs its standby input (minor) or its
slate (major) though it has a better input configured, when a program is stepped down, when
the GPU is at its limit (half the ticks of 10 s at reduced effort, or a picture given up),
when no decoder worker can be started, when the files on disk are not what runs, when the last
reload of the files was refused or invalid, when the self-check finds faults, and for the
modulator (§9.3). A new alarm stays `new` until acknowledged; acknowledged it stays while its
condition stands and then goes; one whose condition went before anyone acknowledged it stays
`cleared` until acknowledged. Acknowledge one or all:

```sh
curl -H "$AUTH" -X POST http://127.0.0.1:8090/api/alarms/source%3Anews/ack   # one, by its key
curl -H "$AUTH" -X POST http://127.0.0.1:8090/api/alarms/ack                 # all
```

Alarms are in memory: after a restart, what still stands is raised again as new. The event
log (`/api/events`) says what happened: sources, forces, formats, inputs that went or came
back, reloads, the modulator's writes, alarms. It is the operator's short memory; the log over
OpenTelemetry (§10) is the record.

**When decoder workers cannot be started**, `/healthz` says `degraded: decoder workers:
none could be started since <time> (<n> starts failed; the last: <error>); see the log`,
and the gauge `decoder_workers_failing` is 1. That is said once two starts in a row have
failed, whether the workers are made ahead (`ready_workers`) or started by an input that
found none ready; one failure that the next start recovers from is not said. It clears at
the next worker that starts. Look in the log for "a decoder worker could not be made ready
ahead" and "worker could not be started": a worker that ends before its `Hello` usually
means its sandbox cannot be set up (on nixark, the unit's hardening kept it from mounting
its /proc; §5.1). An input without a worker is on its fallback chain, so nothing may look
wrong on air until an input goes live.

The gauge `state_persisted` is 1 when the server keeps table versions and source ids in a
state file across restarts (`[state] file`, or `state.json` in `$STATE_DIRECTORY`), and 0
when it keeps nothing.

Each audio track's series carry `carrier`, `program`, `track` and `codec` (`ac3` or `eac3`)
labels. `audio_channels` is the layout on air: 1, 2, 6 or 8 (7.1). `audio_encode_failed_total` counts frames the encoder failed on; each was sent as a
silent frame, so the sound has a gap but the stream does not.

Every encoder series (`encoder_*`) has a `service` label (the program's id) and a `codec` label (`mpeg2`, `h264`). For
MPEG-2 programs: `encoder_shed_total` counts the pictures the encoder gave up because a
tick would not have ended by its deadline (each is one frozen frame on the channel), and
`encoder_reduced_total` the pictures it coded with less effort for the same reason (no
frozen frame: the picture is there, at about 3 % more bits or as much less quality);
`video_ticks_reduced_total` counts the ticks coded so. The encoder sheds effort first and
pictures only for what that does not cover. A steady gain of `video_ticks_reduced_total`
(half of the ticks and more) means the card is at its limit; the overload governor then
steps the programs whose step costs no picture. For
H.264 programs watch `encoder_shed_total` and `encoder_late_total` (the CPU does not keep
up), `encoder_delay_ms` (from a picture to its coded picture; it must stay well under
`delay_ms` − 600), `encoder_worker_restarts_total` and `encoder_circuit_open` (1: the worker
keeps failing and is paused).

**A video PID never runs dry.** The modulator drops a whole carrier for about half a second
when a video PID runs dry by its reckoning. The server keeps every video PES at
least 66.7 ms clear of that: when no picture of a program is ready in time it sends a repeat
of the last picture, and the program goes on at its next key frame. Watch, per
program (`carrier`, `program` labels):

| Metric | What |
|---|---|
| `video_buffer_dry_margin_microseconds` | The least margin of the last half second: how long before the video buffer would have run dry by the modulator's rule the PES began. About 400,000 for our encoders; 76,700 while repeats fill; below 66,700 only for a stream that runs at its cap: a passed stream whose own coding leaves less, or the encoder of a program that does not pass video |
| `video_buffer_dry_over_total` | PES that began less than 66.7 ms from that edge |
| `video_dry_margin_least_microseconds{stream}` | Over the last minute, the least margin of the PES of a passed stream (`stream="passed"`) and of the encoders (`"encoded"`). A passed stream is planned to keep 66,700 or more wherever its own rate allows; less means its own coding leaves less, and the carrier depends on the box's slack (about 0 for a stream at its cap) |
| `video_dry_margin_p1_microseconds{stream}` | The first percentile of the same: how close the channel runs, not only its worst moment |
| `video_dry_pes{stream}` | PES counted in that minute. With 0 (an encoder's minute while its program passes) the two above are not exported for that stream: no data, not a margin of 0 |
| `video_repeats_total{cause}` | Repeats sent: `missing` (the encoder or passed stream had not delivered), `waiting` (the next picture may not enter the buffers yet, at a switch), `late` (it came too late and was dropped), `resync` (pictures up to a key frame were being dropped) |
| `video_repeats_refused_total` | A repeat was due and the stream's syntax allowed none (a warning in the log): the carrier may drop |
| `video_resync_dropped_total` | Pictures dropped after repeats until a key frame |
| `video_end_codes_moved_total` | End codes taken off a stream's last access unit and sent on the last repeat (a switch whose new stream came late) |

The checker's rule `EQAM-VIDEO-DRY` (S1) says the same from the output alone.

**A missing series means no data.** A series whose value would be "nothing measured" is
left out of `/api/metrics`, `/api/state` and the OpenTelemetry export until there is a value,
rather than shown as 0: the margins above before a program's first PES or in a minute with no
PES of that kind, `pcr_interval_max_microseconds` before two PCRs,
`video_dts_margin_min_microseconds` before the first access unit, `decoder_card_use_percent`
where the card does not report it, `decoded_picture_spare_ms` before the first picture, a
passed stream's hold, sync and loudness gauges before they are measured, and each `device_*`
series until the modulator has reported it. In a dashboard, an absent value is a gap, not a
zero.

**Built-in stream checker.** With `[output] self_check = true` (the default), an independent
checker (`tb-ts-verify`) reads every carrier's output as it is sent. Its findings appear in the
metrics and the log. The same checker runs on files:

```sh
tb-ts-verify capture.ts
```

A capture of a whole carrier is checked as above. A stream of one program taken out of a
carrier, such as a viewer's stream of the virtual tuner, is checked with `--partial`
("Checking a viewer's stream", below).

**OpenTelemetry.** `[telemetry]` sends log lines, structured events and every metric to an
OTLP/HTTP endpoint (for example VictoriaLogs and VictoriaMetrics). [`SERVER.md`](SERVER.md)
lists the events. It is off by default:

```toml
[telemetry]
enabled = true
logs_url = "https://monitoring.example:9428/insert/opentelemetry/v1/logs"
metrics_url = "https://monitoring.example:9428/opentelemetry/v1/metrics"
instance_name = "plant1"    # default: the host's name
```

Set `logs_url`, `metrics_url` or both. `[tuning.telemetry]` sets `metrics_interval_s` (10),
`summary_interval_s` (10 when logs are exported, else never) and `timeout_s` (5).

**The operator's web UI** is on the server's one listener:
`http://<server>:8090/` (it sends you to `/ui/`; signing in is below). The tree on the left picks the page.
*Status* shows the plant, the encoder's load, the alarms (Acknowledge, or Reset for one that
cleared), each carrier's fill and programs, the inputs and the last events, live; the strip
under the title says only what is wrong. *Event Log* has the last 200 events. *Line-up* edits
the lineup in a table, or one program at a time with Edit; each edit waits under Pending
changes: Check is a dry run with the reload's report, Apply applies exactly what was
checked, with `If-Match`, so a lineup changed meanwhile is refused with 412 and Re-read
takes it up. *Line-up* also adds a program (a carrier and an id; it then opens the program's page, with
its number, channel and source id filled in) and removes one, and the program's page sets its
audio tracks (language, layout, codec; up to three). The *Defaults* box sets what every
program takes when it and its carrier say nothing: format, max rate, standby input and audio
tracks. A program with no tracks anywhere has no sound, and the table says so.
*Inputs* and *Carriers* edit the same pending changes: add an input by its kind
and id, change where it listens or what it reads, and remove it once nothing uses it (its
*Used by* column says what does); add a carrier on a free slot, change its destination,
interface, TSID and what its programs inherit, and remove it once no program is on it. So an
input added, a program pointed at it and the old input removed are one Check and one Apply.
An RTMP or SRT input's page says where to send its stream, with the key the server made for
it, and New key makes another (the producer with the old one is cut off). A new UDP input
takes the first free port of the host's `[listen] udp_ports`; a port the host does not open
is refused by Check. *Modulator* shows the box's
16 slots, desired against observed, with pause and resume, and, when the box did not take a
write, why the writes halted and a Resume writes button (§9.3). **Watch** beside a program
(on *Status* and in the line-up table) opens the *Watch* page, which plays that channel live,
picture and sound, as it goes out on the cable. Its toolbar picks the channel (or Prev and
Next), the audio track (a second language is listed as SAP) and the captions (CC1 to CC4
and the digital services the program carries; Off at first), and has Full Screen and Stop.
Beside the picture: its format and codec, frames shown and dropped, the A/V offset, the audio
buffer, the decode time, what was received and transport errors; the program's format,
source and rate; and Force, which puts the program on its standby input or the slate at once
(Automatic gives it back; it is not saved in the lineup). Stop, or another page, ends the
stream. One channel at a time. The browser decodes it: MPEG-2
in the page, H.264 with the browser's own decoder (see "Watching a channel in a browser", below). If the
browser holds the sound back, click the picture's "Click for sound". The Watch buttons are
there only while the server serves viewing (`/api/channels` answers).

**Signing in.** Open `http://<server>:8090/` from any machine that reaches the server (the
module's `openFirewall` opens the port, §11). The first time, the page shows a **Sign in**
box: paste the token (§10, "The API's token") in **API token** and press **Save**. The box
says where the token file is. The browser keeps the token (in its local storage for this
address) and sends it with each request. The page stops asking the server while it is
signed out; after Save it goes on. If the server refuses the token, the box says "The server
refused this token." **Log out**, at the bottom of the tree on the left, signs this
browser out. Every page of the web UI, Watch included, needs the token; the stream URLs
themselves do not (below). Opened by a LAN address over plain HTTP, which the browser does not
count as a secure context (`http://127.0.0.1`, `localhost` and HTTPS are), MPEG-2 programs
play with sound, 0.2 to 0.35 s later than by `127.0.0.1` (the Player box's **Audio output**
says "ScriptProcessor" instead of "AudioWorklet"; picture and sound stay in step),
and the sound may break up when the machine's CPUs are all busy (counted as underruns).
H.264 programs show "H.264 needs a secure page: open this UI over HTTPS, or through an SSH
tunnel to localhost." and play only their sound: the browser's H.264 decoder is not offered to such a
page. To watch H.264 from another machine, open the page through an SSH tunnel (`ssh -N -L
8090:127.0.0.1:8090 <server>`, then `http://127.0.0.1:8090/`) or behind HTTPS. VLC and
ffplay play `http://<server>:8090/stream/<id>` from anywhere.

The server answers whatever name you reach it by (`http://nixark:8090/`, an address, a
tunnel's `127.0.0.1`). A web page of another site cannot use the API through your browser:
the browser never sends the token by itself, and the API refuses a change that a browser
marks as from another site (403 `cross_origin`). Such a page can reach only what is open to
anyone: the UI's files, the guide, `/healthz` and viewing.



The page's files come with the package; `[control] ui_dir` serves another directory
(a reload takes it).

**Watching a channel in a browser (the virtual tuner).** The server can show any channel to
a desktop browser, as it goes out on the cable. It is always on, on the server's one
listener: the web UI's Watch buttons use it, and so can any browser or player that reaches
the server. Open `http://<server>:8090/player/` for the player's own page; it lists the
channels; pick one. The browser decodes the picture and the sound itself. Viewing needs no
token: anyone who reaches the listener can watch every channel. In the host file (§3.1):

```toml
[tuner]
max_viewers = 8          # streams at once; one more gets 503
```

| Path | What |
|---|---|
| `/player/` | The player: its files from the directory the build names (`TB_PLAYER_DIR`), or from `player_dir`. Without either, it answers 404 |
| `/api/channels` | JSON: each program on the air with its `id`, the `carrier` it is on, its `number`, `virtual_channel` (`20.1`), `short_name` and `url` |
| `/stream/<id>` | The program with that `id` in the line-up, as an MPEG transport stream. VLC and ffplay play it too: `vlc http://<server>:8090/stream/wall` |

The stream is the program's packets exactly as they go out on the cable (its PMT, video and
audio), with a PAT that lists this program alone and PSIP that describes this channel alone
(its name, the time, and 12 hours of its guide). A viewer whose network is too
slow loses packets (a glitch in the picture), and never slows the cable or the other
viewers. `ring_packets` (8192, about half a second) is how far a viewer may fall behind
before it loses packets. The URL names the program by its `id`, so it stays the same when a
change of the line-up moves the program to another carrier; a stream that is playing when
the program moves ends ("The stream ended." in the player), and opening the URL again plays
it from its new carrier. A reload takes every change of `[tuner]`: each key counts from the
next request. The metrics are
`tuner_viewers`, `tuner_refused_total`, and per program `tuner_packets_sent_total` and
`tuner_packets_dropped_total`.

**Checking a viewer's stream.** Each packet is the cable's, but the stream as a whole is not
a carrier: the other programs and the null packets are taken out from between the PCRs, and
the standard times every byte by its place between them. So `tb-ts-verify` on its own
reports buffer overflows (`TSTD-TB-OVERFLOW`) and interval faults that the carrier does not
have. Check a viewer's stream as a partial transport stream instead, which leaves out the
checks of arrival time and keeps the checks of content:

```sh
curl -s --max-time 20 -o view.ts http://<server>:8090/stream/wall
tb-ts-verify --partial --fail-on S3 view.ts
```

To check the timing of what goes out on the cable, check the carrier itself (a capture of
its UDP, or `--offline` output) without `--partial`.

The page decodes the picture and the sound in the browser with the project's own decoders
(WebAssembly, one thread), and shows what it sees: decode time per frame, frames dropped, the
buffers, continuity errors and concealed macroblocks. The same video decoder is a command:

```sh
nix build .#tb-m2v-decode
result/bin/tb-m2v-decode capture.ts out.y4m        # the first program's MPEG-2 video
result/bin/tb-m2v-decode --program 3 capture.ts -   # to standard output
result/bin/tb-m2v-decode clip.m2v out.y4m           # an elementary stream
```

`--show-concealment` tints the macroblocks it had to conceal, so damage in a capture shows.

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
    settings = {                                   # the host file (§3.1)
      output.interface = [ { address = "10.42.20.1"; modulator_port = 1; } ];
      modulator = { enabled = true; url = "http://10.42.0.184"; };
    };
    lineup.seed = ./totalblonder-lineup.toml;      # what a new install starts from
    inputPorts.udp = lib.range 5000 5099;           # UDP inputs' ports (RTMP 1935, SRT 9000)
    openFirewall = true;
  };
}
```

**What it needs at least.** `enable = true` alone builds and starts: an empty lineup, the web
UI and control API on port 8090 with the token in `/var/lib/totalblonder/api-token` (§10),
both GPUs' device nodes so the server uses the card it finds, RTMP inputs on 1935, SRT on
9000, UDP on 5000 to 5009. Then, as the plant needs them:

- `openFirewall = true`, for producers and the web UI on other hosts.
- `settings.output.interface`, when carriers must leave from a given address (the modulator's
  networks, §9.1). Without it they leave as the routing table sends them.
- `deviceCredentialsFile` and `settings.modulator`, for the server to keep the modulator's
  settings (§9).
- `lineup.seed`, to start from a lineup of your own rather than an empty one.

`settings` is the host file as Nix values (§3.1); `configFile` names a TOML file instead, read
when the system is evaluated and then treated exactly as `settings`. The lineup's tables
(`carrier`, `defaults`, `input`, `guide`, `statmux`, `overload`, `rating_system`,
`modulator_plan`) are not allowed there: they go in `lineup`.

**Who owns the lineup: `lineup.owner`.**

- **`"api"`** (the default). The server keeps the lineup in `/var/lib/totalblonder/lineup.toml`
  and the control API changes it (§15.1). `lineup.seed` (a TOML file, used as it is) or
  `lineup.settings` (Nix values) is only where a new install starts: the server copies it to
  the lineup file when that file does not exist. **`nixos-rebuild switch` never changes the
  lineup file.** A changed seed is a reload that leaves the lineup as it is, and its report
  (which the switch prints) says that the seed differs from the lineup in use. To take the
  seed anyway: `curl -H "$AUTH" -X PUT -H 'Content-Type: application/toml' --data-binary
  @/etc/totalblonder/lineup-seed.toml http://127.0.0.1:8090/api/lineup` (`$AUTH`: §10).
- **`"nix"`**. The lineup is joined into the one file in `/etc`: the flake owns
  it, every switch reloads it, and the control API reads it and changes nothing.

**Getting the API's changes into the flake.** On the host, `totalblonder --config
/etc/totalblonder/config.toml --lineup > totalblonder-lineup.toml` prints the lineup the
server runs, comments and all. Commit that file to the flake and point `lineup.seed` at it.
The flake then holds what runs, and the next switch is a reload that changes nothing.

- **The check at build time.** The module runs `totalblonder --check` on the host file with
  the seed when it builds the system. A configuration the server would refuse fails the
  build, with the same error. (`--check --env` and `--check --device` are not run: they need
  the host.) A lineup the API made is checked by the server, at each change.
- **Filled in for you.** `deviceCredentialsFile` becomes the credential `eqam`, and
  `modulator.credentials_file` points at it unless the `[modulator]` table names another
  file. `telemetry.logs` and `telemetry.metrics` set `logs_url` and `metrics_url`, turn
  telemetry on, and set `instance_name` to the host's name. What `settings` says wins.
- **Inputs and the firewall.** `inputPorts.rtmp` (1935) and `inputPorts.srt` (9000) are the
  ports of the server's one RTMP listener and one SRT listener, which serve every input of
  their kind; `inputPorts.udp` is the ports UDP inputs may take, one each. They are written to
  the host file's `[listen]`, so the server refuses a UDP input on any other port, and
  `openFirewall` opens exactly these. Adding an RTMP or SRT input is never a firewall change;
  a UDP input takes a port of the list, which is 5000 to 5009 unless you set it (`[ ]` allows
  none). The server makes an RTMP input's stream key (an SRT
  input's passphrase) and keeps it in its state directory; to choose one, put it in
  `settings.input_secrets` by the input's id (from a secret file if the store must not hold
  it), where it wins.
- **Paths.** `lineup.fileDirs` lists the only directories a path of the lineup may name
  (file inputs, captions files, the schedule file); none by default.
- **The state file.** The unit has a state directory (systemd's `StateDirectory=`), so the
  server keeps `state.json` and the lineup file there. Table versions, source ids and the
  lineup survive restarts and system updates.
- **`tasksMax`** (the unit's `TasksMax=`) is 16384 unless you set it: about what the largest
  plant the modulator takes needs. The server counts what a plan needs (its HTTP server's
  threads among it; a viewer takes none), and refuses a reload that needs more than the unit allows
  (`--check --env` prints both numbers).
- **`gpuVendor`** picks the GPU's device nodes the unit gets. `null` (the default): by
  `tuning.gpu.kind`, AMD's for `"hip"`, NVIDIA's for `"cuda"`, and both for `"auto"`, where
  the server uses the card it finds. Set it only to give the unit one vendor's nodes.
- **A configuration change reloads.** The unit reads the checked file from
  `/etc/totalblonder/config.toml`, a link into the store, and the file is in the unit's
  `reloadTriggers`. So when `nixos-rebuild switch` changes the host file (or the seed, which
  it names) and nothing else of the unit, systemd reloads the server instead of restarting
  it (§15). The reload runs `totalblonder --reload`: if the server refuses the change (it
  needs a restart) or finds it invalid, the reload fails, the switch says `Failed to reload
  totalblonder.service`, and the server goes on with what it had. Then restart it yourself
  when the restart may happen: `systemctl restart totalblonder`. A change that also changes
  the unit (the package) restarts it. The unit's reload command is the same
  whatever `[control]` says (`--reload` finds the server by the file's path), so moving the
  control API or turning it off is a reload too.

The module runs the server as a confined systemd service with access to the GPU's device
nodes, and sets `TB_AVWORKER` and `TB_ENCWORKER` (`encoderWorkerPackage`, `null` for a plant
without H.264 programs). `openFirewall` also opens the control API's port: the port of the
host file's `[control] bind` (8090 by default), unless `[control] enabled = false`. That
listener serves the web UI, the guide and viewing to anyone who reaches it, and the API to
whoever has its token (§10). The module sets `[control] token_file` to
`/var/lib/totalblonder/api-token`, in the unit's state directory (the unit has no home
directory); read it with `sudo cat /var/lib/totalblonder/api-token`. `firewallInterfaces`
names the interfaces these ports are opened on: set it, so that they are not open toward the
modulator's networks.

## 12. Passthrough

A program can send its live input's own video and sound on air, untouched, while they are
compliant, and go through the encoder when they are not. This is opt-in. `passthrough = true`
on a program opts in its video and every audio track. The video or a track opts out with its
own `passthrough = false`:

```toml
  [[carrier.program]]
  number = 1
  id = "news"
  short_name = "NEWS"
  virtual_channel = "20.1"
  source_id = 1
  live_input = "studio"
  passthrough = true                     # the video and every track
  video = { format = "1080i", max_kbps = 15000 }
  audio = [
    { language = "eng", layout = "5.1", rate_kbps = 384 },
    { language = "spa", passthrough = false },             # always encoded
  ]
```

The video or one track may also opt in alone: `video = { …, passthrough = true }`, or
`passthrough = true` in one track. Like the other inherited keys, `passthrough` may be set in
`[defaults]` or in a carrier. Passthrough needs a live input: the server refuses it on a
program without `live_input`, because the standby input and the slate are always encoded.

**Turning it on or off while the server runs.** `passthrough` (on the video, on a track, or
on the program), `vbv_delay`, `trusted_dialnorm` and `[tuning.passthrough]` take effect with
a reload (§15), and a program that passes its input can be added, taken off or moved like
any other. The program goes down its fallback chain and back up, as when its input changes:
a passing stream first goes back to the encoder through its normal switch, then the picture
freezes for about a second, the standby input or the slate (with silence) shows for a few
seconds, and the input comes back transcoded. An opted-in program runs `hold_ms` behind its
input and one that opts nothing in `delay_ms` + 1 s, so opting in moves it 0.75 s later and
opting out 0.75 s earlier (with the defaults); the jump is hidden inside the fallback. After
opting in, the picture passes once the input has been compliant for `settle_ms` (10 s), and
a track with measured dialnorm once 3 minutes of its sound agree with it. A track that opts
in keeps its full rate from then on (with the statmux, video gives it up first). The
configuration's check that the statmux can fund every program that may pass at its
`max_kbps` is made for the new file: a file that fails it is refused as invalid, with the
numbers.

**What passes.** Only an input in the program's own codec and format class: the `codec`,
scan, frame rate and line count of `format` (the top of the ladder), and for a track its
`codec`, at most its `rate_kbps`, a coding mode its `layout` allows, and a stream the track's
descriptor in the PMT describes. The PMT never changes. An input in another codec or format is
always encoded, and says so once.

**What video can pass.** MPEG-2 may have any picture size cable allows for the format (SCTE 43
Table 3), so DVD video passes on a 480i program:

| `format` | MPEG-2 sizes that pass | Aspect ratios |
|---|---|---|
| `480i` | 720×480, 704×480 | 4:3, 16:9 |
| | 640×480 | 4:3 (square samples or 4:3) |
| | 544×480, 528×480, 352×480 | 4:3 |
| `720p` | 1280×720 | 16:9 (or square samples) |
| `1080i`, `1080p` | 1920×1080 | 16:9 (or square samples) |
| | 1440×1080 | 16:9 |

The scan and frame rate must be the format's (480i: interlaced, 29.97 Hz). H.264 must be the
format's own size. A picture of another size is refused with `PT-FORMAT-SIZE`, which lists
the sizes that pass. A 480i program passes 4:3 and 16:9 video alike, and its encoder codes
the same aspect as its input (the default, §4), so a switch does not change the picture's
shape. A program with `aspect = "4:3"` or `"16:9"` passes only video of that aspect; the
other is refused with `PT-FORMAT-ASPECT` and transcoded into the program's frame with bars.
A program whose encoder follows its input's raster (the default, §4)
codes a 720×480 input at 720×480 too, so a switch does not change the size. With
`raster = "format"` the encoder makes 704×480; at a switch between that and a passed 720×480
the TV starts a new sequence, and some TVs show the passed picture about 2 % wider.

DVD video (from a DVD, stream-copied) passes when it is otherwise compliant: film (3:2
pulldown flags), video, open GOPs, a sequence header per GOP, chapter breaks that end and
restart the sequence, and `vbv_delay` all pass. Passthrough starts only at a closed GOP;
a DVD with few of them (some have one every minute or two) waits for one, with
`PT-ENTRY-OPEN`. These are refused, and the program is transcoded instead:

| What | Rule | Why |
|---|---|---|
| `video_format` 2 (NTSC) in the sequence display extension, as many DVD encoders write | `BC-VIDEO-FORMAT` | SCTE 43 Table 5 allows only 0 |
| DVD captions (`CC` user data) and no ATSC captions | `PT-CAPTIONS-FORM` | TVs ignore DVD captions, so they would be lost; the encoder sends them as ATSC captions when the program has `captions = { from = "auto" }` (the default) or `{ from = "input" }` |
| A new sequence of another size, aspect ratio or bit rate (a menu, another title) | `PT-SEQUENCE-CHANGE` | A new stream: it passes again after `settle_ms` |
| Field pictures | `PT-M2V-FIELD-PICTURES` | Not supported |

**What "compliant" covers.**

| Stream | Checked | Not checked |
|---|---|---|
| MPEG-2 | Every header and every macroblock (`tb-m2v-verify`, SCTE 43 rules for cable), group length, the decoder buffer in the transport stream (T-STD) at the rate the mux will use, `vbv_delay` against the picture sizes (H.262 Annex C.3.1) | Annex C's buffer over the whole sequence (the T-STD is what governs a transport stream); field pictures are refused |
| H.264 | Headers, picture order and timing, the buffer model and the cable rules (`tb_h264::verify`, SCTE 128), profile and level against the PMT; that the mux can fill a gap in it with repeats of its last picture (`PT-H264-REPEAT`: no `pic_order_cnt_type` 1, slice groups or memory management operation 5) | The slice data itself (no entropy decoding) |
| AC-3, E-AC-3 | Framing, both CRCs, A/53's rules (48 kHz, bsid, rate; one substream of at most 5.1, or 7.1 on a `parameterized` program), constant rate, the descriptor; dialnorm against the loudness measured (below). Checked and passed by whole access unit (7.1: both substreams) | The dialog alone: the loudness measured is that of the whole mix |

A stream also stops passing when input is lost (a TS continuity gap), when the input stalls or
ends, when its producer's clock drifts too far from ours, and while the program shows its
standby input or the slate.

**Loudness (dialnorm).** A/53 Part 5 §5.5 says a track's dialnorm must state the loudness of
its content. Any value from 1 to 31 is legal if it is true. By default (no `trusted_dialnorm`)
the server measures it: the track's sound is decoded all the time (also while it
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
originator (A/85 §7.3.5), name the values to trust in the track, without measuring:
`trusted_dialnorm = [24, 24]` passes 24 only, and `trusted_dialnorm = [20, 31]` a range. `/api/state` shows `dialnorm`, `loudness_lkfs`, `loudness_gated_s`
and `loudness` (`pending`, `agrees`, `disagrees`) for each track.

**MPEG-2 `vbv_delay`.** `vbv_delay = "accept"` (the default) passes a coded `vbv_delay` once
it is checked, and the PMT carries an STD_descriptor that tells receivers to use the leak
method for the stream. `"strict"` passes only 0xFFFF, for receivers you do not trust to honor
that descriptor.

**Latency.** An opted-in program is `[tuning.passthrough] hold_ms` behind its input all the
time, passing or not, so switching never moves the picture in time. Programs without
passthrough are about `delay_ms` + 1 s behind (2.1 s). By default `hold_ms` is derived: the
larger of `max_group_ms` + `max_buffer_delay_ms` + `claim_notice_ms` + `min_slack_ms` + 100,
and `delay_ms` + 1000. With the defaults that is 2850 ms. A `hold_ms` you set must be at least
both.

**Switching.** The input passes after it has been compliant for `[tuning.passthrough]
settle_ms` (10 s). At a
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
as they are shown: at most 15 ms ahead of them and at most 45 ms behind (`[tuning.passthrough]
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
by whole frames, or input lost) or a larger jump is a gap (`PT-A-CONTINUITY`): back after
`settle_ms`.

**The decoder while the video passes.** A passing program's video is not decoded (its decoder,
often the card's, is free for other inputs). When the video stops passing, the decoder takes
the last passed group and the refused one, which are still held, so the encoder has its
pictures on time; if the input ended, the program shows the last passed picture for a second (the fallback hold, not a setting)
and then the standby or the slate. `[tuning.passthrough] decode_while_passing = true` decodes a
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
  for the whole of `settle_ms`. A reason that comes and goes (a refused frame now and then) is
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

An experiment changes how video switches are made and makes switches happen on a schedule.
It is for an investigation on the real plant: which property of a video switch the modulator
objects to (it drops about half a second of a whole carrier when a stream reaches it late by
its own reckoning). It is never part of the configuration: a configuration file
with an experiment table is refused, and says where it goes. An experiment is a file of
its own, whose keys are at its top (`crates/totalblonder/experiment.example.toml` lists them
all), given at start:

```sh
totalblonder --config /etc/totalblonder/config.toml --experiment /var/lib/totalblonder/exp.toml
```

The server reads it again at each reload (`SIGHUP`, `--reload`, `POST /api/reload`), with the
configuration: a changed experiment is applied at once (each program's settings, its
schedules counted again from the reload, the mux's guard that no video PID runs dry), an empty
file ends it, and a file that does not load makes the reload `invalid`, as a configuration
would. A change of a passing program's `pass_block_every_s` or `pass_block_for_s` is refused
(its gates are made with it: restart), and so is a schedule of switches the GPU's memory has
no room for. A server started without `--experiment` has none until it is restarted with one.
While an experiment is set the server says so, as a warning with every value at start and
with each change; the gauge `experiment_active` is 1 and `/healthz` answers `degraded: ...`.

```toml
services = ["dvd"]            # the program ids it applies to (required: an empty or absent
                              # list is refused, so the table never applies to every program)
switch_every_s = 20           # every 20 s the program's encoder is switched to a new session
                              # of the format it is on (as a step down makes one):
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
switch_fill = "repeats"       # the default, as in production; "none": no fill (below)
switch_overlap_ms = 50        # MPEG-2: the new session enters 50 ms before the old stream's
                              # last DTS, with no fill (0 to 1000; below)
switch_gop_timecode = "restart" # "continue": a new MPEG-2 session's GOP time codes go on
video_pause_every_s = 30      # every 30 s the encoder's pictures are dropped ...
video_pause_ms = 200          # ... for 200 ms (1 to 5000), then a key frame (below)
video_pause_fill = "repeats"  # the default, as in production; "none": the hole is left
video_pause_key_ms = 33       # the key frame is asked for this long after the pause (0 to
                              # 2000; default one frame period)
start_order = "audio_first"   # at a start, for the whole plant: "video_first" (production) or
                              # "audio_first" ...
start_lead_ms = 800           # ... and the other stream this long after the first one's first
                              # packet actually sent (0 to 3000; default 0)
```

**`start_order`, `start_lead_ms`**: the order of a start's streams, for the whole plant, at
its start, for a carrier a reload adds and within a program a reload adds (a reload of a
running carrier does not change it). Production is the video first, the audio as soon as
every program's video on the carrier has sent its first packet (the box re-buffers about
150 ms after the first audio packet, and video that begins after that re-buffer makes a
second one). The lead counts from the first packet actually sent, not from a timer. With the
audio first, frame 0 moves on by the lead.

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

**The fill and the guarantee.** The server never lets a video PID run dry: at an MPEG-2 switch the outgoing stream's cadence goes on with repeats (below),
and whatever does not come in time the mux fills with repeats of its own. Three settings take
that away for one program, to show the modulator the old hole for comparison:
`switch_fill = "none"`, `video_pause_fill = "none"` and `switch_overlap_ms`. With any of
them the mux's guarantee is off for the program (`dry_guard=false` in the start line), the
H.264 splices enter at the old stream's last DTS again, and `EQAM-VIDEO-DRY` findings are
expected.

**`switch_fill`** (MPEG-2; `"repeats"` is the default and production): no switch leaves a
hole in the picture cadence. The outgoing stream goes on with repeats of its last picture,
one each frame period, and the incoming stream's first picture follows the last repeat by
one frame period, in PTS and in DTS. A repeat is a P picture whose macroblocks all copy the
picture before (the pictures the encoder makes when it sheds or holds a picture): a few
hundred bytes.

- Between two encoder sessions (a step, `switch_every_s`, a raster change), the outgoing
  session codes the repeats: it holds from the switch on, so every picture it codes after it is
  one (the frames it was given and had not coded yet among them: the picture freezes up to a
  few hundred milliseconds earlier than the switch). The gap before the new stream, about D,
  is filled. Into passthrough the mux makes them.
- Out of passthrough, repeats are appended to the passed stream in its own sequence and GOP
  (`tb_m2v_syntax::tail`): temporal_reference counts on, the field parity goes on, vbv_delay
  0xFFFF. A stream that ends half a frame period off the program's grid (soft telecine) gets a
  first repeat of three fields, which brings it back to the grid and to the top field the
  encoder starts with. Where that is not possible (the stream codes vbv_delay, has field
  pictures, or its parity does not meet the grid; `switch fill: the passed stream cannot go
  on with repeats here` at `info`), the mux's repeats fill instead, with a
  vbv_delay of their own.
- The new encoder's first bytes enter the mux D before its first DTS, as always, plus the time
  the repeats still in the decoder's buffer take at its rate, so the two streams together
  never hold more than the new one alone (H.222.0 Annex K.3.3).

**`switch_overlap_ms = N`** (MPEG-2 session switches: a step, `switch_every_s`, a raster
change): no fill; the new session's first access unit enters N ms before the old stream's
last DTS. To learn whether the box minds two streams overlapping in its buffer model. With
N = 0 the new stream's first PES begins at the old stream's last DTS (`dry` 0). The mux counts N from the old stream's last DTS as it was
sent; the new session's first picture is the one on the frame grid whose DTS less D is at
or before that time, so the first picture has up to a frame period less than D (8 to 25 ms
measured). An N above about D less two frame periods (400 ms at 480i) enters as early as the
new session can. Measured offline (the switch line's `new_first_pcr_ms` less
`old_last_dts_ms`): N = 0, 50, 200 and 400 gave 0.0, −50.0, −200.0 and −400.0 ms.

**`switch_gop_timecode = "continue"`**: a new MPEG-2 session's GOP time codes count the
program's frame periods from its start, as the first session's do, so successive sessions
continue each other's (`GOP-TIMECODE-CONTINUITY` is quiet). A passed stream's time codes are
its own.

**`video_pause_every_s`, `video_pause_ms`**: a gap with no stream change. Every N seconds
the program's encoder (either codec) delivers no pictures from the first I or P picture
after a point two frame periods ahead, for M ms, and goes on with a key frame, as the mux's
late-drop rule would. One line per pause: `experiment: video pause`, with the pictures
dropped and the DTS gap. With `video_pause_fill = "repeats"` (the default) the mux fills the
hole with repeats and the key frame follows them. With `"none"` the hole is left: the key
frame's PES begins at its DTS less D, so its `dry` is the DTS gap less D. The
gap is about the pause, two frame periods and `video_pause_key_ms`; so with `video_pause_ms`
about D less three frame periods, `video_pause_key_ms` from 0 to 70 sets `dry` from about
−30 to +40 ms, to find the box's edge for a stream (the log line gives the gap).

**One line per switch.** Each video switch on the carrier is logged once its new stream's
first five access units have gone (`video switch on the carrier`; at `info` with an
experiment, `debug` without):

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

## 14. Operator cheat sheet

**What makes viewers rescan.** A TV keeps the channel list it found in its last scan. Some
changes move a channel out of that list, and viewers must scan again to find it:

- a program's `virtual_channel`, `source_id` or `service_type`;
- a program added to a carrier (a TV finds a new channel only by a scan; a program moved to
  another carrier, with its channel and `source_id` the same, is found again by most sets
  when they re-tune, by all after a scan);
- a carrier's `id` or `tsid`;
- a carrier's RF channel (`[[modulator_plan.rf_module]]` `first_rf_channel` or `channel_plan`, or
  the box's own RF settings).

These changes do not need a rescan: `short_name`, `long_name`, and the guide (the schedule
file, an HLS input's events, `[guide] length_h`). TVs pick them up from the tables.

**What needs a restart.** Many changes apply with a reload, live (§15): names, the guide,
the statmux's floors and weights, importance, a program's format, rate, codec and captions,
its audio tracks, the inputs and which programs use them, passthrough on or off and its
settings, and programs added to a carrier, taken off one, or moved. Others need a
restart, and a reload says which, and changes nothing. Check the file first with `--check`.
A restart keeps the table versions and the source ids in the state file (`[state]`, §3), so
TVs see the new tables as new. The schedule file is not configuration: the server reads it
again every 10 seconds, with no reload.

**What a restart costs.** Every carrier goes off the wire from the old server's last packet
to the new one's first (about 1 s on the plant with the GPU's choices kept). Then each carrier
sends its tables and clock alone for 0.2 s, then its
pictures, each program at a key frame, and its sound once every program's pictures have
begun, the sound starting with the first picture. The modulator re-buffers about 0.15 s after
it first sees sound (its output stops for 0.4 s): with the pictures first that is the only
stall, about 0.4 s of frozen picture; with the sound first a second stall followed and lost
pictures and sound (measured on the plant). The time with no picture at a
takeover was 0.96 to 1.28 s with the pictures first on the plant. The log says it for each carrier (`start: from the process's start to the carrier's
first datagram and first picture`), and so do the metrics
`start_first_datagram_milliseconds` and `start_first_picture_milliseconds`.

**The GPU's timing.** Two things about the kernels depend on the card and are timed on it:
the transform kernel's thread blocks (`[tuning.gpu] transform_blocks = "auto"`) and how the
motion kernels add up their sums (`[tuning.gpu] motion_sums = "auto"`; `"plain"` or
`"accumulated"` fix it, and on AMD cards both are the same). The picture is the same whatever
is chosen. They are timed on the card once and kept in the state file, for that card, driver and server
build (whatever the line-up). The server never times them by itself while it is on air: on the
plant that made the muxes skip slots on every carrier. After a new driver, card or server
build, a start finds no choice and times them first, before its carriers begin: that one start is 2 to 5 s longer (1.5 s for
two 480i programs and a 720p one on an RTX 2000 Ada), it logs `GPU kernels: none timed …
timing them now`, and every later start reads the choice from the state file. Without a
state file to keep the choice in, such a start runs the
card's usual kernels, logs `GPU kernels: none timed …` at `warn`, and
`gpu_transform_blocks_timed` is 0. To time them by hand, with the server
stopped:

```sh
systemctl stop totalblonder
totalblonder --config /etc/totalblonder/config.toml --calibrate   # 2 to 5 s of the card
systemctl start totalblonder
```

It refuses while the server answers on its control address. `--calibrate --if-missing` times
only when no choice is kept. `curl -H "$AUTH" -X POST http://127.0.0.1:8090/api/gpu/calibrate` times
them on air instead: **it disturbs every carrier's output for 2 to 5 seconds**, and says so
in its answer. Use it only when a restart is worse.

**The motion search's neighbors.** After its own motion search, every macroblock of an MPEG-2
program also tries the motion its neighbors found, and takes the cheapest in prediction error
and in the bits its vectors cost. It tries one, the left one; this is not a setting. One
because on the RTX 2000 Ada it costs no more than the search took
before it had this pass (0.3 to 1.6 % of a tick over six line-ups) where two cost 4 to 10 %,
and with the f_codes and the rounding it has 5.9 % of the bit rate where two have 6.4 %.
Each one more gives the same picture in fewer bits and costs GPU time. Measured on
an RX 7900 XTX on 13 clips (crowd_run, park_joy, pedestrian_area and FourPeople as 1080i, 720p
and 480i, football as 480i; four rates each; 2026-12-02), against the search before it tried
any neighbor but the left one:

| Neighbors | Bit rate at equal luma PSNR, mean (range) | Tick, one 1080i program | Tick, 16 × 1080i + 32 × 720p + 16 × 480i |
|---|---|---|---|
| 1 | −2.9 % (−1.2 to −5.7) | +0.4 % | not timed |
| 2 | −3.6 % (−1.6 to −7.0) | +3.1 % | +2.8 to +3.8 % |
| 3 | −4.5 % (−2.0 to −8.2) | not timed | not timed |
| 4 | −4.7 % (−2.2 to −8.5) | +9.1 % | not timed |

(Ticks are medians of free-running ticks, `tools/gate/kernel_ab.py`, six and ten rounds,
against the server before it had this pass, whose own second pass had been made cheaper in
the meantime: 0.550 ms for one program, 4.14 to 4.18 ms for the line-up. The rounds of one
build spread by 1 to 3 %. With 0 the tick of one program is 2.9 % shorter. With the
quantizer's rounding and the f_codes of each picture, which the server also has since then,
2 saves 6.4 to 6.6 % of the bit rate in all.) The times are the AMD card's: on an NVIDIA
card they are not measured.

On an NVIDIA card the first start after a new server build or driver also takes about 2 s
longer: the driver compiles the kernels for the card and keeps the result (the NixOS module
puts its cache in the state directory, `CUDA_CACHE_PATH`; without a writable cache every start
pays it). Any NVIDIA card from the RTX 20 series on loads the same build.

**When a channel's input is bad**, force the program off it, then fix the input at leisure:

```sh
curl -H "$AUTH" -X POST 'http://127.0.0.1:8090/api/program/news/source?force=standby'  # or force=slate
curl -H "$AUTH" -X POST 'http://127.0.0.1:8090/api/program/news/source?force=auto'     # give it back
```

The program cuts to its standby input (or the slate) within about a second and a half,
picture and sound together, and stays there whatever the input does. `force=auto` gives the
decision back to the fallback chain: the live input returns once it has run cleanly for
3 seconds. `/healthz` says `degraded` while any program is forced, `/api/state` lists each
program's force (member `forced`), and the metric `program_source_forced` is 2 (standby) or
3 (slate). A program a reload added has it too. The answer is JSON (`{"service", "force", "was",
"note"}`). A reload keeps the force; a restart does not (every program starts on `auto`):
to keep a channel off its input for good, change its `live_input` in the file.

**When a channel is bad, look here:**

| Where | What it tells you |
|---|---|
| `totalblonder --config FILE --check --explain` | The plan: every value and where it came from, and each carrier's budget |
| `/api/metrics` `program_source` | What a program shows: 1 its live input, 2 its standby input, 3 the slate |
| `/api/metrics` `source_switches_total` | How often a program changed source: a live input that comes and goes |
| `/api/metrics` `program_source_forced` | A program the operator forced to its standby (2) or the slate (3) |
| `/api/metrics` `decoded_late_pictures_total` | Pictures an input's decoder delivered too late: a decoder or a CPU that does not keep up |
| `/api/metrics` `audio_tracks_on_main_audio` | Tracks that carry the main audio because the input has none in their language (§6) |
| `/api/metrics` `device_*`, and the modulator's alarms in the log | What the box reports: reachable, RF locked, TS sync errors, active alarms (§9.3) |
| `--check --env` | Host problems: missing files, addresses, busy ports, the GPU, the worker binaries, a reused source id |
| `--check --device` | What the box holds now, which account polls and which writes, what the supervisor would change, and whether the program-table patch is in place |

## 15. Reloading the configuration

Edit the file, check it, and reload:

```sh
totalblonder --config FILE --check --env        # what the server will check too
totalblonder --config FILE --reload             # asks the running server; prints its report
kill -HUP "$(pidof totalblonder)"               # the same, by signal (the report is in the log)
systemctl reload totalblonder                   # on NixOS: the same as --reload
totalblonder --config FILE --reload --dry-run   # what a reload would do; nothing applied
```

`--dry-run` makes every check and plan a reload makes and prints what it would apply
(result `planned`), or why it would be refused, and the modulator writes it implies, one line
each. A carrier added fills its slot and a carrier taken off empties it, and the line says
exactly what is written (`modulator: stream table write: slot 3: stream
UDP://239.1.1.3:5000, name TB3`, `slot 3: cleared`), with the RF plan's `carriers_on`, which
follow the carriers (`RF plan write: carriers on …`): each only once the box has shown the
drift on `confirm_polls` polls, and within the write limits. Read these lines before you
reload a plant with a supervisor; pause it to hold the writes.

When the reload changes the supervisor's own settings (the box's address, its accounts, the
RF plan), the supervisor starts again, and the lines name everything the file asks of the
box, as for a start: `modulator: the supervisor at http://…`, then one line for each
slot of a carrier (`stream table write, where the box differs: slot 3: …`), one for the slots
cleared, and one for the RF plan. What the box already holds is not written; `totalblonder
--config FILE --check --device` reads the box and shows the values.

`--reload` asks the server that runs FILE. It finds it by the file's path, not by what the
file says, so it also works when your edit moves the control API or turns it off. Give it
the path the server was started with. Who may run it: root and the server's own user, so on
NixOS use `sudo`. Another user is told `the server's reload socket refused this user` and
nothing is applied. `sudo totalblonder --config FILE --reload` always
works. If no server answers for that path at all, `--reload` sends `POST /api/reload` to the
control address the file names (`[control] bind`), with the token from the file
`[control] token_file` names when it can read it. The server reads the
file again, makes every check `--check` and `--check --env`
make, and compares it with the plan it runs. Then one of these happens:

| Result | What it means | Exit, HTTP |
|---|---|---|
| applied | Every change is live. `config_generation` goes up by one for each step | 0, 200 |
| started | The reload is accepted, and the server makes it in several steps or must wait before a step (below). `--reload` follows it to its end and prints each step | as it ends: 0 or 1; 202 |
| unchanged | The file gives the plan that runs (a comment, a default written out) | 0, 200 |
| refused | A change needs a restart. **Nothing** was applied; the report names each key and why | 1, 409 |
| invalid | The file does not load, or the host lacks something it needs. Nothing was applied; the report has the error with its line | 1, 422 |
| failed | The server could not apply it (its video thread is gone). Nothing was applied | 1, 500 |

A reload is checked whole before anything is applied. If one change of the file needs a
restart, the others are not applied either: fix the file or restart. While the files on
disk are not what runs (the host file or the lineup file edited and not reloaded, or the
lineup file missing), `/healthz` says `degraded` and why, with the reason the last reload was
refused, invalid or failed when it was. A change through the control API that is refused or
invalid changes nothing, and `/healthz` stays `ok`. The report is also in the log (event `config.reload`), in `GET
/api/config` (member `reload`: the generation, when it was loaded, `in_flight`, the last
report) and in the metrics `config_reload_total{result}` and `config_generation`.

**A reload in several steps.** You reload once. When a change cannot go on air at once, the
server makes it in steps and does the waiting:

- A step waits while something holds it: a guard time (a PID or a program number rests 5
  seconds after it was taken off), a change of the same program's tracks that is still
  going on air, a carrier that is still ending. The server tries again ten times a second,
  and makes the step when nothing holds it.
- Some changes need a step in between, for example a program replaced by another at its
  number: the old program is taken off first, and the new one joins 5 seconds later.
- `--reload --dry-run` prints the steps (`step 1 of 2: …`) and what the first step waits
  for. Read it to know what viewers will see, and in which order.
- `--reload` prints `reload started`, then each step as the server applies it, then `reload
  applied`. It exits 0 only when the last step is applied. `kill -HUP` gives the same in the
  log. `GET /api/config` shows `in_flight`, the steps applied, the steps to do and what the
  next step waits for.
- If you reload again while a reload is in flight, the new file wins: the server plans it
  from what runs now, and the steps of the old reload that were not applied are dropped. The
  report says so. A second reload that is refused or invalid changes nothing, and the
  reload in flight goes on.
- If a step fails after earlier steps were applied (a wait of more than 60 seconds, for
  example), the result is `failed`, and the report names the step. The steps before it stay
  applied. The server then runs a whole, valid configuration that is between your old file
  and your new one, and `/healthz` says `degraded`. Reload again to go on from there.

**What each change does to viewers:**

| Change | Viewers see |
|---|---|
| `short_name`, `long_name`, an audio track's `label`; `[guide]` `schedule_file`, `length_h`; `[[rating_system]]`; `[tuning.guide]` but the leap seconds | Nothing. The tables change at the next second (their versions step by one) and TVs pick them up |
| A program's `virtual_channel`, `source_id` or `service_type` (the program stays on its carrier at its `number`) | Picture and sound go on: only the tables change (the channel's entry in the table of channels, and with a new `source_id` its guide). The TV shows the new number once it reads the table: some at once, most when the viewer tunes again or after a scan. A program on its slate shows the new number on it. A new `source_id` starts the channel's guide anew in the TV, and the old `source_id` is never given to another service. If the tracks change in the same reload and the service type with them, the server makes two steps: the tracks, then the type (or the other way where the rules need it) |
| `video.min_kbps`, `video.weight`, `[tuning.statmux]` | Nothing. The statmux takes them at its next allocation; a higher floor is given only once the other programs have been lowered |
| `importance`, `[overload]`, `[tuning.overload]` | Nothing. They count from the next decision of the overload governor and the decoders' placement |
| `captions.from`, `captions.services`, a file input's `subtitles` | No freeze: the picture and sound go on. The old captions are cleared from the screen, the program's tables say the new caption services, then the new captions start (or none). A TV showing captions shows the new ones; some TVs need the viewer to select captions again for a new caption service |
| `video.format`, `max_kbps`, `film`, `raster`, `aspect`, `ladder`, `preset`, `threads` | That program freezes or goes black for about a second (the TV re-syncs to the new stream), as when the overload governor steps it down. Other programs are not touched. Programs change one at a time |
| `video.codec` (MPEG-2 to H.264 or back), a format change that changes an H.264 program's level | As above, and the program's PMT names the new codec from the new stream's first picture. The TV restarts its video decoder there: expect it to re-acquire the picture (a second or two of black or a frozen picture on some sets). No rescan: the channel, its PIDs and its number stay. A TV that cannot decode H.264 loses the picture of that channel (MPEG-2-only sets) |
| A program's `live_input` or `standby_input`; an input's settings (`[[input.*]]`: its address, port, key, URL, path); an input added or removed | The programs whose input changes: a freeze of about a second, then their standby input (or the slate, with silence) at the next GOP, then the new input once it has run cleanly for 3 seconds (a cut at a GOP, picture and sound together). A standby input that changes while the program is on its live input shows nothing. Programs whose input does not change are not touched, also when another program is attached to or detached from the input they share. A listener that moves frees its old port first; a port that cannot be bound refuses the reload (as `--check --env` would). No rescan |
| `passthrough` turned on or off (a program's video, a track, or the whole program); `[tuning.passthrough]`, `video.vbv_delay`, a track's `trusted_dialnorm` | That program (for `[tuning.passthrough]`, each program that passes its input before or after): a passing stream goes back to the encoder at once (a normal passthrough switch), then the program goes down its chain and back up as for a new input (a freeze of about a second, a few seconds of standby or slate, its input transcoded, 0.75 s later or earlier when it opts its first stream in or its last one out). An MPEG-2 program whose video opts in or out also changes its encoder (a short freeze, inside the fallback), and its PMT may name a new STD_descriptor from the new stream's first picture. It passes once the new gates have seen `settle_ms` of compliant input, a track with measured dialnorm after 3 minutes of its sound. A track that opts in waits for the statmux to give it its full rate first. Other programs are not touched |
| A change of a program that passes its input: its `video` settings (format, `max_kbps`, codec, …) or its `audio` tracks, in one file | Three steps, each as its own row above. 1: its passthrough is turned off (a freeze of about a second, standby or slate, then its input transcoded). 2: the video changes (a short freeze) and each track changes at its frame. 3: its passthrough is turned on again (down the chain and back once more; it passes after `settle_ms`). A program that opts out or in with the change has two steps. Other programs are not touched |
| A program added (`[[carrier.program]]`) | The other programs are not touched (with the statmux their rates first make room for the new program's floor, a second or two). The new program's tables (the PAT, its PMT, the channel in the CVCT, its guide) go out with its first picture, a key frame: a TV tuned to the carrier sees the new channel in its tables at once, but most TVs list it only after a **scan** (some find it when they re-tune). It shows its input, or the slate until its input has run cleanly |
| A program taken off | Its picture holds its last frame and its sound ends (its last GOP is sent whole, with an end code); then its channel leaves the tables. A TV on it shows black or "no signal" and drops it at its next scan. The other programs are not touched (with the statmux they get its rate back once its last picture has left). Its PIDs rest 5 seconds: a program added in their place joins after that time (the server waits) |
| A program replaced by another service at its `number` (one file) | Two steps. The old program is taken off as above. Its PIDs rest 5 seconds, with nothing on them. Then the new program is added as above. The other programs are not touched |
| A program moved: to another carrier, or to another `number` on its carrier (its `virtual_channel` and `source_id` the same) | It is taken off where it was and added where it goes, as above, its guide following it. A TV on it loses it; one that re-tunes by channel number finds it on the new carrier if it updates its list from the tables there (many do; others need a scan) |
| A carrier added (`[[carrier]]` with its programs) | The other carriers are not touched. The new carrier's stream starts at once (null packets, then its tables, alone for
0.2 s, as at a start); each of its programs joins it as a program added (above): its tables go with its first picture, and TVs list it after a scan. With the statmux it has a pool of its own. Its modulator slot: see `--dry-run` (the box shows the input once the slot is set) |
| A carrier taken off | Each of its programs is taken off as above (the last picture, then its channel leaves the tables); then its PAT, with no program, goes out for half a second, and then its stream stops: the box sees its input go away, as at a stop of the server. Its slot is emptied: the supervisor clears it on the box (its URL and name), and turns its RF carrier off unless `carriers_on` says otherwise. The other carriers are not touched. A carrier with the same id, transport stream id or destination is added again once its stream has ended: the server waits (a few seconds) |
| A running carrier's `destination` or `tsid` | Two steps. The carrier is taken off as above: each of its channels ends with its last picture, then the stream stops. About 5 seconds after the reload (its programs' PIDs rest that long) the carrier is added as above, and each channel comes back with its first picture. A TV on one of its channels must tune again; after a new `tsid`, or on a new RF place, it needs a scan. The other carriers are not touched. The modulator's slot gets the new address only at the end (see `--dry-run`) |
| `[tuning.output]` `carrier_rate_bps`, `pcr_interval_ms`, `null_floor_share` | These are every carrier's: every carrier is taken off, and all come back 5 seconds after the reload, as above. All channels are off for that time (about 4 seconds without a picture's packets, measured offline). The inputs, the decoders and the GPU keep running (a restart stops them too) |
| `[input] clock` | Every program with an input: as for a new input (a freeze, a few seconds of standby or slate, its input back), all at once. Programs without an input are not touched |
| `[state] file` | Nothing on air. The new file gets everything the old one holds (table versions, source ids, the card's measurements) and keeps what it already had; from then on the server writes there. The old file is left where it is: remove it yourself. A file in which one of your source ids is another service's is refused. Without `[state] file` and without a state directory, nothing is kept from then on |
| `[control]` (`bind`, `enabled`) | Nothing on air. The API answers at the new address; the old address is closed once the request it is answering (the reload itself, if you asked there) has its answer. Turned off, nothing listens, and `--reload` and SIGHUP still work. The new address must be free while the old one is still open: to another address on the same port, go by another port first |
| `[telemetry]`, `[tuning.telemetry]` (the URLs, `enabled`, `log_level`, the intervals, the resource, the headers) | Nothing on air. Logs, events and metrics go to the new collector from the reload on (the reload's own event among them). What the old exporters still held is sent to the old collector in the background; the reload does not wait for it |
| `[modulator.program_table]` (`patch`, `check_interval_min`, `alarm_after_h`) | Nothing on air. The supervisor takes the new settings at once: turned on, it checks the patch now; turned off, it stops using telnet and FTP (§9.4) |
| `[modulator]`, `[modulator_plan]` and `[tuning.modulator]` otherwise: `url`, `credentials_file`, `enabled`, `level_dbmv`, `[[modulator_plan.rf_module]]`, `status_interval_s` | Nothing on air from the server. The supervisor logs out of the box and starts again with the new settings, as it starts with the server: it logs in (as the read-only account to poll; as the Administrator only to check and to write, §9.3), reads the box and compares. It writes nothing that a restart with the same file would not write: only what `--reload --dry-run` lists, under every guard (§9.3), and nothing while paused. **Read the dry run first**: the box takes a written slot or RF plan on air. A change of an RF module that changes a carrier's rate (its QAM mode) is refused |
| `audio` (a track added or taken off; a track's `codec`, `layout`, `rate_kbps`, `language`, `input_track`) | The picture and the other tracks are not touched. Each changed track changes at one audio frame (32 ms), one track at a time: the PMT (and the channel's entry in the guide's table of channels) names the new track from its first frame, or drops a removed one after its last. A TV playing that track restarts its sound decoder there: expect a short gap or click, and some sets switch to the main track or need the viewer to pick the language again. A track added appears in the TV's audio menu; one taken off disappears (a TV on it falls back to the main track). With the statmux, a wider or added track starts only once video has given up its rate (a fraction of a second); a narrower or removed one gives it back a second after its last frame. No rescan |

**What is refused, and why.** The server refuses a change it cannot make without a gap or an
error on air, and names it:

- a format that does not fit the server's unit of GPU memory: one session of it in one
  extent (`[tuning.gpu] extent_mib`, 256 by default, holds four sessions of 1080 lines; a
  restart with a larger one). Nothing else of a program's video is held to what the
  server started with: a format of any frame rate, MPEG-2 programs and H.264 programs in
  any number are taken, and take their memory as they start. Whether the card has the
  memory is not known at a reload: it is taken from the driver when a session opens, and
  a program that finds none waits and says so in the log (`no extent for the session that
  waits for one`, `no picture memory`), while inputs' decoders leave the card to make
  room;
- a carrier
  added on an interface whose sender hands datagrams to the kernel ahead of time when the new
  carrier's socket cannot be (the result is `failed`, nothing applied; restart);
- `[input] decode`;
- the output (`[output]`, and `[tuning.output]` but the carrier rate, the PCR interval and
  the null floor), the GPU, the decoders, turning the statmux on or off.

Not refused (the server waits, above): a change of a program's tracks while its last
change is still going on air; a new track on a PID taken off less than 5 seconds ago (the
old stream must be gone from every TV first); a program added on a carrier and number whose
program was taken off less than 5 seconds ago (a program's PIDs follow its number); a
carrier added while one with its id, its transport stream id or its destination is still
ending; a running carrier's `destination`, `tsid` or interface, and the carrier rate, the
PCR interval and the null floor (the server takes the carrier off and adds it again). A
program's video and its audio may change in one reload: they go on air one after
the other.

A refused reload needs a restart:
`systemctl restart totalblonder`. TVs see the restart as all carriers going away for a few
seconds.

**Cheat sheet.**

| You want to | Do |
|---|---|
| Rename a channel | `short_name`, reload |
| Give a channel another number | `virtual_channel`, reload (nothing on air changes but the tables; TVs show the new number after a tune or a scan) |
| Give a program more bit rate | `min_kbps` or `weight` (statmux), reload; `max_kbps` reloads too, with a short freeze |
| Change a program's format | `video.format` within its ladder, reload (a short freeze); otherwise restart |
| Change a program's codec | `video.codec`, reload (the TV re-acquires the picture; no rescan) |
| Change a program's captions | `captions`, reload (no freeze; the old captions are cleared, the new ones start) |
| Add, remove or change an audio track | `audio`, reload (that track's sound restarts at the change; keep a track's place to keep its PID: add at the end, remove from the end) |
| Change the format, rate, codec or tracks of a program that passes its input | reload once (the server turns its passthrough off, makes the change and turns it on again: two trips down its fallback chain) |
| Turn passthrough on or off | `passthrough`, reload (the program falls back for a few seconds and comes back transcoded; it passes after `settle_ms`) |
| Change the guide | the schedule file (read every 10 s, no reload), or `[guide]`, reload |
| Add an input, move a program to another input, or feed a second program from an input | `[[input.*]]`, `live_input`, `standby_input`, reload (those programs fall back for a few seconds) |
| Add a program to a carrier, take one off, or move one | `[[carrier.program]]`, reload (the new channel's tables go with its first picture; TVs need a scan to list a new channel; keep `virtual_channel` and `source_id` to move one) |
| Move a carrier to another address or interface, or give it another `tsid` | change the `[[carrier]]`, reload once (its channels are off for about 5 seconds; TVs tune again, and scan after a new `tsid`) |
| Add a carrier, or take one off | `[[carrier]]`, reload (check `--dry-run`'s modulator lines first; a carrier taken off ends after its programs) |
| Replace a program by another at its number | change the `[[carrier.program]]`, reload once (the server takes the old one off, waits 5 seconds, adds the new one) |
| Know what a reload will do, in which steps | `--reload --dry-run` |
| Send logs and metrics somewhere else, or turn them on or off | `[telemetry]`, reload (nothing on air) |
| Move the control API, or turn it on or off | `[control]`, reload (nothing on air) |
| Change the virtual tuner's settings | `[tuner]`, a reload |
| Use another token file for the API | `[control] token_file`, reload (nothing on air; the old token is refused from then on) |
| Move the state file | `[state] file`, reload (nothing on air; the old file's content goes with it) |
| Do several of these with a change that takes steps (a carrier's tsid and the control address in one file) | reload once: the control API, the state file and telemetry change at the first step, the supervisor at the last; `--reload` follows it to the end |
| Point the supervisor at another box | `[modulator]` `url`, `--reload --dry-run`, read its modulator lines, reload |
| Know what runs | `GET /api/config`: the plan, its generation, the last reload, whether one is in flight |

### 15.1 Changing the lineup through the control API

When the host file names a lineup file (§3.1), the control API reads and changes the lineup:
the carriers, programs, inputs, defaults, the guide's settings, the statmux and overload
settings, and `[modulator_plan]`. Each change is a reload, exactly as if you had edited the
lineup file and run `--reload`: the same checks, the same report, the same refusals. The
server writes the lineup file only when the reload is accepted. Without a lineup file the
API reads the lineup and refuses every change (`no_lineup_file`).

The full reference is the OpenAPI document, `GET /api/openapi.json`.

**Addresses are key paths.** A part of the lineup is addressed by its keys, as in the file,
`/`-separated. After a list of tables, the next segment picks one element: a carrier by its
`id`, a program by its `id`, an input by its `id`, a rating system by its `name`, anything
else by its place, from 1. The JSON is the file's TOML, key for key, so a key a program
inherits from its carrier or `[defaults]` is not under the program unless it sets it: add
`?resolved=1` to read the value in force and where it is set (`{"value": …, "from":
"carrier"}`). A client may also send
the whole key path as one segment with its slashes encoded (`carrier%2F1%2Fprogram%2Fnews`),
as clients generated from the OpenAPI document do.

```sh
API=http://127.0.0.1:8090
AUTH="Authorization: Bearer $(sudo cat /var/lib/totalblonder/api-token)"   # the API's token (§10)
curl -H "$AUTH" $API/api/lineup                                   # the whole lineup, JSON
curl -H "$AUTH" $API/api/lineup.toml                              # the lineup file itself
curl -H "$AUTH" $API/api/lineup/carrier/1/program/news            # one program
curl -H "$AUTH" $API/api/lineup/carrier/1/program/news/audio/1    # its first audio track, if it has its own
curl -H "$AUTH" "$API/api/lineup/carrier/1/program/news/audio/1?resolved=1"  # the one in force, and from where

# change a name (a merge patch: keys you give are set, null removes one)
curl -H "$AUTH" -X PATCH -d '{"short_name": "NEWS2"}' $API/api/lineup/carrier/1/program/news

# what it would do, without doing it (dry_run=1 or dry_run=true; anything else is
# refused with 400, never taken for a write)
curl -H "$AUTH" -X PATCH -d '{"video": {"format": "1080i"}}' "$API/api/lineup/carrier/1/program/news?dry_run=1"

# add a program, replace one, take one off (what takes a program or a carrier off the air,
# or removes a whole list or an element by its place, needs If-Match: else 428)
curl -H "$AUTH" -X POST -d @program.json $API/api/lineup/carrier/1/program
curl -H "$AUTH" -X PUT  -d @program.json $API/api/lineup/carrier/1/program/sports
ETAG=$(curl -H "$AUTH" -sI $API/api/lineup | sed -n 's/^ETag: //Ip' | tr -d '\r')
curl -H "$AUTH" -X DELETE -H "If-Match: $ETAG" $API/api/lineup/carrier/1/program/sports

# one value
curl -H "$AUTH" -X PUT -d '"NEWS"' $API/api/lineup/carrier/1/program/news/short_name
```

The answer is the reload's report with two more members: `etag`, the lineup's new ETag, and
`written`, whether the file was written. Besides its lines for a person, the report has the
same as items for a program: `changes` (each key changed, with its path, class, program,
whether it is added or removed, and what viewers see), `errors` and `refusals`. The status is the reload's: 200 applied (or
unchanged, or planned for a dry run), 202 started (the server makes it in steps: its
`Location`, `/api/reloads/{id}`, gives it as it stands until it ends; `GET /api/reloads`
lists the last 32 reloads, each report has its `id`), 409 refused (the report says which key needs a restart), 422 invalid (the
report has the error, with its line in the lineup). A request that is wrong in itself is
answered `{"error": {"code": …, "message": …}}`: 404 `not_found`, 409 `exists` (a POST of an
id that is taken), 422 `id_mismatch` (the body's id is not the path's).

**Two people at once.** Every `GET` under `/api/lineup` has an `ETag` (a write's answer has
it too, as `etag`, without the quotes; either form works). Send it back as `If-Match`; if
someone changed the lineup in between, the answer is 412, nothing is changed, and the answer's
`ETag` is the lineup's: read it again. `If-None-Match` with the tag you have answers 304
while nothing changed, and `HEAD` gives the head of any `GET`. To retry a write safely (a
timeout, a lost answer), send it with `If-Match`: if the first attempt went through, the
retry is 412 and changes nothing; `GET` the lineup to see that it holds your change. If you edit the lineup file by hand, reload it before you use the
API: until then every write is refused with 409 `lineup_edited`. To throw the edit away instead, `PUT` the whole lineup
with `If-Match` set to the ETag of the lineup that runs (the 409's message gives it): that
write replaces both. The ETag is always the running lineup's.

**Several changes at once.** A move of a program to another carrier, or a new carrier with its
programs and inputs, is one JSON Patch (RFC 6902) of the whole lineup, whose paths are the
URL's key paths (`-` after a list appends):

```sh
curl -H "$AUTH" -X PATCH -H 'Content-Type: application/json-patch+json' $API/api/lineup -d '[
  {"op": "move", "from": "/carrier/1/program/news", "path": "/carrier/2/program/news"},
  {"op": "replace", "path": "/carrier/2/program/news/virtual_channel", "value": "21.1"}
]'
```

It is one reload: all of it applies, or none (a `{"op": "test", …}` that fails stops it).
A `PUT` of the whole lineup (JSON, or the file itself with `Content-Type: application/toml`)
does the same. Separate requests would take the program off the air in between.

**What the API cannot change.** The host file's keys: interfaces and addresses, the control
API's own address, the virtual tuner, telemetry, the state file, the GPU, `[tuning]`, the modulator's address
and credentials. `GET /api/config` shows them. The host file's `[input_secrets]` is never
readable or writable here; the keys the server made are (`/api/inputs/ID/publish`,
`/api/inputs/ID/key`). A UDP input may listen only on a port of `[listen] udp_ports`. On NixOS
both are module options (§11).

**Back into the flake.** `totalblonder --config /etc/totalblonder/config.toml --lineup` (or
`curl -H "$AUTH" $API/api/lineup.toml`) prints the lineup file the server runs. Save it in your
flake and point `services.totalblonder.lineup.seed` at it (§11).
