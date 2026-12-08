# The server: how it is put together

> Using the server (configuration, inputs, the modulator, monitoring) is in
> [`GUIDE.md`](GUIDE.md). This document is how it works inside.

State of 2026-11-26, with the inputs added since (SRT, HLS). `docs/SPEC.md` says what the server must do; `docs/ARCHITECTURE.md`
describes the workspace's rules and the encoder. This document describes the server built on
top of them: the crates of the stream path, the threads and clocks of the process, and where
the untrusted parts are isolated.

## 1. Data flow

```
 producer ───────► ingest thread ──InputEvent──► decoder worker ──frames──► program source
 (RTMP, SRT,       (tb-rtmp / tb-tsin /           (tb-avworker:              (tb-timeline:
  TS over UDP/RTP,  tb-hls: sans-io protocols)     libavcodec in a            mapper, frame
  HLS pull)                                        sandboxed child)           clock, fallback)
                                                                                   │
                     slate (generated) ─────────────────────────────────────────►─┤
                                                                                   ▼
 tables thread ──TableSet──┐                video hub thread: the encoder's device and Engine,
 (tb-psip, every 10 s)     │                one session per program, at each tick: picture of
                           ▼                presentation time T submitted at T − Δ
                   carrier queue ◄──VideoAu (PTS/DTS on the carrier's STC)───────┘
                           ▲
 audio thread ──AudioAu────┘  (tb-audio sample clock → tb-ac3)
                           │
                           ▼
                   mux thread (one per carrier): tb-mux, slot by slot ──Block──► pacer thread
                                                                                (one per output
                                                                                 interface)
                                                                                     │
                                                                           UDP / RTP datagrams,
                                                                           7 packets each, sent
                                                                           at their slot times
```

A program that opts in to passthrough (`passthrough = true`, SPEC §9.4) has its live input's
packets checked by `tb-passthrough`'s gates in the decoder thread, as they arrive, before the
decoder's longer hold:

```
 ingest ─► decoder thread ─┬─ every packet ─► gates ─┬─ released access units, switch plans,
                           │  (at arrival)            │  claims ──► video hub: a third source
                           │                          │             of coded pictures beside the
                           │                          │             encoders (encode::pass), the
                           │                          │             statmux's inelastic need
                           │                          └─ released syncframes, switches ──►
                           │                                         audio thread (per track)
                           └─ every packet, held latency − Δ − J longer ─► decoder ─► mapper
                                                    (pinned to the gates' map) ─► encoder path
```

The hub carries a switch out as the gate plans it, with the step-down's machinery: the
encoder's stream ends cleanly, then the passed stream with its mux parameters, and back. The
decoder decodes the passed input as well, so the fallback chain and the switch back have
pictures.

A program whose video is H.264 (`codec = "h264"`) has its own encoder: libx264 in a sandboxed
worker process (`tb-encworker`), one per program. The hub drives it like an MPEG-2 session,
through the same trait (`encode::ProgramEncoder`): the same pictures, captions, times, statmux
commands and step-down. Its pictures are converted on the card like MPEG-2's, then copied to
host memory with the conversion plan, and from there into the worker's shared memory. The
workers' CPU time is seen by the decoder placement (`placement.rs`), which measures the idle
time of every core: an input moves to software decoding only while the cores the H.264
encoders leave are idle.

Pictures of an input decoded on the card's video decoder (NVDEC, VA-API) take a shorter way
than the arrow from the worker suggests: they never come to host memory. The worker leaves
each one on the card as decoded, the decoder thread passes on a handle, the program source
keeps handles in its frame store, and the hub converts the chosen picture into the encoder's
input planes with a kernel plan that runs ahead of the tick's own kernels (`surface.rs`,
`devconv.rs`; ARCHITECTURE §5.5). Size, aspect (bars and the Active Format Description), color
matrix and bit depth are converted there. Pictures decoded in software come converted to the
program's size through shared host memory, and the hub uploads them, as the slate is.

## 2. Crates of the stream path

| Crate | Kind | What |
|---|---|---|
| `tb-media` | pure | The contract between receivers, the decoder worker and the server: codecs, streams, packets, decoded-frame descriptors |
| `tb-rtmp` | pure | RTMP server for publishers: handshake, chunk streams, AMF0, the publish flow, FLV tags (legacy and Enhanced RTMP) into `tb-media` events |
| `tb-tsin` | pure | MPEG-TS input over UDP or RTP: reordering, PAT/PMT/PES demuxing into `tb-media` events (also used for SRT and for HLS's TS segments) |
| `tb-hls` | pure | HLS and LL-HLS: playlists (parts, preload hints, date ranges), a fragmented-MP4 demuxer, the fetch planner; the HTTP side is the server's `hls_input.rs` |
| `tb-ts` | pure | Transport stream primitives from H.222.0: PIDs, continuity counters, PCR and 33-bit time stamps, packets with adaptation fields, PES headers and a packet cursor, sections with CRC-32/MPEG-2, section packetizer and reassembler |
| `tb-psip` | pure | PAT, PMT, CVCT, MGT, STT, EIT, ETT and their descriptors, built from one validated lineup; guide windows; versions that change only with content; US rating messages limited to those CTA-766 permits |
| `tb-mux` | pure | One carrier's constant-rate multiplexer: slot clock with exact PCR, T-STD admission, table carousel, video by `DTS − D` through token buckets, audio by PTS, late-AU policy |
| `tb-output` | adapter | Datagram framing (UDP, RTP), sinks (UDP unicast/multicast with interface and TTL, file), the pacer |
| `tb-audio` | pure | Resampling with a trimmed ratio, channel mapping, BS.1770 loudness, the −24 LKFS normalizer and −2 dBTP limiter, the AC-3 sample clock |
| `tb-ac3` | pure | AC-3 and E-AC-3 encoder (A/52, Annex E), with a strict parser, a reference decoder for tests, and a streaming decoder for players (`tb_ac3::player`, the virtual tuner's, built for WebAssembly) |
| `tb-captions` | pure | SubRip/WebVTT cues to CEA-608 and CEA-708 bytes, per-picture `cc_data()` |
| `tb-ts-verify` | pure + CLI | Independent transport stream checker (TR 101 290, cable table rules, PSIP cross-checks, T-STD) |
| `tb-eqam` | pure | The modulator's web forms: refusal screen, typed pages, whole-form writes, supervisor; the program-table patch over telnet and FTP (the visit, its closed set of operations, its schedule) |
| `tb-sandbox`, `tb-decoder-proto`, `tb-avworker` | adapter / pure / binary | The decoder worker: a confined child process running libavcodec, its wire protocol and shared-memory rings, and supervision |
| `tb-h264` | pure | H.264 parsing, access units, the cable verifier (SCTE 128-1/128-2, H.222.0 §2.14), and the SEI writers for captions, AFD and bar data |
| `tb-encoder-proto`, `tb-encoder-client`, `tb-encworker` | pure / adapter / binary | The H.264 encoder worker: session parameters checked against SCTE 128-1, the wire protocol, the frame pool and output ring, supervision; the only program that links libx264 |
| `totalblonder` | binary | Configuration, threads, clocks, inputs, slate, video hub, control API |

The encoder crates (`tb-m2v-*`, `tb-device*`, `tb-engine`, `tb-convert`, `tb-timeline`) are
described in `docs/ARCHITECTURE.md`.

## 3. Time

- **Process time** is 27 MHz ticks since the process epoch (`time.rs`). Every carrier's STC is
  its own constant offset (`stc0`) plus process time, and its pacer sends slot `n` at
  `epoch + n · 1504 / R`. So one clock drives every carrier, every PCR is exact by construction,
  and the relation of slot to STC never changes (SPEC §5.1).
- **Program cadence**: frame `k` is presented at `T_k = P0 + k · period`; the hub submits it at
  `T_k − Δ` (Δ = 1.1 s by default: encode budget, decoder buffer delay, margin). The encoder's
  90 kHz clock is `T_k / 300`, so its PTS/DTS move onto a carrier's STC by adding `stc0`.
- **Inputs**: a decoded frame that arrived at `r` is given to the mapper as if it had arrived at
  `r + Δ`, so the jitter buffer `J` is measured on the presentation timeline.
- **Two clocks** implement this: `RealClock` (monotonic) and `VirtualClock`, which advances only
  when the offline driver asks and every worker is waiting. With the virtual clock the whole
  server runs as fast as its work allows and writes each carrier to a file: deterministic, and
  usable on machines without the card (`totalblonder --offline SECONDS --out DIR`).

## 4. Threads

Every message between threads names a program by its `ids::ProgramId` (given once per
process, kept by a reload for a program that stays on its carrier at its number), a carrier
by its `ids::CarrierId` and an audio track by its `ids::TrackId` (program and PID), never by
a place in a list: `CarrierMsg`, the mux's and the statmux's calls (`ProgramKey`), the audio
thread's tracks, the PMT switches, the overload governor.

| Thread | Count | Blocks on | Owns |
|---|---|---|---|
| video hub | 1 | the device (GPU waits) | `Engine` (CUDA or reference adapter), sessions, frame providers, the H.264 encoder workers' handles (never blocks on them in real time) |
| audio | 1 | nothing | per-track `tb-audio` pipelines and `tb-ac3` encoders (AC-3 or E-AC-3) |
| tables | 1 | nothing | lineups, version state |
| mux | 1 per carrier | nothing (1 ms sleep) | `Mux`, the carrier's queue, its gauges, the self-check (`tb-ts-verify` on every packet, SPEC §11.2), the virtual tuner's tap (each viewer's PID filter and the producing half of its ring; never waits, SPEC §13.6) |
| pacer | 1 per interface | the deadline of the next datagram | sockets |
| ingest | 1 per input | the socket | the protocol session |
| device | 1 | the modulator (30 s a request at most); 200 ms waits while the modulator is off | the supervisor's controller and its session; a reload replaces the supervisor whole |
| http | 2 workers, and up to 16 for the handlers, whatever the listeners and viewers (SPEC §13.1) | the sockets (tokio); a handler on a reload's or a lineup write's answer from the main thread (60 s at most) | the server's one HTTP listener (`http.rs`: the control API, which serves the UI, the guide and viewing too), hyper on a tokio runtime of its own, kept to the CPUs the timely threads leave (`crew::keep_beside`); handlers read atomics, snapshots and the registry; a viewer's stream is a task that empties its ring into the response as the socket takes it (SPEC §13.6). Nothing on the threads above waits on it (ARCHITECTURE §1, rule 7) |
| reload-socket | 1 | its Unix socket | `totalblonder --reload`'s way in: one word (`reload`, `dry-run`, or `config` to follow a reload in steps), the same answers as the API's |
| main | 1 | 100 ms sleeps | signals, the crew's watch, the reload transaction (`reload::Reloader`) |
| summaries | 1 | 100 ms sleeps | the interval events; waits while their interval is "never" |
| watch | 1 | 500 ms sleeps | the operator's view (SPEC §13.7): reads the registry's series and the plan that runs, makes the live document `GET /api/live` copies, gives the alarms their conditions and logs events; reads only (atomics, and the plan's lock for a copy) |
| telemetry-retire | 0, or 1 for a moment | the old collector | the exporters a reload replaced: flushes them and stops them, then ends |

Queues are bounded and never block a producer: a full queue drops and counts. The pacer never
waits for the mux: a datagram whose block has not arrived is sent as nulls, and the mux skips
the slots it missed (SPEC §4.3).

**A reload** (SPEC §13.4) starts no thread and ends none of those that make the streams
(a change beside the signal path starts and ends threads of its own part: below). `SIGHUP`
sets a flag, and `POST
/api/reload` queues a request with a reply channel, as does a write under `/api/lineup` (SPEC
§13.5.3, its own queue of at most 4); the main thread carries each out between its 100 ms
sleeps, one at a time: it reads and checks the host file and its lineup file (or, for a
write, the host text that runs and the new lineup, written to the lineup file once the reload
is accepted), diffs them, and applies it through two queues
made at start: the video hub's (`video::HubReload`, at most 8 waiting, taken at the hub's next
tick: settings and in-place changes at once, a switch when no other switch is in progress) and
the table thread's mailbox (`tables::TablesMailbox`, taken within 50 ms, then the tables
are rebuilt). A change of a program's PMT video entry (its codec, level or captions) is held
in the carrier's `on_air::CarrierTables` by the main thread before either queue hears of it;
the hub's switch stamps the new PMT under that lock and queues it just before the new stream's
first access unit, with the MGT and CVCT the table thread made for the new entry, which the
mux sends right after the PMT. A program a reload makes H.264 takes a picture slot of the hub's
(`pictures::PictureStore`, SPEC §13.4), given back when its H.264 encoder is gone; its encoder
worker is started by the same pool as any H.264 program's and ends with its encoder. A program's importance is a shared value its decoder threads read
(`decode::Priority`). The plan `/api/config` explains, the reload status `/healthz` and
`/api/config` report, and the lineup that runs (`reload::LineupNow`, which `GET /api/lineup`
reads without the main thread), are shared with the HTTP server's handlers.

**A part beside the signal path** (SPEC §13.4, class *beside*; `beside.rs`,
`reload/beside.rs`) is replaced whole by a reload, in two steps on the main thread: the new
part is made while the old one serves (the step that can fail: then the reload is failed
and nothing has changed), and a swap that cannot fail puts it in use after the rest of the
reload. Telemetry (`telemetry::Exporters`): the new OpenTelemetry exporters are built (the
SDK starts their batch and reader threads), the layer of the process's one subscriber is
pointed at them (`tb_telemetry::Telemetry::replace`: every event reads the pointer with one
lock-free load, `arc_swap`), every series is registered on the new meter, and the old
exporters are flushed and stopped by `telemetry-retire`, not by the main thread: a collector
that does not answer delays neither the reload's answer nor anything else. The control API
(`control::Api`): a listener on the new address is bound and served by the HTTP runtime,
then the old one is retired: it closes its socket at once, and each of its connections
answers the request it has (the reload's own, when it was asked there) and closes. `totalblonder --reload` does not depend on that
address: it asks through the reload socket (`control::ReloadSocket`, an abstract Unix
socket named after the configuration file's path; who is answered: SPEC §13.1). The
state file (`tables::StateSlot`): the new file is written with the old one's content, then
the slot, which every writer asks for the file under its lock, names the new one, and the
table thread saves its versions there. The modulator's supervisor (`device::Supervision`):
the `device` thread runs for the life of the server (it waits while the modulator is off);
a reload gives it a new supervisor, made as a start makes one, and it ends the one it runs
(logged out) and runs the new one.

**A program added or taken off by a reload** (SPEC §13.4) starts and ends no thread either:
it is a session in the video hub, tracks in the audio thread, ends in the input set (whose
runners are started and stopped as for any input change), a program in its carrier's mux and
statmux, and series in the registry. What it needs is made by the main thread before anything
is applied (`reload::ProgramFactory`, the runtime's `Factory`); the hub then adds or ends one
program at a time, every one taken off first. A table change that waits for a frame (a video
entry's switch, an audio track's step, a program announced or retired) holds its carrier's
slot (`on_air::CarrierTables::reserve`) until the carrier thread reports it in effect
(`tb_mux::Mux::take_done`, `CarrierTables::ack`), so at most one is in flight per carrier.
A program's series are added to the registry's own group and retired by value when it goes
(`control::SeriesGroup::retire_values`; the carrier thread follows its mux's programs for
its per-program gauges). Measured on bagel, real time, 52 reloads (26 applied, 1
unchanged, 14 refused, 11 invalid) in two minutes: the same 12 threads and 2 worker processes
from start to end; over the last 40, in 6 s, file descriptors 52 to 55 and resident memory
+1.1 MB. With codec and caption switches (2026-12-01, 240 reloads in 110 s, 79 switches):
10 threads throughout; the H.264 encoder worker of a program made H.264 starts with its
encoder and ends with it (1 process, then 0); file descriptors 9, 15 with the worker;
resident memory +2.3 MB; metric series 199 throughout.

## 5. Isolation of libav and libx264

libav is not linked into the server. The decoder runs in `tb-avworker`, a child process
started by `tb-sandbox` in its own user, mount, PID, network, IPC and UTS namespaces, with a
read-only minimal root, no network, rlimits, Landlock and a seccomp allow-list installed after
libav has initialized. It receives `tb-media` events over a `SOCK_SEQPACKET` channel and returns
frames in sealed `memfd` rings; the parent validates every descriptor before touching a byte and
kills a worker that lies. The child is not a copy of the server: it is made with `CLONE_VM` and
`CLONE_VFORK`, as `posix_spawn` makes one, and runs in the server's memory only until its
`execve`, so a worker's start does not stop the server's threads for the time a copy of its page
tables takes (SPEC §13.4). A crash, hang or protocol violation becomes a typed event and a restart
with backoff; the program falls to its slate meanwhile. Containers and network protocols are
parsed in Rust, so the worker only ever sees elementary stream packets.

The server keeps `[tuning.decode] ready_workers` decoder workers ready ahead of the inputs
that will need them (SPEC §13.4, "Decoder workers made ahead"): started, confined as any
worker, with their hardware device open. An input a reload starts, or a decoder whose worker
ended, takes one and has it at once; no device is opened at that moment. The pool is refilled
one worker at a time, and only while the running programs' ticks have room for what opening a
device costs them. Its series:

| Series | What |
|---|---|
| `decoder_ready_workers` | workers ready now |
| `decoder_ready_workers_wanted` | workers the pool is to keep: `ready_workers`, less those the card's account has taken back |
| `decoder_ready_refill_waiting` | 1 while the pool is low and a worker waits to open its device until the ticks have room (the log says so at WARN, every 30 s) |
| `decoder_ready_refills_total` | workers made ready |
| `decoder_ready_refill_failures_total` | workers that could not be made ready (the next is tried 1 to 32 s later) |
| `decoder_workers_failing` | 1 while no decoder worker can be started: the last two starts or more failed, ahead or for a decoder that found none ready, and none has started since (`/healthz` is degraded and says why, SPEC §13.4); 0 otherwise |
| `decoder_ready_handed_out_total` | workers given to a decoder |
| `decoder_ready_found_none_total` | decoders that needed a worker and found none ready: they started one, as without a pool |
| `decoder_ready_discarded_total{reason}` | ready workers not given to a decoder: `died` (ended while waiting), `no_answer` (no answer to the device check in 250 ms), `lost_device` (its device did not answer), `surplus` (more than wanted) |

libx264 is isolated the same way, in a second kind of worker: `tb-encworker`, one process per
H.264 program, started by `tb-sandbox` with the same strict policy (every layer required; the
server does not start H.264 programs on a system without them). It takes planar 4:2:0 pictures
from sealed slots of shared memory and writes access units into a ring the parent reads. The
parent (`tb-encoder-client`) computes every time stamp itself and checks each access unit
against what it sent (slot, IDR flag, ticket, reordering and latency bounds, NAL structure); a
lie kills the worker. A crash, a hang or a violation is an event and a restart with back-off;
after repeated failures a circuit breaker pauses the worker, which is logged at ERROR.
`tb-encworker` is GPL-2.0-or-later because it links libx264; the server, which only talks to
it, and every other crate are MIT.

## 6. Running it

```
totalblonder --config FILE --check                     # validate only
totalblonder --config FILE                             # real time, until killed
totalblonder --config FILE --duration 60               # real time, for a minute
totalblonder --config FILE --offline 10 --out DIR      # 10 s of stream into DIR/carrier-N.ts
totalblonder --config FILE --offline 10 --out DIR --reload-at 4 NEW.toml   # … reloading NEW at 4 s
totalblonder --config FILE --reload                    # ask the running server to reload FILE
tb-ts-verify --rate 38800000 DIR/carrier-1.ts          # the independent checker on the result
```

Live inputs need the decoder worker: `TB_AVWORKER=/path/to/tb-avworker` (the NixOS module
sets it), or `tb-avworker` beside the `totalblonder` binary. H.264 programs need the encoder
worker: `TB_ENCWORKER=/path/to/tb-encworker` (the NixOS module sets it too), or
`tb-encworker` beside the binary. An offline run waits for the encoder workers, so its files
are the same each time (with `TB_OFFLINE_UNIX0` set, byte for byte).

`crates/totalblonder/totalblonder.example.toml` lists every key. The control API (default
`0.0.0.0:8090`, the server's one listener) serves `/healthz`, `/api/metrics` (Prometheus) and
`/api/state`; every `/api/` route but `/api/channels` and `/api/auth` needs its token (GUIDE §10).

### Telemetry

`[telemetry]` sends OpenTelemetry over OTLP/HTTP (protobuf), from `tb-telemetry` (the
OpenTelemetry SDK; reqwest over rustls for https). Each signal has its own whole URL and is off
until it has one:

| Signal | What | VictoriaLogs / VictoriaMetrics path |
|---|---|---|
| `logs` | log lines at `log_level` and above, and every wide event | `/insert/opentelemetry/v1/logs` |
| `metrics` | every `/api/metrics` series, every `metrics_interval_s` | `/opentelemetry/v1/metrics` |

A series whose name ends in `_total` is a counter, any other a gauge; labels become attributes.
Resource attributes are `service.name`, `service.instance.id` and `host.name` (the host's name
unless `instance` is set), and those in `[telemetry.resource]`. Exporting never blocks the
stream: records go to a bounded queue that drops when the collector is behind.

A **wide event** is one record per unit of work, with every field that describes it and the
fields of the context it ran in (`carrier`, `service`, `program`, `channel`, `input`, `role`,
`peer`). Each thread and program has a context span, so ordinary log lines carry the same
fields. Code makes one with `tb_telemetry::wide!("noun.verb", key = value, …)`, fills it with
`set`, `add` and `error`, and it is reported when dropped, with `duration_ms`; `emit()`
reports an instant one.

| Event | When | Notable fields |
|---|---|---|
| `server.start`, `server.run` | start; exit | config path, mode, the start's `start.carriers`, `start.programs`, `start.inputs` (every event of the run carries them), video device; `stop` (signal, duration), `outcome` |
| `input.session` | an input's `Streams` … `End` | `stream.N.codec`, `.size`, `.fps`, `.sample_rate`; packets, keyframes, bytes; `outcome` (closed, transport, protocol, local) and `reason` |
| `rtmp.connection` | an RTMP publisher's connection | `peer`, `rtmp.app`, `rtmp.close` |
| `decoder.worker` | a sandboxed decoder's life | generation, confinement, pictures, audio blocks, `exit` |
| `decoder.circuit_open`, `decoder.violation` | the worker keeps failing; it lies | pause, what |
| `encoder.worker` | an H.264 encoder worker's life | codec, generation, confinement, latency, pictures, access units, x264 warnings, `exit` |
| `encoder.circuit_open`, `encoder.violation` | the H.264 worker keeps failing; it lies | codec, pause, what |
| `source.switch` | a program changes source | `from`, `to` (live, standby, slate), `held_s`, health of each feed; WARN going down |
| `video.step` | the overload governor steps a program | direction, from and to format, rung, starting rate |
| `passthrough.mode` | a passthrough stream's mode or set of reasons changes | `stream`, `codec`, `from`, `to`, `cause`, `compliant_for_ms`, `needed_ms`, and for each reason `reason.N.rule`, `.source`, `.clause`, `.observed`, `.required`, `.group`, `.au`, `.count`; WARN leaving passthrough or refused |
| `passthrough.switch`, `passthrough.switch_refused` | the hub switches a program to or from its passed stream; it cannot in time | `to`, `at_ms` / `first_pts_ms`, `start_bps`; `why` |
| `device.request` | one HTTP exchange with the modulator | method, request kind, status, `outcome` |
| `device.alarm`, `device.alarm_cleared`, `device.write` | the supervisor's actions | alarm, detail |
| `config.reload` | each reload (SPEC §13.4) | `result` (applied, unchanged, refused, invalid, failed), `generation`, `key.N` (each changed key and its class), `action.N`, `refused.N` (each key that needs a restart, and why), the error; WARN unless applied or unchanged |
| `tables.cycle` | each table rebuild (10 s) | schedule reloaded, sets delivered, queue full, failed, versions saved |
| `carrier.interval`, `service.interval`, `input.interval`, `process.interval` | every `summary_interval_s` | every series of that entity: a counter's gain over the interval (name without `_total`), a gauge's value; `service.interval` adds its `format`, `codec`, `source` and each audio track's `audio_codec.<track>` (`ac3` or `eac3`), `process.interval` the CPU share of each thread (not the H.264 workers': they are processes of their own) |

`[telemetry]` and `[tuning.telemetry]` change by a reload (SPEC §13.4, class *beside*): new
exporters are made and put in use, the old ones flushed to their collector in the
background. Nothing on air changes.

The interval events are on by default only when logs are exported. Without a logs URL, wide
events are written to stderr as one line each; with one, only those at WARN or worse are.

In VictoriaLogs every field is queryable, for example:

```
event.name:service.interval | stats by (service) sum(encoder_shed) shed, sum(late_au) late
event.name:process.interval | stats max(thread_cpu_pct.video-hub) hub, max(process_resident_bytes) rss
event.name:source.switch to:slate | fields _time, service, from, held_s
event.name:input.session -outcome:closed | fields _time, input, peer, outcome, reason, duration_ms
```

## 7. Measured

- Real time on nixark, RTX 2000 Ada, 3 carriers and 7 programs (720p, 1080i, 1080p, 480i)
  for 20 s: 0 late or dropped access units, 0 pacer underruns, PCR every 30.0 ms, every access
  unit delivered at least 408 ms before its decoding time, 99.8 % of datagrams within 50 µs of
  their slot time (worst 568 µs). TSDuck: PCR-derived rate exactly 38,800,000 bit/s, 0 PCR with
  jitter over 1 µs, 0 continuity errors; ffmpeg decodes every program without error (the last
  picture of a file cut by the stop is the only damage). The UDP carrier, captured by TSDuck on
  the same host, is byte-exact in rate and continuity.
- Live input on nixark, real time: ffmpeg published 1080p30 H.264 + AAC over RTMP into a
  720p program next to a 480i slate program. The sandboxed decoder started with all 13
  confinement layers; the program went slate → live → slate (`program_source` 3 → 1 → 3);
  sound followed (silence, the 440 Hz tone at −26 dB RMS after loudness control, silence);
  0 dropped access units; ffmpeg decodes the file without an error; **`tb-ts-verify` finds
  nothing at any severity** (PCR accuracy 19 ns, rate exactly 38.8 Mbit/s, every table interval,
  the T-STD buffers).
- Pictures on the card on nixark (2026-11-28), next to the live server: six programs (720p,
  1080i, 480i) from six looping files (H.264 1080p30, 1080i, 720p59.94 and 480p 4:3, 10-bit
  HEVC 1080p30, MPEG-2 480i), each session starting over every 20 s. With the pictures on
  the card (the default) over 56 s: no picture shed, no late tick, ticks of 1.51 ms on
  average, 7.6 s of CPU in the six workers and 10.8 s in the server. With
  `keep_decoded_on_gpu = false` (then `decode_pictures = "host"`): 16 pictures shed, 23 late ticks, ticks of 1.87 ms, 39.4 s in the
  workers and 17.1 s in the server. Frames of every program look alike in both (bars, colors,
  the 4:3 input pillarboxed). The 10-bit input's region (256 MiB) holds 41 pictures of
  1080p, so a few of its pictures a second still come through the host; `decode_pool_mb`
  sizes that.
- Film mode on nixark: a 23.976 fps RTMP source into a 1080i program with `film = "auto"`
  is coded as pictures of three and two fields in strict alternation (`repeat_first_field`);
  both video streams pass `tb-m2v-verify`, `tb-ts-verify` finds nothing, ffmpeg decodes
  without error (end of file included: the stop is clean).
- Fallback chain on nixark: a program with a live RTMP input and a looping file as standby
  went slate → standby → live → standby, picture and sound; `tb-ts-verify` finds nothing.
- With audio, subtitles and the statmux on (3 carriers, 7 programs, 20 s): 0 dropped video
  or audio, every track with its language and layout, PCR every 30 ms; the in-process
  self-check reports 0 findings at every severity on all three carriers; the whole server uses
  about 15 % of one core (the video encode is on the card).
- H.264 on bagel (2026-11-30, reference adapter, no GPU): offline, carriers mixing H.264
  1080i, 720p59.94 and 480i with MPEG-2 480i, subtitles, statmux on and off: `tb-ts-verify`
  finds nothing; each H.264 stream passes `tb_h264::verify` and ffmpeg's strict decode with
  every frame. MPEG-2-only configurations give byte-identical files before and after. In real
  time, two H.264 programs from looping files: the statmux moves their rates; a worker killed
  with SIGKILL is open again 128 ms later, 11 pictures lost, the other program untouched; a
  1080i program that could not keep up stepped to 480i (181 frames of 1080i, then 704 × 480,
  `end_of_seq` between, the stream passes `tb_h264::verify` and ffmpeg). On this loaded
  machine without real-time priority the mux thread skips slots in real time whatever the
  codec, so the real-time files there are not a compliance result.
- Offline on bagel with the reference adapter (one 480i program with a stereo and a 5.1 track,
  subtitles, a schedule): the stream ends on a whole GOP with `sequence_end_code`;
  `tb-m2v-verify` and `tb-ts-verify` find nothing; ffmpeg and CCExtractor read the captions back;
  TSDuck decodes the guide, the rating in the PMT and the ETT.
