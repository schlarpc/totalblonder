# totalblonder — design spec

> This is the design record: what the server must do and why, written before the code and
> kept as decisions were made and features were built (sections marked **[built]**). For using
> the server, see [`GUIDE.md`](GUIDE.md); for what exists today, [`STATUS.md`](STATUS.md).
> Dates and "has not been run" statements below are from when each part was written.

Status: draft v1, 2026-11-24. Written before any server code exists and before anything has
been sent to the modulator's data ports. §19 lists what has been verified so far. The
hardware spike M0 (§16) has not been run; it settles the items marked [unknown] in §2 and
"pending M0" in §4.

The sections follow the dependencies of the design, starting at the modulator and working
back toward the producers: what the box requires (§2), an overview (§3), what must leave the
host (§4), the clock that drives it (§5), the mux (§6), the tables (§7), the encoders and
rate allocation (§8), ingest and fallback (§9). Then come the parts beside the stream path:
modulator control (§10), monitoring (§11), the failure matrix (§12), the operator interface
(§13), capacity (§14), tests (§15), milestones (§16), code conventions (§17), and the
assumptions and open questions (§18).

How to read this document:

- **[decided]** marks a decision the owner has made. **[proposed]** marks a choice made in this
  draft that the notes did not settle; each can be revised without changing the architecture.
  **[unknown]** marks something nobody has measured or answered; each has an entry in §18.
- **[K]** and **[I]** are carried over from the notes: [K] is general knowledge that was not
  checked against a document or the device; [I] is an inference from cited material.
- References such as (standards-digest §1.2) point at `docs/notes/standards-digest.md` section 1.2.
  The other notes are cited the same way: `software-survey`, `corruption-48`, `device`,
  `manual`, `firmware`, `research`, `design-inputs`. A fact about the box, a
  standard or third-party software that has no reference is an error in this document.

## 1. Scope

A single long-running Rust process, `totalblonder`, that:

1. accepts live content from network producers (first: one RTMP-push producer),
2. decodes it and re-encodes it to a rate-controlled broadcast profile (MPEG-2 or H.264 video,
   AC-3 audio),
3. multiplexes up to six programs into one constant-bitrate MPEG-2 multi-program transport
   stream (MPTS) per QAM carrier, for up to 16 carriers,
4. generates every table a cable-ready TV needs: PAT and PMT (the MPEG "program specific
   information", PSI) and the ATSC "program and system information protocol" tables (PSIP):
   MGT, CVCT, STT, and later EIT and ETT for the program guide,
5. sends each MPTS over UDP or RTP to a Blonder Tongue EQAM-420B-4-64, which modulates what
   arrives (MPTS pass-through mode),
6. configures and supervises the modulator through its web forms, and
7. watches the RF output with an HDHomeRun tuner and checks that every carrier is on air,
   decodable and correctly labeled.

The owner's stated priorities are "high quality, bullshit-resistant" and "extremely robust",
with the full feature set: program guide (EPG), second audio (SAP), MPTS and dynamic bitrate
allocation (design-inputs "Feature candidates").

### Non-goals

- 4K and HEVC. The box documents only MPEG-2 and H.264, and TV tuner paths are not expected to
  decode HEVC [K] (design-inputs "Decisions so far").
- Encryption, on-demand, pay-per-view, channel logos, directed channel change, data broadcast.
  No clear-QAM TV supports them [K] (design-inputs "Not worth pursuing").
- SCTE 65 out-of-band tables. They serve set-top boxes, not TVs (standards-digest §2.9).
- Replacing or permanently patching the modulator's firmware. RAM-only patches are considered
  in §10.4; a rebuilt flash image is not (corruption-48 §5 item 5).
- Changing the modulator's network or login settings, ever (README "Safety rules").
- Distribution of the binary. Linking libx264 makes it GPL, which is acceptable in-house
  (software-survey §10, §11 item 5).
- SMPTE 2022-1 forward error correction. It is not documented for the box and is pointless on
  a clean LAN (software-survey §8).

### Design principles

- **The mux never stops.** Each carrier's output is driven by a clock, not by its inputs. If
  every producer, decoder and encoder fails, the carrier still carries valid tables, PCRs, a
  slate and silence at the exact nominal rate.
- **One timeline, ours.** Every output timestamp comes from the carrier's output clock.
  Producer timestamps are only hints for ordering and pacing. The output never signals a
  discontinuity (standards-digest §1.8).
- **Switch inputs, not bitstreams.** Fallback and source changes happen in front of the
  encoder, on raw frames and samples. The encoder then produces one continuous elementary
  stream and the mux needs no splice logic (standards-digest §1.8).
- **Isolate failure per program.** A dead or misbehaving input degrades one program. A crashed
  encoder degrades one program for the time it takes to restart it. Nothing a producer sends
  can move another program's packets.
- **Measure, then believe.** Every claim about conformance is checked by our own parsers, by
  TSDuck as an independent oracle, and by a real tuner after the modulator. A number in this
  document that was not measured on this hardware is labeled as an estimate.
- **Treat the modulator as fragile.** Its firmware has three confirmed configuration and
  memory defects (corruption-48 §0). Writes are few, whole-form, ordered, verified by reading
  back, and limited to an allow-list.
- **Pure logic apart from I/O.** The mux scheduler, table generators, statmux controller,
  timeline mapper, fallback state machine and supervisor are pure state machines with no
  clocks, sockets or libav calls inside them, so they can be unit-tested.

## 2. Constraints from the modulator

This section collects what the box is known to do with its input. The rest of the design is
built against it. Items marked [unknown] are measured in M0.

| Item | Value | Source |
|---|---|---|
| Mode | MPTS: 16 inputs, one per carrier, passed through. **[decided]** | manual §4.2; design-inputs "Decisions so far" |
| Programs | At most 6 per MPTS, each 1 video and at most 3 audio | manual §4.2 |
| PSI/PSIP in MPTS mode | "Pass thru"; the server must generate all of it | manual §4.3 (Appendix C) |
| Guide tables (EIT/ETT) | Reported working on another unit of this model; not tested on ours [unknown] | design-inputs "Facts from the owner"; research §4 |
| Video | MPEG-2 or H.264. H.264 is documented but untested here | manual §4.2; design-inputs "Codec choice per channel" |
| Audio | AC-3. The FPGA parses audio PES and frame sync even in MPTS mode [I] | research §1 item 3 |
| Transport | Clear UDP or RTP, URL form `UDP://a.b.c.d:port` or `RTP://a.b.c.d:port` | manual §4.1; device §11.4 |
| Addressing | 224.0.0.0–239.255.255.255 is joined as multicast (IGMPv2 now, v3 available); other addresses are unicast. Whether a unicast address means the sender or the box is unresolved [unknown] | manual §4.1; device §4 |
| Duplicates | No two inputs may use the same address and port | manual §4.1 |
| Input ports | Inputs 1–8 arrive on GIGE1, 9–16 on GIGE2 | device §3 "statusedit.cgi" |
| Rate ceiling | 38.8 Mbps per carrier documented. The 256-QAM Annex B payload rate is 38,810,701 bit/s ± 5 ppm (±194 bit/s), set by the modulator's symbol clock | manual §4.2; standards-digest §8 |
| Rate adaptation | The box inserts and deletes null packets and corrects PCR. It does no rate control: excess input "pixelates" | manual §4.2; standards-digest §8 |
| Internal model | Even in MPTS mode the FPGA reschedules packets against decoder buffer models; it is not a bit pipe [I] | research §1 item 3 |
| Packets per datagram, RTP details, jitter tolerance, FEC | Not documented [unknown] | manual §4.1 |
| RF | 16 carriers, all on, 256-QAM Annex B, 40 dBmV, on cable channels 2–5, 10–13, 6/95/96/97 and 140–143 | device §4 |

Consequences:

- The server emits an MPTS that conforms to the cable transport rules (SCTE 54 and its
  decoder buffer model), because the box applies such a model itself (research §1 item 3).
- The server's rate must stay below the modulator's payload rate at every instant, because
  the box can only remove null packets, not content (standards-digest §8).
- Nothing that depends on an [unknown] row is fixed in the design. The datagram format and
  pacing precision are configuration until M0 has run.

## 3. System overview

```
 producers                      totalblonder (one process)
┌──────────┐ RTMP push  ┌───────────────────────────────────────────────────────────────┐
│ producer │───────────►│ ingest ─► decode ─► timeline mapper ─┐   one of these per     │
└──────────┘            │ (libav)   (libav)   (pure)           │   configured input     │
┌──────────┐ LL-HLS     │                                      ▼                        │
│ others   │◄ ─ pull ─ ─│              ┌──────────── program (×≤6 per carrier) ───────┐ │
└──────────┘  (later)   │   standby ──►│ fallback selector ─► frame clock ─► video    │ │
                        │   slate   ──►│ (pure)               (output fps)   encoder  │ │
                        │   silence ──►│                   ─► sample clock ─► AC-3    │ │
                        │              │                      (48 kHz)       encoder  │ │
                        │              └───────────────┬──────────────────────────────┘ │
                        │      rate caps ▲             │ access units (PTS/DTS on the   │
                        │   ┌────────────┴───┐         ▼ carrier clock)                 │
                        │   │ statmux        │   ┌───────────────────────────────────┐  │
                        │   │ controller     │◄──│ mux (one per carrier, pure core)  │  │
                        │   │ (per carrier)  │   │ slot scheduler, PCR, PES/TS       │  │
                        │   └────────────────┘   │ packetizer, T-STD model, nulls    │  │
                        │   ┌────────────────┐   │                                   │  │
                        │   │ PSI/PSIP       │──►│ sections ─► carousel              │  │
                        │   │ generators     │   └──────────────────┬────────────────┘  │
                        │   └───────▲────────┘                      │ slots (188 B)     │
                        │   lineup, │ guide                         ▼                   │
                        │   ┌───────┴────────┐          ┌───────────────────────┐       │
                        │   │ control plane  │          │ pacer (one per NIC)   │       │
                        │   │ axum, SQLite   │          │ 7 packets / datagram  │       │
                        │   └───┬────────┬───┘          └──────────┬────────────┘       │
                        │       │        │                         │                    │
                        │  ┌────▼─────┐ ┌▼──────────┐              │                    │
                        │  │ device   │ │ RF probe  │              │                    │
                        │  │ supervisor│ │ driver    │              │                    │
                        └──┴────┬─────┴─┴────┬──────┴──────────────┼────────────────────┘
                 HTTP forms,    │            │ hdhomerun_config    │ UDP or RTP, 16 streams
                 telnet (few)   ▼            ▼                     ▼
                        ┌───────────────┐  ┌───────────┐   ┌───────────────────────┐
                        │ EQAM-420B     │  │ HDHomeRun │   │ EQAM-420B GIGE1/GIGE2 │
                        │ control port  │  └─────▲─────┘   │ 16 × 256-QAM carriers │
                        └───────────────┘        │ ~30 dB  └───────────┬───────────┘
                                                 └──── attenuator ◄────┤ coax
                                                                       ▼ TVs
```

Runtime model **[decided]**:

- A `tokio` multi-thread runtime runs the control plane, the device supervisor, the probe
  driver and anything that waits on the network without libav.
- Dedicated OS threads run everything that blocks or must not be delayed: one ingest-and-decode
  thread per input, one video-encode and one audio-encode thread per program, one mux thread
  per carrier, one pacer thread per output network interface.
- Threads are joined by bounded channels (`crossbeam`). Producers of data never block: a full
  queue means the item is dropped and a counter is incremented. The one exception is the
  mux-to-pacer ring, described in §4.3, which never blocks either side by construction.
- Shutdown is a `CancellationToken`. A mux and its pacer are the last things to stop.

Terms used below:

| Term | Meaning |
|---|---|
| Carrier | One QAM channel of the modulator, fed by one MPTS. Numbered 1–16; carrier *n* is the box's input slot *n* (device §3 "statusedit.cgi"). |
| Program | One TV channel inside an MPTS: one video stream and one to three audio streams. Numbered 1–6 per carrier. |
| Service | The stable identity of a TV channel across restarts and lineup changes: a name, a virtual channel number and a `source_id`. A service is placed on one program of one carrier. |
| Input | One producer's stream, as the lineup names it (`[[input.KIND]]`): an RTMP publisher or an SRT caller on the server's one listener of its kind, a UDP port, an HLS pull, a file. |
| Slot | The position of one 188-byte TS packet in a carrier's output. Slots are numbered from 0 at process start. |
| R | The nominal TS rate of a carrier: 38,600,000 bit/s by default (38,800,000 until 2026-11-29; §10.5). |
| STC | System time clock: the carrier's 27 MHz time base, carried in the stream as PCR. |
| AU | Access unit: one coded picture or one coded audio frame. |
| D | The video decoder-buffer delay, `bufsize / maxrate`, 0.5 s by default (§8.2). |

## 4. What leaves the host
This section fixes the interface between the host and the modulator's GigE ports: what a
datagram contains, where it is sent and when. Everything upstream exists to fill these
datagrams. The items marked "pending M0" stay configurable until the spike has measured what
the box accepts (§2).

### 4.1 Datagram format

**[proposed, pending M0]** Each datagram carries exactly 7 TS packets, 1,316 bytes, the
common convention [K] (standards-digest §8). Two framings are implemented and selected per
carrier:

- UDP: the 1,316 bytes are the UDP payload.
- RTP: a 12-byte header in front, payload type 33, a 90 kHz timestamp taken from the slot
  clock of the first packet, and a sequence number (software-survey §8).

Which the box prefers, and whether it needs exactly 7 packets, is [unknown] (software-survey
§12 item 1). The box's stream URL selects `UDP://` or `RTP://` to match (§2).

### 4.2 Addressing

**[proposed, pending M0]** One multicast group per carrier, `239.10.0.<carrier>:5000`
(carrier 1 matches the spike address in software-survey §2.6). Every stream has a distinct
address and port (§2). Carriers 1–8 are sent on the interface cabled to GIGE1 and 9–16 on the
one cabled to GIGE2 (§2). Sixteen carriers are about 58,000 datagrams/s and about 620 Mbit/s
of payload, too close to one gigabit port's limit, which is another reason to use both
(software-survey §8). Multicast is sent with an explicit outgoing interface and a TTL of 1–4,
and must never reach the box's 10/100 control port (manual §2; software-survey §8).

**[decided 2026-11-26]** Each GigE port is on a VLAN of its own: VLAN 20 `10.42.20.0/24` for
GIGE1 and VLAN 21 `10.42.21.0/24` for GIGE2. `nixark` sends from one SR-IOV VF in each, so
carriers 1–8 go out one interface and 9–16 the other. Each VLAN's only receiver is the box, so
a group reaches it even if the switch floods it. That makes IGMP snooping, an IGMP querier and
ARP irrelevant to the data path. IGMPv2 stays, with no source filters. The box's live addresses
(GIGE1 inside the control port's subnet, GIGE2's corrupted mask and gateway) are replaced by one
`admin.cgi` save (§18 item 2; firmware §4.1).

### 4.3 Pacing

One pacer thread per output interface **[decided]** (software-survey §8):

- A min-heap of per-carrier deadlines. Datagram `k` of a carrier is due at
  `epoch + k · 7 · 1504 / R`, 271.34 µs apart, computed from `k` in integer nanoseconds.
- The thread sleeps with `clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME)` until about 50 µs
  before the earliest deadline, spins the remainder, then sends everything due within the
  next 100 µs in one `sendmmsg`.
- `SCHED_FIFO` and CPU pinning are options; `SO_TXTIME` with the `fq` qdisc is the upgrade
  path if userspace pacing is not precise enough for the box (software-survey §8). UDP
  segmentation offload is never used, because it sends bursts (software-survey §8).

The ring between mux and pacer is indexed by slot. **[proposed]** The pacer owns time: when a
datagram's deadline arrives and the mux has not filled its seven slots, the pacer sends seven
null packets in their place and advances. The mux sees the pacer's position and skips the
slots it missed. The slot-to-time relation of §5.1, and with it every PCR, therefore stays
exact even when the mux thread is late; only payload is delayed, and the underrun is counted.
The pacer never waits for the mux and the mux never waits for the network.

**[fixed 2026-12-06]** Each datagram is decided once, by one holder: the mux claims it before
it makes its packets, or the pacer gives it up when it is due and unclaimed (nulls). Both
move one counter by compare-and-swap (`tb_output::pacer::Position`). A datagram claimed and
not yet queued (the mux thread lost the CPU while it made it) is the one thing the pacer
waits for, inside the datagram's send window; so every packet the mux makes goes out, unless
the pacer thread itself stalls past the window. Before, the mux read the pacer's position
once and filled the ring from it; a mux thread stopped in between made blocks for slots the
pacer had already sent as nulls, and those were thrown away (`stale`) with packets whose
continuity counters and PCRs the mux had counted as sent: on bagel under load (no real-time
scheduling) a carrier file lost 14 packets of a video PID and two programs' PCR-only packets
(62 ms between PCRs) in 4 stale blocks.

**[fixed 2026-12-07]** A carrier's output starts with what its mux has made, whichever of its
two threads comes up first: its first datagram is the mux's first block, and nothing is sent
before it. The mux claims nothing until the pacer has opened the carrier, at the pacer's
first turn for it: at the start slot the carrier was given, or, when the pacer comes to it
later than the mux's lead before that slot, at the first datagram due the lead (and the
release margin) after that turn. Until the mux claims the first datagram the pacer neither
sends nor gives up anything of the carrier: when that datagram comes to its release
unclaimed, the start moves on by the lead, by compare-and-swap on the same ledger, so it is
either claimed by the mux or moved, once. From the first claim on, everything above holds
unchanged: a mux late after the start costs nulls, a pacer stalled past a window `skipped`.
A mux is not to be late for memory the server takes meanwhile: the extents made during a
start (and on air) bring their host pages in without holding the process's memory map
(§13.4, "The pages come in without holding up the process", fixed 2026-12-07), which held
carrier 1's mux for 118 ms on the plant's start of 2026-12-07 17:27:21.
What the modulator sees at a start: no datagram, then the carrier's first datagram at its
due time `epoch + n·1504/R` for the first slot `n` the mux made (RTP sequence number 0, the
timestamp of that slot), beginning with the PAT (§5.6), then one datagram every
`7 · 1504 / R` (271.3 µs at 38.8 Mbit/s). A carrier that a reload adds, or makes anew
(§13.4), joins its pacer and starts the same way, without touching the carriers that run.
Before, the start slot was fixed before the threads ran and the pacer decided every slot
from it on. A pacer that came up late skipped the mux's first blocks, with the first PAT,
PMT and PCRs (on nixark on 2026-12-07 both pacers came up 24 ms after their carriers' first
slot, the extent 0 lock of 53 ms in between, and skipped 71 datagrams each), which the
self-check had seen; or, later than the lead and `max_late`, the mux skipped to where the
pacer was and the self-check saw a hole of nulls. On a file the pacer sent its backlog at
once and nulls for what the mux had not claimed (50.9 ms between PCRs at a start, STATUS
§1.6zb). A mux that came up late was preceded on the wire by nulls the self-check never
saw. Tests: `tb_output::pacer` `a_pacer_that_comes_up_late_starts_the_carrier_with_what_the_mux_made`
and `a_mux_that_comes_up_late_starts_the_carrier_with_what_it_made`; `runtime`
`a_carrier_starts_with_its_tables_and_pcr_whichever_thread_comes_up_first`.

A send error is counted and logged and the datagram is skipped. The socket is reopened after
`n` consecutive errors. Time is never made up by bursting: a datagram is sent inside a
window around its own due time (5 ms after it at most) or never. After a stall of the pacer
thread the datagrams whose windows have closed are skipped and counted
(`skipped_datagrams_total{carrier}`); to the receiver they are lost datagrams. The socket does
not block: a datagram it will not take at once is a send error.

## 5. Clock and timeline

### 5.1 Carrier output clock

**[decided]** Each carrier has one output clock. Every PCR, PTS and DTS on that carrier is
derived from it (standards-digest §1.2 recommendation).

**[proposed]** The clock is a slot counter. A carrier's stream is an endless sequence of
188-byte slots, numbered `n = 0, 1, 2, …` from process start. Slot `n` nominally leaves the
host at

```
t(n) = epoch + n · 1504 / R   seconds        (1504 bits per packet, R = 38,800,000 bit/s)
```

where `epoch` is a `CLOCK_MONOTONIC` instant chosen at start. One slot lasts 38.76 µs; there
are about 25,797.87 slots per second. All conversions use exact integer arithmetic on `n`
(128-bit intermediate), never a running floating-point sum, so there is no cumulative
rounding error.

The carrier's STC at slot `n`, in 27 MHz units, is

```
STC(n) = stc0 + floor((188·n + 10) · 8 · 27,000,000 / R)
```

`stc0` is an arbitrary start value. The `+ 10` is the offset of the byte that holds the last
bit of the PCR base field inside a packet, which is the instant a PCR refers to
(standards-digest §1.2; the offset 10 is [I] from the adaptation-field layout in
standards-digest §1.1). A PCR written into slot `n` is `STC(n)` split into base and extension.
Because the value depends only on the slot index, PCR accuracy against byte position is exact
by construction; the ±500 ns limit (standards-digest §1.2) is met with the only error being
the rounding to one 27 MHz tick (37 ns).

The pacer (§4) sends slot `n` at `t(n)`. The relation between slot index and time therefore
holds on the wire up to pacing jitter, which the box's input buffer and PCR correction absorb
(§2; tolerance [unknown], M0).

Frequency accuracy: the standard requires the 27 MHz clock within ±30 ppm and drift below
0.075 Hz/s (standards-digest §1.2). The clock here is the host's `CLOCK_MONOTONIC`.
**[proposed]** The host runs an NTP client that slews (never steps) the clock; the server
exports the kernel's reported frequency error and alarms above 20 ppm. A free-running host is
assumed to be within ±100 ppm [K] (standards-digest §8), which still keeps R below the
modulator's rate: R is 0.54 % under 38,810,701 bit/s (§10.5).

All 16 carriers read the same host clock but keep separate slot counters and separate `stc0`
values. Programs on one carrier share that carrier's STC, which is permitted (standards-digest
§1.2).

### 5.2 Program output cadence

Each program produces output on a fixed cadence tied to its carrier's STC, whether or not it
has input:

- Video: one frame every frame period of the configured output format (for example 1001/60000
  s for 720p59.94). Frame `k` has presentation time `PTS_v(k) = P0 + k · period`, computed in
  27 MHz units and rounded to 90 kHz when written.
- Audio: one AC-3 frame of 1536 samples every 32 ms; frame `j` has `PTS_a(j) = P0 + j · 2880`
  in 90 kHz units (standards-digest §5.3). Because 2880 ticks per 1536 samples is exact, the
  48 kHz sample clock is locked to the 27 MHz clock in the required ratio (standards-digest
  §1.2) as long as exactly 1536 samples are produced per frame, which the sample clock in
  §5.4 guarantees.

`P0` is the program's start time on the STC plus a fixed pipeline delay `Δ`:

```
Δ = encode budget + D + mux margin        (defaults: 0.5 s + 0.5 s + 0.1 s)   [proposed]
```

A frame with presentation time `T` is handed to the encoder when the STC reads about `T − Δ`.
The encoder may take up to the encode budget to return it; the mux then has `D` plus the
margin to deliver it before its decode time. `Δ` is constant for the life of the process, so
the PCR-to-DTS relation never moves, including across rate changes (software-survey §5.3
item 2).

Every PES header carries a PTS, and a DTS when it differs (standards-digest §1.7). Neither
ever jumps: there is no time-base discontinuity on the output and `discontinuity_indicator` is
never set (standards-digest §1.8).

### 5.3 Mapping input timestamps

Producers run on their own clocks and their timestamps reset. The producer restarts each RTMP
connection at a keyframe with timestamps from zero, sends nothing while idle, and jumps its
timestamps forward across idle periods.

**[proposed]** The timeline mapper is a pure state machine per input. It holds one *session*
at a time. A session is a run of input with consistent timestamps, described by an affine map

```
out_time = offset + in_time · (1 + skew)
```

from input timestamps to carrier STC time.

- **Session start.** The first decodable frame of a session (a keyframe) is mapped so that it
  is due for presentation `J` after its arrival, where `J` is the jitter-buffer target
  (default 1 s). `skew` starts at 0.
- **Skew estimate.** The mapper tracks the minimum of `arrival_time − in_time` over a sliding
  window (default 30 s). The slope of that minimum over time is the producer's clock error
  relative to ours. `skew` follows the estimate through a
  slow filter and is clamped to ±500 ppm. It moves audio and video together, so it never
  changes their relative timing. The estimate corrects the slope of the buffer depth only, so
  a weak depth term is added to it: `(settled − depth) / 10 min`, at most 50 ppm, with the
  depth measured on the fastest frame of the newest window bucket. Without it the estimation
  noise integrates into a random walk of the depth (tens of ms in a month); with it the depth
  stays within a few ms of where it settled (`crates/tb-timeline/tests/long_run.rs`).
  **[changed 2026-11-30]** `settled` is the depth of the first bucket after the session's
  first 4 s, brought into `[J/2, 3J/2]`, and a later bucket's when it is 10 ms or more deeper
  (a decoder that was slow at the start). It was `J`. A session's first picture is often
  slower than the ones after it (a decoder just opened), so the buffer is that much deeper
  than `J`, and the term worked that off at its 50 ppm: the map moved 3 ms a minute for half
  an hour and more, and passed sound with a fixed anchor slipped out of its lip-sync window
  every 10 to 11 minutes (§9.4; STATUS §1.6b). A locked session already kept its settled
  depth.
- **Discontinuity.** A session ends, and the next packet starts a new one, when any of these
  holds: the transport connection closed; a timestamp goes backwards; the difference between
  the input timestamp step and the arrival-time step exceeds `reset_threshold` (default
  500 ms) for more than a few packets; or the buffer depth leaves `[0, 2·J]` for longer than
  `resync_after` (default 5 s) despite the skew correction.
- **Gap.** If no frame is due and none arrives, the mapper reports "no frame". It does not
  end the session until one of the discontinuity rules fires or `live_timeout` (default 2 s
  beyond the buffer) passes.

The mapper outputs frames and samples labeled with output times. It never changes the output
cadence; that belongs to the next stage.

### 5.4 Frame clock and sample clock

These two components convert "frames and samples with output times, possibly missing" into
"exactly one frame per frame period and exactly 1536 samples per 32 ms, forever".

Video frame clock **[proposed]**: at each output frame tick with presentation time `T`, take
the newest mapped frame whose output time is ≤ `T`. If it is the frame already shown, it is
repeated. If more than one new frame is due, the older ones are dropped. This is the only
place where frames are dropped or repeated, and both are counted. An input at 30.000 fps
feeding a 29.97 fps output therefore drops one frame in 1001; a producer running 100 ppm slow
repeats one frame in 10,000. Scaling and pixel-format conversion to the output format happen
here, after selection, so dropped frames cost nothing.

Audio sample clock **[proposed]**: input audio is resampled to 48 kHz by libswresample with
its ratio trimmed by the session's `skew` plus a small proportional correction on the audio
buffer depth, clamped to ±500 ppm in total. If the buffer still runs dry, the missing samples
are silence with a 10 ms fade at each edge; if it overfills past `2·J`, the mapper ends the
session (§5.3). When an input has no audio at all, as with the producer today, the sample clock produces digital silence.

A/V sync: video and audio of a session share one `offset` and `skew`, so their relative
timing is the producer's. The target is audio within ±1 AC-3 frame of video, checked with a
sync clip (standards-digest §5.5).

Measured with the sync clip (`tools/rfprobe/sync.py`), the sound was between 10 ms before
and 18 ms after its picture, a different amount at each start of a session and steady from
there. Three things made it, and with them gone it is within a millisecond at every start
(three programs, 1080i, 720p and 480i, twelve starts):

- The frame clock shows a picture at an output tick, up to a tick from where the mapper
  put it; the sound stays where the mapper put it. A session's first picture is now put on
  the output's frame grid (`MapperConfig::grid`: the first grid time `J` or more after its
  arrival), so the pictures of an input at the output's rate are shown at their own times.
  An input at another rate, or one whose clock drifts, still has its pictures up to half a
  tick either side of their sound: that is what showing them at another rate is.
  And a map that follows the producer's clock moves by itself: the depth term brings the
  buffer to `J` when the session's first picture was slower than the ones after it (a
  decoder just opened; 30 parts per million for minutes on a quiet machine, more after an
  overloaded start), and the pictures move off the ticks again. With `[input] clock =
  "lock"` (`MapperConfig::lock`; not the default yet) a session's map has the rate of
  exactly 1: it keeps the depth its first two seconds showed, and when the producer's clock
  has moved that depth by three quarters of a tick (three readings running) the map moves by
  one whole tick at 500 parts per million and is locked again. Measured with the looping
  sync clip over 200 s: the sound 0 to 1 ms from its picture throughout, where the following
  map was 3 ms off after 95 s.
- The AC-3 encoder delays its input by 256 samples (5.3 ms), which nothing took off: an
  input's blocks are now put that much earlier on the track's time line.
- A video hub that fell behind its clock left the frame periods it missed out, and the
  encoder sessions, which count their display time by the pictures they are given, stamped
  every later picture that much early: a stall of 150 ms left the sound 150 ms behind its
  pictures until the server was started again. The hub now makes those periods up as
  repeats (`video::MAX_BEHIND`).

**Frame-rate conversion [built 2026-12-09].** The frame clock chooses per *display unit*: a
field of an interlaced program (59.94 a second at 480i and 1080i), a frame period of a
progressive one (59.94 at 720p, 29.97 at 1080p). Which picture of a source at another rate
each unit shows is one cadence, from the exact rates (`tb_timeline::pulldown`): with
`R = a / b` the program's display units per source unit (a source frame, or a field of an
interlaced source taken field by field), source unit `k` is shown for
`⌊((k+1)·a + p) / b⌋ − ⌊(k·a + p) / b⌋` units, phase `p / b`, computed by a Bresenham
accumulator in whole numbers: never fewer than `⌊R⌋` or more than `⌈R⌉`, and no unit gained
or lost over any length of run. On an interlaced program a source frame that starts on an
even unit starts with the top field, and one of an odd number of fields turns the next.

| Source | Program | R | Shown for |
|---|---|---|---|
| 23.976p | 480i, 1080i | 5/2 | 2, 3 (3:2 pulldown) |
| 24p | 480i, 1080i | 2500/1001 | 2 and 3, 498 threes in 1001 |
| 25p | 480i, 1080i | 2400/1001 | 2 and 3, 398 threes in 1001 |
| 29.97p | 480i, 1080i | 2 | 2 |
| 30p | 480i, 1080i | 2000/1001 | 2, and 1 twice in 1001 |
| 50i, by fields | 480i, 1080i | 1200/1001 | 1 and 2 |
| 59.94p | 480i, 1080i | 1 | 1 |
| 23.976p, 25p | 720p | 5/2, 2400/1001 | 2 and 3 frame periods |
| 50p, 50i bobbed | 720p | 1200/1001 | 1 and 2 |
| 60p | 720p | 1000/1001 | 1, and 0 (left out) once in 1001 |
| 25p | 1080p | 1200/1001 | 1 and 2 frame periods |

- *Expression.* **Soft** where each source picture can be one coded picture that says how
  long it is shown (H.262 §6.3.10 and §7.12, repeat_first_field and top_field_first on
  progressive_frame 1; H.264 pic_struct, Table D-1): a progressive source, every picture 2 or
  3 fields (1 to 3 frame periods at 720p), a sequence that may repeat a field (H.262 Table
  8-7: not 1080p at 29.97) and the program's `video.film` switch on. **Hard** otherwise: each
  frame period's fields are taken from the source units the cadence chose (one instant, or two
  woven) and coded as an ordinary frame, and a frame shown again is coded again (§8.2). An
  interlaced source is taken by fields unless it is at the program's frame rate on an
  interlaced program (then its frames go whole, R = 2, each field on its own parity). A field
  shown on a field of the other parity is resampled to that field's lines by the converter's
  polyphase filter, half a field line away (`tb_convert`, the row lattices).
- *Locked to the input.* The cadence's phase is set by the source's first picture: it is
  shown from the unit nearest to its mapped time (§5.3), so pictures are within half a unit
  of their sound, from the first field of the frame nearer for an even whole R (29.97p on
  480i, so its frames are never woven). The difference between where the cadence places each picture and its mapped time
  is filtered (jitter of milliseconds is ignored) and kept within three quarters of a slip:
  past that the phase moves by one display unit (a picture shown for one unit more or less,
  and only one that stays within `⌊R⌋` and `⌈R⌉`: a 3 becomes a 2 or a 2 a 3), or by R units
  where R is whole (a picture repeated or left out, the fields keeping their parity). With
  `[input] clock = "lock"` the map has the output's rate and the cadence never slips but at
  the map's own moves; with `"follow"` it slips as often as the producer's clock is off by a
  unit (100 ppm: every 167 s at 480i).
- *Breaks.* Source units missing from a run (the decoder or the producer dropped them) are
  skipped in phase: the picture before is shown over their units. Anything else that does not
  fit the cadence (a discontinuity, a new session of the map, the loop of a file input, a
  change of rate or scan, the standby input taking over) begins it anew at the next picture.
- *The rate.* The rate is the one the bitstream gives, unless the pictures come at another: a
  soft-telecined MPEG-2 stream says 29.97 and gives 23.976. After eight intervals their mean
  decides, snapped to the nearest standard rate within 1 % (23.976, 24, 25, 29.97, 30, 50,
  59.94, 60); a source at none, or of no rate, is shown by the plain rule above.

Until 2026-12-09 a program chose a picture per field with the plain rule only, and an
interlaced source's frames went whole into the program's frames: a 50i input repeated one
frame in five (its two fields again, a step back in time five times a second) and left two
fields in five unseen.

**Film mode [built 2026-12-09].** A file input or an HLS VOD playlist may be played at a
speed (`speed`, GUIDE §5.3): `"film"` (25 to 24000/1001 frames a second,
`s = 960/1001`) or a ratio `N/D` from 1/2 to 2. Its time is its own time over `s`, for
everything: time stamps are scaled exactly before the input's pacing (a stream's time base
divided by `N`, its stamps times `D`); frame rates (announced and in the bitstream) times `s`,
so a 25p film is 23.976 and the cadence above makes it 3:2; its sound is stretched to the new
length with its pitch kept (WSOLA, `tb_audio::stretch`: frames of 21 ms overlapped by half,
each within 5.3 ms of where the speed puts it, the positions whole-number functions of the
frame so the length never drifts); its subtitles' times are scaled; a scheduled VOD
playlist's air times, and its `EXT-X-DATERANGE` guide events, are stretched about its first
`EXT-X-PROGRAM-DATE-TIME`. Refused: on RTMP, SRT and UDP inputs at load, and on a live HLS
playlist when it is read (a live input plays at its producer's pace); and for a program that
passes such an input through (what passes keeps its own speed). The server cannot tell film
from 25p video: it is the operator's choice.

### 5.5 Wall-clock time

The STT (§7.4) needs UTC. The mux converts a slot time to UTC through a
`CLOCK_MONOTONIC`-to-`CLOCK_REALTIME` offset sampled once a second. If the host clock is
unsynchronized the STT is still sent, and the condition is exported and alarmed, because TVs
set their clock and place guide entries from it [K] (design-inputs "Feature candidates").

### 5.6 A start **[built 2026-12-01]**

A restart takes every carrier off the wire from the old server's last datagram to the new
one's first, and the modulator then needs time of its own before viewers see pictures. The
old server's stop is clean (its streams drained, each with its end code, then PCR and
tables). Measured on the plant in 10 restarts (wire and RF captured from before the stop):
the wire was silent 2.4 to 2.7 s. Of that, the timing of the transform kernel's thread blocks
(`[tuning.gpu] transform_blocks = "auto"`) took 1.1 to 1.5 s at every start, the GPU and its
arenas about 0.4 s, and the first datagram went out 0.7 s after the server logged `running`.
With `transform_blocks = "usual"` the silence was 1,043 and 993 ms. The new server's time base
continues the old one: each carrier's STC offset comes from the Unix time at the new epoch
(`runtime::stc0_for`), so the new first PCR less the old last PCR equals the wall-clock gap
(to 0.5 ms on the plant).

**The order of a start.** What is slow happens before the time base is set:

1. The configuration, the state file's source ids, the modulator's credentials.
2. The GPU: the video hub's thread makes its device (context, arenas, kernel image: 0.4 s on
   the plant, 0.39 s on bagel's RX 7900 XTX) and waits (`runtime::open_video`).
3. The transform kernel's thread blocks, from the state file (below): no timing.
4. The time base (the epoch, 60 ms ahead: `runtime::EPOCH_LEAD`), then the carriers,
   inputs, audio, tables, the hub's sessions, the muxes and the pacers; `running`. The
   carriers' first datagrams go at the epoch, 30 to 40 ms after `running`, or later when a
   pacer comes to its carrier later than the mux's lead before that: each carrier starts at
   its mux's first block (§4.3), and its preamble, which ends at its time, is that much
   shorter.

**The start preamble [built 2026-12-01].** On resumption the modulator always discards the
first ~19 ms of its input (the first I and P pictures; the screen then waits for the next key
frame, 0.5 s later), and 0.6 to 1.4 s in it re-buffers (a 378 ms stall of its output, then an
unflagged +408 ms jump of its own PCR), losing no content (measured on the plant, 10
restarts; what the re-buffer follows was found later, below). So for the start preamble
(`OutputPlan::preamble_ms`: 1500 until the change below, now 200; a setting,
`start_preamble_ms`, until 2026-12-08) each
carrier sends only its tables (PAT, PMT, PSIP) and its programs' PCR, and every program's
elementary streams begin after it (`tb_mux::Mux::hold_streams`): by construction no access
unit, repeat or audio frame goes earlier, and a program's PCR goes only after its PMT's first
packet (before, a video PID could carry PCR before any PMT named it). The time line
(`runtime::StartTimes`, process time from the epoch):

| | Process time |
|---|---|
| The carriers' first slot: tables, then PCR | 0 |
| The end of the preamble | the preamble, 200 ms |
| Frame 0 of every program presented | the preamble, the plant's longest buffer delay D and 100 ms (at least Δ and 100 ms, as before) |
| The first access unit of each program enters the mux | its DTS − D: after the preamble, at a key frame (the first of its stream) |
| The first audio frame | at frame 0's time less the audio lead (40 ms) |

Nothing is dropped at the preamble's end: the streams are planned after it. From then on the
output is the same as without a preamble but for the time shift (frame 0 at 2.1 s instead of
1.2 s for D = 0.5 s): the same access units and frames, the same PES. What differs is the
first ~1.5 s (tables and PCR alone; the PCR after the PMT) and, as the carousel and the PCR
take other slots at first, the slots of the table and PCR packets until about half a second
after the preamble (`tb-mux` test `a_preamble_that_holds_nothing_back_changes_nothing`).

The preamble and the checkers. A PMT names PIDs whose streams begin up to the preamble, D
and the audio's start later. TR 101 290 §5.2.1 item 1.6 (PID_error) leaves the period to the
user, at most 5 s for video and audio, and item 2.5 (PTS_error) is a repetition period, which
begins with the first PTS. `tb-ts-verify` gives a PID that long to its first packet and its
first PTS after the PMT that first names it (`--stream-start-s`, 3 s by default; the
self-check the start's own, `StartTimes::stream_start_s`), and its 1 s and 700 ms after that.
The PCR PID carries its PCR all along, so it is never absent. The never-dry rule (§6.6) holds
from each video PID's first PES.

**Reported.** Each carrier of the start logs one line once its first picture has gone (`start:
from the process's start to the carrier's first datagram and first picture`, with
`first_datagram_ms` and `first_picture_ms`, by the slot times of its first packet and of its
first video PES's first packet, from `main`'s first instruction), and exports them as
`start_first_datagram_milliseconds{carrier}` and `start_first_picture_milliseconds{carrier}`.

Measured on bagel (real time, RX 7900 XTX, the transform kernel's choice kept, 2 carriers, 3
programs; a capture on the same host, the process start taken by the shell just before it):

| | Before (`usual`) | Before (`auto`) | Now (3 runs) |
|---|---|---|---|
| Process start → `running` | 0.38 s | 2.62 s | 0.33 to 0.34 s |
| Process start → first datagram | 0.90 s | 3.18 s | 0.36 to 0.37 s |
| First datagram → first video PES | 0.02 s | 0.02 s | 1.57 to 1.58 s |
| First video PES → first audio PES | 0.44 s | 0.44 s | 0.48 s |
| The server's own line against the capture | | | within 2.8 ms |

The first datagram now follows `running` by 30 to 40 ms (the epoch's lead, 60 ms, less the
plant's making, about 27 ms). Before, a PCR could go out before any PMT (both captures: PCR at
the first datagram, PAT 20 ms later); now the PAT goes first and the PCR 7 ms later, after the
PMT (once the PAT came 20 ms after the first datagram, nulls before it: the table thread's
first build). `tb-ts-verify` finds nothing at any severity on the captures; with
`--stream-start-s 1` it finds the preamble (PID-MISSING, PTS-REPETITION), as it should. The
pacer thread ran without real-time priority here (no `LimitRTPRIO`): 1 to 2 % of datagrams
more than 250 µs late, none over 5 ms, no underrun; not chased.

**The video first [changed 2026-12-01, from plant measurements].** History: an earlier
build began each carrier's audio first (800 ms before the video), on the hypothesis that the
modulator re-buffers about 200 ms after the first audio packet, so that the stall falls
before any picture. Measured on the plant over 11 starts with that build:

- The box re-buffers (a 378 ms stall of its output, a +408 ms jump of its PCR) about 150 ms
  (126 to 179 ms) after the carrier's **first audio packet** on RF, with high confidence
  across the 11 starts, including two video-first runs in which it ignored video that had
  arrived up to 292 ms before the audio.
- A video stream that begins **after** that re-buffer triggers a **second** re-buffer 200 to
  300 ms after its first packet: in 28 of 32 carrier-starts with the audio first, with audio
  leads of 300, 800 and 1500 ms alike. It loses 11 pictures and about 380 ms of audio.
- With the video first (by as little as 60 ms) there was no second re-buffer (0 of 8
  carrier-starts), and nothing was lost but at most a few pictures on two carriers in one
  run; the single stall then shows as about 400 ms of frozen picture.
- The time with no picture at a takeover was 1.40 to 2.13 s with the audio first, 0.96 to
  1.28 s with the video first.
- The preamble of tables and PCR alone (`OutputPlan::preamble_ms`) has no measured benefit at any
  length; it stays at 200 ms for the rule that a PMT goes before its streams.
- **Unexplained:** in 2 of 11 starts an MPEG-2 480i carrier beside a live H.264 program
  stopped for 1.33 to 1.36 s, always at a fixed time after that carrier's first video packet
  (+2.10 s on one carrier, +2.77 s on another), whatever the re-buffer did; and the box's
  Timestamp Error count rises about 0.7 per start on the test carriers.

So the rule built: **on each carrier, no audio packet leaves before the video of every one
of its programs has sent its first packet**, and the audio follows as soon as that is true
(`tb_mux::StartOrder::VideoFirst`, `Mux::set_start_order`). A start's time line:

| | Process time |
|---|---|
| The carriers' first slot: tables, then each program's PCR after its PMT | 0 |
| The video begins, each program at its first key frame, at its DTS − D | the preamble, 200 ms (every PMT has gone twice) |
| The audio begins: once every program's video on the carrier has sent its first packet | about 450 ms later (measured offline; frame 0's DTS − D to its PTS less the audio's 40 ms lead) |
| Frame 0 of every program's video and audio presented | the preamble's end, the plant's longest D and 100 ms (at least Δ and 100 ms) |

The audio's frame 0 (`StartTimes::audio_p0`) is the video's frame 0, so the sound begins with
the first picture, exactly: at the gate's opening the mux leaves out every audio frame
presented before the program's first picture (counted in `ProgramStats::audio_before_video`),
so the first audio frame's PTS is the first picture's, or the next frame on the audio grid
(32 ms) for a program whose tracks run on a grid of their own. **The bound:** the carrier's
audio waits at most until a second after frame 0 is presented (`StartTimes::bound`,
`tb_mux::START_BOUND`); a program whose video has not begun by then (an encoder that failed)
no longer holds it, and the audio of every program goes from then, each from its frame due
then (its earlier frames dropped as late). The never-dry rule (§6.6) is untouched (the video
is not held). The checkers' start period covers it (`StartTimes::stream_start_s`).

**A program added to a running carrier** (§13.4) keeps the same order within itself: its
audio leaves only once its video has sent its first packet, from its first frame presented
no earlier than its first picture; it waits at most `tb_mux::START_BOUND` (1 s) after its
first access unit may enter (`DTS − D`), then goes. Its tracks also hold their frames until
it is announced (§13.4). **A carrier a reload adds** starts as a carrier at the start does:
its preamble, then the video first, with the same bound counted from its preamble's end.

**Experiments** (GUIDE §13): `start_order = "audio_first"` or `"video_first"`, with
`start_lead_ms`: the other stream begins that long after the first one's **first packet
actually sent** (an earlier knob, `start_video_lead_ms`, ran its timer before the video's
key-frame wait, so at 300 ms the audio still went first on the plant). Audio first moves frame
0 on by the lead, and the audio's frame 0 is on its grid from the preamble's end, as before.
`[tuning.output] start_audio_lead_ms` is removed; a file that sets it is refused (an
unknown key).

Checked: unit test `a_start_begins_the_video_before_the_audio` (the time line, the bound, the
audio-first experiment); offline (HIP, `tests/reload.rs` `a_start_begins_with_the_video`): on
both carriers every program's first video packet 452 ms before the first audio packet, the
audio's first PTS equal to the video's; a program added by reload: its video's first packet
418 ms before its audio's, its audio's first PTS 14 ms after its video's (the next audio
frame); `tb-ts-verify` nothing at S1 to S3. **Not yet run on the plant.**

**The kernels with a choice** (`crate::calibration`). The image has the transform kernel in
four sizes of thread block (`[tuning.gpu] transform_blocks`) and the motion kernels in two
forms of adding up their sums (`[tuning.gpu] motion_sums`: `plain`, or `accumulated` through
NVIDIA's difference instruction; `tb_device::kernel::Sad`). The coded streams do not depend
on either. The fastest choice is a property of the card, its driver and the kernels
(`tb_engine::calibrate`: the sizes first, then the forms with the size chosen, where they are
different code). With `auto` it is kept in the state file (§13.3) under a key of exactly
these: the runtime, the card's name and PCI bus id, the driver's version and a digest of the
kernel image. The MPEG-2 formats it was timed with are recorded in the entry and are not part
of the key **[changed 2026-12-02]**: on both cards measured the same choice won on every
line-up (`notes/gpu-load-and-power.md` §6.4), and with them in the key every change of the
line-up, a third program of a format already coded included, made a start without a timing. A start that finds it there takes
it. One that does not (a new card, driver or build of the kernels) times
the kernels then, before the GPU is set up for the hub and the time base is set, and keeps
the choice (`runtime::time_kernels_at_start`; `[tuning.gpu] time_at_start` could turn it off
until 2026-12-08)
**[changed 2026-12-02]**: the carriers have not begun, so nothing on air is disturbed, and the
timing is paid once per card, driver and build. Measured on the plant (RTX
2000 Ada, production's 720p and two 480i programs, the service's own state file): the first
start timed in 1.54 s and sent its first datagram 2,079 ms after the process started, the
next read the choice and sent it at 358 ms; both logged `gpu_transform_blocks_timed 1`.
Without that setting, or without a state file (the choice could not be kept, and every start
would pay), it runs with
the card's usual kernels (those measured fastest on the one card of its kind that was
measured: the RTX 2000 Ada's 8 blocks and plain sums, the RX 7900 XTX's 64 blocks), logs once at `warn` that no timed choice exists and how to get one, and exports
`gpu_transform_blocks_timed 0` (1 when the kernels that run were timed; the gauge exists when
either setting is `auto`). A setting that is not `auto` stands whatever is kept. **A running server never
times on its own [changed 2026-12-01].** Until then a start without a choice timed the sizes
10 s after `running`, beside the live encoder. Measured on the plant (RTX 2000 Ada, CUDA): the
timing took 1.47 s, one hub tick ran 20.4 ms against its 16.7 ms, the muxes skipped 196 and
189 slots on the two production carriers (about 7.5 ms each), the PCR was about 120 µs off
its byte position, and the self-check reported a transport buffer overflow; nothing was
seen on RF, but it is a fault on air. The sizes are now timed only off the air or on
request:

- `totalblonder --config FILE --calibrate` sets the card up as the server would (the same
  kind and ordinal, its kernel image, the plant's MPEG-2 sessions), times the sizes, keeps
  the choice in the state file under the start's key, and exits. It refuses while a server
  answers on the plant's control address (on that card it would disturb its output).
  `--if-missing` first reads the card's identity without a context
  (`tb_device_gpu::identify`: the runtime's initialization alone) and times only when the
  state file has no choice under the key; where a start would not use a timing (the
  reference kernels, neither setting `auto`, no MPEG-2 program, no state file) it does
  nothing and succeeds. (The NixOS module ran it as `ExecStartPre` under an option,
  `calibrateBeforeStart`, until the server timed at start itself; the option is gone.)
- `POST /api/gpu/calibrate` times them on air, now, beside the running encoder. Its
  answer begins with a warning that the output was disturbed, and the server logs one at
  `warn`.

Measured on bagel (RX 7900 XTX, HIP): a start with an empty state file logged the warning
and `gpu_transform_blocks_timed 0` and timed nothing in its run; `--calibrate` beside it was
refused; stopped, `--calibrate --if-missing` timed in 2.1 s (chosen 64) and kept it; again,
0.07 s and nothing timed; the next start read it back (`gpu_transform_blocks_timed 1`). The
first timing after the machine had been idle took 16.4 s, its ticks 25 times slower than
the next one's (8 blocks: 63.4 ms against 2.7 ms); not looked into (the card's clocks, or
the runtime's first load of the kernels, are likely).

## 6. Mux

The mux is written in-house **[decided]**. FFmpeg's muxer emits nothing when an encoder
stalls, writes whole access units back to back, has no ATSC descriptors or PSIP and cannot
change the program set without a restart (software-survey §3.1). Upipe's `upipe_ts_mux` is the
design reference for a clock-driven TS mux (software-survey §5.2).

### 6.1 Structure

One mux per carrier, on its own thread. Its core is a pure function
`next_packet(state, slot_index) -> [u8; 188]` plus queue inputs. The thread keeps the
mux-to-pacer ring filled `lead` ahead of real time (default 20 ms, about 516 slots).

Inputs per program: a queue of video AUs, a queue of audio AUs per audio stream, and the
program's current delivery rate `r_p` from the statmux controller (§8.4). Inputs per carrier:
the current set of PSI/PSIP sections with their repetition periods (§7).

### 6.2 Packetization

- PES: one video frame per PES; `PES_packet_length` 0 for video; `data_alignment_indicator`
  1; PTS on every PES and DTS when different; AC-3 in `stream_id` 0xBD with one AC-3 frame per
  PES **[proposed]** (standards-digest §1.7).
- A PES starts at the start of a TS packet with `payload_unit_start_indicator` set. The last
  packet of a PES is padded with adaptation-field stuffing, the only stuffing allowed in
  packets carrying PES (standards-digest §1.1).
- Continuity counters are kept per PID by the mux and never jump, whatever the inputs do
  (standards-digest §1.4).
- PCR is carried on each program's video PID (standards-digest §1.2 recommendation). If a PCR
  is due and the video queue has nothing to send, the mux emits an adaptation-only packet
  (which does not advance the continuity counter). PAT and PMT packets never carry an
  adaptation field (standards-digest §1.1).
- A key frame's first packet sets `random_access_indicator` and, because the video PID is
  the PCR PID, carries a PCR (H.222.0 §2.4.3.5 allows the flag on a PCR PID only with one).
  For H.264, `elementary_stream_priority_indicator` goes on the packet with the random access
  picture's first slice (SCTE 128-2 §6.4.2.1) **[built]**.
- E-AC-3 is carried as AC-3 is: `stream_id` 0xBD, one access unit (1,536 samples) per PES,
  the PES starting with independent substream 0 (A/52 Annex G §G3.2–§G3.3) **[built]**. The
  server's E-AC-3 access unit is one syncframe of six blocks (A/53-6 §5.1), and the mux puts
  each access unit whole into one PES (`tb_mux::Mux::push_audio`), so no access unit is split.
- Null packets are `47 1F FF 10` followed by 184 bytes of 0xFF (standards-digest §1.5).

Audio overhead: a 192 kbit/s AC-3 frame is 768 bytes; with a 14-byte PES header it needs five
TS packets, so the stream occupies 235 kbit/s of the multiplex, 22 % above the elementary
rate. At 384 kbit/s the figure is 423 kbit/s. [I, arithmetic from standards-digest §5.3 and
§1.1.] The carrier budget uses these exact figures, not the "× 1.05" rule of thumb in
software-survey §5.3. An E-AC-3 frame of six blocks at `kbps` is also `kbps` × 4 bytes (two
16-bit words per kbit/s, A/52 §E2.3.1.3), so the same arithmetic holds: 640 kbit/s is 2,560
bytes, 14 packets, 658 kbit/s (`totalblonder::config::audio_ts_bps`).

### 6.3 Slot scheduling **[proposed]**

For each slot the scheduler picks the first of the following that has something to send. A
later class never delays an earlier one, and every class is bounded so that it cannot starve
the ones below it.

1. **PCR due.** `pcr_interval` (default 30 ms) is the most between two PCRs of a program on
   the wire, by their own values. The required maximum is 100 ms (H.222.0 §2.7.2); the
   margin allows for the box's own retiming. The PCR goes on the next video packet of that
   program, or on an adaptation-only packet. The mux aims inside the interval **[fixed
   2026-12-02]**: a PCR is due when it would be over the interval if it went a *lead*
   later, and the lead is what it may wait once it is due: a slot, a slot for each other
   program of the carrier (a slot carries one PCR), and the time the video PID's transport
   buffer takes to make room for a packet (188 bytes at Rx: an adaptation-only packet
   enters TBn too). Of the programs whose PCR is due the one that waited longest goes
   first, and one whose transport buffer has no room does not hold the others'. So the
   gaps on the wire are between the interval less the lead and the interval: 29.6 to 30 ms
   for six MP@HL programs at 38.8 Mbit/s. An interval shorter than twice the lead cannot be
   kept (the PCRs would take the carrier): the mux refuses it (`tb_mux::min_pcr_interval`,
   `ConfigError::PcrIntervalShort`) and so does the configuration loader, per carrier
   (0.7 ms for six programs at 38.8 Mbit/s, 21 ms for six at 1 Mbit/s; every value from 1 to
   100 ms loads at the default rate). Before, a PCR was due "one slot early" by slot
   starts, with 64 ticks for the PCR's place in its packet (80 bits: more than 64 ticks
   below 33.75 Mbit/s): an interval of 100 ms gave 100.016 ms at 2 Mbit/s, and a PCR that
   waited for the transport buffer or for another program's came later still. A stream
   whose Rx changes while it runs (a passed stream's, §9.4) cannot be refused: its lead is
   then held to half the interval.
2. **Tables.** The carousel (§7.6) offers at most one section packet per slot, earliest
   deadline first, subject to the per-PID buffer models in §6.4.
3. **Audio.** Each audio stream is delivered as a smooth constant-rate flow timed so that the
   first byte of a frame arrives `audio_lead` (default 40 ms) before its PTS. The AC-3 decoder
   buffer is only 2,592 bytes (standards-digest §1.6), so audio cannot be sent far ahead: the
   usable lead is about 50 ms [K] (software-survey §5.3 item 6).
4. **Video.** Each program's video queue drains at its delivery rate `r_p` through a token
   bucket with a depth of a few packets. The depth limits only a program that was idle. A
   program with an AU that may go, waiting for a slot, keeps all the credit it earns: slots
   that went to other streams are made up, so it gets its whole `r_p` while it has data
   **[built]**. (With a plain bucket, programs at uneven rates on a full carrier lost credit
   whenever others held the slots, fell behind, and their AUs were dropped as late: seen on
   nixark on 2026-11-29 with five programs.) Among programs with a token and data, the one whose
   head AU has the earliest decode time goes first. A program's video packets are also spaced
   by its transport-buffer model (§6.4).
5. **Null.**

Deadlines: the mux delivers the last byte of every AU before its DTS and starts no AU more
than 1 s (MPEG-2 video, audio) or 10 s (H.264) before its DTS (standards-digest §1.6). With
`Δ` and `D` as in §5.2, a video AU normally completes about `D` minus the encoder's current
buffer occupancy ahead of its DTS, which is how a buffer-compliant stream behaves when
delivered at its declared rate.

Why this respects the encoder's buffer model: an encoder configured with `max_bitrate = r`
and `vbv_bits = r·D` guarantees that a decoder fed at constant rate `r` after an initial delay
`D` neither underflows nor overflows. The mux provides exactly that channel: a constant
`r_p` (in TS terms, with about 3 % allowed for PES and TS packing, software-survey §5.3
item 1) and a constant `Δ`. §8.4 explains how `r_p` and the encoder's cap change together
without breaking the guarantee.

**Open [2026-12-02].** `tb_mux::ts_rate_for` is the transport rate for an elementary rate:
the payload at 188/184, per access unit a PES header and a packet of stuffing, and 8 bytes
per PCR. The PCR's bytes are not taken at 188/184 (each takes the place of a payload byte),
and the PCRs now come up to their lead earlier than the interval (§6.3 item 1). The byte of
stuffing counted too many per access unit covers both at the plant's 30 ms (245 bit/s to
spare, about 75 used); under an interval of about 6 ms at 30 pictures a second it does not,
and the rate is short of the worst case by up to a few kbit/s. Pinned
(`ts_rate_for_is_a_bound_at_every_pcr_interval`, ignored), not fixed: the passthrough
planner has a copy of the formula (`tb_passthrough::delivery`), and the two change together.

### 6.4 Decoder buffer models

The mux runs the transport-level decoder model (T-STD) for its own output as it schedules,
and refuses any packet that would break it; the packet waits one slot. The quantities
(standards-digest §1.6):

| Buffer | Size | Drain rate | Scheduler rule |
|---|---|---|---|
| Transport buffer per PID | 512 bytes | Video: 1.2 × the profile's maximum rate; audio: 2 Mbit/s; system: 1 Mbit/s | Never more than 512 bytes of one PID ahead of its drain. For audio and tables this forces spacing between packets of the same PID |
| System transport buffer TBsys, one per program (PAT plus that program's PMT; H.222.0 §2.4.2.3) | 512 bytes | 1 Mbit/s | A PAT packet goes only when every program's TBsys has room for its 188 bytes, a PMT packet when its program's has: a PAT and a PMT packet may go back to back, a third packet of the two waits (a PMT of two packets after a PAT) **[fixed 2026-12-02: the carousel admitted against a buffer per PID]** |
| System buffer Bsys, one per program (PAT plus that program's PMT) | 1,536 bytes | 80 kbit/s | PAT and each PMT are scheduled within this |
| PSIP PID smoothing buffer (0x1FFB, each EIT PID, each ETT PID) | 1,024 bytes | 250 kbit/s | Large sections are spread across slots, never sent back to back (standards-digest §2.3). A packet takes 188 bytes of it (H.222.0 §2.6.30: the bytes of transport packets enter it) **[fixed 2026-12-02: 184 were counted, so a PID alone on the carousel ran at 255.4 kbit/s and the buffer overflowed]** |
| AC-3 audio main buffer | 2,592 bytes | Decoder removes one frame per 32 ms, with its PES header | Bounds `audio_lead`. A frame counts with the 14 bytes of its PES header (H.222.0 §2.4.2.3) **[fixed 2026-12-02: the frames alone were counted; with the 40 ms lead no more than three frames are in the buffer, and nothing changes on the wire]** |
| E-AC-3 audio main buffer | 12,896 bytes (A/52 §G3.6.1) | One access unit per 32 ms | Bounds `audio_lead` |
| Video MBn | MPEG-2: BSmux + BSoh (+ VBVmax − vbv_buffer_size at Main level), Rbx = Rmax (H.222.0 §2.4.2.3); H.264: BSmux + BSoh with Rbx = 1200 × MaxBR (§2.14.3.1) | Leak method: into EBn at Rbx, *only while EBn is not full* | Video packets wait for room in a model of MBn and EBn together (`tb_mux::bucket::LeakMb`) **[changed 2026-12-01]**; a passed MPEG-2 stream's two together within its vbv_buffer_size (below) |
| Video elementary buffer | The encoder's `vbv_bits` | Decoder removes one AU at each DTS | Guaranteed by the encoder if delivery is at `r_p`; the mux models it and counts violations |

**Open [2026-12-02].** MBn also holds each PES packet's header until the payload byte after
it is transferred (H.222.0 §2.4.2.3: "all PES packet header bytes that are in MBn and
immediately precede that byte, are instantaneously removed and discarded"). The mux's model
and the checker's count the payload alone. While EBn has room the header leaves with the
next byte, at once; while EBn is full, MBn keeps 19 bytes for every PES whose first payload
byte waits in it, which neither counts. A stream that fills EBn is one sent ahead of its
encoder's schedule, which the mux holds within its vbv_buffer_size (below), where MBn is then
empty; no input was found that shows it on the wire.

MBn drains into EBn only while EBn has room (H.222.0 §2.4.2.3: "If EBn is full, data are not
removed from MBn"), and EBn empties only as access units are decoded. A stream delivered
faster than the schedule its encoder counted on fills EBn and then MBn, so the mux models the
two together: each video packet's PES payload enters MBn, MBn leaks at Rbx while EBn has
room, each access unit leaves EBn at its DTS, and a packet waits while MBn has no room for
184 bytes **[built 2026-12-01]**. Until then the mux modeled H.264's MBn alone (draining at
Rbx always) and MPEG-2's not at all. A passed 6 Mbit/s CBR stream whose vbv_buffer_size is
Main level's largest (D 306 ms, MBn 10,000 bytes) runs EBn about full; when its delivery rate
rose before a switch out of passthrough (the grant for the encoder that takes over), the mux
sent it ahead of its schedule, and `tb-ts-verify` found `TSTD-MB-OVERFLOW` by up to 78 bytes
in the two seconds before every switch out (48 to 104 findings in 150 s on bagel, 36 in
100 s with this build before the fix). The checker was right: its model is the clause's. The
passed MPEG-2 stream's own buffers (its level, vbv_buffer_size and bit_rate) go to the mux
with the switch (`tb_passthrough::MuxParams::mpeg2`); our MPEG-2 encoder's are its format's
level, its vbv and its ceiling. With our encoders MBn never binds: the output is
byte-identical to before where nothing switches.

**A passed stream within its own buffer [built 2026-12-01].** The leak method lets MBn hold
up to its size (BSmux + BSoh, 10,000 bytes at Main level) on top of a full EBn. The
modulator does not take it so: at every exit from passthrough on the plant (2026-12-01) its
lead on the passed stream dipped by about 30 ms and took about 6 s to come back. The exact
T-STD of the wire capture shows why: from the gate's decision to leave, 2 s before the
switch, EBn was full and MBn held 9 to 10.4 kB (before then at most 0.4 kB). The grant the
statmux raises for the encoder that takes over had hurried the passed stream's last access
units into the buffer. So a passed MPEG-2 stream's MBn and EBn together are kept within its
vbv_buffer_size (`Multiplex::within_bytes`, `LeakMb::within`), and its access units leave at
the rate the gate planned them at, whatever the grant (`VideoAu::max_bps`, §6.6): the tail
before a switch out leaves as the stream did before it. A tb-mux test raises the grant by
3 and 9 Mbit/s for the last 2 s of such a stream: its last five access units leave in the
same slots as with no raise (before: earlier, with MBn filled).

For MPEG-2 Main Profile at High Level the transport buffer drains far faster than the carrier
rate, so video bursts are harmless (software-survey §5.3 item 6). The token bucket in §6.3
still limits bursts, because the box runs its own buffer model and its tolerance is [unknown]
(research §1 item 3).

### 6.5 Carrier budget

Worked example for six programs with one stereo track each, using §6.2's figures. The video
pool is what the statmux divides.

| Component | kbit/s | Basis |
|---|---|---|
| Nominal rate R | 38,800 | §2 |
| Null floor, 2 % | 776 | standards-digest §8 recommendation (2–3 %) |
| PAT every 90 ms | 17 | one packet per cycle |
| Six PMTs every 300 ms | 30 | one packet each per cycle (a PMT may take two: twice this) |
| PSIP base PID (MGT, CVCT, STT) | 25 | standards-digest §2.3 (Annex G.8 estimate) |
| EIT and ETT, when enabled | up to 200 | software-survey §5.3 item 1 (estimate) |
| Six AC-3 streams at 192 kbit/s | 1,410 | §6.2 |
| **Video pool, TS level** | **about 36,300** | remainder |
| Video pool, elementary level | about 35,200 | minus 3 % packing |

That is about 5.9 Mbit/s of video per program at six programs. The vendor's own density
examples are 2–3 HD MPEG-2 programs, or 5–6 HD H.264 programs, or 6 SD MPEG-2 programs per
carrier (research §3), so six HD MPEG-2 programs on one carrier should not be expected to
look good.

### 6.6 When an encoder does not deliver **[built 2026-11-30]**

**The rule.** The modulator drops the whole carrier when a video PID runs dry by its
reckoning (§10.5): when the first packet of a video PES arrives after the largest DTS
already sent on the PID. So the mux guarantees, for every program and both codecs:

> The first byte of every video PES leaves the mux no later than the largest DTS already
> sent on its PID less `VIDEO_DRY_MARGIN` (66.7 ms, two frame periods at 29.97 Hz).

It is a property of the mux, not of its inputs (`tb_mux` module documentation):

- From `URGENT_WINDOW` (10 ms) before that deadline, a PID with no PES in progress is
  *urgent*: a class between the PCR and the tables that waits only for the transport
  buffer models (TBn takes a packet within 512 bytes at Rx, MBn within 184 bytes at Rbx) and,
  for an access unit, one token (below).
- If its next access unit may go (its `DTS − D` and `not_before` have come, its PMT switch is
  valid), it starts. Otherwise the mux sends a **repeat** of the stream's last picture: a P
  picture whose macroblocks all copy the reference shown last, made from the stream as it was
  sent (`tb_m2v_syntax::tail::Tail::repeat_at`, `tb_h264::repeat::RepeatMaker`). MPEG-2:
  temporal_reference and the field parity go on, a coded vbv_delay gets a value Annex C.3.1
  allows (below), a field pair is completed before one. H.264: frame_num after
  PrevRefFrameNum, order counts after every picture so far, `ref_pic_list_modification` to the
  frame shown last, the picture timing SEI of the HRD, the slice in the stream's own CAVLC or
  CABAC.
- After a repeat the stream goes on only at an access unit that resets what the repeats
  changed: the first of a new stream, an MPEG-2 I picture after a GOP header (broken_link set
  on an open GOP), an H.264 IDR picture. It must be decoded after the repeats and, in the same
  MPEG-2 sequence, no earlier than the last anchor sent is shown. The pictures before it are
  dropped and counted (`video_resync_dropped_total`). A stream starts at a key frame.
  **H.264's random access interval through a stall [decided 2026-12-06].** SCTE 128-2
  §6.4.2.3 puts SRAP pictures at most 1 s apart by DTS, plus less than two pictures. That
  holds except through a run of repeats: repeats are P pictures, so an H.264 encoder that
  delivers nothing in time for more than about 1 s puts its random access points further
  apart by as long as the run lasts, and the gap ends at the first access unit after the run
  (an IDR picture, as above). On bagel under load (x264 `veryfast` starved of CPU) 1.50 s and
  2.00 s on two programs of a carrier file, each the span of a run of repeats, its IDR
  pictures in the run dropped as not following them. The owner's decision: the bound is
  given up while repeats run, as an exception stated here, not hidden. Reasons: a viewer
  already watching sees a freeze either way, and only a receiver that joins or recovers inside
  the stall waits longer; the stall is an overload the governor steps away from (§12.1) and
  an alarm says. Not chosen: a random access point the mux makes by sending the last IDR
  access unit again (its captions taken out), which shows every viewer a picture up to a GOP
  older than the one frozen and puts the stream's largest access unit through the buffers at
  the worst moment. A better way, if the bound is wanted back: send the late IDR picture
  after the repeats with its times and HRD timing set anew, rather than dropping it, so the
  random access point shows the newest picture (not built). `tb-mux`'s
  `h264_srap_interval_holds_but_through_a_run_of_repeats` holds the exception: a gap past the
  bound has a run of repeats in it, ends at the first access unit after the run, and is past
  the bound by no more than the run lasts.
- An end code (`sequence_end_code`, end of sequence) stays at the end of its access unit only
  if the next access unit is sure to start in time; otherwise it is taken off and ends the
  last repeat, the one after which the next sequence is sure to start (H.264's is left out,
  an IDR picture follows), so a repeat never follows an end code. (A first version put it at
  the start of the next sequence's first PES, H.222.0 Annex K's splice form; `tb-ts-verify`
  said `PES-VIDEO-ALIGN`, A/53-3 §5.5.1.) It never begins a PES **[fixed 2026-12-01]**: when
  the next sequence's first access unit comes after the end code was taken off and could go
  with no repeat between (it came after the last access unit had gone, yet in time), the
  mux makes a repeat for it first, which carries the end code if that access unit still
  decodes after it; else the stream goes on at its next key frame. Until then such an end
  code began the next sequence's first PES, `PES-VIDEO-ALIGN` (seen offline with a reload's
  switch and a slate-to-live change in the same tenth of a second). The cost, in that rare
  case, is the new stream's first group: 15 pictures in `tb-mux`'s test
  `an_end_code_never_begins_a_pes`. An access unit a repeat ends the sequence for must also
  decode after it (until then the rule did not ask, and such an access unit went with a DTS
  not after the repeat's).
- The urgent class waits for the token bucket only for an access unit (a PID that was idle
  has `token_depth` packets of credit; one that is not runs back to back at its rate), never
  for a repeat. An urgent access unit sent ahead of its tokens let a passed CBR stream at
  its cap run ahead of its rate (a first version; `TSTD-MB-OVERFLOW`).
- A PES that follows the one before back to back starts as soon as its token allows: it can be late
  only if the one before ended late, which the late rule below prevents. A stream at its cap
  can end a picture within a few ms of its DTS, so the next PES begins within the margin (the
  DVD at 7.86 of 8 Mbit/s: 51 of 6,980 PES within 33 ms on the plant; a passed 6 Mbit/s DVD
  stream as little as 4.5 ms before the edge, an encoder at its 8 Mbit/s cap after a switch
  out 19.3 ms; none dropped, the box's slack for a stream at its cap measured between −2.8
  and +4.2 ms). The exemption is as narrow as each stream allows **[changed 2026-12-01]**:
  - *A program that may pass its input's video*: its MPEG-2 encoder's rate control keeps
    `VIDEO_DRY_MARGIN` of its buffer free (`SessionConfig::vbv_reserve_bits`, the margin at
    its ceiling: 533,867 bits at 8 Mbit/s). Its rate control works with a buffer delay of
    `D − m` while the stream (its vbv_buffer_size) and the mux keep `D`; delivered at its
    rate from `DTS − D`, every picture is then in the decoder's buffer `m` before its DTS, and
    the PES after it begins at least `m` before the largest DTS sent (an access unit that does
    not follow back to back begins at its `DTS − D`, which is at least `m` before the DTS
    before it when `D ≥ m` plus the longest picture, 50 ms: always). The cost is that much less
    buffer for the rate control (29 % at 480i 8 Mbit/s). Where the session's rate could then not
    carry its first picture (`tb_m2v_rate::control::first_min`), it opens with its whole
    buffer.
  - *A passed stream*: the gate plans each access unit to begin at least `m` before the
    largest DTS before it wherever its ceiling allows (§9.4, "Pacing"), and the mux sends each
    at the rate of that plan (below).
  - *A program that does not pass video, and an H.264 session*: unchanged; their output is
    byte-identical to before. Our encoders' PES begin about `D` before their DTS (400 to 480 ms
    measured) except at their cap.
- An access unit with a planned rate (`VideoAu::max_bps`: a passed stream's, its group's
  rate) is sent at no more than that rate, or the program's if that is less **[built
  2026-12-01]**: the token bucket runs at it, for the lateness test too. A grant raised for
  what follows (the encoder after a switch out) then does not hurry the passed stream's last
  access units (§6.4).

**vbv_delay of an MPEG-2 repeat** (H.262 §6.3.9, Annex C.3.1). In a stream that codes it,
picture `n`'s bits enter at `R(n) = d*(n) / (τ(n) − τ(n+1) + t(n+1) − t(n))`, which must be
positive and at most bit_rate, and all of picture `n` must be in the buffer at `t(n)` (C.6),
so `τ(n+1) ≥ t(n+1) − t(n)`. A repeat takes the value nearest the stream's own `τ` in
`[t(n+1) − t(n), τ(n) + t(n+1) − t(n) − d*(n)/bit_rate]`, at most 45,000 (A/53-4 §6.1.5,
SCTE 43 §7.1.5). That interval is not empty when picture `n` itself arrived within its own
vbv_delay at bit_rate. A sequence never mixes coded and 0xFFFF values (§6.3.9): a repeat in a
0xFFFF sequence says 0xFFFF.

**Who does what.** The hub delivers an access unit for every picture it can: at a switch the
outgoing stream's cadence goes on (§12.1, §9.4), the MPEG-2 encoder repeats a picture it
sheds, a restarted H.264 worker begins with an IDR picture. The mux is the last line: whatever
did not come (an encoder late or restarting, a GPU tick that failed, a shed burst, a full
carrier queue, the passthrough gate's stall or its own late drop, a switch whose new stream
may not enter yet), it fills. A refused push (queue full, order, an empty access unit
**[fixed 2026-12-02: an empty one did not count]**) or an access unit lost on the
way to the carrier (`CarrierMsg::VideoLost`) makes the next one wait for a key frame. At the
end of a run the hub says the stream ends (`end_video`): the queue is still kept from running
dry, and no repeat follows its last access unit.

**Late access units.** If an AU can no longer be delivered by its DTS, the mux drops it and
the pictures after it up to the next keyframe, and counts them (`late_au_total`); the hole is
filled with repeats. The viewer sees a freeze of at most one GOP, as before, now without a
carrier drop. "Can no longer be delivered" is decided when the AU is at the head of its queue,
in both directions (H.222.0 §2.4.2.6, EBn shall not underflow; `tb_mux` `late`, checked by
Verus against `c::late_decision_ok`):

- it is dropped when, delivered from this slot at the program's rate (with the credit the
  program is owed, and no faster than a packet a slot), the packet after its last could not
  start by its DTS less 32 slots (1.2 ms). That packet is the first of the next PES, which
  must leave by the DTS or the PID runs dry (the rule above); the AU's own last byte has
  arrived a packet's time at the program's rate before. The 32 slots are what that packet
  may wait for a slot once it has its token: the slot grid, a burst of tables (16 packets),
  audio and the other programs' PCRs. That covers the AU that cannot arrive even with every
  slot of the carrier;
- it is **not** dropped when at that rate that packet may start by then: the mux keeps the
  encoder's promise (§6.3) and does not give up a picture that fits the buffer with that
  much to spare.

For an AU of a few packets the count before the fix (176 bytes a packet, one packet more,
no 32 slots) asks for less time than this one, and the planners that mirror the mux still
plan with it (the passthrough gate's delivery planner, the x264 size cap): the mux drops an
AU only when both counts say it is late, so it drops nothing they keep.

The 32 slots are an allowance, not a bound **[open]**: the audio frames of many programs due
in the same milliseconds can hold more slots than that (50 streams of five packets), and a
picture at the very edge then ends late (`video_sent_late`) and the PES after it starts after
its DTS. Making the tail of a PES urgent in its last milliseconds, as the first packet of a
PES is, would bound it by construction; not built.

The packets counted are the ones it takes: 184 bytes of the PES packet each (a 188-byte packet
less its header, H.222.0 §2.4.3.2), 176 for a packet with a PCR (an 8-byte adaptation field),
of which there is one on the first packet and one per PCR interval of the delivery
(`pes_packets`, `packets_at_rate`). **[fixed 2026-12-02]** Until then every packet was counted
at 176 bytes, 4.6 % more time than a picture needs: a picture that needed
96 to 100 % of the time it had was dropped with the rest of its GOP while the mux's own model
of the encoder's channel (`video_model_late`) said it was in time (one program at 6 Mbit/s,
vbv_buffer_size 112, a picture of 97 % of the buffer: 294.6 ms needed of 305.8 ms, judged
late, 15 pictures dropped). The passthrough planner and the x264 size cap still plan with the
old count (`tb_passthrough::delivery`, `encode/x264.rs`): they are as strict as the mux or
stricter, which is the safe side.

**Repeats of film pictures [built 2026-12-01].** A repeat is presented where the picture shown
last ends: its PTS and the fields it is shown for (three for a film picture with
repeat_first_field or pic_struct 5 or 6), later by the frame periods its DTS was put off, so
the time stamps stay on the stream's field grid. When the access unit that is to follow the
repeats is queued (a key frame that may follow), the repeat is three fields long if two would
end on the field that access unit begins with (MPEG-2: repeat_first_field with
progressive_frame, where H.262 Table 8-7 allows it; H.264: pic_struct 5 or 6, where the stream
is coded with fields and sends pic_struct): the field order goes on into it (H.262 §7.12,
H.264 §D.2.3). Before, a repeat after a picture of three fields was presented a field early
(over the picture before), and the key frame a 3:2 stream went on at could begin on the field
the repeats ended on. When the access unit is not there yet the repeat is two fields; a key
frame that comes later may then still begin on the other field (the case is rarer: the
hub's own switches no longer need the mux's repeats in film mode, §12.1).

**Repeats in the buffer models.** A repeat is a few hundred bytes at most (MPEG-2 480i: 288; H.264
less). It goes through TBn, MBn and the token bucket like any access unit (its first
packet from the urgent class, which spends credit the bucket may not have, a packet or two).
It adds less than a picture's bits to EBn. The encoder's own buffer model holds with repeats
in place of its pictures: every access unit still enters no earlier than its `DTS − D` at no
more than the delivery rate, so the buffer holds at most `R·D` (no overflow), and the pictures
after the gap arrive no later than they would have (no underflow). The statmux does not see
repeats (they are not the encoder's).

**Counted and exported** (§11.3): `video_buffer_dry_margin_microseconds` (the least margin of
the last half second), `video_buffer_dry_over_total`,
`video_repeats_total{cause=missing|waiting|late|resync}`, `video_repeats_refused_total` (a
stream whose syntax allows no repeat; a warning, and the PID then runs dry),
`video_resync_dropped_total`, `video_end_codes_moved_total`; and, over the last minute in
buckets of 5 s, the distribution of the margin of a passed stream's PES and of the encoders'
(`stream=passed|encoded`, from the mux's histograms of 1 ms, `tb_mux::DryHistogram`):
`video_dry_margin_least_microseconds` (the least), `video_dry_margin_p1_microseconds` (the
first percentile) and `video_dry_pes` (PES counted) **[built 2026-12-01]**. A minute with no
PES of a kind (the encoder of a program that passes) has no least and no first percentile:
those two series are not exported for it, rather than read 0 (§11.3). `tb-ts-verify` checks the rule on the output independently
(`EQAM-VIDEO-DRY`, S1, 50 ms; §11.2).

**What it does not cover.** The mux cannot send what it is not given time for: if the pacer
skips slots (`mux_underrun_slots_total`, the mux thread behind), the first packet goes late
with every other packet. A stream whose syntax allows no repeat (H.264 `pic_order_cnt_type`
1, memory management operation 5, slice groups, no VUI timing; anything before its first
sequence header or SPS) is counted and left; such an H.264 stream is never passed through
**[built 2026-12-01]**: the gate refuses it (`PT-H264-REPEAT`, with the same test the repeat
maker uses, `tb_h264::repeat::syntax_allows`; a stream without VUI timing is already
ineligible, its frame rate unknown, `PT-FORMAT-RATE`), and the server's own x264 streams never
have it (the encoder's tests check every access unit). A passed stream whose own coding
leaves less than the margin even at its ceiling (a heavy picture after a long stretch of
full buffer) keeps what the ceiling allows; `video_dry_margin_least_microseconds{stream=
"passed"}` shows how close it runs. An encoder at its cap on a program that does not pass
video keeps no reserve (above). A 3:2 film stream that goes on at a
key frame that came after the last repeat was made may begin it on the other field (above).

For audio, the mux substitutes the pre-encoded silent AC-3 frame for each missing frame at
once, because a silent frame is always valid in place of any other (software-survey §1). If a
program's video queue is still empty after `encoder_timeout` (default 2 s), the program
supervisor restarts the encoder; the new encoder starts with a keyframe on the existing
cadence and the existing PIDs and counters.

## 7. Tables

The generators are written in-house on `bitstream-io` and `crc` (`CRC_32_MPEG_2`) **[decided]**
(software-survey §1, §4.1). No Rust or C library writes the full ATSC set (software-survey
§4.5). Each generator is a pure function from a lineup description to section bytes.

### 7.1 Identifier plan

| Identifier | Rule | Source |
|---|---|---|
| `transport_stream_id` (TSID) | One per carrier, unique across the plant, never changed. Default `0x0100 + carrier` (carrier 1 is 0x0101, as in the spike) **[proposed]** | standards-digest §2.7, §10.3; software-survey §2.6 |
| `program_number` | 1–6 by program position on the carrier. Never 0 | standards-digest §1.3 |
| PMT PID | `0x0030 + 0x10 · (program − 1)`: 0x30, 0x40, … 0x80 | standards-digest §2.2; manual §4.3 |
| Video PID | PMT PID + 1. Also the PCR PID | standards-digest §2.2 |
| Audio PIDs | PMT PID + 4, + 5, + 6 | standards-digest §2.2 |
| PSIP base PID | 0x1FFB: MGT, CVCT, STT | standards-digest §2.2 |
| EIT PIDs | 0x1D00–0x1D7F, one per 3-hour window (§7.5) **[proposed]** | standards-digest §2.2 (range); standards-digest §3.5 |
| Event ETT PIDs | 0x1E00–0x1E7F, paired with the EIT PIDs; channel ETT on 0x1E80 | standards-digest §2.2 |
| `source_id` | One per service, 0x0001–0x0FFF, unique across all 16 carriers, allocated once, stored in SQLite and never reused | standards-digest §2.7 |
| Virtual channel | Two-part `major.minor`, both below 1000, unique across the plant, configured per service | standards-digest §2.6 |

PIDs depend only on the program position, and the TSID only on the carrier, so both stay the
same when a service's content changes. Receivers cache TSID-to-frequency and PIDs per channel
(standards-digest §10.3); moving a service to another carrier or position is a lineup change
that may need a rescan on the TV [I] (standards-digest §10.3).

**Programs added and taken off while the server runs [built 2026-12-01]** (§13.4). A new
program's PAT entry, PMT, CVCT channel and guide go on air with its first access unit, a key
frame, and are valid before any packet of its own (its PCR included): the PAT first, then its
PMT, then the MGT, the CVCT and the guide tables whose content changed, each one version on.
A program taken off sends its last access unit and audio frame, then the PAT without it and
the tables that change with it; its PCR goes on until that PAT has gone whole; then its PIDs
fall silent. Its number (so its PIDs) is not given to another program on the carrier for 5 s
(`reload::PID_GUARD_S`, as for an audio track's PID): by then the PAT and the CVCT without it
have been repeated about fifty and a dozen times (90 ms and 400 ms cycles), so a receiver
that missed an instance has seen one, and its last picture has been presented; no receiver
then joins its streams to a new program's on the same PIDs. A PID taken again goes on from
its continuity counter. A moved service keeps its `source_id` and virtual channel (they are
the service's, not the position's) and its guide follows it.

Each carrier's CVCT lists only that carrier's own programs **[proposed]**, for the reasons in
standards-digest §2.8.

### 7.2 Table set

| Table | PID | Our cycle | Required maximum | Increment |
|---|---|---|---|---|
| PAT | 0x0000 | 90 ms | 100 ms | Minimum |
| PMT, one per program | §7.1 | 300 ms | 400 ms | Minimum |
| MGT | 0x1FFB | 100 ms | 150 ms | Minimum |
| CVCT | 0x1FFB | 250 ms | 400 ms | Minimum |
| STT | 0x1FFB | 1 s | 10 s on cable, 1 s terrestrial | Minimum |
| EIT-0 | window PID | 500 ms | 500 ms recommended | Guide |
| EIT-1 to EIT-3 | window PIDs | 3 s | none on cable | Guide |
| EIT-4 and later | window PIDs | 30 s | none | Guide |
| Event ETT | window PIDs | 10–60 s | none | Guide |
| Channel ETT | 0x1E80 | 60 s | none | Guide |
| RRT | 0x1FFB | 10 s (≤ 60 s) | only for rating systems of our own (`[[rating_system]]`); never for regions 1 and 2, which CTA-766 defines | Ratings |

Maxima are from standards-digest §2.3; our cycles follow its recommendation and leave margin
because the box may shift packets. The loopback run of the spike pipeline measured MGT gaps up
to 170 ms and CVCT gaps up to 440 ms with injection periods set at the limits
(software-survey §2.6), which is why ours are set well inside them.

All tables of a carrier together get at most the 300 kbit/s of §6.5 in any one second. The
carousel enforces this with one token bucket over every table PID. The base tables (PAT, PMT,
MGT, CVCT, STT, RRT) go first; the guide (EIT, ETT) takes what they leave. So a guide that is
too large repeats more slowly, and cannot take rate from audio, video or the base tables. The
mux counts the repetitions lost this way (`Mux::table_deferrals`).

**The budget follows the base tables [fixed 2026-12-02].** Their intervals are the
standards', for any number of programs (A/53-3 §5.4.1 and SCTE 54 §7.5 for the PAT and each
PMT; A/65 Table 7.1 for the MGT and the CVCT), and a PMT is at least one packet per program
per period. With the budget fixed at 300 kbit/s the MGT went over 150 ms from 36 programs of
one-packet PMTs on a carrier and a PMT over 400 ms from 38, and nothing refused the carrier.
Now the carousel adds up what the base tables need at their periods
(`Carousel::base_demand_bps`: 80 kbit/s for six programs of one audio track, 164 for
eighteen) and its budget is the 300 kbit/s while that has room for them, else a quarter more
than they need and the burst (`tb_mux::carousel::budget_for`; the guide takes the quarter).
So the mux keeps the intervals whatever the table set is, and takes the rate from the null
floor and the programs when a table set needs more than the plan gave.

The plan must then not be given such a table set: the configuration loader builds each
carrier's tables as its lineup makes them (no guide events, no rating of a current event) and
asks the carousel itself (`tb_mux::carousel::check_tables`, the carousel run alone for ten
seconds of slots). It refuses a carrier whose base tables need more than the 300 kbit/s has
room for (six programs of three audio tracks with 247-character names and a four-day guide:
232 kbit/s, 314 with the burst and the quarter), and a carrier with a base table that cannot
keep its interval at any budget: the tables of the PSIP base PID share one smoothing buffer
(§6.4) and go whole and in order, so the MGT waits behind a CVCT in flight (the same six
programs with the default guide: 166 ms; 64 programs of one track: 174 ms). What the loader
cannot see is what changes while the server runs (an event's rating in a PMT, the ETTs the
MGT lists once the guide has events): there the budget follows, and the plan is short by
what it adds **[open: not measured on the plant]**.

**[decided]** The minimum set (PAT, PMT, MGT, CVCT, STT) comes first. EIT and ETT, ratings,
captions and multi-audio follow as independent increments, each of which only adds sections
or descriptors.

### 7.3 PAT, PMT and descriptors

PAT: the carrier's TSID and its programs. PMT per program (standards-digest §4.2):

- Program loop: registration descriptor `GA94`; `content_advisory_descriptor` when the current
  event is rated (ratings increment).
- Video: `stream_type` 0x02 (MPEG-2) or 0x1B (H.264); `data_stream_alignment_descriptor`
  (required); `caption_service_descriptor` when captions are present (captions increment);
  `AVC_video_descriptor` for H.264.
- Each AC-3 stream: `stream_type` 0x81; `AC-3_audio_stream_descriptor` in its full form
  through the language field (required); registration descriptor `AC-3`;
  `ISO_639_language_descriptor`; `component_name_descriptor` when two tracks share language
  and service type (standards-digest §4.3, §4.4).
- An E-AC-3 stream **[built]** (a track with `codec = "eac3"`, §8.3): `stream_type` 0x87;
  `E-AC-3_audio_descriptor`
  (tag 0xCC, A/52 Table G.1) with `bsid` 16, full service, the service type, the channels, the
  mainid and priority and the language; registration descriptor `AC-3` (SCTE 54 §7.2.3 uses
  it for both codecs); `ISO_639_language_descriptor`. mainid values are unique across both
  codecs, and at most one stream of either is primary (A/53-3 §5.4.2, §5.8.1.4). On
  service_type 0x02 a program with audio also has an AC-3 complete main track: "There shall
  be at least one audio elementary stream that is an AC-3 complete main audio service (CM)"
  (A/53-3 §5.1.3.1, p.10; §5.1.3.2 the same for 0x03). The clause is not limited to
  terrestrial use. Cable takes it too: SCTE 54 §7.3 asks for a complete main service of any
  codec, but holds E-AC-3 to A/53 Part 6, whose §7.1 adds E-AC-3 to services of type 2 or 3
  beside that AC-3 one. E-AC-3-only audio needs a parameterized service (§7.9). The server
  fills the service type and the channels from the encoder's configuration of the mode on
  air (`tb_ac3::broadcast::eac3_descriptor_fields`), so they match the stream
  (A/53-3 §5.8.1.3); mainid is the track's index, as for AC-3. For an `auto` track the PMT's
  channels change with the frame (§7.8, §8.3); the EIT's are those of its widest mode.

A changed table gets `version_number + 1 mod 32`, and a table whose content did not change
keeps its version. Version counters are stored in SQLite so they keep incrementing across
restarts (standards-digest §1.3). What one table is, and so what steps together:

| Table | One version for | Steps when | Source |
|---|---|---|---|
| PAT | the carrier (transport_stream_id) | its program list changes | H.222.0 §2.4.4.5 |
| PMT | each program, alone | that program's PMT changes (its streams on air, its captions, its current rating) | H.222.0 §2.4.4.9: "Version number refers to the definition of a single program" |
| CVCT | the carrier | any channel's entry changes | A/65 §6.3.1 |
| EIT-k | **every instance on EIT-k's PID** (one per source_id) | any field of any instance changes | A/65 §6.5, p.42–43 |
| Event ETT-k | every ETM on ETT-k's PID | any ETM changes | A/65 §6.6, p.45 |
| RRT | each rating region | that region's table changes | A/65 §6.4; Annex D.4.4 |
| MGT | the carrier | any field of its loop changes: a version, a PID, a byte count | A/65 §6.2, p.26 |

An EIT-k is one table, not one per channel. A/65 §6.5: "version_number – This 5-bit field
is the version number of EIT-i. The version number shall be incremented by 1 modulo 32 when
any field in the EIT-i changes. [...] The value of this field shall be identical to that of
the corresponding entry in the MGT", and the MGT has one entry per EIT-k (§6.2,
table_type_version_number: "the value of this field for EIT-3 will be the same as that of
the version_number that appears in the actual EIT-3"). So when one program's events change
(a caption source starts or stops, a schedule changes, a program is added or taken off),
every channel's instance of each EIT-k that changed takes the new version, with its content
as it was, and the MGT steps with the new entries. A version per instance would leave the
MGT entry unequal to all but one of them. The scope of a version is the PID (§6.2, Annex
D.9): at a window boundary EIT-1 becomes EIT-0 by the MGT's PIDs, and each table keeps its
version. `tb-ts-verify` judges `SECT-VERSION-NOOP` for an EIT or ETT over the table on its
PID: a new version is a no-op only when no instance changed.

### 7.4 MGT, CVCT, STT

- MGT (standards-digest §3.2): starts a TS packet with `pointer_field` 0; lists the CVCT and,
  when the guide is enabled, every EIT, event ETT and the channel ETT with PID, version and
  exact byte count. Whether a CVCT-only MGT is acceptable is an open point in the standard
  (standards-digest "Open questions" 2); until the guide increment the MGT lists the CVCT and
  an EIT-0 containing empty instances **[proposed]**.
- CVCT (standards-digest §3.3, §10.1): one entry per program with `short_name` (up to 7
  UTF-16 units), two-part number, `modulation_mode` 0x03, `carrier_frequency` 0,
  `channel_TSID` equal to the PAT's TSID, `service_type` 0x02 (0x07 for a parameterized
  service, §7.9), `source_id`, and the optional `service_location` and
  `extended_channel_name` descriptors. The service-location descriptor must equal the PMT, so
  both are generated from one structure.
- STT (standards-digest §3.1): GPS seconds, `GPS_UTC_offset` from configuration (18 s [K]),
  daylight-saving fields from a configured rule. The value in each STT is computed for the
  slot in which its last byte is sent, so it is exact to well under the ±1 s requirement.

### 7.5 Guide: EIT and ETT

- Windows are 3 hours on UTC boundaries; EIT-0 is the window containing now (standards-digest
  §3.5). **[proposed]** Window number `w` (hours since the GPS epoch divided by 3) uses EIT
  PID `0x1D00 + (w mod 128)` and ETT PID `0x1E00 + (w mod 128)`. At a boundary only the MGT
  changes: each table type moves to the next window's PID, which is how the standard expects
  the roll to happen (standards-digest §3.5). Version numbers are tracked per PID
  (standards-digest §3.2).
- Default depth is EIT-0 to EIT-7 (24 hours), configurable from 4 to 56 windows
  (standards-digest §3.5 recommendation).
- Every service has an instance in every window, empty if it has no events. An event that
  spans windows appears in each with the same `event_id`. Events are sorted and do not overlap
  (standards-digest §3.5).
- Event source: the control plane holds a schedule per service (§13.1). A service with no
  schedule gets one generated event per window titled with the channel's short name, so the
  guide is never blank **[built]**.
- **One model, several views [built 2026-12-04].** The guide is one model in the server
  (`guide.rs`): a program is what its source said (the schedule file, an HLS input's date
  ranges), checked and bounded once, its text kept whole (400 characters of title, 8,000 of
  description) with its details (the episode's title, season and episode, categories, date,
  first showing or repeat, image). At each table rebuild the table thread makes the guide of
  every channel of the plant, and from that one value come each carrier's EIT and ETT
  (cut to what the tables carry: 96 code units of title, 1,000 of description, the 20-bit
  length, the event id from the start minute; the season, episode and episode title at the
  head of the ETT text, since A/65 has no field for them), each PMT's rating of the event on
  air, and the XMLTV document (§13.1 `GET /guide.xml`): the EIT's events and placeholders,
  every event after its last window, the text whole. A channel's guide keeps programs in
  start order, none overlapping another, none starting in the minute another starts in (the
  event id); the rest is counted (`tables.cycle` `guide.programs_left_out`).
- **Genres [built 2026-12-04].** An event's categories become its genre descriptor (A/65
  §6.9.13 Table 6.38, tag 0xAB), with the codes of Table 6.20 (§6.7.2, p.58–59;
  `tb_psip::genre`): each category that is a name of the table (case ignored) or one of a
  few aliases (`Animation` → Animated, `Kids` → Children, `Science Fiction` → Sci-Fi, …;
  `guide::genre_of`). The descriptor "should" have a basic genre (p.78): when no category is
  one, the server puts one first, Sports for a sport, News for news, Movie for Classic Film,
  Entertainment otherwise (`guide::basic_for`). A program whose categories name no genre has
  no descriptor. `tb-ts-verify` checks it (`DESC-GENRE`).
- Text is one string, language `eng`, uncompressed Latin-1 (standards-digest §3.8).
- `ETT_table_id_extension`: the standard requires unique values but warns that non-zero values
  break some receivers (standards-digest §3.6). It is a configuration switch, default unique,
  to be settled on real TVs [unknown].

### 7.6 Carousel

The carousel is a pure scheduler: each section has a period and a next-due slot. Each slot it
offers the most overdue section packet that the buffer models (§6.4) admit: the PID's own,
and for the PAT and a PMT the TBsys and Bsys of each program the packet enters. Sections on
one PID are sent whole and in order. A table update replaces the section set atomically at a
section boundary. A PMT change tied to an access unit is sent at once, outside the period
(§7.8).

The PAT goes first, then the PMTs and the base PID's tables, then the guide, which spends only
what the base tables leave of the budget (§6.5). In the guide, EIT-0 goes first while it keeps
its period (an instance that has waited less than 450 ms): it is the guide's one table with an
interval, 500 ms recommended (A/65 §7.1; SCTE 54 §7.8.1.2), and behind the later EITs that
fall due with it, at about 5 ms a packet from the budget, it came 530 ms apart (until
2026-12-08; `tests/sim.rs` `eit0_keeps_its_interval_when_the_later_eits_fall_due`). The rest
of the guide spends only from a full bucket; EIT-0, while it keeps its period, spends what the
base tables will not need before the bucket could fill again (the packets of every base table
waiting or due within the refill of a whole bucket). It spent only from a full bucket too
until 2026-12-09, and waited for the bucket to fill again after each table that spent from
it: after a boundary of the guide's windows the ETTs and the later EITs fall due together,
every 30 s, and when that met an EIT-0 instance (every 90 s) the last sections of the
instance came over 500 ms apart (nixark's carrier 2 at 03:00 UTC, 502 ms; `tests/sim.rs`
`eit0_keeps_its_interval_on_carrier_2`, its tables as they went on air). A kilobyte RRT
every 10 s did the same (`eit0_keeps_its_interval_beside_a_busy_carousel`). An EIT-0
larger than the guide's share cannot keep its period whatever goes first; it then waits its
turn with the rest of the guide, which it would otherwise hold back for good.

### 7.7 Later increments

- Ratings **[built]**: `content_advisory_descriptor` in the PMT (current event) and EIT, with
  the US rating (region 0x01) restricted to the 54 permitted combinations (standards-digest
  §3.4), and up to seven ratings in rating systems of our own. Each `[[rating_system]]` of the
  configuration (region 3..=255, dimensions with up to 14 values) is sent as an RRT and listed
  in the MGT (A/65 §6.4); schedule events rate in it by dimension name and value abbreviation,
  with an optional `rating_description_text` of up to 16 characters that receivers may show.
  A/65 asks for ATSC-assigned region numbers and only 1 and 2 are assigned, so any region of
  our own is unassigned: harmless on a private plant, and the reason the receiver lists it as
  "downloadable" or "open V-chip" ratings (47 CFR §15.120(d): receivers respond to changes in
  the rating system). `tb-ts-verify` checks the RRT's syntax and that every region an advisory
  uses has its RRT with the values used.
- Captions **[built]**: a text subtitle track of a program's live input (a subtitle file of
  a file input among them, below) is translated by `tb-captions` into pop-on captions on CEA-608 CC1 and
  CEA-708 service 1, laid out on CEA-608's 15 rows of 32 columns (at most four rows on the
  screen, CTA-608-E B.3) and scheduled into each picture's `cc_data()` at the fixed counts
  per frame rate (CTA-708-E §4.3.6); a source's own captions are passed through;
  `caption_service_descriptor` in the PMT and EIT (standards-digest §6), listing the services
  sent.
  - **The source decided, and changed in the running stream** (2026-12-07,
    `totalblonder::captions`, `tb_captions::switch`). `captions.from = "auto"` (the default)
    takes the live input's own CEA-608/708 while its pictures carry captions, else the
    services it makes from its text subtitle tracks (each service's in its language, else,
    for a program's one service, the first), else none; `off`, `input` and `input_subtitles`
    name one. "Carries captions": caption data (a parity-valid
    pair that is not the null pair and not XDS, CTA-608-E §9; a DTVCC block of a service 1 to
    6 with a byte other than NUL) in 2 frames within 1 s; it stops after 30 s with no
    construct with `cc_valid` 1, or 5 min of padding only (`tb_captions::switch::Presence`
    has the reasons). A change of source, by `auto` or by a reload of `captions.*` (in place,
    no encoder switch), is three steps: the outgoing source finishes its DTVCC packet and its
    screen is erased (EDM and ENM on each CEA-608 data channel it used, DeleteWindows on each
    DTVCC service); the PMT's caption_service_descriptor and the EITs' change to the incoming
    source's services (`on_air::CarrierTables::switch_captions`: a new version tied to the next
    video access unit; a service is withdrawn only after every access unit with its bytes has
    gone to the carrier, so the mux sends the PMT after them); then the incoming source
    starts. An encoder switch is not a change of source: the captions from the input's text
    tracks keep their screen through it (2026-12-09). The captioner's clock is the program's
    grid of field periods, not a count of the pictures it is given, so a switch's gap (the
    outgoing encoder shows its last picture again while the input goes on) does not put it
    behind the input; what was due in the gap goes from the first picture after it
    (`tb_captions::Captioner::skip`). Until then it fell 0.4 to 0.5 s behind at every
    switch, set itself to the input's time anew, and erased and sent again the caption on
    the screen. A switch to the other display aspect moves CEA-708's windows to that grid by
    replacing the screen, not clearing it (`tb_captions::Captioner::follow`: the new grid's
    screen goes into the window set not shown, and one packet deletes the old set and shows
    the new); CEA-608 has nothing to move. The input's captions pass with only the services announced
    (`tb_captions::switch::Relay`): a service it begins later is announced first. An EIT
    event keeps a service that stopped after it began (A/65 §6.9.2). Every DTVCC packet of a
    program takes the next `sequence_number` whichever source made it (§5.1). The lineup's
    caption entry is the most a program may announce, which its PMT is sized for: seven
    entries (the CEA-608 data stream, services 1 to 6) with `auto` and `input`. The CEA-608
    data stream is one entry whichever fields carry it (CTA-708-E §4.5: "at most one CEA-608
    datastream signaled"; until 2026-12-08 an entry per field; `tb-ts-verify`'s
    `DESC-CAPTION` checks it). Not done: an input's
    extended DTVCC services (7 to 63) are not passed; CEA-608 Text mode is not erased by
    EDM; while a program's video passes its input through, the PMT keeps what the feed last
    announced.
  - **Styling translated** (2026-12-06). Read from the file: italics (`<i>`), underline
    (`<u>`), the text color of SubRip `<font color>` and of the ASS overrides such files
    carry (`{\c&HBBGGRR&}`, `{\i}`, `{\u}`, `{\r}`), WebVTT's default color and
    background classes (W3C WebVTT §5.1, §5.2) and the `::cue` rules of its `STYLE` blocks
    (tag and class selectors; `color`, `background-color`, `font-style`, `text-decoration`);
    the placement of SubRip `{\an1}` to `{\an9}` (bottom, middle line, top; left, center,
    right) and of WebVTT's `line`, `position` and `align` settings. A line goes on the
    CEA-608 rows that cover that place of the safe-title area, within the configured top and
    bottom rows; a position puts the cue's box edge or center at that place of the 32
    columns. CEA-608 carries each character's color as the nearest by hue of its seven
    (white for none, black and grays), with PACs and mid-row codes (47 CFR 79.101(h)(1)),
    italics and underline, and the placement as row and column. CEA-708 carries the colors
    at the nearest two-bit level of each component (§8.8) with the alpha as solid,
    translucent or transparent, the background too, italics and underline in the pen, and a
    cue's alignment or position as a window as wide as its text, anchored at its bottom left,
    center or right on the grid and justified that way (§8.4.4, §8.4.9.1); centered cues
    without a position keep the 32-column window of predefined window style 2.
  - **Not translated.** Bold: neither service has a weight (79.101(h); CTA-708-E §8.10.5.9),
    and a larger pen or another font would change the row's width. Backgrounds on CEA-608:
    the background attribute codes of CTA-608-E §6.2 are optional in receivers and each
    costs a space and a doubled code. WebVTT `size`, `vertical` and regions; SubRip `\pos`
    (its coordinates are on a script resolution SubRip does not carry). Roll-up
    presentation keeps its fixed window (the server sends pop-on).
  - **Colors that do not fit.** A pop-on screen whose load fits before its start only
    without its colors is sent on that service with italics and underline alone, and
    logged ("subtitle cue sent without its colors"). Plain files (no colors, no alignment
    other than centered, no position) give the bytes they gave before styling was carried
    (`tb-captions/tests/plain_bytes.rs`).
  - **Several caption services** (2026-12-08, `captions.services = [ { language,
    input_track } ]`, one to six, default one in English; until then one service, from
    `captions.language` and `captions.input_track`). Service *i* goes on
    (`captioner::track_of`): the 1st on CC1 and CEA-708 service 1, the 2nd on CC3 and
    service 2, the 3rd to 6th on CEA-708 services 3 to 6 alone. Why: CTA-708-E §6.1 makes
    service 1 the "Primary Caption Service" and service 2 the "Secondary Language Service";
    CTA-608-E §4.1 Table 1 makes CC1 the "Primary Synchronous Caption Service" and CC3 (field
    2) the "Secondary Synchronous Caption Service ... usually used for second language
    captions", while CC2 and CC4 are "Special Non-Synchronous Use Captions" that share
    field 1's and field 2's one pair a frame with CC1 and CC3 (CTA-708-E §4.1: 960/1.001
    bit/s of CEA-608 in all, §4.3.6: one CEA-608 construct per field per frame), so a third
    language would halve a synchronous channel's rate; a third to sixth language is
    CEA-708 alone. Six: the standard services (§6.1: "6 Standard services"; 7 to 63 need
    the extended header, §6.2.2, and receivers' menus offer CS1 to CS6). The descriptor then
    has at most seven entries (A/65 §6.9.2 and CTA-708-E §4.5 allow 16). All services are in
    one `cc_data()` a picture (A/53-4 §6.2.3: `cc_count` constructs, field 1 and field 2
    pairs, then DTVCC), the captioner placing each service's packets in the DTVCC channel's
    nine slots a field period (8640/1.001 bit/s shared, §4.1; service blocks
    time-division-multiplexed, §6.2). The PMT and EIT entries (`config::caption_services`):
    one CEA-608 entry, in service 1's language (it "has no meaning", A/65 §6.9.2; CTA-708-E
    §4.5 signals at most one CEA-608 data stream, and "the CEA-608 data itself signals the
    individual CEA-608 caption channels": so each CEA-608 channel's language cannot be
    announced, the nearest A/65 allows is each CEA-708 service's), then each CEA-708
    service *n* in service *n*'s language; `easy_reader` 0, `wide_aspect_ratio` as before.
    The input's own CEA-708 services are announced in the services' languages by number.
    Choosing (`config::resolve`): each service the track it names; a program's one service
    falls back to the first track, several do not (two would show one track under two
    languages): a service without its track is left out and the others keep their places.
    Two services naming one track are refused; so is a subtitle file of caption bytes named
    by one of several (it carries its own channels). Passthrough and made services are one
    or the other per program: `auto` passes the input's own while it carries captions, and
    makes the services otherwise. Tests: `captioner` (two and six languages decoded per
    channel and service from one `cc_data()`, the CEA-608 budget held every picture),
    `config::tests::several_caption_services` (the descriptor's bytes against Table 6.26),
    `captions::tests::two_services_follow_the_input_s_tracks`, and the offline
    `reload::two_caption_languages_on_air` (CC1, CC3, services 1 and 2 read back from the
    carrier, the PMT's entries and languages).
  - **Subtitle files are a file input's** (2026-12-08, `[[input.file]] subtitles = [ { path,
    language } ]`; until then a program's `captions = { from = "file", file }`). A subtitle
    file's times are its media's own, so it lines up only with that media: a library file
    with its `.srt` beside it. On a program it could name any live input, a network one
    among them, with which it can never be in time; on the file input it cannot. Each file
    is a text subtitle track of the input, before the tracks inside the file (their numbers
    for `input_track` count the files first), chosen as any track is
    (`config::resolve`). The captioner reads the files when it is made
    (`captioner::captioner`; `crate::captioner` is the server's captioner), not the input's
    reader, so a change of them is in place and leaves the input running
    (`InputPlan::for_reader`). `[lineup] file_dirs` fences each file's path as it does the
    input's. A program's `captions.file` and `captions.from = "file"` are refused, naming
    the input's key (`config::load`'s `moved_keys`). A program without a live input has no
    captions (it had, counted from its own start, with a file).
  - **Subtitle tracks of the input** (`captions = { from = "input_subtitles", language,
    input_track }`, 2026-12-06). The file input reads Matroska and MP4 as well as MPEG-TS, in
    pure Rust (`tb-container`: RFC 9559 Matroska with its codec mappings; ISO/IEC 14496-12
    sample tables, reusing `tb_hls::fmp4`'s sample entries): container parsing stays in the
    server and out of libav, as for fragmented MP4 (§9.2), and the sandboxed worker is not
    given text at all. Every text subtitle track is a `CodecId::Text` stream whose extradata
    says its text (`tb_subtitles::stream`): SubRip (Matroska `S_TEXT/UTF8`; MP4 `tx3g`
    turned into SubRip markup with its `styl` records, 3GPP TS 26.245 §5.16), WebVTT
    (`S_TEXT/WEBVTT`, MP4 `wvtt` of ISO/IEC 14496-30, under the file's header), ASS/SSA
    (`S_TEXT/ASS` and kin, the script's header, one event per packet). The input's decoder
    thread reads the chosen track's packets as they arrive (`totalblonder::subtitles`), puts
    each cue on the input's own clock (the run and its milliseconds, `continuity`), and the
    program's captioner takes them from there as it takes a subtitle file's. Bitmap tracks
    (PGS, VobSub, DVB subtitles) are left out and logged; a program whose input has none it
    can read logs that it has no captions. Changing the track (`language`, `input_track`)
    is made in the running stream, as every change of caption source is. Not done:
    WebVTT cue settings in Matroska `BlockAdditions` and MP4 `sttg` (cues are placed by
    their text alone); text subtitles inside MPEG-TS (none is standard there); HLS WebVTT
    subtitle renditions (§9.2).
  - **ASS and SSA** (2026-12-06), files (subtitle files, told by `[Script Info]`) and the
    events of ASS tracks (`tb_subtitles::ass`, from the "Sub Station Alpha v4.00+ Script
    Format" specification and the Aegisub manual's "ASS Override Tags"). Read: `PlayResX`,
    `PlayResY` (one made from the other at 4:3, both absent 384 × 288, as libass),
    `WrapStyle`; `[V4+ Styles]` and SSA's `[V4 Styles]` by their `Format` line
    (`PrimaryColour`, `Italic`, `Underline`, `Alignment` with SSA's numbering, `MarginL`,
    `MarginR`, `MarginV`, `OutlineColour` as the background of an opaque box,
    `BorderStyle` 3); `Dialogue` events by theirs (the event's margins over the style's);
    `\N`, `\n` (a line break only with `WrapStyle: 2`), `\h`; `\c`, `\1c`, `\i`, `\u`,
    `\an`, `\a`, `\pos`, `\r`, `\rStyle`. Onto the cue model: the numpad row is the
    line (top, middle, bottom) moved in by `MarginV` through `PlayResY`, the column the
    alignment held off the edges by `MarginL` and `MarginR`; `\pos` puts the alignment's
    point at `x / PlayResX`, `y / PlayResY`. Dropped and counted per event
    (`ass::Dropped`, logged for files): drawings (`\p`), karaoke (`\k`, `\K`, `\kf`,
    `\ko`), animation (`\t`, `\move`, `\fad`, `\fade`, `Effect`). Dropped silently:
    fonts, sizes, spacing, scaling, rotation, outline, shadow, blur, the other colors,
    alpha, `\org`, `\clip`, `\b`, `\s`, `Layer`.
  - **SCC and MCC** (2026-12-06), subtitle files told by their first line
    (`Scenarist_SCC`, `File Format=MacCaption_MCC`): caption bytes, sent as they are by
    `tb_captions::bytes`, bypassing the layout. SCC: each line's hex words are field-1 pairs
    with their parity bits, one a frame from its time code (pairs of even parity reported
    and not sent). MCC (V1.0, V2.0): each line's SMPTE 291 packet (DID 0x61, SDID 0x01) with
    the format's compression letters expanded, its CDP's `cc_data` section (SMPTE 334-2,
    CTA-708-E §11) giving the frame's CEA-608 pairs of both fields and its DTVCC constructs,
    joined into caption channel packets (CTA-708-E §5) placed at the frame where they begin.
    Time codes: `HH:MM:SS:FF` non-drop and `;` (also `.`, `,`) drop-frame (SMPTE 12M: two
    frame numbers dropped each minute but every tenth, four at 60 Hz), at 29.97 Hz for SCC
    and at MCC's `Time Code Rate` (`24`, `23.98`, `25`, `30`, `30DF`, `60`, `60DF`; `30` is
    taken as exactly 30 Hz, `30DF` as 29.97). `Captioner::add_608` puts each pair in the next
    free slot of its field from the time's slot (one pair a field a frame), `add_dtvcc` each
    packet in the first free run of DTVCC slots from the time's field period (nine a field
    period): the per-field budget of CTA-708-E §4.3.6 holds and every picture is what
    `validate_shown` accepts. The program's `caption_service_descriptor` names what the
    file sends when it sends it (`Parsed::sent`): CC1 alone for an SCC file. A file of
    caption bytes carries its own channels and services: only a program's one caption
    service takes it.
    Not done: a translation of SCC's CEA-608 into a CEA-708 service; MCC services other
    than 1 and CC3 are sent but not announced; `tb-m2venc --cc-text` takes text formats only.
- Multi-audio: SAP and described-video signaling per standards-digest §4.3, including the
  unresolved labeling conflict noted there.
- AFD and bar data **[built]**: every picture carries an Active Format Description (`DTG1`
  user data after the captions; A/53-4 §6.2.4; standards-digest §7), and a boxed picture also
  `bar_data()` (GA94 0x06, §6.2.3.2). The decoder worker reports the rectangle it fitted the
  source into; `tb_m2v_syntax::afd::describe` gives the code Table 6.14 names for its aspect
  (1001 or 1011 pillarboxed in a 16:9 frame, 1010 or 1011 letterboxed in a 4:3 frame, 1000
  for the full frame), else 0100 (wider than 16:9) or 0000, and the bars' line and pixel
  numbers in SMPTE ST 2016-1:2009 Table 2's numbering: 1080i rows alternate field lines 21…
  and 584… (Annex B, Table B.2), 720p and 1080p count from lines 26 and 42, 480i edges are
  the first-field line (23…) of their row pair (§6.6 allows either field), and 480-line pixels
  are numbered over 720 (coded pixel x is 8 + x). The slate is 1000. The program's frame aspect
  is that of the format on air, the aspect the encoder signals: 16:9 above 480 lines; at 480
  lines 4:3 or 16:9, the live input's unless the program fixes one (§9.4.3). Live sources are
  fitted into it.
- Emergency alert sections (SCTE 18) are not planned; standards-digest §9.3 gives the reasons
  and recommends program substitution.

### 7.9 Parameterized services (service_type 0x07) **[built 2026-11-30]**

A/53 Part 6 allows an E-AC-3 main service of more than 5.1 channels only on a virtual channel
of service_type 0x07, a parameterized service (A/53-6 §7.1, §7.2; A/71 §4). A service opts in
with `service_type = "parameterized"` (GUIDE §6); the default stays 0x02. What the standards
ask of such a channel, and how the server meets each:

- **The VCT entry** (A/71 §4): service_type 0x07, and one or two `component_list_descriptor()`s
  (tag 0xBB, A/71 Table 6.1) in its descriptor loop, with `stream_info_details()` for each
  essential component. `tb_psip::tables::component_lists` makes them from the program as on
  air, so they follow the PMT; the CVCT is a carousel table whose version changes only with
  its content.
- **The primary list** (alternate `0`) names the video (0x02 or 0x1B) and each audio codec
  once (A/71 §6.1: a stream_type at most once per descriptor), format_identifier `GA94`
  (A/71 §6). A/71 §4 note 1 lets MPEG-2 video and AC-3 be left out; they are named anyway,
  so the list is the whole set a receiver needs. E-AC-3 carries A/53-6 Table 7.1's one byte:
  fscod `00` (48 kHz, the only rate A/53-6 §5.1 allows), sourcefscod 0 (the encoder codes
  48 kHz sources), reserved `1`, max_channels; length_of_details 1 (§7.2.9). max_channels is
  "the maximum number of audio channels which might be carried": the most of the program's
  E-AC-3 tracks (`tb_psip::lineup::Audio::max_channels`, LFE counted, 8 for 7.1). It is the
  track's configured most, not its mode on air, so an `auto` track's switch changes the PMT
  (§7.8) and not the CVCT. MPEG-2 video, H.264 and AC-3 carry no details (length 0): no
  standard in force defines a structure for 0x02, 0x1B or 0x81 [V: A/53-3:2013 and its
  Amendment 1 (2023), A/53-4, A/53-5, A/72-1, searched].
- **H.264 and A/72 Part 2 [V, read 2026-12-01]**. A/72 Part 2:2014 (AVC transport) did ask
  more. Its §6.3 says a virtual channel whose program carries 0x1B video "shall" have
  service_type 0x07, and gives `stream_info_details()` for 0x1B in Table 6.1: AVC_profile
  (2 bits), level_idc (6), caption_data_rate (3), reserved (5), then `future_fields()`. Those
  are 16 bits, but its text says "the value of length_of_details is 1": the document
  contradicts itself, so no length is right by it. ATSC withdrew Part 2 in 2023. Amendment
  No. 1 to A/72 Part 3:2014 (14 August 2023, §1.3, §1.4): "A/72-2 is being withdrawn. The
  current AVC signaling is defined in A/53-3:2023", and "There are no known implementations
  of A/72-2". A/53-3 Amendment 1 (15 February 2023, §5.1.3.1) lets service_type 0x02 carry
  0x1B video and defines no details. The amendment calls A/53-3 "a subset of the signaling in
  A/72-2"; that is not quite so: A/53-3 allows 0x1B on 0x02, which Part 2 forbade, and asks
  for the data_stream_alignment_descriptor, which Part 2 did not [I, from the two texts].
  **[decided]** An H.264 program stays on service_type 0x02 by default, and a parameterized
  service lists 0x1B with no detail bytes. A receiver built to Part 2 could reject that list
  (A/71 Annex B.1); it could reject a 1-byte or 2-byte one too, as Part 2 gives no
  consistent length. Since no implementation is known, the risk is taken.
- **An alternate list** (alternate `1`, A/71 §6, §6.1): the video and AC-3 alone, sent when
  every E-AC-3 track of the program has an AC-3 track of the same language and service type.
  That is A/71's case of content "simulcast on a second program element ... using a different
  codec": a receiver that decodes AC-3 but not E-AC-3 may then present the channel (Annex
  B.1, Figure B.2). Without such a simulcast there is one list.
- **The PMT** is as on any channel (§7.3): A/71 asks nothing of it. The E-AC-3 descriptor of
  a 7.1 track says number_of_channels `101` (A/52 Table G.3: more than 5.1, complete main
  only; it describes independent substream 0 with its dependent substreams, §G3.5).
- **The audio** (A/53-6 §7.2): a main service of up to 7.1; the stream has at most four
  independent substreams and one dependent substream, of independent substream 0 (§7.2.8);
  more than 5.1 is independent substream 0 in 3/2 + LFE carrying a downmix of the whole
  program, plus dependent substream 0 with the added channels, lfeon 1 (§7.2.8.4). The 7.1
  encoder (`tb_ac3::Eac3SevenOneConfig`) makes exactly that. A receiver that wants up to 5.1
  decodes independent substream 0 and ignores the dependent one (§7.2.8.4), so a 7.1 track
  needs no separate 5.1 track beside it. A/53-6 §7.2 says "zero or more audio services are
  permissible", and A/53-3 §5.1.3.1's AC-3 complete main service is a rule of service_type
  0x02 and 0x03 only [V]. So E-AC-3-only audio is allowed here and on no other service type
  the server makes. SCTE 54 §7.3's complete main service of either codec still applies (the
  lineup keeps it). Music and effects and the other §7.2 service types are legal on 0x07; the server
  makes complete main, visually impaired and hearing impaired only, as on 0x02.
- **Validation at load** (`tb_psip::lineup::check_service_audio`, also for every PMT made
  for a stream on air): number_of_channels `101` only on 0x07; a track's most above 5.1 only on
  0x07; no descriptor saying more than its track's most; on 0x02 and 0x03 an AC-3 complete
  main service in every program with audio (A/53-3 §5.1.3.1, §5.1.3.2). The configuration
  refuses `layout = "7.1"` with AC-3 or on a `digital_tv` service, and a program whose every
  track is E-AC-3 on a `digital_tv` service, naming the setting and the clause.
- **What receivers do** (A/71 Annex B.1): a receiver checks every stream_type of a list, its
  `stream_info_details()` and its length_of_details; if any is unknown or unsupported, the list
  fails, and the channel is offered only if the other list (when there is one) passes.
  Receivers that do not know service_type 0x07 at all are expected not to offer the channel.
  **[unmeasured]** Which clear-QAM TVs tune a 0x07 channel, whether they accept a list with
  length_of_details 0 for 0x02, 0x1B and 0x81, and whether a 5.1-only E-AC-3 decoder accepts
  max_channels 8, are not known. So a program that matters keeps an ordinary 0x02 channel too
  (GUIDE §6).
- **The checker** (`tb-ts-verify`, independent of the writer): `VCT-CLIST-*` rules for the
  descriptor's syntax, instances and alternate flags, its presence on 0x07, the PMT's 0x1B and
  0x87 streams in the primary list, Table 7.1's details, and max_channels and fscod against
  every access unit; §7.2's audio rules in place of §7.1's on 0x07, so `PMT-AUDIO-AC3-CM` (S3
  on 0x02 and 0x03) is not reported there; and the S4 note `VCT-CLIST-AVC-DETAILS` for 0x1B
  listed with length_of_details 0, informational: the withdrawn A/72 Part 2 above
  (`docs/notes/ts-conformance-rules.md`).

### 7.8 A PMT change at an access unit **[built]**

Some changes of a stream must change its PMT at one exact access unit: an E-AC-3 track whose
channels follow its source (§8.3), and later a passed-through stream whose layout or codec
changes (§9.4). This section says what "exact" means and how the mux does it.

**When a PMT applies.** H.222.0 §2.4.4 (p.46): "The most recently transmitted version of the
TS_program_map_section with the current_next_indicator set to a value of '1' shall always
apply to the current data within the transport stream", and "A new version of a
TS_program_map_section becomes valid when the last byte of that section with a new
version_number and with the current_next_indicator set to '1' exits Bsys." Bsys is the
T-STD's system buffer: 1,536 bytes, fed through TBsys (512 bytes, drained at 1 Mbit/s) by
the PAT and the program's PMT, and drained at Rsys = max(80 kbit/s, transport rate / 500),
which is 80 kbit/s at 38.8 Mbit/s (H.222.0 §2.4.2.3, p.15–16, and equation 2-7, p.18). So the
PMT applies to bytes by the time they arrive at the T-STD, not by their PTS or DTS.

**Open [found 2026-12-02 by the generated run of `tb-mux`'s `tests/checker.rs`].** The access
unit of a video PMT change waits for the PMT to be valid, 18 ms for each of its packets
through Bsys, and the mux holds the PID's repeats meanwhile (a repeat of the old stream would
go under the new PMT; `repeats_held_for_switch`). A stream with its buffer's lead does not
notice. One with none does: after a picture of 97 % of the buffer every picture arrives a
few ms before its decoding time, and the one held for the change then starts 9 to 10 ms
after the decoding time before it, which is the PID run dry of §6.6. The server ties a video
PMT change to the first access unit of a new stream, which comes with its buffer's lead, so
it does not make this input; the mux's API allows it. Pinned
(`a_pmt_switch_on_a_stream_with_no_lead_runs_its_pid_dry`, ignored), not fixed.

**The rule.** A PMT change tied to access unit *k* of a stream is frame-exact when:

1. the new PMT's first packet arrives after the last byte of access unit *k* − 1 of that
   stream, so every byte of the old layout arrives while the old PMT applies; and
2. the new PMT is valid (its last byte has left Bsys) before the first byte of access unit
   *k* arrives, so every byte of the new layout arrives while the new PMT applies.

The version is the old one plus 1 modulo 32 (H.222.0 §2.4.4.9, p.51), from the table thread's
stored versions (§7.3), so a later table set with the same content has the same version.

**What it costs.** A one-packet PMT puts 184 bytes into Bsys: 18.4 ms at 80 kbit/s when Bsys
is empty, plus 1.5 ms in TBsys; a PAT or an earlier PMT still in Bsys adds up to 18.4 ms each
(at most 153.6 ms for a full Bsys). So the new PMT must arrive about 20 ms or more before the
new layout's first byte. The audio's delivery lead does not change the rule; it gives the
room for it. An audio frame starts at most 40 ms before its PTS (§6.3), frames are 32 ms
apart, and one takes at most 14 packets (about 10.5 ms at the 2 Mbit/s that TBn allows),
so the old frame ends at least about 21 ms before the new one may start. The mux sends the
PMT in that gap and holds the new frame until the PMT is valid. The new frame then still
arrives before its PTS. Measured in `tb-mux`'s test (`a_pmt_switch_takes_effect_at_its_frame`):
the PMT goes two slots after the old frame's last packet, and is 26 to 32 ms ahead of the new
frame's first packet.

**The repetition period.** The switch instance is sent at once, outside the carousel's
period, and the next regular instance is one period (300 ms) after it, so the 400 ms limit
(§7.2) holds across the switch. A receiver that misses the switch instance (a lost packet)
learns the new PMT from that next instance, as it would learn any PMT change.

**current_next_indicator = 0 is not used.** H.222.0 allows a "next" PMT with
current_next_indicator 0 (§2.4.4.9), but nothing requires one. A PMT is always one section,
and A/65 §6.3.1 (p.31, under the VCT, the one ATSC table with a "next" form) says "For tables
small enough to fit into one section, use of 'next' tables is strongly discouraged". A "next"
copy would also not move the switch: the switch is still the current section's arrival.

**The T-STD.** The switch instance is one more section in Bsys and TBsys; the carousel sends
it only when the PMT PID's transport buffer and the program's Bsys admit it (§6.4). It is
sent ahead of the PAT and outside the tables' budget: one packet per change of a stream.

**How [built].** `tb_mux::Mux::pmt_at(program, stream, table)` ties a PMT (a
`tb_psip::build::Table`) to the next access unit pushed on any stream of the program (video
or an audio track). When that access unit is at the head of its queue and the one before it
has gone whole, the carousel sends the PMT at once (`Carousel::switch`). It bounds when the
PMT is valid: the slot's end, plus the time for TBsys to empty, plus the time for Bsys to
empty, with both models fed by the PAT and the PMT. The access unit waits until then. The
changes of one program's PMT take effect in the order given: a table set's PMT that arrives
while a switch waits is kept back until the switch is done (so the table thread's next set,
which already holds the new content, never goes early).

**Every version airs.** The table thread's stored versions step by one at each change, so
the version on air must step by one too, whatever the mux refuses or drops. So no switch is
ever dropped. An access unit carries a list of switches. A switch whose access unit is
refused waits for the next access unit pushed on its stream, and one whose access unit is
given up as late moves to the next access unit, ahead of that unit's own switch. Before
the access unit goes, its switches go one after the other, each once the one before it is
valid. While an earlier switch of the list is in force, none of the stream's bytes
arrive, so it describes no frame wrongly (`tb-mux` tests
`a_switch_whose_frame_is_refused_still_takes_its_version`,
`a_switch_on_a_dropped_frame_still_takes_its_version`: versions 0, 1, 2 and 0, 1, 2, 3).
A switch of one stream may be sent while a switch of another stream of the program waits
for its access unit, once that one has been sent whole: the versions still go out in order.

**Two tracks switching on one frame.** Two `auto` tracks of one program fed the same source
change mode on the same frame. Each stamps its own switch, so the versions are consecutive;
the second also describes the first track's new mode. The second PMT goes out once the first
has gone whole and its own track's old frame has ended, and it is valid only when Bsys has
drained both. Worst case: a PAT, the first PMT and the second PMT in Bsys together, 552 bytes,
55.2 ms at 80 kbit/s, plus about 4.5 ms in TBsys, counted from the first PMT. The first PMT
goes when the old frame ends, which is at least about 61 ms before the new frame's PTS (the
frame started 72 ms before it; a 2,560-byte frame takes about 10.5 ms). The new frame must then
arrive whole, up to about 10.5 ms more, before its PTS. So in the worst case, with the largest
frames and a PAT just ahead, the second track's frame does not fit. The mux then gives it up
as late (§6.6): that track loses one frame, 32 ms, counted in `late_audio_frames_total`. Its
switch moves to the next frame, so the PMT is still right and the version still steps by one.
Measured in `totalblonder`'s test `two_tracks_switching_on_one_frame_take_consecutive_versions`
(two 448 kbit/s tracks, 5.1, stereo, mono, 5.1): versions 1 to 8; the second track's frames
waited up to 18.2 ms for their PMT and still ended 21.5 ms before their PTS; nothing was
dropped. Three tracks switching together would add one more PMT, 18.4 ms more [unmeasured].
`tb_psip::build::OnAir` and `pmt_table` make the PMT of a
program's streams as on air, with the version the next table build would give it.
`tb-ts-verify` judges each audio frame against the PMT valid when the frame's first packet
arrives, by its own Bsys model (§11.2).

## 8. Encode and rate allocation
Each program has one video encoder and one audio encoder per track. Both run on the carrier's
output cadence (§5.2) and never see a gap or a timestamp jump, whatever the input does. This
section defines the encoder interface, the coding constraints, and how a carrier's bit rate
is divided between its programs.

### 8.1 Video encoder trait **[decided]**

All video encoders sit behind one trait. The mux and the statmux controller know only the
trait.

```rust
/// One coded picture, timestamps already on the carrier clock.
struct AccessUnit { data: Bytes, pts: Stc90k, dts: Stc90k, keyframe: bool, avg_qp: Option<f32> }

struct RateCap { max_bitrate: u32, vbv_bits: u32 }   // vbv_bits = max_bitrate · D

enum RateChange {
    /// Takes effect at a frame the encoder identifies; no keyframe is forced (libx264).
    Seamless,
    /// Takes effect at the next GOP boundary (mpeg2video reopen; NVENC, which forces an IDR).
    AtNextGop,
}

struct EncoderCaps {
    rate_change: RateChange,
    strict_vbv: bool,          // output never violates the configured buffer model
    fixed_gop: bool,           // keyframes exactly every N frames, closed GOP
    a53_captions: bool,        // writes caption side data into the bitstream
    interlaced: bool,
}

trait VideoEncoder: Send {
    fn caps(&self) -> EncoderCaps;
    /// Queue one frame. `frame.pts` is the output presentation time; captions ride as side data.
    fn submit(&mut self, frame: &VideoFrame) -> Result<(), EncodeError>;
    /// Next finished access unit, if any. Never blocks longer than `deadline`.
    fn poll(&mut self, deadline: Instant) -> Result<Option<AccessUnit>, EncodeError>;
    /// Request a new cap. Returns the PTS of the first frame coded under it, once known.
    fn set_rate(&mut self, cap: RateCap) -> Result<RateTicket, EncodeError>;
}
```

The four statmux requirements on any implementation **[decided]**: mid-stream rate change,
strict VBV/HRD compliance, a fixed IDR (keyframe) cadence, and caption side data. An encoder
that cannot change rate at all may still be used with a static cap; an encoder that violates
its buffer model may not be used.

| Implementation | Status | Rate change | Captions | Interlace | Source |
|---|---|---|---|---|---|
| `mpeg2video` (libav, CPU) | Reference, default codec **[decided]** | Close and reopen at a closed-GOP boundary with the tracked buffer fullness as `rc_initial_buffer_occupancy`; `bit_rate` is latched at init | Yes (`a53cc`) | Yes | software-survey §3.2, §5.1 |
| `libx264` (CPU) | **[built 2026-11-30]** in a sandboxed worker (`tb-encworker`), the server's `encode::x264` | `x264_encoder_reconfig` of the VBV in the worker (libav is not used); no IDR; an access unit reports the newest ticket at its submission | Yes (T.35 SEI) | Yes (MBAFF) | software-survey §3.2, §5.1 |
| NVENC H.264 (RTX 2000 Ada) | Later candidate | Each change forces an IDR, so only at GOP boundaries | Yes | No on Ada | software-survey §9.2 |
| Friend's CUDA MPEG-2 encoder | Later candidate, unseen [unknown] | Unknown | Unknown | Unknown | design-inputs "Facts from the owner" |

`ffmpeg-the-third` does not expose `rc_buffer_size`, `rc_min_rate` or
`rc_initial_buffer_occupancy`; they are written through the raw context pointer in one named
`unsafe` module (software-survey §3.3).

### 8.2 Video profiles

Common to both codecs **[proposed]**, each from the cited rule:

- Closed GOP of 0.5 s (30 frames at 59.94 fps, 15 at 29.97 fps), scene-cut keyframes
  disabled, with a sequence header (MPEG-2) or SPS/PPS (H.264) at every keyframe. There is no
  normative GOP rule for MPEG-2 on cable; 0.5 s is the informative suggestion and satisfies
  the ≤ 1 s rule for H.264 (standards-digest §5.1, §4.6).
- Constant buffer delay `D = vbv_bits / max_bitrate = 0.5 s` for every program, so the
  PCR-to-DTS offset is the same at every rate (software-survey §5.3 item 2).
- No filler: MPEG-2 has none, and x264 runs with `nal-hrd=vbr`. The mux pads with null packets
  (software-survey §5.1).
- Output frame rates are the 1000/1001 family by default (59.94, 29.97). Integer rates (60,
  30) are legal (standards-digest §5.1) and configurable per program; whether the TVs treat
  them equally is [unknown].

MPEG-2 (standards-digest §5.1): Main Profile at High Level; formats limited to the table in
that section (1920×1080 at up to 30 fps progressive or interlaced, 1280×720 at up to 60 fps,
704×480 and 640×480); `vbv_buffer_size_value` ≤ 488, that is 7,995,392 bits; `vbv_delay` ≤
0.5 s; color description signaled explicitly. With `D` = 0.5 s the buffer limit caps a
program at about 15.99 Mbit/s [I, from the two limits]. Encoder options start from the HD set
in software-survey §3.2 (`trellis`, `mbd=rd`, `intra_vlc`, `non_linear_quant`, `dc=10`), whose
quality is "adequate, not broadcast-grade" [K].

H.264 (standards-digest §4.6, §5.2): High Profile, Level 4.0 (4.2 for 1080p60); access unit
delimiter in every AU; SPS and PPS in-band at every keyframe; VUI with timing information;
at most 30 Mbit/s. The TS packet that starts a keyframe's PES sets `random_access_indicator`,
and the packet with its first slice sets `elementary_stream_priority_indicator`.

**[built 2026-11-30]** What the server's H.264 programs are (`codec = "h264"`,
`crates/totalblonder/src/encode/x264.rs`):

- The four formats of the server, at the lowest level SCTE 128-1 Tables 9A-9C give: 4.0 for
  1080i, 1080p29.97 and 720p59.94, 3.0 for 480i. MBAFF, top field first, for the interlaced
  ones. The PMT's `AVC_video_descriptor` says High at the highest level of the program's
  ladder (a stream may use a lower one, H.222.0 §2.6.65).
- High profile with every preset (SCTE 128-1 Table 6 allows `profile_idc` 100 or 77 on cable,
  not Baseline's 66; the server signals and buffers 100). x264 says in its SPS the lowest
  profile whose tools are on, and `ultrafast` turns all of High's and Main's off: it wrote
  Constrained Baseline at progressive formats and Main at interlaced ones, which the parent
  refused, so the worker restarted in a loop and the program had no video. The worker turns
  the 8x8 transform on for every preset (the slower ones have it already), and the SPS then
  says High (`tb-encworker/tests/presets.rs`: each preset on each row of Tables 9A-9C).
- An IDR picture every half second (the MPEG-2 GOP), at the program's GOP phase (SPEC §8.4),
  closed, no scene cuts. `D` = 0.5 s; no NAL HRD (x264 cannot change the buffer of a stream
  that signals one, and the statmux must), so the T-STD is the leak method (H.222.0
  §2.14.3.1) and the mux keeps MBn (`tb_mux::VideoTstd::h264`). The ceiling is within the
  level's rate and what MBn drains: 11.49 Mbit/s at 480i, 23.24 at 1080 and 720p.
- The encoder's delay is bounded by what `Δ` leaves (§5.2): `Δ − D − 0.1 s − 4` frame periods,
  in whole frames (11 frames at 29.97 Hz, 26 at 59.94 with `Δ` = 1.1 s). x264 cuts its
  lookahead to it; a thread count it cannot fit is refused at load. In film mode the bound
  is counted in the longest pictures (three fields, or three frame periods at 720p), the two
  reordered pictures are that long, and the hub takes two frame periods more to decide a
  picture: with `Δ` = 1.1 s that leaves 5 pictures at 1080i and 6 at 720p, enough for one
  frame thread; two need `Δ` of about 1.3 s.
- Captions, AFD and bar data go in `user_data_registered_itu_t_t35` SEI messages (SCTE 128-1
  Tables 12-18) on every picture. x264's version string (a `user_data_unregistered` SEI in a
  worker's first IDR) is dropped: it put the first slice past the second packet.
- The last access unit of a stream (the end of a run, a step-down) ends with `end_of_seq`.
- **[built 2026-11-30]** Film mode (§7.6 of ARCHITECTURE) works as for MPEG-2: the hub
  decides each picture and how long it is shown, and the picture says so in its
  `pic_struct` (H.264 Table D-1). On 1080i and 480i a film frame is shown for three fields
  (5, top-bottom-top; 6, bottom-top-bottom) or two (3, 4), and the first field of each
  picture follows the last field of the one before (H.264 §D.2.3). On 720p a frame is shown
  for one, two or three frame periods (0, 7 frame doubling, 8 frame tripling). At 1080p29.97
  film mode makes one-period pictures, as for MPEG-2.
  - SCTE 128-1 asks for `pic_struct_present_flag` 1 and a picture timing SEI in every access
    unit "for bitstreams that carry the picture structure information (such as film mode)"
    (§7.2.1.4), and `fixed_frame_rate_flag` 1 (Table 7). Frame doubling and tripling need
    `fixed_frame_rate_flag` 1 (H.264 Table D-1). With it, consecutive pictures are output
    `DeltaTfiDivisor` clock ticks apart (H.264 §E.2.1, Table E-6): 2, 3, 4 or 6 at
    `time_scale` = 2 × the frame rate (SCTE 128-1 Table 11). The PTS of each picture is the
    time of its first field; a picture never starts before the one before has been shown.
  - The order of a frame's two field order counts must agree with its `pic_struct`: top
    first (3, 5) needs TopFieldOrderCnt ≤ BottomFieldOrderCnt, bottom first (4, 6) the
    other way (Table D-1). x264 orders them by its `b_tff` alone, so in an interlaced film
    session every picture carries its own x264 parameters with `b_tff` set to its first
    field.
  - The DTS is still the PTS of the picture R places earlier, so its steps are two or three
    fields. x264's VBV drains each picture for its own display time; its removal times can
    differ from the DTS by up to R fields (it counts coded order), which the buffer tests
    check at the DTS. For the same reason film mode with the NAL HRD is refused: x264's
    `cpb_removal_delay` and `dpb_output_delay` would contradict the PES time stamps.
  - IDR pictures stay on the time grid: the first picture that starts at or after each
    half-second point, so up to two fields (two frame periods at 720p) late.
  - Captions carry the `cc_count` of each picture's display time (`tb_timeline::captions`), as
    on the MPEG-2 path. The statmux divides by display time (`Coded::units`).
  - Video between films (interlaced fields, a woven picture at a cut) is coded as ordinary
    two-field pictures in the same session.

The producer delivers 1920×1080 at 30 fps progressive.
MPEG-2 allows 1080p at 29.97 or 30 fps, so no interlacing is needed for it (standards-digest
§5.1).

### 8.3 Audio **[decided]**

- **None set: the input's audio [built 2026-12-08].** A program whose `audio` no level sets
  (program, carrier, `[defaults]`) has one track, `layout = "auto"` (§second audio: the
  input's main stream, the coding mode following its channels), in English by default; a
  list set empty (`audio = []`) is a program without sound. Until then a program none set
  went out with video only and nothing said so (the end-to-end walkthrough of 2026-12-08:
  six programs made without audio, all silent). `--check --explain` lists the default with
  why. On bagel: a program with no audio, fed 5.1 AAC over RTMP, sends 5.1 AC-3.
- **The tracks follow the input's streams [built 2026-12-08]**, as captions follow theirs
  (`captions.from = "auto"`). A program with no `audio` set (`ProgramPlan::audio_follows`)
  has one track per audio stream of its live input, at most three, each `layout = "auto"`
  in its stream's language (English when it has none or one that is no ISO 639-2 code), the
  first the input's main audio, the others its stream at their place (`input_track`), on the
  program's PIDs +4 to +6 (`config::follow_audio`). The decoder says each input's audio
  streams as the input announces them (`live::AudioSeen`; an MPEG-TS input announces again
  at a new PMT version, `tb_tsin`); the reload transaction's follower
  (`Reloader::follow_audio`, every 100 ms on the main thread) compares them with the
  program's tracks once they have held for 2 s, and changes the tracks on air as a reload
  does (`reload::plan::audio_only`, `apply_audio`: each track added, coded anew or taken off
  at its frame, its PMT, MGT and CVCT with it, each state between legal), then the plan that
  runs and the table thread's lineups take them. Not while a reload is in flight or a change
  of the program's tracks is on its way; not while the program is off its live input (it
  keeps what its live input gave it, so a failover does not change its tables); not on a
  PID taken off within `PID_GUARD_S`; not for a program that passes its input through.
  Rate: without the statmux, a track more only within the carrier's `left` (the budget
  counts each following program's one track); with it, from the carrier's flexible audio
  budget once the statmux has made room. A carrier without room carries fewer: as many of
  the input's streams as fit, in its order (`Reloader::follow_fits`), and the program says
  what it leaves out and why, a warning once and a minor alarm while it lasts
  (`Status::audio_left_out`, `audio:<service>`). Until 2026-12-08 the change was refused
  whole at debug level on each look, with nothing said
  (`reload::in_place::a_following_program_carries_what_fits_and_says_what_it_leaves_out`). A reload of the files carries a program's tracks
  from its input (`reload::carry_follow`, the same program on the same live input), so it
  does not take them back to the file's one. Whether a program follows changes in place
  (`ProgramChange::follows`): until 2026-12-08 removing the `audio` that gave a program the
  same one track it then had by default was `unchanged`, the plan that runs kept the old
  setting, and the program did not follow (found on nixark when its `[defaults] audio` was
  removed; `reload::plan::tests::audio_follows_changes_in_place`). Tested: `config::tests::audio_follows_the_input_when_none_is_set`,
  `reload::in_place::a_reload_keeps_the_tracks_a_program_s_input_gave_it`; on bagel, a UDP
  input fed MPEG-TS with English, then English and Spanish, then English: the program's
  tracks on the wire one, two (eng, spa), one, each change logged; a 75 s raw capture across
  three changes, `tb-ts-verify` S1 to S4 all 0. Not done: a program's tracks stay as they
  are when its input has no audio at all; a stream's language changing within the same set
  is a change of that track (coded anew); a standby input's streams are not followed.

- Codec: AC-3, 48 kHz, 192 kbit/s stereo or 384 kbit/s 5.1 for main tracks, at most
  448 kbit/s (software-survey §3.2; standards-digest §5.3). **[changed 2026-11-26]** The
  encoder is our own pure-Rust `tb-ac3`, not libav's (the owner does not trust FFmpeg's).
  Its dialnorm defaults to 24, so the libav
  default of −31 below no longer applies.
- **[built 2026-11-30]** A track may be E-AC-3 instead (`codec = "eac3"`; AC-3 stays the
  default): A/52 Annex E, one independent substream 0 of six blocks, 48 kHz, bsid 16
  (A/53-6 §5.1, §7.1.5), from the same `tb-ac3` encoder. Its rate is any whole kbit/s from 32
  to 640. A/53-6 §5.1 allows up to 3,024 kbit/s and one substream can say 1,024; 640 is the
  largest AC-3 rate, so no E-AC-3 frame is longer than the longest AC-3 frame at 48 kHz
  (2,560 bytes), and the encoder uses no Annex E coding tool that would make more rate worth
  its cost to video (`totalblonder::config::EAC3_MAX_KBPS`). Everything else is the same for
  both codecs: the pipeline, the budget, the statmux, the metrics. The mux uses the E-AC-3
  main buffer, 12,896 bytes (A/52 §G3.6.1).
- **Risks of E-AC-3 on this plant [unmeasured].** The modulator's FPGA parses audio PES and
  AC-3 frame sync even in pass-through mode (the 420A firmware notes in `docs/notes/research.md`
  item V1_0_13; the PES-header error monitor in `docs/notes/firmware.md`). E-AC-3 has the same
  sync word with bsid 16; what the FPGA does with such frames has not been measured. Most
  clear-QAM TVs are required to decode only AC-3. On service_type 0x02 a program with audio
  shall have an AC-3 complete main service (A/53-3 §5.1.3.1; §7.3), so the server refuses a
  program whose every track is E-AC-3 there; on a parameterized service (§7.9) it is allowed,
  and TVs without E-AC-3 play no sound (`tb-ts-verify` rule `PMT-AUDIO-AC3-CM`, S3 on 0x02
  and 0x03).
- Loudness: every input is normalized to −24 LKFS, with a true-peak limit of −2 dBTP, and
  every track carries `dialnorm` −24, including silence (standards-digest §5.4).
  **[changed 2026-11-30]** AC-3 and E-AC-3 inputs are decoded without their dynamic range
  control words (libavcodec's `drc_scale` 0; its default applies them): the decoded sound is
  the coded content at the loudness its dialnorm states (A/53-5 §5.5), which is what a
  passed track's dialnorm is measured against (§9.4) and what the normalizer measures. The libav
  default of −31 must be overridden (software-survey §3.2). **[proposed]** For live input the
  normalizer is a slow gain driven by an `ebur128` measurement, not one-pass `loudnorm`, which
  adds up to 3 s of latency [K] (software-survey §3.2).
- The audio encoder runs on the sample clock at all times, encoding silence when there is no
  input. A pre-encoded silent frame of each of a track's coding modes, in its codec, is kept
  for the case where the encoder itself has failed (§6.6; software-survey §1) **[built]**: the
  frame is sent in place of the failed one and counted (`audio_encode_failed_total`).
- Up to three audio streams per program (manual §4.2). All tracks of a program are encoded
  frame-synchronously with identical PTS (standards-digest §4.3).
- **[built]** Each track takes one of the live input's audio streams: `input_track = N` if
  set, else the stream in the track's language, else (main track) the first left, else an
  unlabeled one in order, else the main track's stream (`totalblonder::audio_routes`). Only
  the streams a track takes are decoded; one stream may feed several tracks, each downmixed
  to its own layout. Layouts: mono (1/0), stereo (2/0), 5.1 (3/2 + LFE), or `auto`: the
  coding mode follows the source on air (mono, stereo, or 5.1 for anything wider; the slate is
  stereo), at one constant rate, with the AC-3 descriptor's `num_channels` = '1101', "at most
  6 channels" (A/52 Table A4.5). All three modes are encoded every frame from the 5.1 bed
  (the narrower ones by the A/52 downmix) so a change has no gap; the one matching the
  source is sent.
- **[built 2026-11-30]** An E-AC-3 `auto` track codes its source's channels too: 1/0, 2/0 or
  3/2 + LFE, as an AC-3 one does. Its descriptor cannot say "at most": `number_of_channels`
  has no such form (A/52 Table G.3), and it must match independent substream 0 (A/53-3
  §5.8.1.3). So the PMT changes with the frame where the mode changes, by the rule of §7.8:
  the new PMT goes after the last frame of the old mode and is valid (out of Bsys) before the
  first byte of the first frame of the new one, with the next version. The audio thread
  decides the mode of each frame, so it stamps the PMT and ties it to that frame
  (`totalblonder::on_air`); the table thread's builds describe the same state, from the same
  versions, under the same lock. The EIT keeps the descriptor of the widest mode, "more than
  two channels": A/65 §6.9.1.2 asks for the E-AC-3 descriptor of the audio "planned for or
  present as an element of the event", and a source may change its layout during an event;
  a guide that changed with every switch would also churn the EIT and MGT versions. The CVCT's
  service location descriptor names stream_type, PID and language only (A/65 §6.9.5), so it
  does not change. Until 2026-11-30 the track coded every mode in 3/2 + LFE (a stereo
  source with silent center, surrounds and LFE): its stereo mode lost about 1.5 coarse SNR
  steps and its mono mode about 2 against 2/0 and 1/0 at the same rate, and a mono source
  came out 1.5 dB lower on a stereo TV. The rates, the statmux and the give-back are those of
  an AC-3 `auto` track (§8.5).
- **[built 2026-11-30] 7.1** (`layout = "7.1"`, E-AC-3 only, on a parameterized service
  only, §7.9). Each access unit is independent substream 0 in 3/2 + LFE carrying the 5.1
  downmix (`Ls' = 0.707·(Ls + Lrs)`, the same as `tb_audio`'s 7.1 → 5.1) and dependent
  substream 0 with Ls, Rs, Lrs, Rrs (A/53-6 §7.2.8.4, §10; `tb_ac3::Eac3SevenOneConfig`),
  both in one PES (A/52 §G3.3). The rate is for both: 64 to 1,152 kbit/s, split 5/9 to the
  core; at 1,152 the core is 640, so no syncframe is longer than the longest the modulator
  was seen to carry, as for 5.1 (`EAC3_SEVEN_ONE_MAX_KBPS`). The budget is that of an access
  unit of `kbps` × 4 bytes, the same formula as one frame. The descriptor's
  number_of_channels is `101` (`eac3_program_descriptor_fields` with 8 channels). The
  pipeline runs at 7.1; the decoder worker keeps a 7.1 source at 7.1 for such a track
  (`AudioLayout::SourceWide`: L C R Ls Rs Lrs Rrs LFE, the side pair as Ls/Rs, the back pair
  as Lrs/Rrs). **No upmix:** a 5.1 or stereo source on a fixed 7.1 track keeps its layout
  inside 7.1, the rears silent (the mixer puts a lone surround pair in Ls/Rs); the silent
  rears cost few bits. The limiter holds the 5.1 downmix below −2 dBTP as well as the eight
  channels (`tb_audio::limiter::Limiter::with_sums`): correlated Ls and Lrs near full scale
  sum to +3 dB in the core and would clip at the encoder's input. Its silent access unit (two
  frames) is pre-encoded like any mode's.
- **7.1 `auto`.** An E-AC-3 `auto` track on a parameterized service has four modes: 1/0, 2/0,
  3/2 + LFE and 7.1 (sources of seven channels or more), at most 96, 192 and 640 kbit/s and
  the ceiling. The pipeline runs at 7.1 and the 5.1 mode codes the mixer's 7.1 → 5.1, the
  same mix as the 7.1 core. The PMT switches at the access unit as for the other modes
  (§7.8); a passed access unit's mode is read from its substreams (`TrackSwitch::mode_of`).
  The statmux gives back the difference to the ceiling per mode as before. An AC-3 `auto`
  track stays at most 5.1 everywhere.
- **AC-3 `auto` keeps "at most 6 channels".** A/52 Table A4.5 defines the "at most" form
  (MSB 1) and A/53-3 §5.8.1.1 allows `num_channels` 1 to 13, so its descriptor is true of every
  frame and its PMT does not change. A receiver may restart its audio on a new PMT version,
  so a change that is not needed is not made.
- **Receivers [unmeasured].** Some receivers restart their audio decoder when the PMT
  changes; a mode change already changes the decoder's output channels. How the TVs on the
  plant handle a PMT version change mid-program has not been tested.

### 8.4 Statmux control loop

Statistical multiplexing here means dividing one carrier's fixed video pool (§6.5) between
its programs according to how hard each is to encode at the moment. No open-source statmux
exists to reuse (software-survey §5.2). **[decided]** The controller is ours; milestones
start with static caps and add the controller later (software-survey §5.3 item 7).


One controller per carrier, a pure function run on a fixed tick.

| Aspect | Design | Source |
|---|---|---|
| Cadence | Once per GOP period (0.5 s). **[proposed]** Programs' keyframes are staggered across the GOP period so their I-frames do not coincide | software-survey §5.3 item 3 |
| Inputs per program | Bits and average quantizer of each AU of the last GOP (`AV_PKT_DATA_QUALITY_STATS`), the configured weight `w`, floor `Rmin` and ceiling `Rmax`, and whether the program is showing the slate | software-survey §5.1 |
| Complexity | `C` = exponentially weighted mean of (bits × average quantizer) per GOP. Encoders do not expose look-ahead costs through libav | software-survey §5.1, §5.3 item 3 |
| Allocation | `R_i = Rmin_i + (pool − ΣRmin) · w_i·C_i^α / Σ w_j·C_j^α`, α between 0.7 and 1 | software-survey §5.3 item 3 |
| Limits | Clamp to `[Rmin_i, Rmax_i]`; change at most 15–20 % per tick; ignore changes below a hysteresis threshold | software-survey §5.3 item 3 |
| Slate | A program on its slate is pinned to `Rmin` **[proposed]** | — |
| Invariant | The sum of mux delivery rates `Σ r_p` never exceeds the pool | software-survey §5.3 item 4 |

`Rmax` for an MPEG-2 program is at most 15.99 Mbit/s with `D` = 0.5 s (§8.2).

The allocation is computed in floating point and only proposes. The rates and their order
are kept by a core of whole numbers (`tb-statmux` `core.rs`, checked by Verus), which holds
every bound of this section around whatever is proposed: the limits, the pool, the starting
rates too **[fixed 2026-12-02]** (above 2^53 bit/s the proposed starting shares summed to
more than the pool), and limits of any size are refused or taken, never added up past 64
bits.

The quantizer in `C` is on the scale of MPEG-2's quantiser_scale (the step value, 1–112),
which the MPEG-2 encoder reports. An H.264 encoder's mean QP is mapped onto it with
`quantiser_scale ≈ 2^((QP − 12) / 6)` (`tb_statmux::h264_qp_to_quantiser_scale`). This is an
estimate from the transcoding literature [I], used so that mixed-codec carriers allocate by
about equal quality.

**Inelastic programs [built 2026-11-30].** A program whose input passes through (§9.4) has
no encoder to command: it needs a fixed rate (`Controller::set_inelastic`) and takes no part
in the allocation. A rising need is funded by lowering the elastic programs (no hysteresis)
before any is raised, and the program's mux rate is raised only when the whole difference is
free (`Controller::granted`); a falling need is released at a time the caller gives, when the
access units that needed it have left the mux. `Controller::set_elastic` puts the program back
on its encoder. The server's use:

- The need is the largest claim (`tb_passthrough::VideoGate::claim_at`) of what the gate has
  released and not yet delivered. The hub raises it as soon as a group is released, seconds
  before the group's access units may enter the mux, so funding (which waits for the lowered
  encoders' tickets and one `D`) is done in time.
- Into passthrough: inelastic at the plan, the encoder's rate kept until its last access unit
  has left the mux; back: elastic again, the passed stream's rate kept until its last DTS.
- An access unit that needs more than is granted waits at the hub, and is handed when its
  delivery must begin; both are counted (`passthrough_grant_waits_total`,
  `passthrough_grant_late_total`).
- `tb_statmux::check_worst_case` is run at load: the floors of the programs that stay elastic
  and the `max_kbps` of those that may pass fit the smallest pool (every `auto` audio track at
  its ceiling). An `auto` track that may pass holds its ceiling (no give-back, §8.5): what its
  input sends is not known before it is verified. The pool arithmetic is in one place
  (`config::pool_es`).
- Without the statmux a program's mux rate is its ceiling, which covers every claim (a claim is
  at most `max_kbps`).

### 8.5 Lower before raise **[decided]**

A rate change has two halves, the encoder's cap and the mux's delivery rate `r_p`, and their
order differs by direction (software-survey §5.3 item 4):

- **Decrease.** Lower the encoder's cap first. Lower `r_p` only after the change has taken
  effect in the encoder *and* one buffer delay `D` has passed, because AUs coded under the old
  cap are still in the queue and need the old rate.
  A decrease ends in one of two ways **[fixed 2026-12-02]**: with that evidence, or taken
  back. When the encoder was not given the lower cap (it refused: an H.264 session that
  signals the HRD has a fixed rate, a worker may be gone; or the program has no session
  yet), the server says so (`Controller::refused`) and the controller counts the encoder at
  the cap it had; `r_p` does not move, and the next tick decides again. Until this fix the
  server logged the refusal and reported nothing: the decrease waited for a ticket that never
  came, and the allocation, which leaves a program with a change in progress alone, never
  moved the program again (`tb-statmux` test
  `a_lowering_the_encoder_refuses_does_not_hold_the_program_for_good`). No time bound ends a
  decrease: the controller cannot tell a lost ticket from a slow encoder, and the server
  answers every encoder command with a ticket or a refusal in the same call
  (`video::run_commands`).
- **Increase.** Raise `r_p` first, then the encoder's cap.
- **Funding.** An increase may use only rate released by decreases that have completed. In
  between, the released rate is sent as nulls.
- **A new stream** (a step, a raster change, a reload's switch: `Controller::restart`) takes
  the mux's rate with its first access unit, a second or more after the switch was decided.
  It takes the grant of the time its first access unit is queued (the hub reads the
  controller's mux rate then), and a grant made while that access unit waits in the mux's
  queue replaces it there (`tb_mux::Mux::set_video_rate`) **[fixed 2026-12-01]**. Until then
  it carried the rate of the decision: a raise the statmux made meanwhile (the encoder already
  at the raised rate) was undone when the new stream started, and the mux delivered below the
  encoder's rate until the next grant. On the plant the program was raised to its 8 Mbit/s
  ceiling within a tick of a raster switch and stayed at 7.47 Mbit/s in the mux (its ceiling
  allowed no further grant); with the switch fill's full-size pictures (GUIDE §13) 14 pictures
  were dropped as late about two seconds later (the first late one a 67 kB P picture).
  Offline (`tests/reload.rs` `a_switch_drops_no_picture_as_late`, a 10 % ceiling raise by
  reload with the statmux): 28 pictures dropped before, none after; `tb-mux` test
  `a_rate_set_while_a_new_stream_waits_is_kept`.
- **The old stream's rate** is held until its last access unit has left the mux
  **[fixed 2026-12-02]**. When the new stream starts below what the mux delivers for the
  program (a step to a format with a lower ceiling), `Controller::restart` takes the time the
  old stream's last access unit that needs the rate has left the mux (`release_at`: the hub
  gives the old stream's last DTS; what follows of the old stream is the fill's repeats, a few
  hundred bytes each) and keeps the mux rate until then as a pending release, as
  `set_inelastic`, `set_elastic` and `remove_program` do. The difference goes back to the pool
  at that time, with a `Mux` command, and until then the allocation leaves the program
  alone. Until this fix the controller counted the new rate from the decision and handed the
  difference out at the next tick, while the mux still delivered the old stream at the old
  rate, so the mux was asked for more than the pool until the new stream started (`tb-statmux`
  test `a_restart_under_a_lower_ceiling_frees_nothing_before_the_new_stream`). A step that is
  refused (the new session does not open) is taken back by a second `restart` with the old
  limits, which returns the rate the mux kept: the old encoder goes on at it and nothing is
  lowered (`a_refused_step_lowers_the_mux_only_on_the_encoders_evidence`).
- **A rate the carrier does not take** (its queue is full: its thread is behind, and access
  units are being dropped too) is owed **[fixed 2026-12-02]**: the hub gives it again at
  every pass until it is taken, the newest of a program in place of an older one, and gives
  the program's encoder no new rate meanwhile (the command is answered as refused), so a
  raise does not reach the encoder before the mux. Until this fix the hub logged the rate
  and dropped it, and the controller counted a rate the mux did not have until the program's
  next command. What is left: a decrease that is owed leaves the mux above what the
  controller counts until the carrier takes it. The bookkeeping has a test
  (`video::owed_tests`); the hub with a full queue has none.
- **A refusal** by the controller leaves it as it was, and the hub does not start a stream
  the controller does not count **[fixed 2026-12-02]**. `restart` refused (the new floor does
  not fit the pool, or the smaller one on its way): the step is not made, as when the new
  session cannot be opened (a reload's switch is tried again in a second, a raster is not
  tried again until the input's shape changes, the governor decides again). `set_elastic`
  refused when a program comes back from passthrough: its encoder starts at no more than
  the mux delivers for it. Until this fix the new stream of a refused step started at its
  floor while the controller went on commanding the old stream's limits, and an encoder back
  from passthrough started at its ceiling. No test pins this: the carrier's budget keeps the
  floors of a configuration within the smallest pool (§6.5), so a refusal inside the hub was
  not produced; the handling is by reading.

**Audio that follows its source [built].** An `auto` audio track (§8.3) codes mono at most
96, stereo at most 192 and 5.1 at its `kbps` (the descriptor's `bit_rate_code` says "at most
`kbps`", MSB 1, A/53-3 §5.8.1.1), and with the statmux on, what it leaves of its ceiling is
part of the video pool. The carrier's budget still holds every track at its ceiling, so the
worst case always fits. The same order holds across audio and video: a track that needs a
wider mode says so and keeps its current one until the statmux has *reached* a pool smaller
by the difference (`tb_statmux::Controller::request_pool`: the decreases it needs are made at
the next tick without hysteresis, and the pool shrinks only once the mux rates fit under
it), and only then is it granted. A track that drops to a narrower mode does so at once and
gives the rate back one second later, when its frames at the old rate have left the mux.
While a smaller pool is on its way it is the pool every floor and need is checked against,
in every call that takes one (`set_limits`, `set_inelastic`, `set_elastic`, `add_program`,
`restart`): a floor that fits only the pool as it still is would keep the smaller one from
ever being reached, and the track would wait for good. `restart` and `set_elastic` checked
against the pool as it was until 2026-12-02 **[fixed]** (`tb-statmux` tests
`a_floor_accepted_while_the_pool_shrinks_fits_the_smaller_pool`,
`a_floor_accepted_by_set_elastic_while_the_pool_shrinks_is_reached`); a step or a return from
passthrough whose floor does not fit the smaller pool is now refused.
Checked on nixark (2026-11-28) with three live 720p programs filling the pool: a program
gave up about 370 kbit/s before each grant, the track's frames were 1536 bytes in 5.1 and 768
in stereo, and the self-check found nothing. An E-AC-3 `auto` track takes the same path: its
modes' rates are the same, and the transport rate of a mode is computed the same way for
both codecs (§6.2).

### 8.6 Encoder lag

"Has taken effect" is measured, not assumed (software-survey §11 item 3). `set_rate` returns a
ticket; the encoder wrapper resolves it to the PTS of the first frame coded under the new cap:

- libx264: the change applies to "whichever frame is encoded next", about look-ahead plus
  thread delay after the frame being submitted (software-survey §5.1). The wrapper resolves
  the ticket conservatively to the frame submitted at the time of the call; the decrease is
  complete when that frame's AU has left the encoder plus `D`. **[built]** Each access unit
  carries the newest ticket at its submission (`tb-encoder-client`); the encoder's wrapper in
  the server (`encode::x264`) reports the ticket of the last rate change with the first access
  unit whose ticket is that one or newer.
- mpeg2video: the encoder is closed and reopened at the next closed-GOP boundary with
  `rc_initial_buffer_occupancy` set from the wrapper's own model of buffer fullness, so the
  buffer model is continuous across the reopen (software-survey §5.1, §11 item 2). The ticket
  resolves to the first frame of the new GOP. This is the riskiest part of the statmux and
  has its own milestone. Whether a small libav patch that re-reads `bit_rate` is preferable
  is open (software-survey §12 item 4).
  **Correction (2026-11-25):** a reopened encoder that writes a different `bit_rate` in its
  sequence header violates H.262 §6.1.1.6, which requires repeated sequence headers to be
  identical apart from quantizer matrices. The legal
  mechanism is one continuous sequence whose header declares the program's ceiling rate, with
  `vbv_delay` 0xFFFF in every picture (variable-rate semantics), while the mux varies delivery
  below the ceiling. For libav `mpeg2video` this means keeping `rc_max_rate` fixed at the
  ceiling across reopens (or ending the sequence with `-seq_end 1`, which is legal but risky
  at junctions). The CUDA encoder spike implements the continuous-sequence method and states
  what the mux must guarantee in return (`tb_m2v_rate::vbv`).
- NVENC: as mpeg2video in timing, because each change forces an IDR (software-survey §9.2).

**What the controller takes as evidence [settled 2026-12-02].** The controller is told each
ticket with the rate the encoder was given for it (`Controller::ticket(program, bps,
ticket)`), and a decrease takes a ticket only if that rate is the decrease's. It completes on
the first access unit reported with exactly that ticket (`Controller::access_unit`), not
with a newer one: a newer ticket is of a rate the controller did not command, which may be
higher, and an access unit coded under it does not show that the encoder is under the
decrease's cap. "That ticket or newer" is resolved one level down, by the encoder's wrapper,
which knows the order of its own tickets (the bullet for libx264 above; our MPEG-2 encoder
gives each ticket to the first picture it applies to). Until this was settled the sentence
above read as if the controller compared, and the controller took any ticket for a waiting
decrease: the ticket of the rate a joining program's encoder starts at (its grant, set by the
hub, not a command) completed a decrease made while the program waited for its start, and
the mux delivered below the encoder's rate (`tb-statmux` test
`a_program_joining_is_delivered_at_the_rate_its_encoder_was_given`). The hub now starts a
joining encoder at the rate the controller has for it.

## 9. Ingest and fallback
Ingest turns a producer's connection into decoded frames and samples with the producer's
timestamps. The timeline mapper (§5.3) places them on the output clock, and the fallback
chain decides, frame by frame, what each program's encoders are fed.

### 9.1 RTMP push **[decided]**

The first ingest path accepts the producer's RTMP push (design-inputs "Feature candidates"). Holding the connection also keeps the producer awake,
because a connected RTMP sink counts as demand there.

- Implementation: **superseded (2026-11-26)**: the RTMP server is our own sans-io `tb-rtmp`,
  so libav never faces the network; only codecs go to the sandboxed decoder
  (`docs/SERVER.md` §5). Originally: libav's `rtmp` protocol with `listen=1`, through
  `ffmpeg-the-third`, one listener per configured input, reopened after every disconnect
  (software-survey §1). libav
  accepts one publisher per open (software-survey §11 item 9), which matches one producer
  instance per input. The fallback, if several publishers must share a port or connection-level
  control is needed, is the `rml_rtmp` crate (software-survey §1, §4.2).
- Each accepted connection is a new mapper session (§5.3). The producer starts every connection at
  a keyframe with timestamps from zero and reconnects on its own with backoff.
- After a wake, the producer's real content returns about 15 s later. The fallback chain (§9.5) covers that interval.
- **One listener for every RTMP input [built 2026-12-08]** (`ingest::run_rtmp`, `[listen]
  rtmp`, §13.5.1). It starts with the first RTMP input and stops (its port closed) with the
  last: each input's thread puts it on the listener (`ingest::Registered`) as a route by its
  application and stream key, and takes it off when it stops. `connect` is accepted for an
  application some input has, `publish` for the application and key of one; the publisher
  feeds that input only, and a new publisher of the same input replaces the one before. An
  input that stops (a reload, the server's stop) ends its open session with
  `End(Local("input stopped"))` and its publisher's connection is closed on the listener's
  next turn (at most 50 ms); the other inputs' publishers go on. The stream key is the access
  control (`[input_secrets]`); two inputs with the same application and key are refused at
  load. Tested by `ingest::tests::one_rtmp_listener_serves_every_input_by_its_key`, and the
  listener's limits by the RTMP tests before it. Until 2026-12-08 each RTMP input had its own
  listener on its own `bind`, so each needed its own firewall port.
- **SRT likewise** (`ingest::run_srt`, `[listen] srt`): one listener (`srt-tokio`'s
  multiplexed listener) for every SRT input; a caller's stream id names the input, and the
  caller is accepted with that input's passphrase (AES-128) or none; a caller with no stream
  id, or one no running input has, is refused (`Notfound`). Each input has one caller at a
  time, a new one replacing it (its session finished first). The listener's latency is every
  SRT input's (`[input] srt_buffer_ms`): srt-tokio sets it on the listener, not per caller,
  and SRT takes the larger of the two ends'. Tested by
  `ingest::tests::one_srt_listener_serves_every_input_by_its_stream_id` (an encrypted input
  and an open one on one port, an unknown stream id and a missing passphrase refused, a
  caller replaced, an input stopped with the other going on). On bagel (2026-12-08, the
  RX 7900 XTX): two RTMP inputs on `127.0.0.1:19350`, each fed by its own ffmpeg (keys `k1`,
  `k2`), both programs live from their own input; an SRT input added by a JSON Patch, fed by
  ffmpeg's libsrt as a caller with `streamid=s1`, its program live; a caller with
  `streamid=nope` refused with SRT's 404.

### 9.2 LL-HLS pull **[built 2026-11-28]**

`[[input.hls]]` with a `url` (multivariant or media playlist; `max_variant_kbps` caps the
variant taken). Built as the other inputs are: the playlist parser (with `EXT-X-PART`,
`EXT-X-PRELOAD-HINT`, `EXT-X-SERVER-CONTROL`, `EXT-X-PART-INF`), a fragmented-MP4 demuxer and
the fetch planner are pure Rust in `tb-hls`; MPEG-TS segments go through `tb-tsin`; the HTTP
client is `reqwest` (blocking, rustls on ring) in `totalblonder::hls_input`; decoding stays in
the worker. (The earlier plan, fMP4 into libav through a custom AVIO context, would have put
container parsing in the server's libav, which the isolation rule excludes.) The planner
starts `PART-HOLD-BACK` before the live edge at an independent part, fetches part after part,
takes the preload hint when it is the next part, otherwise makes a blocking reload for it,
and falls back to whole segments when the parts are gone. The variant with the highest
bandwidth is taken with every audio rendition of its group; each rendition's `LANGUAGE`
labels its audio, so a program's second audio track takes it. Packets are paced by their time
stamps. A discontinuity, an ended playlist or a failure ends the session; the input starts
again after two seconds. Checked on nixark against a simulated live LL-HLS origin (0.5 s parts,
blocking reloads, preload hints, a separate Spanish rendition): picture and both languages
continuous; and against ffmpeg's ordinary live HLS, TS and fMP4 segments.

**Scheduled VOD [built 2026-11-28].** A VOD playlist whose segments carry
`EXT-X-PROGRAM-DATE-TIME` (a generated channel, "everything that ever aired") runs on its
schedule: the input plays the segment airing now, fetches each at most 8 s before its air
time, reads the playlist again every minute (keeping the position by air time) and past its
end waits for more. Packets are restamped onto the air-time clock (anchored at the first
segment and after each discontinuity), so episodes follow each other without a timeline
session break; packets already past are dropped and video then waits for a key frame. The
variant playlist's `EXT-X-DATERANGE`s of `CLASS="totalblonder.program"` with an `X-TITLE` (and
`X-DESCRIPTION`, `X-RATING`) become the guide (`X-` attributes are HLS's client-defined
namespace and the class says whose they are; ranges of other classes, such as a third-party
stream's ad breaks, are not read for the guide) of every service airing the input, at most one event per start minute (event
ids come from the minute: the longer of two stays). Bumpers and promos stay out: a range marked
`X-GUIDE="NO"` or shorter than a minute is skipped, and the event before a gap of up to five
minutes runs on to the next, so the skipped spans leave no hole. Checked on nixark:
joined 15 s into one episode, the next (a separate encode after `EXT-X-DISCONTINUITY`) began on
its air time with only the content's own 20 ms of encoder priming between them; the titles
were in the guide and the checker found nothing. libav's own
`hls` demuxer treats LL-HLS as ordinary HLS (software-survey §1). The producer stamps
`PROGRAM-DATE-TIME` at push time, not capture time, so
it is not a better clock than arrival time. An HLS request also counts as demand for 30 s.

### 9.3 Decode

Software H.264 decode through libav, one thread per input, costing roughly 0.1–0.2 core per
1080-line stream [K] (software-survey §1). Decoding starts at the first keyframe of a session.
A decode error burst (default 5 errors in 2 s) ends the session, so the fallback chain takes
over instead of showing corruption. NVDEC offload is a later optimization (software-survey
§9.6 item 3).

Decoded frames go to the mapper in pooled buffers through a bounded queue. If the queue is
full the decoder drops the frame and counts it; it never waits.

### 9.4 Passthrough **[built 2026-11-30]**

A program may opt in, per stream, to send its live input's own coded video and sound on air
while, and only while, they are compliant (`passthrough = true` in its `video` table and on
each audio track; GUIDE §12). The checks are `tb-passthrough`'s gates (its crate documentation
has the design); this section is how the server runs them.

- **What passes.** Only the codec and format class the program is configured for, so the PMT
  never changes: MPEG-2 at the program's scan, frame rate and line count and a width of its
  class (§9.4.1: 720×480 passes on a 480i program), H.264 at the program's size, scan and
  frame rate (the top of its ladder),
  AC-3 or E-AC-3 as the track's codec, within its rate and layout, described by the track's
  descriptor as it is in the PMT. Verified group by group (MPEG-2 down to the macroblocks with
  `tb-m2v-verify` under SCTE 43's rules, 256-QAM; H.264 headers, structure, timing and buffer model with `tb_h264::verify`,
  without entropy decoding; AC-3 and E-AC-3 framing, CRCs and the A/53 rules; dialnorm against
  the measured loudness, below). A coded MPEG-2 `vbv_delay` is checked against the stream's
  sizes and rate (H.262 Annex C.3.1) and passes; the PMT then carries an STD_descriptor with
  leak_valid_flag 1 (H.222.0 §2.4.2.3, §2.6.32; `tb_passthrough::VbvDelay`).
- **Where.** In the decoder thread of the program's live input (`totalblonder::pass`). An
  input that a program passes through feeds that program alone (the configuration refuses to
  share it, §9.6), so a program's gates see its input alone. The standby input and the slate
  are always encoded.
- **The hold.** An opted-in program is `latency` (4 s) behind its input at all times, passing
  or not, so a switch never moves its timeline. The decoder path holds the compressed packets
  for the difference (`latency − Δ − J` more than an ordinary input), not decoded pictures.
- **Opting in and out while the server runs [built 2026-12-01]** (a reload, §13.4). The hold
  is the one thing a switch cannot cross: a program that opts its first stream in falls
  `latency − Δ − J` further behind its input (0.75 s with the defaults), one that opts its
  last stream out comes that much closer. So the change goes through the fallback chain, as
  an input change does (§9.5): the passing streams first leave through their normal switch
  (their statmux claim released as at any exit), the program shows its standby input or
  the slate for a few seconds, and comes back up on its input with the new hold, its
  passthrough made anew on new queues. A viewer sees what an input change shows: a
  freeze of about a second, the standby or the slate (with silence) for a few seconds,
  then the input transcoded; then, after `settle_ms` of compliant input, the passed
  picture (a switch, the picture held as in the table of GUIDE §12) and, for a track with
  the default dialnorm policy, the passed sound once its loudness has been measured for 3
  minutes. Opting out, the input comes back transcoded and stays so. A program that only
  changes which tracks pass, or a gate setting, goes the same way (its hold may be the
  same; its gates are made anew all the same).
- **The decoder rests while the video passes [built 2026-11-30].** The input's video packets
  reach its decoder only as the video gate gives them (`DecoderFeed::WhenTranscoding`):
  every one while the program transcodes, none while it passes. When passthrough ends the
  gate gives the last group it released (kept for this) and the group it refused, each held
  by its own arrival like every packet. The hold (2.5 s with the defaults) is longer than the
  gate takes to decide, so those pictures are decoded on time for the encoder's first
  picture. The fallback chain is told the decoder rests (`LiveEvent::Paused`): it keeps the
  input on air with its last picture, its liveness being the gate's. When the input truly
  ends or stalls while passing, the gate leaves, the decoder decodes the last released group,
  and the program holds that group's last picture for `hold` and then goes to standby or
  the slate (§9.5): "the last picture" is the last passed one, decoded only then. Pictures
  of a time a passed stream covers, or decoded late because the gate held them, do not count
  against the decoder in the governor's measure. `decode_while_passing = true` decodes
  always, as before 2026-11-30.
- **One map [revised 2026-11-30].** `tb_passthrough::ProgramMap` is the one owner of the
  program's map now. While the video gate has a run (passing, or verifying in the shadow), it
  is that run's map, on the program's frame grid, and the input's mapper is pinned to it
  (`tb_timeline::Mapper::pin`, 1 ms early). Otherwise (the video is ineligible or refused, or
  anchors anew after a slip) it is the mapper's own map, the transcoded pictures'. So it is
  known as soon as the input's first pictures are decoded, whatever the video gate does, and
  the sound can pass on it. A slip, a late or incomplete group (a stall), or a slip of the
  sound's hold re-anchors the program: the video gate anchors afresh and every stream follows
  (`PT-REANCHOR`).
- **Lip sync of passed sound [built 2026-11-30].** Passed audio frames are on our exact 32 ms
  grid: they cannot follow a map that moves, and a mapper that follows the producer's clock
  (§5.3) moves in small steps. So an audio run keeps its anchor while each frame is within
  ATSC IS-191's window of its pictures as they are shown (the sound at most 15 ms ahead of
  its pictures, at most 45 ms behind; standards-digest §5.5; `[tuning.passthrough]
  max_sound_lead_ms`, `max_sound_lag_ms`). Beyond the window the track goes to the encoder at
  the next frame and passes again after `resume_after_slip` (3 s), anchored anew
  (`PT-A-SYNC`).
- **The window holds the sound against the pictures on air [built 2026-11-30].** Passed
  pictures are on the program's map exactly. Transcoded ones are shown at the output's ticks
  (frame periods, or fields of an interlaced program): the frame clock shows a picture at the
  first tick its selection offset lets it (§5.4), up to `3P/4` from its map time while the
  input's rate locks to the ticks, and at a cadence of offsets for an input at another rate
  (four offsets 8.3 ms apart for 23.976 Hz on 29.97 Hz frames). Until 2026-11-30 the window
  was against the map, so on air the sound was up to a tick further off than the gate's own
  measure: 14.5 to 48.8 ms behind at 29.97 Hz from a 23.976 Hz input (3.8 ms past IS-191's
  45 ms) while the gate said 23 ms. Now the program's frame clock reports where it shows each
  new picture of the live input against its map time (`FrameClock::placed`), the server keeps
  the least and greatest offset of the last second or two (`source::Placement`, less the
  decoded pictures' 1 ms pin bias) and gives them to the audio gates
  (`AudioGate::set_placement`; 0 while the video passes). A run anchors on the grid frame
  nearest to where the middle of that range is in the middle of the window, and every frame is
  checked with the whole range: from `e − hi` to `e − lo` behind its pictures, `e` being its
  offset from its map place. With 32 ms frames a range wider than 28 ms (60 ms less a frame)
  fits only some anchors; from one that does not, the track waits and says so once
  (`PT-A-SYNC`, cause `waiting`). What the construction does not cover: the frame clock
  wrapping its phase (a picture dropped or repeated as the map drifts across a tick) moves the
  pictures by a tick before the gate, which judges frames up to the hold ahead, has seen the
  new range; the next frame it judges slips (§5.4: a wrap comes only after the map has moved
  by a quarter tick beyond the band, which a following map of a host-clock input no longer
  does, §5.3). `sync_ms` in `/api/state` is the sound against the middle of the pictures'
  range, `pictures_ms` the range; the metrics `passthrough_sound_late_ms` and
  `passthrough_sound_early_ms`.
- **A clean step of the sound's time stamps [built 2026-11-30]** (`PT-A-STEP`). A looping
  file whose sound is longer than its pictures steps the sound's stamps back at each loop (by
  28 ms for the test clip: the input's stamps are carried on by the video, `continuity`), and
  some live sources step them at a splice. A step with every frame present and valid (no
  input lost, no framing error), back by up to 250 ms or forward by up to 250 ms and not a
  whole number of frames (whole frames forward are frames missing), is a new anchor: the run
  ends before the stepped frame as at a slip, that frame anchors the next run on the map, and a
  passing track is back after `resume_after_slip` (3 s), in the middle of the window by the
  construction above. Anything else is a gap (`PT-A-CONTINUITY`), back after the hysteresis
  (10 s). The program is not re-anchored (the pictures did not move). 250 ms is half the
  mapper's jump threshold (§5.3): beyond it the input's own time line is in question.
- **Dialnorm verified by measurement [built 2026-11-30]** (`dialnorm = "measured"`, the
  default; `tb_passthrough::loudness`, rule `PT-A-LOUDNESS`). A/53-5 §5.5: dialnorm "shall
  indicate the loudness of the encoded audio content" in LKFS, by BS.1770 Annex 1; any value
  from 1 to 31 is legal if true (A/85 §7.3). The rule we derive from A/85, each choice the
  conservative one (when in doubt the track is transcoded, which normalizes it to −24 LKFS
  and says 24):
  1. *What is measured*: the full program mix of the decoded track, every channel but the LFE
     with BS.1770-4's weights (Annex 1 Table 3), gated as BS.1770-4 gates (400 ms blocks every
     100 ms, absolute gate −70 LKFS, relative gate −10 LU, eqs. (3) to (7)), without the
     stream's dynamic range control (§8.3). A/85 measures the Anchor Element (dialog) when it
     can be isolated, else the full mix over the content's duration (§5.2.1, §5.2.3);
     short-form content is always its full mix (§5.2.4, Annex J.4); downstream, where neither
     the anchor nor the content's boundaries are known, BS.1770 is applied directly (§5.2.7).
     We are downstream. A full-mix measure of wide dynamic range content reads louder than its
     dialog (A/85 Annex A.2): such a program, if its dialnorm states its dialog, may be
     transcoded.
  2. *Over what*: the content since dialnorm last changed (an *epoch*). Agile dialnorm changes
     at content boundaries (A/85 §3.4, §7.5) and content is measured over its duration
     (§5.2.3, §5.2.4), so a change of dialnorm is a new epoch. The relative gate is taken over
     the epoch's last 30 minutes: BS.1770 gates a measurement by its own interval, here the
     content, so a quiet passage is gated out as in a whole-program measure.
  3. *Entry*: at least 3 minutes of gated sound of the epoch, and agreement. Short form is
     "less than approximately two to three minutes" (A/85 §3.4): at the upper end, a whole
     short-form piece is measured before a track is trusted. The track is on air through the
     encoder meanwhile; waiting costs nothing.
  4. *Running*: the epoch's last 10 minutes, worked out every second of sound. Long enough
     that scenes do not decide (A/85 §5.2.3: momentary and short-term loudness of long-form
     content vary), short enough to find a wrong dialnorm within a program: a 2 dB error is
     reached after 3.9 minutes of content 4 dB too loud in a full window (93 s when the
     epoch is 250 s old), 4.9 minutes of content 6 dB too quiet.
  5. *Tolerance*: ±2 dB (A/85 §6, §7.1: variations "of up to approximately ±2 dB ... are
     acceptable"), dialnorm being whole dB. "Operators should not intentionally operate at the
     high or low side of this range": the measure cannot know intent, so the whole range is
     accepted.
  6. *Silence and quiet passages* decide nothing: blocks below the gates are not counted, and
     a window with less than 3 minutes of gated sound has no verdict (a passing track stays).
  7. *Leaving*: a passing track leaves on a measure outside the tolerance (and the measurement
     starts again, so it is judged anew on fresh sound, not on the window that refused it), at
     a change of dialnorm (the new epoch has no measure yet), and when the measure is more
     than 10 s behind the frames it vouches for (the decoder stopped). The line names the
     rule, the loudness measured, the window and its gated seconds, and the dialnorm.
  The sound is decoded for this whether the track passes or not: only the video decoder rests
  while passing (§9.4 above), the audio decoder takes every packet after the hold. Cost: the
  AC-3 decode the server did anyway, and the meter's two second-order filters a sample and
  channel. `dialnorm = 24` and `dialnorm = [low, high]` stay as the operator's word for an
  input (A/85 §7.3.5: content delivered at a loudness agreed with its originator), checked
  frame by frame (`PT-A-DIALNORM`), not measured.
- **A stream the mux cannot keep alive is not passed [built 2026-12-01].** An H.264 group
  with an SPS or PPS that a repeat cannot follow (`pic_order_cnt_type` 1, slice groups,
  separate colour planes, no VUI timing) or a picture with memory_management_control_operation
  5 is refused (`PT-H264-REPEAT`, SPEC §6.6): the mux could not fill a gap in it, and a gap
  drops the carrier (§10.5).
- **Switching** is a stream change (§12.1), carried out by the hub as the gate plans it: into
  passthrough, the encoder codes up to the plan's last picture and ends its stream, then the
  input's access units with the mux parameters of their stream; back, the passed stream's
  last access unit with its end of sequence, then a new encoder at the program's current rung
  from a key frame. A plan that reaches the hub after the encoder was given a later picture
  is refused and the gate held off (`PT-SWITCH-REFUSED`). Audio switches at a frame boundary
  with no gap; the codec is the track's, so the mux's audio parameters stay.
- **The splice [built 2026-11-30]** (`tb_passthrough::switch`). No byte of the new stream
  enters the decoder's buffers before the old stream's last DTS (`VideoReconfig::not_before`,
  held by the mux; H.264 since 2026-11-30 76.7 ms before it, below), so the two streams share
  no buffer (H.264: for 77 ms), whatever their levels and
  rates (H.222.0 Annex K.3.3). The new stream counts on delivery from there, not from
  `DTS − D`, so the gap is its first picture's need, not its whole `D`:
  - Into passthrough the gate starts the passed stream as late as its first group still
    fits the ceiling and ends within a frame period of a start at `DTS − D` (a later start
    would leave the stream less in the buffer than its coding counted on, and later groups
    would need more rate), and, since 2026-12-01, as its access units' dues allow ("The plan"
    below: its own schedule, the margin within the group, the start before). The encoder codes
    until its last DTS is at that start (its
    reordering counted) and its last picture is shown before the passed stream's first. For
    H.264 that last picture is an IDR picture, so the random access points across the switch
    are the gap apart, at most SCTE 128-2 §6.4.2.3's 1 s plus less than two pictures; the
    gate does not switch where its plan would leave more (`PT-SWITCH-RAP`). The gap is the
    passed stream's own start: a frame period for a stream whose first pictures are small,
    about `D` less a group for others (`D` is 1 s for H.264 without HRD parameters).
  - Out of passthrough, and at an H.264 step (§12.1), the new x264 session's first picture
    follows the old stream's last picture, its buffer filled for the time it has
    (`vbv_buffer_init`, at a cap that keeps x264's own floor of a frame period within it),
    unless its first picture needs more room (that of an IDR picture of any content at its
    rate: `Format::h264_first_picture_bits`) or SCTE 128-2's interval from the old stream's
    last random access point would be exceeded; the interval wins, down to a frame period
    (and if even that is too long it is counted: `encoder_switch_rap_late_total`). Out of
    passthrough an H.264 stream in the passed stream's format may begin up to `D − 0.6 s`
    before the passed stream's last DTS, so the PID never goes 700 ms without a PTS
    (TR 101 290 2.5); within one level two streams fit the buffer (every byte arrived within
    the longer `D`, at most 1 s, at most at the level's rate). An MPEG-2 encoder keeps its
    whole `D` (its rate control guarantees its first picture only with it): `D` and three
    frame periods. MPEG-2 has no random access interval rule (SCTE 54 §9.2 is informative).
- **The video PID never runs dry at a switch [built 2026-11-30]** (§6.6, §10.5). The new
  stream's first access unit begins to arrive at least 66.7 ms before the old stream's last
  DTS (or after the old stream's cadence was carried on to it):
  - MPEG-2 out of passthrough: the passed stream goes on with repeats of its last picture
    in its own sequence until the frame before the encoder's first picture (the switch fill,
    `pass_fill`), where they can be made there (vbv_delay 0xFFFF, frame pictures, the parity
    meeting the grid). Where not (a stream that codes vbv_delay, field pictures, an off-grid
    end), the mux's repeats carry the passed stream's cadence (§6.6: a coded vbv_delay gets
    a value of its own; a field pair ends before a repeat) until the encoder's first access
    unit may enter, and the passed stream's end code moves to the end of the last repeat.
  - MPEG-2 into passthrough **[changed 2026-12-01]**: the encoder ends with its last picture
    (decoded by the passed stream's `not_before`), and the mux's repeats of it (§6.6: a few
    hundred bytes each) carry the cadence until the passed stream's first access unit may
    enter, when its gate planned (earlier, a stream at its cap would stay early and overfill
    the buffer). Until 2026-12-01 the encoder went on to the frame before the passed stream's
    first picture by coding its last frame again: at its cap those pictures were full size (120
    to 320 kB at 8 Mbit/s on bagel), their delivery ran past `not_before`, and the passed
    stream, queued behind them, began late: on the plant 115 and 112 ms before its first DTS
    where its plan said about 270, its next access units 38 to 66 ms before theirs. Delivered
    at its ceiling, barely above its own rate, it stayed that far behind for many seconds: 11 s
    on, a heavy group (an I picture of 84 kB, two B pictures and an I picture of 57 kB) reached
    the head of the queue 62 to 67 ms before its DTS where 79 ms were needed, and 12 pictures
    were dropped as late, at the same point of the clip in every cycle.
  - H.264, either way and at a step: the new stream's first access unit may enter 76.7 ms
    (`SPLICE_MARGIN`: the mux's margin and urgent window; into passthrough the encoder goes on
    that much longer where the passed stream's first picture leaves the time)
    before the old stream's last DTS (at a step, a frame period more: the hub's bound on the
    old last DTS may be a picture late). The two streams share the decoder's buffer for that
    long, the old stream's last two or three pictures and 77 ms of the new one at its rate
    (77 kB at 8 Mbit/s), which a Level 3 CPB of 10 Mbit holds beside them (Annex K.3.3).
  An experiment's `switch_fill = "none"` takes all of this away for comparison (GUIDE §13).
- **Pacing.** (Changed 2026-12-01: the next item.) Each group's rate is the least that keeps its delivery within a frame period of
  the run delivered as early as possible at the ceiling (or ends before the next group may
  start anyway): delivered group by group at their least rates, a stream coded for a buffer
  ends each group as late as it can and needs ever more (a 480i stream that 3.73 Mbit/s
  carries needed 13.5 Mbit/s that way). The model makes the mux's lateness test at each access
  unit's start (every packet as if with a PCR, and one more), so nothing the gate plans is
  given up by the mux; the unit then takes the packets the mux sends (184 bytes each, an
  adaptation field in a key frame's first packet, the PCRs as a loss of rate) **[changed
  2026-11-30]**: with the test's count as each unit's length too, its 4.5 % grew from unit to
  unit, and a DVD stream coded to its own 6 Mbit/s at its buffer's limit needed 6.5 to 7.6
  (`PT-RATE-STREAM`). A claim lasts until the test's end of its last unit.
- **The plan: the stream's own schedule and the modulator's margin [built 2026-12-01]**
  (`tb_passthrough::delivery::Planner`). A frame period's lag at a group's end, and a group's
  rate below the ceiling, left the heavy pictures of a stream at its cap little margin: in the
  model of the plant's DVD stream its PES began as little as 38 ms before the largest DTS sent
  before them where delivery at the ceiling gives 71.5, and up to 31 ms after the stream's
  own schedule. Now each group ends no later than the run delivered at the ceiling (no slack),
  and each access unit is due by the earliest of:
  - *its own schedule*, for a stream that codes vbv_delay: the bits from picture n's start
    code enter the VBV from `t(n) − τ(n)` at R(n) ≤ bit_rate (H.262 Annex C.3.1), so its first
    byte (the headers before the picture start code) `8 · h / bit_rate` before that. An
    H.264 stream or MPEG-2 with vbv_delay 0xFFFF fills its buffer at bit_rate while it has room
    (H.262 Annex C.3.2, H.264 Annex C), which can begin before `DTS − D`, where the mux never
    begins: it has no due of this kind;
  - *the modulator's margin*: `VIDEO_DRY_MARGIN` (66.7 ms) before the largest DTS before it on
    the PID (the run's own; at the switch into passthrough the encoder's, which the mux's
    repeats keep the margin for);
  - *where the delivery planned before begins it*, carried alongside: no access unit is
    planned later than before.

  Each due is made possible from the group's start at the ceiling, so a due never fails a
  group; every start stays at or after `DTS − D`, every rate at or below the ceiling, so the
  buffer argument of `delivery` holds. The rate is the least that meets them. Each access unit
  carries its group's rate to the mux (`ReleasedAu::max_bps`, §6.6), which sends it no faster,
  and the switch's latest start (`not_before`) meets the same dues. A synthetic stream shaped
  after the plant's (`tb-passthrough` `tests/delivery.rs`; no DVD content): over 200 s the
  least margin 42.7 → 76.1 ms, the latest start against its own schedule +33.3 → 0 ms; with
  heavier pictures the plan is as early as the ceiling itself (margin 4.9 → 38.3 ms, the
  ceiling's own), a frame period earlier than before.
- **The claim stays at the stream's ceiling.** A group's claim is its rate, at most the
  ceiling (`ts_rate_for` of the lesser of the stream's bit_rate and the program's
  `max_kbps`); no headroom above it. The stream's own schedule never needs more than its
  bit_rate (Annex C.3.1: R(n) ≤ bit_rate), and the ceiling's allowance of a PES header and a
  packet of stuffing per access unit and the PCRs makes delivery at it from `DTS − D` begin
  every access unit no later than the own schedule (the plant's DVD stream: at least 2.1 ms
  earlier, 14.6 at the median); delivered faster than its bit_rate, a stream that keeps its
  buffer full (the DVD stream: 99.3 %) would gain little and overfill vbv_buffer_size. So
  `PT-RATE-CEILING` and the configuration's worst case (every passing program funded at its
  `max_kbps`) check what they checked. Since every access unit is sent at its plan, the
  program's grant is no longer what hurries a passed stream: before, the grant was the
  largest claim released and not over (often the ceiling for all), and at the exit the
  encoder's.
- **What the stream's vbv_delay means (measured 2026-12-01).** The plant's DVD stream (dvd1,
  720×480i, 6 Mbit/s, vbv_buffer_size 112, 6,308 pictures) read against its pictures' own
  decoding times (the gate's stamps, on the frame grid; the clip's own PES time stamps step
  2,970 and 3,060 ticks of 90 kHz, 3,003 on average, and on them R(n) scatters by about 1.5 %
  around bit_rate), R(n) is 6.000 Mbit/s to 0.2 % throughout: the
  vbv_delay values are its own 6 Mbit/s schedule, not the DVD's 10.08 Mbit/s multiplex, and
  the VBV under that schedule holds at most 99.3 % of vbv_buffer_size (1 underflow: the clip's
  last picture, cut).
- **Access units, by service type.** The audio gate cuts the input into access units, not
  syncframes: an AC-3 frame, or E-AC-3 independent substream 0 with the substream frames
  after it (A/52 §E2.3.1.2, §G3.3). An access unit is whole when the next one starts or when
  the input packet ends with it. It is checked with `tb_ac3::broadcast::check_access_unit`
  under the program's service_type and released whole, so a 7.1 input passes, bit for bit,
  on a parameterized service (§7.9), against a descriptor of `101`. On service_type 0x02 a
  7.1 input is refused (`PT-A-BROADCAST`): the reason cites A/53-6 §7.1 and §7.1.5 and says
  that a parameterized service (`service_type = "parameterized"`) allows 7.1.
- **Not passed** while the program's source is not its live input (`PT-SOURCE`). A passing
  program costs no encoder: the overload governor neither steps it nor counts it.
- **Why a channel transcodes.** One `passthrough.mode` event per change of a stream's mode or
  when a rule joins its reasons, with every field of every reason (rule id, clause, observed,
  required, group, access unit, count, last group); metrics per service, codec and stream;
  `/api/state` field `passthrough`. The reasons are every rule that refused the stream since
  it last passed or was compliant for the hysteresis: a reason that comes and goes within the
  hysteresis is counted, not said again, and the set clears in the line into passthrough. A
  video stream in another format is ineligible from its first random access point, said once
  with every mismatch (size, scan, rate), and its groups are not judged until its format
  changes. A block of the server's (`PT-SOURCE`, `PT-SWITCH-REFUSED`, `PT-BACKLOG`,
  `PT-REANCHOR`) is said when it ends passthrough, or once when it keeps a compliant stream
  off; a stream waiting at startup for its input is not news. Every refused unit is counted
  by rule in the metrics, also those no line said.

#### 9.4.1 MPEG-2 rasters on cable **[built 2026-11-30]**

A program's format names one raster, but cable allows more for each class of format. SCTE
43 §7.1.2 Table 3 (the cable MPEG-2 table) lists these rows; A/53 Part 4 §6.1.2 Table 6.2
(broadcast) has only the rows marked A/53. Aspect ratio codes: 1 square samples, 2 4:3
display, 3 16:9 display. Frame rate codes: 1 23.976, 2 24, 4 29.97, 5 30, 7 59.94, 8 60 Hz.
[V: read from both PDFs and `tb_m2v_verify::format_widths`, which is the verifier's own table]

| Our class | vertical_size_value | horizontal_size_value | aspect_ratio_information | Scan, frame_rate_code | A/53 | Level (lowest, SCTE 43 §7.1.3.1) |
|---|---|---|---|---|---|---|
| 480i29.97 | 480 | 720 | 2, 3 | interlaced 4, 5; progressive 1, 2, 4, 5, 7, 8 | no | Main |
| 480i29.97 | 480 | 704 | 2, 3 | as 720 | yes | Main |
| 480i29.97 | 480 | 640 | 1, 2 | as 720 | yes | Main |
| 480i29.97 | 480 | 544 | 2 | interlaced 4; progressive 1 | no | Main |
| 480i29.97 | 480 | 528 | 2 | interlaced 4; progressive 1 | no | Main |
| 480i29.97 | 480 | 352 | 2 | interlaced 4; progressive 1 | no | Main |
| 720p59.94 | 720 | 1280 | 1, 3 | progressive 1, 2, 4, 5, 7, 8 | yes | High |
| 1080i29.97, 1080p29.97 | 1080 | 1920 | 1, 3 | interlaced 4, 5; progressive 1, 2, 4, 5 | yes | High |
| 1080i29.97, 1080p29.97 | 1080 | 1440 | 3 | interlaced 4, 5; progressive 1, 2, 4, 5 | no | High-1440 |

Other rules of the same clause that a passed stream meets: bit_rate_value at most 97000 on
256-QAM (67500 on 64-QAM) and vbv_buffer_size_value at most 488 (Table 2); chroma 4:2:0 and
no size, rate or frame rate extensions (Table 4); the lowest profile and level that hold the
stream (§7.1.3.1); video_format '000' when a sequence_display_extension is sent (Table 5);
colorimetry explicit in that extension except for the "NTSC formats" (480 lines, frame_rate_code
4, interlaced), which may omit it and then are SMPTE ST 170 (§7.1.4); vbv_delay at most 45000
or 0xFFFF (§7.1.5); frame_pred_frame_dct 1 with progressive_frame 1 (§7.1.6).

- **No 1280×1080.** Neither table has it for MPEG-2 (SCTE 128-1 Table 9B has 1440×1080 for
  H.264, not 1280×1080). A 1280×1080 input is refused `PT-FORMAT-SIZE`.
- **No rule for a 720-wide picture's display extension.** SCTE 43 and A/53 Part 4 ask
  nothing of a sequence_display_extension or pan-scan for 720×480. A stream may send one
  (display_horizontal_size 704 says the 4:3 or 16:9 picture is the middle 704 samples; it then
  also sets the source aspect ratio AFD refers to, A/53-4 §6.2.4.2), or none. Both pass.
- **Which tables we use.** The server checks passed MPEG-2 against SCTE 43 (verifier profile
  `scte43-256qam`: every carrier is 256-QAM, §2) and takes the class from the same table.
  Our own encoder codes the live input's raster when it is in the table (§9.4.3), else the
  A/53 raster of its format (704×480 at 480i). Note: SCTE 54
  2024 §7.4 says MPEG-2 video on cable "shall comply with" A/53 Part 4, whose table has only
  704 and 640 at 480 lines; SCTE 43 2015 (R2021) is the cable MPEG-2 video standard and allows
  the rest. The owner asked for 720×480; a plant that follows SCTE 54 2024 to the letter would
  set A/53 (the gate then lists 704 and 640 in `PT-FORMAT-SIZE`). [V, both texts]

**Matching.** An MPEG-2 input passes when its scan, frame rate and vertical size are the
program's and its width is a row of the table at them (`tb_m2v_verify::format_widths`);
`BC-FORMAT` then checks its aspect ratio against that row (544×480 at 16:9 is refused there).
`PT-FORMAT-SIZE` names the legal widths. A program whose 480-line frames have a fixed
display aspect (`aspect = "4:3"` or `"16:9"`, §9.4.3) passes only a stream that signals that
aspect (`PT-FORMAT-ASPECT`: MPEG-2 aspect_ratio_information, H.264 the VUI's sample aspect
with the size); a program that follows its input's aspect, the default, passes either. Every
class is enabled. Tested at the gate: all six 480i widths at 4:3, 720 at 16:9 too, 720 at
each aspect against each fixed aspect, 1440×1080i; in real time: 720×480i.

**The T-STD of the passed stream** is its own: D from its own vbv_buffer_size and bit_rate,
Rx = 1.2 × Rmax of its own profile_and_level_indication (H.222.0 §2.4.2.3): 18 Mbit/s at
Main level (a 720×480 or 704×480 stream), 72 Mbit/s at High-1440 (1440×1080), whatever level
the program's encoder uses. MBn is not modeled for MPEG-2, as for the encoder's own streams.

**At a switch between 704 and 720.** Each switch is a stream change (§12.1): sequence_end_code,
then a new sequence header with the new size and aspect ratio. The PMT and PSIP do not change
(the PMT has no MPEG-2 level or size; the caption service descriptor's wide_aspect_ratio stays
as configured, as at a step-down). AFD does not carry over: after a sequence header the area
of interest is the sequence's own until an AFD comes (A/53-4 §6.2.4). Our encoder writes the
AFD of its own fit; a passed stream carries its own or none. What a receiver sees:

- H.262 §6.3.3 gives the display aspect ratio of the whole coded width when there is no
  display extension: 720×480 at 4:3 has samples 8:9 wide, 704×480 at 4:3 10:11. Our encoder
  takes the decoder's sample shape for a 720×480 input (8:9, libav's reading of the same
  rule) and scales the whole 720 into 704. A receiver that reads H.262 that way sees the same
  picture geometry on both sides of the switch, sharper while passed.
- BT.601 and SMPTE RP 202 (cited by SCTE 43 §6 and Table 1, informative) treat 704 as the
  middle of the 720 samples, 8 on each side being the analog blanking edge; SCTE 128-1 Table
  9A gives 720×480 and 704×480 the same sample aspect (10:11 at 4:3, 40:33 at 16:9), so for
  H.264 on cable they are the same active picture. A receiver that works that way sees the
  passed picture about 2.3 % wider (720/704) than the encoded one, the 8 extra samples on
  each side mostly in its overscan, and the change at each switch.
- So the standards do not agree that the rasters are the same active picture: H.262's
  aspect ratio says no (each coded width is the whole picture), the production standards and
  SCTE 128-1 say yes. [V, the texts; what a given TV does is unknown until a TV test]

#### 9.4.2 DVD-sourced MPEG-2 **[built 2026-11-30]**

What DVD video has, against the gate's rules and the standards:

| Property | Standard | The gate |
|---|---|---|
| 720×480, 4:3 or 16:9, MP@ML | SCTE 43 Table 3 | Passes (§9.4.1) |
| 3:2 soft telecine: repeat_first_field, top_field_first on progressive_frame 1 pictures | H.262 §6.3.10; §7.12 (fields alternate) | Passes; in display order each picture's PTS is where the one before ends, by its 2 or 3 fields, across cadence changes; in coding order each DTS follows the one before by the interval of H.262 Annex C.9 or C.11 (a B picture's own fields, else the previous I or P picture's); `OUT-FIELD-PARITY` and the PCE rules checked by the verifier |
| Open GOPs after the first, closed_gop 0, leading B pictures | H.262 §6.3.8 | Pass inside a run; a run starts and passthrough enters only at a closed group (`PT-ENTRY-OPEN`), since after a switch the decoder has no earlier picture |
| broken_link 1 | H.262 §6.3.8 (an edit; a decoder may skip the leading B pictures) | Legal: passes inside a run (`GOP-BROKEN-LINK` is S4); not an entry point (its leading B pictures cannot be decoded) |
| GOPs of up to 18 pictures, 45 fields with repeats (0.75 s) | DVD-Video; no MPEG-2 rule (SCTE 54 §9.2 informative) | Within `max_group_ms` (1 s). Before a run, repeat_first_field was counted as a progressive sequence's frame tripling and an 18-picture film GOP was refused `PT-GROUP-DURATION`; fixed |
| Coded vbv_delay | H.262 §6.3.9, Annex C.3.1; SCTE 43 §7.1.5 (at most 45000) | Checked and passed (`PT-M2V-VBV-DELAY`, `vbv_delay = "accept"`); a new sequence's values are checked on their own |
| A sequence header per GOP | H.262 §6.1.1.6 (repeats identical but the matrices) | Passes; a different one is `PT-SEQUENCE-CHANGE` |
| sequence_display_extension | H.262 §6.3.6; SCTE 43 Table 5 | Passes with video_format 0; DVD encoders often write 2 (NTSC), which Table 5 does not allow: `BC-VIDEO-FORMAT` (S3) refuses it. Colorimetry may be absent at 480i29.97 (§7.1.4) |
| sequence_end_code at chapter or VOB boundaries, then the same sequence again | H.222.0 Annex K.3.2; H.262 Annex D.14 (concatenation; decoder behavior left to the application) | Passes inside a run when it ends a group, the next sequence has the same header and extension, starts without B pictures from before it (`GOP-OPEN-START`), and its first field continues the alternation; otherwise `PT-SEQUENCE-CHANGE` or `PT-SEQUENCE-END` ends the run there with the input's own end. A new sequence with other parameters is a new stream: transcoded, then entered at a switch |
| DVD captions: user data 'CC' 0x01 0xF8 after the GOP header | Not ATSC or SCTE; A/53-4 §6.2.2 (receivers discard unknown user data); SCTE 43 §7.2.2 (line 21 captions shall be carried per A/53, may also be SCTE 20) | Not passed without A/53 captions (`PT-CAPTIONS-FORM`): on air they would be lost. The decoder (libav) turns them into A/53 caption data, which the encoder carries when the program has `captions = true` (measured, §STATUS 1.6b). Likewise SCTE 20 alone. With A/53 captions beside them, passes |
| Other user data (an authoring tool's own) | A/53-4 §6.2.2 (receivers skip it) | Passes |
| Field pictures | H.262 §6.1.1.3 | Refused (`PT-M2V-FIELD-PICTURES`), as before |

#### 9.4.3 The encoder follows the source's raster and display aspect **[built 2026-11-30; the aspect 2026-12-01]**

Until 2026-11-30 a 720×480 source was scaled to 704 whenever it was transcoded, and every
passthrough switch changed the raster. The owner asked why an input whose size is legal is
rescaled. Until 2026-12-01 a 480-line frame was always 4:3, so a 16:9 SD source was
letterboxed in it (360 of the 480 lines used). Now a program codes its live input's raster
when that raster is legal on cable for the program's class, and a 480-line program codes its
frames at the live input's display aspect (`Format::frame_for`):

| Class | MPEG-2 (SCTE 43 Table 3) | H.264 (SCTE 128-1 Tables 9A-9C) |
|---|---|---|
| 480i29.97 at 4:3 | 720, 704, 640, 544, 528, 352 × 480, aspect_ratio_information 2 | the same six, aspect_ratio_idc of the row's 4:3 (10:11 at 720 and 704, 1:1 at 640, 40:33 at 544 and 528, 20:11 at 352) |
| 480i29.97 at 16:9 | 720 and 704 × 480, aspect_ratio_information 3 (the table's only 480-line rows with it; 640 has 1 and 2, the narrower three 2 alone) | 720 and 704 × 480, aspect_ratio_idc 5 (40:33; Table 9A has no 16:9 entry for 640, 544, 528 or 352) |
| 1080i29.97, 1080p29.97 | 1920 and 1440 × 1080, 16:9 (1440 at High-1440 level) | 1920 and 1440 × 1080 (1440 with 4:3 samples) |
| 720p59.94 | 1280 × 720 only | 1280 × 720 only |

- **One value for the shape.** A format (`config::Format`) is a raster, scan, frame rate
  and display aspect together: 704×480 and 720×480 each exist as a 4:3 and as a 16:9 format
  (`480i`, `480i720`, `480i-16x9`, `480i720-16x9`); the other four 480-line rasters exist at
  4:3 only, so a 16:9 frame at a raster without a 16:9 row cannot be named. The MPEG-2
  sequence header's aspect_ratio_information (`video::session_config`), the H.264 sample
  aspect (`ProgramPlan::h264_params`), the fit of a picture into the frame (`devconv::fit`),
  the AFD and bar data (`devconv::active_format`) and the CEA-708 window grid of a subtitle
  file's captions are each made from the format of the frame on air. A/53 Part 4 Table 6.2 has 704×480 at 4:3
  and 16:9, so `raster = "format"` with a 16:9 frame is inside A/53.
- **The display aspect.** `aspect = "input"` (the default): the frame has the nearer of 4:3
  and 16:9 to the live input's pictures, from their size and sample aspect (no sample aspect:
  square samples). A picture wider than the geometric mean of the two (1.54:1) is 16:9: it
  fills more of a 16:9 frame than of a 4:3 one (`config::SourceShape`). 720×480 with 8:9 or
  10:11 samples is 4:3, with 32:27 or 40:33 samples 16:9; an HD input on a 480i program is
  16:9. `aspect = "4:3"` or `"16:9"` fixes it: the program's 480-line formats have that
  aspect from the start and no input changes it. Without a live input a following program
  is 4:3. Above 480 lines a frame is 16:9 whatever the key says; the key then decides the
  480i rung of the program's ladder (a 720p program stepped down to 480i codes a 16:9 input
  as a 16:9 frame, where before it was letterboxed).
- **The aspect comes first.** The frame has the input's raster when the tables have that
  raster at the frame's aspect, else the class's own raster (704×480) at that aspect, into
  which the picture is scaled. A 16:9 input of 640, 544, 528 or 352 × 480 is coded as
  704×480 16:9, every line used, not as a letterboxed 4:3 frame at its own width.

- **Who decides, and when.** The video hub, from the live input's own pictures (feed 0; the
  standby input and the slate never decide). When the input's pictures have called for
  another format for half a second (another legal raster, none any more, or the other
  display aspect), the program switches to a session of the new format through the step-down
  machinery (§12.1), at the same rung (its raster never wider than the rung, which is a
  ceiling: §12.1): a stream switch with its sequence_end_code and new
  sequence header, the mux's parameters of the new stream, the slate redrawn in the new
  frame. A change of the aspect alone (a DVD going from a 4:3 title to a 16:9 one) is the
  same switch, to the same raster. A new input session of another shape is the same. A step
  of the overload governor lands in the input's frame at the new rung. Nothing is decided
  while the program is passing or switching.
- **What stays.** The slate and the standby input are made in the frame on air, so a fall
  back does not switch the stream (a 4:3 standby in a 16:9 frame is pillarboxed, a 16:9 one
  in a 4:3 frame letterboxed; the slate's bars and text fill either). PSIP and the PMT do
  not change: neither says the picture's aspect (the caption service descriptor's
  wide_aspect_ratio stays 1, as before). The T-STD is MP@ML for every 480-line format (Rx 18
  Mbit/s); 1440×1080 has High-1440's (Rx 72 Mbit/s, vbv_buffer_size at most 448 units, the
  ceiling 14.68 Mbit/s at D = 0.5 s).
- **Passthrough.** A passed stream is in the input's raster and aspect, and so is the
  encoder of a following program once it has switched: a passthrough switch changes neither.
  A gate's plan that arrives while the encoder is still about to follow its input (the half
  second, or a switch in progress) is refused (`passthrough.switch_refused`, "follows its
  input ... first"), and the gate plans again 10 s later, as after any refused plan. A
  program with a fixed aspect passes only a stream of that aspect (`PT-FORMAT-ASPECT`,
  §9.4.1); with `raster = "format"` a passed 720×480 stream still differs from the encoder's
  704 in width (§9.4.1).
- **The picture.** A picture at the frame's own raster whose shape is within 3 % of the
  frame's is copied sample for sample (`devconv::fit`): 720×480 4:3 is 8:9 samples by H.262
  §6.3.3 and 10:11 by BT.601 and SCTE 128-1, and 720×480 16:9 is 32:27 and 40:33 likewise;
  neither reading is worth resampling every line for. The H.264 stream at 720 says 10:11 or
  40:33 (SCTE 128-1); the MPEG-2 stream says 4:3 or 16:9 over 720 (8:9, 32:27). A 16:9 picture
  in a 4:3 frame (`aspect = "4:3"`) is letterboxed, every column kept, AFD 1010; a 4:3
  picture in a 16:9 frame (`aspect = "16:9"`) is pillarboxed, AFD 1001, with bar data. AFD is
  written at 720 and 704 (ST 2016-1 numbers no other 480-line raster); at 640, 544, 528 and
  352 a fitted picture has no AFD.
- **Refused or scaled.** A raster outside the table (1280×1080, 720×576, 960×720) is scaled
  to the class's raster as before. A session the pool has no room for is refused: the
  program keeps the frame it has, the picture fitted into it, and the format is not tried
  again until the input's shape changes. A session's memory is a slot of an extent of its
  kind (§13.4): a 16:9 session is of the kind of the 4:3 one at its raster and shares its
  batch, and a session at any other raster (640, 544, 528 or 352 × 480, 1440×1080) is of a
  kind of its own, whose first session takes an extent. Following a raster is something a
  program can do without: it is granted when the session can be placed with the spare
  extents left over (`Memory::may_open`), and otherwise tried again every half second while
  the input calls for it (an extent is asked for meanwhile). A step of the governor or a reload's switch does
  not wait for it: when the input's raster has no room at the new rung and the rung's own
  raster has (`Encoder::has_room`), the program goes to the rung's own raster in the same
  display aspect.
- **`raster = "format"`** pins the class's A/53 raster. SCTE 54 2024 §7.4 asks MPEG-2 video on
  cable to comply with A/53 Part 4, whose table has only 704 and 640 at 480 lines and no
  1440×1080; SCTE 43 allows the rest (§9.4.1). A plant that follows SCTE 54 to the letter sets
  `format` (and then 720×480 still passes, as SCTE 43 allows, unless the gate's table is A/53).
- **Reload.** `video.aspect` is of the class `switch` (§13.4), as `raster` is: the program's
  encoder switches to the new plan in the input's frame. Refused for a program that passes
  its input through (its gates were made for its plan at start), as every video change is.
- **Verified (the aspect, 2026-12-01, bagel, no GPU).** Unit tests: the decision
  (`config::tests`: the input's aspect from its size and samples, the format for every
  480-line width at each aspect and codec, the key's three values, the ladder's rung), the
  encoder's parameters (every format of the 480i class passes
  `tb_m2v_syntax::profile::check` under `scte43-256qam` with its aspect_ratio_information,
  and `SessionParams::check` with aspect_ratio_idc 3 or 5), the fit and the AFD of 4:3 and
  16:9 pictures in both frames (`devconv::tests`), the pool's counts, and the gate's rule
  (`tb-passthrough` `tests/formats.rs`). The server offline on the reference kernels
  (`tests/reload.rs`, `a_480_line_program_is_made_16_9_and_back`, run by hand, 996 s): a
  480i MPEG-2 program with `aspect = "16:9"` from the start has 704×480 sequence headers
  with aspect_ratio_information 3; a reload to `"16:9"` and one back to `"4:3"` switch the
  program (`video.step from=480i to=480i-16x9`, and back) with sequence headers 2, 3, 2 at
  704×480, the stream clean for `tb-m2v-verify` (`scte43-256qam`, S1 to S3) and an ffmpeg
  decode with `-xerror`, both carriers clean for `tb-ts-verify`; an H.264 program reloaded
  to `"16:9"` goes from aspect_ratio_idc 3 to 5 with no blocking finding of the H.264
  verifier. Not verified: a change of the input's own aspect in a running server (no test
  drives the hub with a live input whose aspect changes; the offline test covers the same
  switch started by a reload); 720×480 at 16:9 in a stream (unit tests of its parameters
  only); the refusal of a passthrough plan while the encoder is about to follow its input;
  the GPU host; the modulator; any TV.

### 9.5 Fallback chain **[decided]**

Every program has an ordered chain of sources: live, then standby, then slate with silence
(design-inputs "Robustness"). The selector is a pure state machine evaluated once per output
frame tick.

| Level | Source | Selected when |
|---|---|---|
| 1 Live | The program's configured input | Its mapper session has delivered frames continuously for `promote_after` (default 3 s) |
| 2 Standby | An optional second input, or a looping local file **[proposed]** | Level 1 is unavailable and this source is healthy |
| 3 Slate | A still image (or generated card with the service name) and digital silence | Always available; generated in-process with no dependency on libav I/O |

Rules **[proposed]**:

- Demotion is immediate in effect: when the selected source has no frame due, the frame clock
  repeats the last frame (§5.4). After `hold` (default 1 s) of repeats the selector moves down
  the chain. Short gaps therefore show a freeze, not a slate.
- Promotion requires the higher source to be healthy for `promote_after`, so a flapping input
  does not flap the picture.
- Video cuts between sources take effect on the first frame of the next output GOP, which is
  at most one GOP (0.5 s) away, so every cut lands on an I-frame without disturbing the fixed
  keyframe cadence. Audio crosses over with a 20 ms fade at the same instant.
- Below level 3 there is one more layer, inside the mux, for encoder failure: §6.6.

**The operator's force [built 2026-12-01].** `POST /api/program/<id>/source?force=standby`
(or `slate`, or `auto` to give the decision back) forces a program down its chain: the
sources above the forced level count as unavailable to the selector
(`source::LiveProvider`, `source::Force`), so it moves at the first GOP after `hold` (within
about 1.5 s) by the chain's own rules, sound and picture together (the audio tracks follow
the program's source), and back to `auto` the live input returns once it has delivered for
`promote_after`. Forced to standby, a program whose standby fails still goes to the slate.
It is the control to reach for when a channel's input is bad (a wrong feed, a frozen
picture the input still sends). The force is shown in the metric
`program_source_forced{service}` (0 none, 2 standby, 3 slate), in `/api/state` (member
`forced`), and in `/healthz` (degraded while any program is forced: what airs is not what
the inputs and the file say). It belongs to the program, so a reload keeps it. A restart
starts every program on `auto`: a force answers an incident, and what a restart runs is
the file (a channel that must stay on its standby belongs in the file: its `live_input`).
A program with no input shows the slate whatever the force. Every program that runs has it,
one a reload adds from that reload on (`runtime::Sources`; until 2026-12-06 only the programs
of the start had it, 404 for the others), and the answer is JSON: `{service, force, was,
note}`, or `{error: {code, message}}` (404 `not_found`, 400 `bad_query`).

**A reload changes a program's input [built 2026-12-01]** (§9.6, §13.4). When a reload gives a
role (live or standby) another input, takes its input away, or changes the input's settings
(its address, its kind), the role counts as unavailable to the selector while the program is
on it (`SourceStats::rewired`), as from a failed input, and its queue is not read meanwhile:
the program keeps its last pictures for `hold`, moves down the chain at the next GOP (standby,
or the slate), and comes back up on the new input once that has delivered for
`promote_after`. No picture of the new input is shown before the move down, so the cut to it
is the chain's own, at a GOP. A role the program is not on when the reload comes (a standby
input, a live input while the program is on its standby) needs no move: the new input is
promoted by the chain's rules. The encoder codes the freeze, the standby and the slate as any
other pictures, so the video PID never pauses (§6.6). Sound follows the source as always.

### 9.6 Inputs while the server runs; one input, several programs **[built 2026-12-01]**

`crate::inputs` runs the inputs. An input runs as a *runner*: its socket thread and its
decoder thread, with a stop flag of their own. A network input (RTMP, SRT, UDP, HLS) runs once
whatever the number of programs it feeds: one socket, one decoder worker, one place in the
decoder placement (the governor counts it once, at the highest importance of its programs). A
file input runs once per program and role: each reads the file on its own, as before. Inputs
have typed ids (`ids::InputId`): kept by a reload for an input that keeps its `id` and kind,
also when its address changes.

**Taps.** The decoder feeds one *tap* per program and role (`live::TapTarget`): the program's
video queue and its tracks' routes. Each tap has its own timeline mapper session, so each
program has its own map of the input, its own fallback state (its `LiveProvider`) and its own
audio routes (its tracks' languages and `input_track` against the input's streams). A decoded
picture is one `Arc` handed to every tap; each program's frame store holds it until its own
frame clock has moved past it.

- **Pictures in host memory** (decoded in software, or with no device slot): the hub uploads
  and converts the picture once per program that shows it, into that program's format. The
  cost is the program's own: one upload through the stage area (a 720×480 picture 0.5 MB, a
  1080-line one 3 MB, per program per picture, within the 32 MB a tick may stage) and one
  conversion, as for an input of its own; the decode is saved.
- **Pictures on the card**: the hub converts per program from the same surface, in each
  program's tick. The surface, and the hub's mapping of it (`surface::Shares`), stays while
  any program's frame store holds the picture: the mapping goes only when the last `Arc` of
  the surface is gone, so a surface two programs use is mapped until both have passed it.
  An exported region (CUDA) is held the same way (`surface::RegionLease`), and given to
  another decoder only once the last picture in it is gone.
- **Sound**: each audio stream is decoded once; each tap's tracks take it in their own layout.
  A network input decodes every audio stream it carries, whether a program takes it or not,
  so a program attached later finds its streams open and the worker is not told the streams
  again (which would start its video again at the next key frame, for every program it feeds).
  The one exception is a 7.1 track (E-AC-3 on a parameterized program) taking a stream the
  others take in 5.1: the stream is opened again in 7.1, and every program's decode of the
  input starts again at its next key frame.

**Passthrough on a shared input is refused** by the configuration, with an error at the
input naming the programs and the one that passes. A passing program's gates see every
packet at its arrival and hold its packets `latency` longer before its decoder; the decoder
rests while the video passes (`DecoderFeed::WhenTranscoding`); the mapper is pinned to the
gates' map. Each of these is the program's, and one decode cannot serve it and another
program at once: the other program's pictures would come seconds late, or not at all while
the video passes. Running each program's gates over the same packets would need a second
decode of the input for the other program, which is what an input of its own gives.
A program may not take one network input in both roles.

**By reload** (`InputSet::apply`, SPEC §13.4): the new plan's runners are compared with those
running.

1. Runners the new plan has and the running plan has not (an input added, an input given its
   first program, an input whose settings changed) are started first. Their threads wait
   until every runner the reload stops has ended (`inputs::Stopped`, sealed once all are
   in), so a listener moved to another address, or a port passed from one input to another,
   never meets its old socket. If one cannot start, those started are stopped again and the
   reload fails with nothing changed.
2. Runners the new plan has not are stopped. A runner that passes a program through ends its
   input's session first (`live::run_decoder`): the gates leave passthrough through their
   normal end (the passed stream's switch back to the encoder, its statmux claim released by
   that switch), and the runner ends once the gates are idle (at most 8 s); then every tap is
   told the input closed. Other runners end at once.
3. A program attached to a running input, or detached from it, is a change of the runner's
   taps (`live::Taps`): the runner goes on, and the programs it keeps feeding are not touched.
   A detached tap is told the input closed.
4. Every program role whose input changed is marked rewired (§9.5).

A new listener that cannot bind refuses the reload up front, as `--check --env` does: the
ports the running inputs hold count as the server's own. The first HLS input added to a plant
with no schedule file (and the last one removed) makes the table thread's guide reader of HLS
events again (`TablesChange::hls`); until 2026-12-08 it was refused, the reader made at start
only, and the end-to-end walkthrough could add an HLS input only by a restart
(`reload::plan::tests::inputs_are_live`; on bagel, a server started with no HLS input took one
by a JSON Patch and its program went live on it).

**What a stopped runner gives back**, and how: its threads end and are joined at the next
reload (`JoinHandle::is_finished`); its decoder worker is shut down, and the worker's shared
memory with it; its place in the decoder placement (`decode::Place` on drop); its metric
series (`control::SeriesGroup`); the mappings of its worker's surfaces in the hub, once no
picture holds them (`Shares::prune`); its exported region (CUDA), by its lease. Every
program has its ends (video queues, routes, source state) from the start, so a reload never
makes or drops them.

**Known on HIP (bagel, ROCm 7.2) [measured 2026-12-01]:** the device memory of a decoder
surface the hub mapped (`hipImportExternalMemory` of the worker's DMA-BUF) is not given back
when the mapping is released, although `hipFree` of the mapped buffer and
`hipDestroyExternalMemory` both succeed and the hub's table of mappings stays at 0 to 5. About
0.55 MB stays per 720×480 surface, about 9 MB per input a reload starts or stops with
pictures kept on the card (a storm of 300 input reloads: +912 MB). The same happens to every
worker restart and re-announcement on HIP, reload or not. With the pictures through host
memory (`keep_decoded_on_gpu = false`, a setting until 2026-12-08) nothing grew (STATUS). CUDA (production) does not map surfaces: its decoders write into the
hub's exported regions, which are reused by lease.

## 10. Modulator control and firmware defects

The modulator is managed through CGI forms on a Boa web server, with root FTP and telnet on
the same credential (device §1). Its live configuration is an 8 KB EEPROM image; a text
"config file" on flash is a second copy that the firmware reconciles at boot (firmware §0;
corruption-48 §2).

### 10.1 Client **[decided]**

A typed client: one Rust type per form, parsed from the page and serialized back.

- Session: `GET login.cgi` for a `session_id`, `POST` the login form, then pass
  `?session_id=` on every request. A second Admin login invalidates the first, and the idle
  timeout is 15 minutes (device §2). The client detects the "Logged Out" page and logs in
  again with backoff. The polls go out with the read-only account and the Administrator logs
  in only to write and to check the configuration mode (§10.2 "Logins"). `POST
  /api/modulator/pause` (§13.1, built) holds the writes and the Administrator's logins, so a
  person can work at the web UI as the Administrator. The box holds four Guest logins at a
  time, each until it is logged out or idle for 15 minutes: the supervisor logs out when it
  stops, and after each Administrator visit (`GET status.cgi?logout=1&session_id=…`, the one
  logout the refusal list lets through), and a login refused for want of a place raises the
  alarm `NoLoginLeft`.
- One request at a time, at least 1 s apart, with a 30 s timeout and one retry for reads. The
  box has a 125 MHz soft CPU, and one page fetch was seen to time out once (device §1, §2).
- Writes are whole forms. The client fetches the form, checks that its set of field names is
  exactly the expected one, changes only the intended values, posts every field back, then
  fetches the page again and compares. `statusedit.cgi` zeroes any row missing from a POST
  (corruption-48 §3, "POST truncation" row; §5 item 4). An unexpected field set aborts the
  write.
- Credentials come from a file or systemd credential, never from the TOML file.

Allowed writes **[decided]**: exactly two forms.

| Form | Used for | Rules |
|---|---|---|
| `statusedit.cgi` | Stream URL, name and Pro:Idiom for input slots 1–16 | All 16 rows in every POST, each as the plan says. Names are 1–10 alphanumeric characters, never empty and never containing `,` `-` `.` (manual §4.2; corruption-48 §2 "Triggers and damage") |
| `qamconfig.cgi` | First channel, carrier on/off, QAM mode, plan and level per RF module, CW off | Only as the four-module sequence of §10.3 |

Hard refusal list **[decided]**, enforced in one function that every request passes through
and covered by unit tests that need no network:

| Refused | Why |
|---|---|
| Any request to `admin.cgi` or `admin_redir.cgi`, by any method, except one bare `GET admin.cgi?session_id=<digits>` (spelled exactly, nothing else in query or body) | Holds reboot, flush, delete-config, passwords and every editable network setting (device §11.3). The bare read applies nothing (firmware §4.1) and gives the configuration mode |
| Any URL whose query contains a parameter starting with `btn` | The CGIs read action fields from the query string; `btnReboot`, `btnFlush` and `btnDeleteConfig` act on a GET (device §9) |
| Any change to network or login settings, through any channel | Owner's rule (design-inputs "Facts from the owner") |
| `config.cgi` upload | The restore parser has unbounded copies and index bugs (corruption-48 §3 row L4, §5 item 3) |
| `mode.cgi` writes | The unit is already in MPTS mode; a switch to SPTS would retune RF module 2 from stale bytes (corruption-48 §1 "Knock-on") |
| `eas.cgi`, `license.cgi`, `time.cgi`, `network.cgi`, `errorlog.cgi`, `diagnostic.cgi`, `debug.cgi` writes | Not needed in MPTS mode; EAS actions replace every program (manual §4.5) |
| Telnet and FTP outside the closed set of the program-table patch (§10.4): ten exact command lines, one of them with a pid, and three FTP transfers of two fixed paths | Telnet and FTP are root (device §8). The set has no command that kills or starts a process, reboots or writes outside `/tmp/pokeword`, and none can be added from outside `tb_eqam::table_patch` |

Reads use bare GETs with only `session_id`, which were all exercised safely during the survey
(device §3, §11.3).

#### 10.1.1 Who holds each setting of the box **[decided 2026-12-06]**

The owner's decision of 2026-12-06: "everything on the modulator is ours. totalblonder is
authoritative, the modular [the modulator] is subservient." There is no setting on the box that belongs to
someone else, and no mark that tells this server's slots from another's (the `owner` mark,
`clear_slots` and `write_rf_plan` of the earlier design are gone). Each setting the box
exposes is in one of these classes:

- **Plan-owned, reconciled.** The value comes from the plan (the lineup's
  `[modulator_plan]` and carriers) or from the default stated here. The supervisor reads it,
  and writes it back when it differs (§10.2).
- **Plan-owned, verified, set by hand.** The value is fixed by this design and checked on
  every poll; while it is wrong the supervisor writes nothing at all. It is not written by
  the loop because the write itself is a known hazard.
- **Host plumbing.** Settings that reach or govern the box itself: its addresses, its
  logins, its clock and logging. A blind write in a loop could cut the server off from the
  box, or reboot it, with nothing left to correct the mistake. They are set deliberately, by
  hand or by a one-off command, never by the reconcile loop; the refusal list (§10.1) makes
  the loop unable to send them.
- **Not in use.** Settings that have no effect in MPTS mode or on this unit, left as they
  are and not read.

Actions (buttons that reboot, flush, delete, clear counters, test or force EAS) are not
settings; none is ever sent (the refusal list).

| Setting | Where | Class | Value | Why |
|---|---|---|---|---|
| Stream URL, slots 1–16 | `statusedit.cgi` `streamGroupAddress<n>`; status page Stream column | Reconciled | The carrier's `destination` (`udp://` or `rtp://`) in its slot; empty in every other slot, whatever it holds (a `file:` carrier's slot, a slot no carrier names) | What the box joins and modulates is the plan's |
| Stream name, slots 1–16 | `streamName<n>`; status page Name column | Reconciled | `TB<n>` in a slot with a stream; empty otherwise | The name guards nothing; it is fixed so that the box's own pages say which carrier a row is |
| Pro:Idiom, slots 1–16 | `proIdiomEnable<n>`; status page Pro:Idiom column (`Disabled`) | Reconciled | Off | The box has no license for it (debug.cgi `Pro:Idiom Enable 0`) and nothing this server sends is encrypted. Off is posted by leaving the box out of the POST, as a browser does with an unchecked box |
| SSM source addresses, slots 1–16 | `streamSourceAddress<n>A/B` | Not in use | — | Rendered disabled under IGMPv2 and not posted. A box in IGMPv3 renders them enabled, and the field-set check then refuses every stream-table write |
| First channel, modules 1–4 | `qamconfig.cgi` `outputChannelA`; carriers B–D follow; status page RF column | Reconciled | `[[modulator_plan.rf_module]] first_rf_channel` | The RF plan is the plan's |
| Carriers A–D on/off, modules 1–4 | `outputChannelControl<A..D>`; status page RF column | Reconciled | `carriers_on`; by default on where a carrier is sent to the network, off elsewhere | An unused carrier is off unless the plan turns it on |
| QAM mode, modules 1–4 | `QAMModeA` | Reconciled | `modulation`, default `256b` | Sets each carrier's payload rate (§10.5) |
| Channel plan, modules 1–4 | `QAMMap` | Reconciled | `channel_plan`, default `std` | |
| Output level | `outputLevel` (module 1's page; global); status page heading | Reconciled | `level_dbmv` (required) | |
| CW test carrier, modules 1–4 | `chkCW1` | Reconciled | Off | A test carrier replaces the module's QAM output |
| `mux_sync`'s program table | the unit's RAM, over telnet and FTP | Reconciled (§10.4) | The one-word patch in place | Its own schedule and guards; a pause holds it |
| TS mode | `mode.cgi` `tsMode`; page header | Verified, set by hand | MPTS | A switch retunes module 2 from stale bytes (corruption-48 §1 "Knock-on") and rebuilds every slot. Alarm `NotMpts`; no write of any form while it holds |
| Configuration mode | `admin.cgi` `configMode` (the one bare read, Administrator only) | Verified, set by hand | Manual | Defect B (§10.3). The only form that sets it is `admin.cgi`, which also holds every network setting and password. Alarm `NotManualMode`; no write unless Manual is seen first in the write's own session |
| Control port address, mask, gateway | `admin.cgi` `ipAddress`, `subnetMask`, `defaultGateway` | Host plumbing | — | The server reaches the box there; a wrong value loses the box until IP RESET at the front panel (EQAM-420B.md "Recovery") |
| Local Control 1 address, mask | `admin.cgi` `local1*` | Host plumbing | — | The second management port; EAS triggers arrive on it |
| GigE data port addresses, masks, gateways | `admin.cgi` `ipAddressGigE_2a`, `_2b` and theirs | Host plumbing | — | A changed GigE address reboots the box at once (firmware §4.1); the data VLANs are fixed outside this server (§18 item 1) |
| IGMP version | `admin.cgi` `igmpType` | Host plumbing | — | Changes how the box joins every stream and which fields the stream form renders |
| Administrator and Guest user names and passwords | `admin.cgi` `adminUsername`, `admin…`/`guest…Password*` | Host plumbing | — | The server's own logins (web, telnet and FTP share the Administrator's); a wrong write locks the server out |
| Web login idle timeout | `network.cgi` `loginTimeout` | Host plumbing | — | Sets how long a login holds one of the box's places (§10.1, the Guest limit) |
| Unit name and location | `network.cgi` `unitName`, `unitLocation` | Host plumbing | — | Cosmetic, but posted in one form with `loginTimeout`; not worth a writer |
| Watchdog | `admin.cgi` `watchdogEnable` | Host plumbing | — | Decides whether the box reboots itself |
| Syslog destination, port, levels | `admin.cgi` `logDestination`, `logPort`, `errors`/`info`/`feedback` | Host plumbing | — | Where the box's log goes (§18 item 11); takes effect at the next boot |
| Time server, clock, DST | `admin.cgi` `timeServer`; `time.cgi` | Host plumbing | — | The box's clock stamps only its event log; the PSIP time is the server's (STT) |
| Event-log lines shown | `errorlog.cgi` `showLines` | Host plumbing | — | A display setting of the page the supervisor reads |
| License | `license.cgi` `licenseValue` | Host plumbing | — | Unlicensed options only (Pro:Idiom) |
| Configuration restore | `config.cgi` upload | Host plumbing | — | The restore parser is unsafe (corruption-48 §3 row L4) |
| EAS streams, trigger interface and port | `eas.cgi` `g1/g2EASstreamName1`, `g1/g2groupIP`, `easTriggerEthInterface`, `easTriggerPort` | Not in use | Unset (`UDP://0.0.0.0:0`, port 0, as surveyed) | No EAS source is planned. The form carries the EAS test and force actions as hidden flags in the same POST, and an EAS event replaces every program (manual §4.5); `tb-eqam` has no reader or writer for it. Open: verify it unset from the status page's EAS rows |
| Virtual channel table | `streamconfig.cgi` | Not in use | — | SPTS mode only; in MPTS the box passes the server's tables through. Its stored rows are garbage (device §11.3), its script assumes 64 rows where MPTS renders 16, and the region overlaps the corruption: not posted |

### 10.2 Supervisor

A pure state machine fed by polled pages. Desired state is the whole box (§10.1.1), from the
configuration file (§13.2): TS mode MPTS and Manual configuration mode (checked), the whole
RF plan, and all 16 rows of the stream table (a URL and name per carrier sent to the network,
every other slot empty, Pro:Idiom off everywhere).

| Poll | Interval **[proposed]** | What is read |
|---|---|---|
| `status.cgi` | 30 s | Per carrier: stream URL, name, Pro:Idiom, input present, bitrate, RF channel and on/off, module lock; page header: mode, uptime, temperature (device §3; manual §5) |
| `qamconfig.cgi?slotNumber=1..4` | 5 min | The RF plan as stored |
| `streaminfo.cgi` | 5 min | PMT PIDs, program numbers and stream types the box detects in each MPTS, compared with what we emit (manual §4.3) |
| `diagnostic.cgi`, `debug.cgi` | 5 min | Oversubscription, TS sync errors, buffer overflows, 100 ms timeouts, bitrates (device §3, §11.3) |
| `errorlog.cgi` | 5 min | Event log lines; the log is lost on power loss (manual §5) |
| `admin.cgi` (bare) | 1 h, in a brief Administrator visit (5 min when the Administrator polls); and by every write, first, in its own session | The configuration mode; Administrator sessions only (§10.2 "Logins") |

The RF plan is read from the rendered QAM pages, not from the configuration export, because
the export is known to disagree with the modulators on this unit (device §5).

Drift is any difference between desired and observed state, in any slot or module: a slot
that holds a stream under another name, or a stream in a slot the plan leaves empty, is
drift like any other, and the supervisor writes it over.

**No modes [decided 2026-12-08].** The supervisor always writes back the form whose drift
it sees ("frankly i want apply always", the owner). The `report` mode of 2026-12-06 is gone,
and `[modulator_plan] mode` with it: a lineup that sets it is refused, the key named as
removed. Its three reasons no longer hold: the polls go out with the read-only account
(§10.2 "Logins"), so watching a box takes no Administrator session; the box is wholly this
server's (§10.1.1), and `--check --device` already says, value by value, what the supervisor
would write to a box before a server is pointed at it; and the guards below stand. To hold
the writes, pause the supervisor (§10.2 "Pause"): a paused supervisor still reads, compares
and alarms (`Drift`, raised once with every difference), and a test holds it to writing
nothing whatever differs (`a_pause_writes_nothing_whatever_differs`).

**Guards on a write.** The supervisor does not write blind:

1. Drift must be seen on `confirm_polls` (2) status polls in a row.
2. Nothing is written while the page header says other than MPTS, or while the admin page,
   as last read, shows a mode other than Manual. Every write reads the admin page first, in
   the Administrator session it writes in, and posts nothing unless that read shows Manual
   (§10.3).
3. Writes are rate-limited: one reconcile per 10 minutes, three per day. A reconcile writes
   the RF plan first, then the stream table, one request at a time (§10.1).
4. Each write reads its form first and aborts on an unexpected field set, and reads the form
   and the status page back after posting (§10.1, §10.3).
5. A write that fails after it has posted, that does not read back, or that aborts for a
   cause that will not clear by itself (an unexpected form, a refused request) halts every
   write: the alarm `WritesHalted` with the write's report, an error in the log (`device
   write FAILED`), and no further write until a person resumes the writes (`POST
   /api/modulator/writes/resume`), or the supervisor is started again (a restart of the
   server, or a reload that replaces it). A write that aborts before posting for a
   transient cause (no answer, logged out) raises `WriteAborted` and is tried again no
   sooner than guards 1 and 3 allow.
6. If the same drift returns after three re-applies, the supervisor stops writing and raises
   an alarm, because something else is changing the configuration. This halt is resumed
   the same way.

**Halted writes, and their resume [built 2026-12-06].** While writes are halted,
`/api/state`'s document `modulator_writes` says why: `halted` holds the `reason`
(`write_failed`, `same_drift_returned`), the `form`, the write's `outcome` and `error`,
the `posts` it made, each value it meant and the box read back (`mismatches`: `what`,
`expected`, `observed`; for a returning drift, that drift), and `since_unix`; `/healthz`
says degraded, the halt in words. `GET /api/modulator` gives the same `halted`, and the web UI
shows it with its resume (§13.7.1, §13.8). `POST /api/modulator/writes/resume` lifts the halt: the supervisor's thread
takes it between two requests, and the reconcile is tried again at once, within guards 1
to 4 (the drift confirmed, the write limits counted from the failed write), so a write
that again does not read back halts again. It is its own endpoint, not the pause's
`POST /api/modulator/resume`, which leaves a halt standing: a pause is asked for to work at
the box and ends by itself after its minutes, so a pause's end, or the resume an operator
sends when done at the box, would otherwise re-arm writes against a box that has just
refused one, with no one having read why. A halt is lifted only by a request that names
it. A reload that replaces the supervisor drops the halt with it (the new one starts with
none), as before (`runtime::tests::halted_writes_are_shown_and_resumed_through_the_api`).

The loop sends nothing that §10.1.1 classes as host plumbing: the refusal list refuses every
form but the two above, and a test drives two days of drift in every form and finds no other
request (`host_plumbing_is_never_written_by_the_reconcile_loop`).

**Logins [decided 2026-12-08].** The box admits one Administrator session (a second login
ends the first) and four Guest sessions, each held until it is logged out or idle for 15
minutes (§10.1). The credentials file holds the Administrator on lines 1 and 2 (required)
and a read-only account (the box's Guest) on lines 3 and 4.

- *Polls.* With a read-only account, every page but `admin.cgi` is polled in one Guest
  session, kept and reused for the supervisor's life (one of the four places, never one per
  poll), and logged out when it stops; a restart or a reload of `[modulator]` is one new
  login. A person can read the box's pages, or work at it as Guest, beside it.
- *Administrator visits.* The Administrator logs in only for a write or for the check of the
  configuration mode, and holds the session only for that. A visit is one job of the client,
  with no poll in its middle: `GET login.cgi`; log in; read `admin.cgi`; for a write, go on
  only if that read shows Manual (defect B, §10.3), then the write's own reads, posts and
  read-back (§10.1); then log out. A write is due only after its guards (below) hold.
- *A person holding the Administrator session.* The login page says so (device §2). A check
  gives way at once and is tried again at its next time; it never logs the person out. A
  write gives way for 15 minutes, with the alarm `WriteWaitingForAdmin` ("Modulator write
  waiting for the admin session"), then takes the session over (the person is logged out),
  as the supervisor did before when it lost its session to a person; the alarm clears when
  the write logs in. Polls go on meanwhile. A person who needs the session for longer pauses
  the supervisor.
- *Without a read-only account* the supervisor polls and writes as the Administrator in one
  session held for its life, as before this decision, reads `admin.cgi` every 5 minutes in
  it, and says so in its log at start. A write still reads `admin.cgi` first.
- `--check --device` is one more login of the polling account, logged out when it is done;
  it never logs in to the web interface as the Administrator. It and the log at start say
  which account polls and which writes. The program-table patch logs in over telnet and FTP
  (§10.4), which do not count against the web logins.

**The configuration-mode check [decided 2026-12-08].** Manual mode is checked at write time,
in the write's own session: that is defect B's guarantee, and it needs no other read. It is
also checked between writes, by a brief Administrator visit at start and then every hour
(`admin_check_interval`), so the alarm `NotManualMode` is raised when the box is out of
Manual mode even while nothing is written; a box in sync is not written for days, and the
alarm would go unseen until the next drift. The cost was weighed against logging a person
out: the visit reads the login page first and gives way when an Administrator is logged in,
so it does not end a person's session, but for a window of about a second between that page
and the login post (a person who logs in during the visit ends the visit instead); it costs
three requests an hour. A visit on every poll would hold the session as before, and one only
at write time would leave the alarm unknown between writes.

**Pause.** `POST /api/modulator/pause` holds the writes and the Administrator's visits for
its minutes; a write or a check queued and not started is withdrawn and decided again when
the pause ends. With a read-only account the polls go on, so the drift and the alarms stay
current; without one the polls stop too, since each holds the Administrator session. A
person pauses to work at the box as the Administrator without being written over or logged
out by a write; reading the box needs no pause.

A drop in uptime means the box rebooted; that triggers an immediate full comparison, and a
visit for the program-table patch (§10.4). A rebooted box that lost its stream table or RF
plan is written back to the plan within the guards above.

### 10.3 Firmware defects A and B

Defect A: a QAM Config save writes RF-channel bytes through an index that is right for only
one of the two tables. In MPTS mode a save for module *m* writes the MPTS table correctly and
overwrites SPTS-table records of other modules. `mux_sync` later retunes modulators from the
table of the current mode. Confirmed in disassembly and by the bytes in this unit's EEPROM
(corruption-48 §1, §8).

Mitigation **[decided: save order]**, as implemented by the client:

1. Verify the page header says MPTS. Never write `mode.cgi`.
2. Save QAM Config for all four RF modules, 1 to 4, in one operation, every time any of them
   changes. A single-module save does not exist in the client's API. Saving all four in the
   current mode also repairs stale RF-channel bytes (corruption-48 §1 "Aftermath"; §5 item 2).
   On this unit the stored MPTS RF channels for modules 2 and 3 are zero while the modulators
   are tuned (corruption-48 §1 "Live fingerprint"), so this sequence is also the first
   supervised write.
3. Read all four pages back and compare; then compare the status page's RF column.
4. In MPTS mode the stray bytes land only in the unused SPTS table, so Unit Name and Location
   are not at risk; they would be if module 4 were saved in SPTS mode (corruption-48 §1).

Defect B: at boot, in Automatic configuration mode, `update_config` parses the flash config
file and overwrites every stream record with what it parsed, zero-filling records that have no
line. This unit is in Automatic mode and holds a 48-line file in a format the firmware
mis-parses (corruption-48 §2). What exactly it wrote at the last boot is not fully explained
(corruption-48 §2 "Open discrepancy").

Mitigation **[decided]**: Configuration Mode is set to Manual before the first configuration
write (design-inputs "Decisions so far"; corruption-48 §5 item 1). That setting lives on
`admin.cgi`, which the client refuses, so the owner makes this one change by hand. What a
save of that form writes is now known (firmware §4.1): only the fields in the POST are
applied, so the save carries Manual mode together with the GigE re-addressing (§18 item 2).
The supervisor confirms Manual mode by that one bare read of `admin.cgi` (§10.1), which only
an Administrator session may make: every write makes it first, in the session it writes in,
and posts nothing unless it shows Manual; a brief visit every hour makes it between writes
and alarms unless the mode is Manual (§10.2 "The configuration-mode check", §18 item 3).
Independently, the supervisor treats the
event-log line "Difference detected in Config File" as an alarm and re-checks everything after
any reboot.

### 10.4 The program table that overruns its memory, and its patch

`mux_sync` rebuilds a per-stream program table every 30 s but clears only a few
bytes of it and appends entries without limit (corruption-48 §2a).
With input streaming, each program's write position advances 8 bytes per elementary stream
per pass, through the following records and then past the end of the heap block into other
memory; the CPU has no memory protection. The defect is proven in disassembly and seen on
the live unit: at 97.5 h of uptime the two programs of stream 1 were writing 19 KB past the
end of the table's mapping (corruption-48 §9). Nothing had broken, because the table sits in
a 256 KB allocator block and the writes were still in that block's unused part [I]; they
leave the mapping after about 86 h and the block at about 149.5 h of uptime with that line-up
(corruption-48 §10.1, §10.3). The table is never read by anything, so the only harm of the
defect is where the stray writes land. This is the defect that best fits the friend's report
of corruption in MPTS mode (corruption-48 §0).

Nothing in the configuration prevents it (corruption-48 §2a "Workarounds"). The mitigations:

| Option | What it does | For | Against | State |
|---|---|---|---|---|
| 1. Patch the running `mux_sync` in RAM (corruption-48 §10) | One instruction changed (`slli r6,r2,2` to `muli r6,r2,2312` at text + 0x1494) so each pass clears the whole table. Written into the live process by a small program uploaded over FTP and run from telnet | Removes the defect; an overrun table recovers in the next pass; no process is stopped, no file or flash changed; both states of the one word are valid | Lost at every boot and at a restart of `mux_sync`, so it must be put back; needs the Administrator telnet and FTP login | **Chosen.** Proven in emulation; applied by hand to the live unit on 2026-12-02 (corruption-48 §10); kept in place by the server, below |
| 2. Patched file in the RAM file system, `mux_sync` restarted | The same instruction in `/bin/mux_sync`, then `kill` and start | Resets the table too | A kill at the wrong moment leaves a semaphore taken for good; a new `mux_sync` takes every carrier off the air for about 36 s as it starts, and the PCR begins again from zero (seen on the unit on 2026-12-02, corruption-48 §10, when one was killed and started from the telnet shell to test the server) | Rejected: the server has no operation that kills or starts a process |
| 3. Reboot on a schedule | Reboot the box (telnet `epcs -c`, manual §7) at a quiet time, more often than the time to leave the block | Uses only vendor-documented behavior | Every carrier is off the air for one boot time (not yet measured). Each reboot runs defect B unless Manual mode is set. The safe interval depends on the line-up | Not built |

**The server keeps the patch in place [built; run against the unit on 2026-12-02: after a
boot, after a `mux_sync` killed and started again without one, and with no `mux_sync` to
patch: corruption-48 §10, the last sections].** While it
supervises the modulator it visits the unit over telnet and FTP as the Administrator, checks
whether the patched instruction is there, and writes it if the firmware's is there and every
guard holds. A pause of the supervisor holds it, as it holds the writes of the web forms.
The decisions are a state
machine without I/O in `tb_eqam::table_patch`; `totalblonder::device::unit_link` moves the
bytes.

A visit is made:

- when the supervisor starts, once it has read the unit's status page;
- at once when the supervisor sees the unit's uptime fall (a boot: §10.2), once the unit has
  been up for 2 minutes (`mux_sync` may not have started before);
- `[modulator.program_table] check_interval_min` after a visit that found the patch in place
  and the table cleared (360, 5 to 720). This is what catches a `mux_sync` started again
  without a boot, which nothing on the unit does by itself (`init` does not respawn it,
  corruption-48 §10.4). The default is 6 hours: the table needs about 86 hours to leave its
  mapping with the mix of 64 sessions of 2026-12-02 and, by the same arithmetic, more than 40
  with every carrier full (16 to 24 bytes a pass per program, 111 KB from the last MPTS
  record to the table's end), so 6 hours is a seventh of the shortest of those times, at four
  clear-text Administrator logins a day;
- 75 s after a visit that wrote, and after one that found the patch in place with the
  table's counters still high, twice at most: `mux_sync` makes a pass every 33 s, and the
  first patched pass clears the table;
- after a visit that failed (the unit not answering, a broken connection, no `mux_sync` yet
  or none any more), 1 minute later, then 2, 4 and so on up to the check interval;
- after a visit that a guard refused, one check interval later. A unit with another firmware
  is not asked again in a loop.

It makes none while the supervisor is paused (§13.1), while the unit is not reached, or with
`patch = false`.

The guards of a visit, in the order they act. Each must hold before the next step is taken,
and none is skipped on any visit:

1. `/proc/version` and `/etc/version` hold the strings of firmware 1.1.13.
2. `ps` shows exactly one `/bin/mux_sync`. Its address map has exactly one region of the
   table's size (0x25000) and exactly one other region large enough for the program.
3. `/bin/mux_sync`, fetched over FTP, has the size and SHA-256 of the 1.1.13 binary.
4. The tool (`pokeword`, 844 bytes, embedded in the server; `tools/tablepatch/pokeword.S`)
   is uploaded to `/tmp` with a parameter block that cannot write (mode word 0), read back
   over FTP and compared before it is made executable.
5. On the unit the tool compares 17 words with what they must be (the program's header, ten
   words around the instruction, three of them calls whose encoding depends on the load
   address, the instruction that loads the table's size, the allocator's size word in front
   of the table), then the instruction itself, which must be exactly the firmware's or the
   patched one. It prints the counters of 24 program slots of the table.
6. Only when that reports the firmware's instruction is the tool uploaded again with mode
   word 1, read back and compared, run again without its argument (it must report the same),
   and then run with its argument `w`: the two switches of the tool, both needed for its one
   store. A visit that finds the patch in place never puts a writing image on the unit.
7. The tool is run again and must report the patched instruction.
8. The tool is removed and `/tmp` listed; the file must be gone. This is done on every path
   once the file may exist, including a stop of the server in the middle of a visit, with one
   new telnet session for it if the first broke. A file that could not be removed is
   reported, and the next visit removes it first.

What can be sent on the two root channels is a closed set, bounded the way the web requests
are (§10.1): the adapter can only carry out an `Operation`, only a visit can make one, and
there is none that takes a command line or a path from a caller, a file or the unit.

| Channel | Everything that is ever sent |
|---|---|
| Telnet | The Administrator's user name and password at the login prompts; `ls /tmp`; `cat /proc/version`; `cat /etc/version`; `ps`; `cat /proc/<pid>/maps` (the pid one to five digits read from `ps`); `chmod 755 /tmp/pokeword`; `/tmp/pokeword`; `/tmp/pokeword w`; `rm /tmp/pokeword`; `exit` |
| FTP | `USER`, `PASS`, `TYPE I`, `PASV`, `QUIT`; `RETR /bin/mux_sync`; `STOR /tmp/pokeword` (the embedded tool with its parameter block filled in from the address map); `RETR /tmp/pokeword` |

No operation kills or starts a process, reboots, or writes any path but `/tmp/pokeword` in
the RAM file system. The one change to the unit is the tool's single aligned word store at
the instruction's address: the word there is the firmware's or the patched one, both valid
programs, with no state in between (corruption-48 §10.4).

Sessions. A visit is one telnet session and one FTP session per file (three, or five when it
writes); each FTP session ends with its transfer, the telnet session with the visit, on every
path. Nothing is known to limit telnet or FTP logins as the web interface limits its own
(`inetd` starts one process per connection; it refuses port 21 for about a minute after many
connections in a row, device §8). Every operation has one deadline (20 s; 3 s once the
server is stopping) and a bound on what is read.

Credentials. The unit's telnet and FTP take the web interface's Administrator login (device
§8), so the patch uses lines 1 and 2 of `credentials_file` (§13.2), also when the web
interface is polled with the read-only account of lines 3 and 4. The password is written to
the telnet and FTP sockets and nowhere else: no log line, error, metric or file holds it.
Both protocols are clear text; the network between the server and the unit's control port
carries the password at every visit.

What the supervisor knows afterwards. With the patched instruction in place every pass
clears the table, so the table cannot grow. `device_seconds_since_table_reset` is how long
the table can have gone without being cleared: since the unit's boot, or since the last visit
that found the patched instruction and no counter above what a cleared table holds (16),
whichever is later. The alarm `ProgramTableUncleared` is raised when that passes
`[modulator.program_table] alarm_after_h` (24; 0 for no alarm).

| State | `device_table_patch_in_place` | `device_seconds_since_table_reset` | Alarms |
|---|---|---|---|
| Patch confirmed in place, table cleared | 1 | Falls to 0 at each good visit; at most the check interval | None |
| Written, effect not seen yet (75 s to 150 s) | 0 | Still counting from the boot or the last good visit | `ProgramTableUncleared` if it was already raised |
| In place and the counters stay high after two more looks | 0 | Counting | `TablePatchTrouble(NotEffective)` at once; `ProgramTableUncleared` at the limit |
| A guard refused (another firmware, another binary, an unexpected map or word, the telnet login not accepted) | 0 | The unit's uptime | `TablePatchTrouble(Refused(…))` at once, raised once; `ProgramTableUncleared` at the limit. Nothing is written |
| Visits fail (telnet or FTP not reachable, no `mux_sync` found, a damaged upload) | 0, or 1 if a visit before had confirmed it and no boot was seen since | Counting from the last good visit | `TablePatchTrouble(Failed(…))` from the second failure in a row; `ProgramTableUncleared` at the limit |
| The unit has booted | 0 until the next good visit | The unit's uptime | `Rebooted`; the others as above |
| `patch = false` | No value | The unit's uptime | `ProgramTableUncleared` at the limit |
| The file could not be removed from `/tmp` | As the visit found | As the visit found | `TablePatchTrouble(LeftBehind)` from the second visit in a row |

A unit that cannot be patched while its table grows therefore raises two alarms: the reason
at once, and the table's own at the limit, which stays until a visit confirms the patch or
the unit boots. A write is logged once at `warn` with the address, the old and the new word
and how far the table had grown (`device.table_patch_write`); every visit is one
`device.table_patch_visit` event, a warning unless it found the patch in place and the table
cleared. Metrics: §11.3.

The settings (`[modulator.program_table]`: `patch`, `check_interval_min`, `alarm_after_h`)
are taken in place by a reload (§13.4). Turned on, a visit is due at once; turned off, the
unit is not visited again and the patch already in its memory stays until its next boot.

`totalblonder --check --device` also looks at the patch, with a visit that has no
writing step, and says whether the server would write.

Verified. `tb-eqam`'s unit tests run the visit and the schedule against a model of the unit:
every guard refusing, a failure and a stop at every operation, the back-off, a boot during a
visit, the settings reloaded. `crates/totalblonder/tests/table_patch.rs` (ignored by default:
it needs the firmware's files) runs the server's own telnet and FTP, and the supervisor's
whole thread, against `tools/tablepatch/fakeunit.py`: the firmware's real `mux_sync` in the
Nios II emulator behind a telnet and an FTP server, where the uploaded tool really executes.
It shows one store at the instruction's address on an unpatched unit, the table's counters
back at 2 after the next passes, a later visit that stores nothing and uploads no writing
image, the patch written again after a boot and after a `mux_sync` loaded at another
address, and nothing left in `/tmp`. `tools/tablepatch/build.py` holds the embedded tool to
its source and checks its disassembly; the crate's tests hold its SHA-256. **Not verified:**
the server's visits on the real unit. The live unit is firmware 1.1.13 and has had the patch
since 2026-12-02 (by `tools/tablepatch/apply.py`, which stays as the tool for work by hand:
it alone can revert), so the server's first visit there should find it in place and write
nothing.

### 10.5 Room for the box's own packets **[built]**

The box sends packets of its own in each carrier and does not make room for them. A carrier
sent at 38.8 Mbit/s (276 ppm under the payload rate, the first default) left it too little:
its buffer grew a little every second, so every stream reached the cable later and later
against the box's own PCR, until audio and then video came after their time stamps. The box
then counts one "Timestamp Error" (`debug.cgi`) and drops about half a second of the carrier,
and starts again. Measured on nixark on 2026-11-29 through an HDHomeRun, next to a capture of
the server's own output, which was on time throughout:

| Carrier | Delay added per second | Time between drops |
|---|---|---|
| Two programs (bars) | 1.0 ms | about 8 minutes |
| Five programs | 1.7 ms | about 110 seconds |

So the box needed about 0.13 % of the payload rate for two programs and 0.2 % for five. What
its packets are is not known. At 38.6 Mbit/s the delay stayed where it was on both carriers.
The carrier rate defaults to 38,600,000 (0.54 % under the payload rate, to 100 kbit/s) and
is refused above 38,694,269 (0.3 % under); with 64-QAM Annex B the same rule gives 26.8
Mbit/s (`[tuning.output] carrier_rate_bps`, derived per carrier from its RF module's
modulation). Experiment 5 of §16 (the behavior near the ceiling) would give the
exact figure; the supervisor could also watch the Timestamp Error counts.

**At video switches [explained 2026-11-30, below].** On the plant, each switch between a
passed DVD stream (720×480) and its encoder (704×480) dropped 492 ms of every program on the
carrier when it reached air, three times out of three, while PMT version switches and audio
switches did not; the server's checkers find nothing. An experiment (`--experiment FILE`, GUIDE §13,
not for production) makes switches on a schedule and changes one property of a switch at a
time (the new stream's lead, the gap, the end code, the mux's rate and D), and logs each
switch on the carrier with the times needed to find it in the RF (`tb_mux::SwitchReport`).
One property it does not change: a new session's GOP time codes start again
(`GOP-TIMECODE-CONTINUITY`, S4, at every switch).

**When a video PID runs dry [measured 2026-11-30; built: §6.6].** The same drop (one
"Timestamp Error", about 0.4 to 0.6 s of every program of the carrier, audio and tables
included) comes when a video PID runs dry by the box's reckoning. Measured on the plant with
an experiment (GUIDE §13) over 11 runs and about 330 events, with no exception,
against captures of the server's own output: with `dry` = the PCR time of a video PES's first
packet less the largest DTS of the PES before it on the PID, the box drops the carrier when
`dry > c`, where `c` is a slack of its own. `c` was 121.7 ms for streams well under their
rate and about 0 for a stream at its cap (a passed DVD stream at 7.86 of 8 Mbit/s), so real
content must be taken to have `c = 0`. H.222.0 allows it (the decoder's buffer may run
empty between access units), so `tb-ts-verify` saw nothing. What it explained:

| Event | `dry` | Box |
|---|---|---|
| MPEG-2 encoder switch (new stream's first DTS = old last DTS + D + 3 frames, entering D before its DTS) | 100 to 142 ms | drops every time |
| The same with `switch_fill = "repeats"` (the old stream's cadence goes on until the frame before the new one's first picture) | below −380 ms | never |
| H.264 splice (`not_before` = old last DTS) | 0.0 | clean so far, no margin |
| Out of passthrough for a passed stream that codes vbv_delay (no fill then) | above 0 | drops every time |
| Pictures withheld (a pause; in production an encoder that does not deliver, the late drop up to a key frame, a restarted x264 worker, a shed burst) | the hole less the next access unit's entry lead (458.75 ms for 480i MPEG-2 at 4 Mbit/s, 229.4 at 8, 305.8 for the DVD stream, 500 for H.264) | drops whenever above `c` |
| Steady state, our encoders | −400 to −480 ms | never |
| Steady state, the passed DVD stream at its cap, PES back to back | 51 of 6,980 PES within 33 ms of 0, never above it | never |

Since 2026-11-30 the mux keeps every video PES at least 66.7 ms before that edge by
construction (§6.6), the fill of a switch is the production behavior (§12.1, §9.4), H.264
splices enter 76.7 ms before the old stream's last DTS, `tb-ts-verify` checks the rule
(`EQAM-VIDEO-DRY`), and the server exports the margin per program
(`video_buffer_dry_margin_microseconds`). The scripts and captures of the investigation are
not in the repository; the plant runs that confirm the construction are listed in STATUS.

**A passed stream at its cap [measured 2026-12-01, built: §6.4, §6.6, §9.4].** Three runs on
the plant with the DVD stream passed (6 Mbit/s CBR, vbv_delay coded, at its cap), one
steady and two with passthrough held off 10 s of every 30 (an experiment), against
captures of the server's output and of the RF:

| Seen | Measured | Cause | Now |
|---|---|---|---|
| The passed stream's PES close to the edge in steady state | `dry` −30 to −4.5 ms (the box's slack for a stream at its cap between −2.8 and +4.2 ms), its start up to 84 ms after its own vbv_delay schedule; an even flow at its ceiling | The stream began up to 155 ms after its plan at the switch into passthrough, queued behind the outgoing encoder's last pictures (its frame coded again, full size at its cap), and at its ceiling, barely above its own rate, never caught up; the gate's plan itself lagged the ceiling's by up to a frame period | The encoder ends at its last picture and the mux repeats (§9.4); the plan keeps the own schedule and the margin where the ceiling allows; on bagel no passed PES within 66.7 ms |
| The box's lead dips about 30 ms at every exit from passthrough, back after about 6 s | The exact T-STD of the capture: from the gate's decision to leave, EBn full and MBn holding 9 to 10.4 kB, 2 s long | The grant raised for the encoder that follows hurried the passed stream's tail | The tail leaves at its planned rate (`VideoAu::max_bps`), MBn and EBn within vbv_buffer_size (§6.4) |
| An encoder at its 8 Mbit/s cap after an exit | its back-to-back PES at `dry` −19.3 ms while the box's lead was about −17 | A capped stream ends pictures just before their DTS | A passthrough program's encoder keeps the margin free (§6.6) |
| 12 pictures dropped as late inside passthrough, twice a cycle of the clip | an I picture of 57 kB reached the head of the queue 62 to 67 ms before its DTS, 79 ms needed | The late start at the switch, 11 s before | As the first row |

The box's own lead on a passed stream at its cap moves by tens of milliseconds as it
retimes (`c` from −30 to +60 ms through a passthrough segment), so the server keeps the
margin of §6.6 for passed streams too, wherever the stream's ceiling allows it.

**The construction on the plant [measured 2026-12-01].** The build of §6.6 and §9.4 at
commit `5996060`, on the EQAM-420B with an HDHomeRun, the wire and the RF captured for the same
minutes (STATUS §1.6d):

| Run | Measured |
|---|---|
| The DVD stream passed, 300 s | worst passed `dry` −73.0 ms over 9,424 PES, none above −66.7; the only encoder PES above −66.7 was −59.8 ms, at the startup raster switch; no Timestamp Error after the startup; margin at the box's output at least 85.6 ms |
| Passthrough blocked 10 s of every 30, 420 s, twice (15 exits each) | no late drop; worst passed `dry` −73.1 ms; worst encoder PES after an exit −72.3 ms (−19.3 before); the box's lead `c` +0.4 to +50.7 ms from 3 s before to 6 s after each exit (it dipped 25–30 ms before, 57–75 ms before the MBn/EBn model); no drops on carriers 1–4 |
| A stream at its cap, before the margin work | the box's edge between −2.8 ms (clean) and +4.2 ms (drop) |

So the margin of 66.7 ms holds on the plant with room. Still open: every server start costs one
PCR gap of 407 ms per carrier, and in several runs two carriers lost a further ~1.36 s about
2.4 s after the start with nothing unusual on the wire. Not measured on the plant: H.264
passthrough's entry, 0xFFFF streams in real time, a passed stream beside production programs
on one carrier.

### 10.6 Who sends each datagram at its time **[built]**

The pacer thread sent each datagram itself, at its time: a thread of a general-purpose
scheduler waking 3,700 times a second for each interface, with a datagram more than 5 ms late
given up. On nixark (a KVM guest) it woke up to a few milliseconds late several times a
minute, also as a real-time thread: the scheduler trace showed its CPU idle and slow to wake.

Where it can, the server now hands each datagram to the kernel 8 ms ahead with its transmit
time (`SO_TXTIME`), and the interface's `fq` queueing discipline sends it then, from the
kernel's own timer. The thread may come to a datagram 8 ms late, and 5 ms more, before the
stream shows anything. Only `fq` sends at a transmit time; any other queue would send the
datagrams as it gets them, 8 ms of them in a burst, which the modulator must never see. So
the server asks the kernel which queue the carrier's interface has (rtnetlink) and falls
back to the thread when it is not `fq` (`[output] pacing`: `auto`, `kernel`, `thread`).

Measured on nixark at the interface (tcpdump, 40 s of carrier 9, six programs, 16 vCPUs):

| | Thread | Kernel |
|---|---|---|
| Departure against the ideal time, 1st to 99th percentile | −34 to +26 µs | −5 to +10 µs |
| Gap between datagrams (272.75 µs), 1st to 99th percentile | 223 to 327 µs | 264 to 282 µs |
| Worst departure | 2.3 ms late | 1.5 ms late |
| Gaps over 1 ms | 9 | 3 |

What is left are stalls of the whole virtual CPU, which stop the kernel's timer too.

### 10.7 Where an input is decoded, by measurement **[built]**

An input's first place came from a table of the card's decoder (capacity by codec and size,
measured one kind at a time), and it stayed there however late its pictures came. On nixark
with 50 inputs the table put 15 on a decoder that then stood half idle, and with all on the
card nothing moved the ones that made it late. Now (`placement.rs`; the table's first place, `placement = "table"`, was never the default
and is gone) every input the card has memory for starts on the card's decoder, each input's
thread counts the pictures that come out of its decoder after the hub needed them
(`decoded_late_pictures_total`), and one governor moves inputs between the card, software,
and key frames only (the input's other packets are not decoded: a picture or two a second,
its sound whole; an input is never taken off the air):

- the inputs on the card late (over 5 % of their pictures in 3 s): one goes to software, the
  one that takes the most off the card among those a software decoder holds, if the machine
  has cores to spare (`spare_cpu_cores`, against the idle time in `/proc/stat`); else the
  input of the lowest `priority` goes to key frames;
- a software input late by itself: to key frames;
- one move every 4 s; after a minute without late pictures one input goes back up, and one
  that comes down again soon is held down twice as long the next time (to half an hour);
- no place is one an input cannot leave: whatever brought it down, an input goes up again
  when its hold is over, no place is behind and there is room above it (cores for software,
  the card's decoder for the card). That holds for an input that was late in software by
  itself too: it is tried there again at its doubling hold, and the other inputs do not
  wait for it. An input left at key frames for good has been refused in all but name;
- an input's first ten seconds are not counted, as the ten after a move are not: its decoder
  has just been opened, and at the server's start so has every other input's;
- the wait before an input goes up is the governor's own as well: it doubles (to half an
  hour) each time a place falls behind after an input went up, and is a minute again when
  an input leaves. The input that comes down is seldom the one that went up, so the hold of
  each input did not stop a full card from being tried every minute.

A trial of a full card still costs the inputs on it late pictures and sound, however rare.
The time its pictures come out ahead does not say that a decoder is nearly full (on nixark
350 ms and more to spare at 40, 41 and 42 inputs on the card, 20 ms within seconds of the
42nd), but the card does: its decoder was at work 89 % of the time at 40 inputs, 92 % at 41,
93 to 98 % at 42. Where the card says (NVML, `tb_device_gpu::nvml`; one NVIDIA card), an
input goes up to it only while the decoder was under 80 % over the last minute
(`decoder_card_use_percent`), and a full card is not tried at all; and a card at 88 % or
more gives an input to software before a picture is late. (At 85 % for the first rule and
none for the second, the late pictures of the start left the card at 88 to 90 %: an hour
without a late picture in one run, and in another an input that went up at 84 % and a card
behind eight minutes later, twice.) Where the card does not say, the trial and its doubling
wait remain.

A program whose input is given key frames only (the governor's lowest place, a decoder that
is behind, the wait for a key frame after a move) keeps its input on the air: the decoder's
thread says so (`LiveEvent::Sparse`), and the fallback chain (§9.5) then takes a picture that
stays for a healthy source, where a second of repeats otherwise means the input is gone.
Without that word an input with key frames more than a second apart went to its slate, and
its sound with it, each time its decoder was spared packets. An input that stops altogether
ends the allowance when it has sent nothing for 0.6 s (`live::AWAY`, the packet hold; the
thread says `LiveEvent::Away`, and says the input is sparse again once packets come): its
program then moves down the chain after `hold` and at the next GOP, as for any input that
stops (§9.5). An input at key frames only still sends every packet (only its decoder is
spared them), so a gap of arrivals is the input's own. (Until 2026-12-06 the allowance ended
with the input's session, which a transport ends only after its idle timeout: 5 s for UDP and
RTP, then the packet hold. The sentence here said "an input that stops altogether ends its
session as before, and that ends the allowance", which did not say when; on bagel a relay
stopped under load, at key frames only, kept its program on the frozen picture for 7.2 s
before it moved to its standby. `source::tests::an_input_at_key_frames_only_that_stops_gives_way_within_hold`.)

The wait after a move is every move that changes where the input is decoded (the card or
software, either way) and every time the worker is told the streams again within a session
(the input admitted again as another kind, a program attached that takes another stream):
the worker opens the decoders anew, and the video's pictures stop until the next key frame.
Nothing goes to the decoder until that key frame (`decode::Place::pass`), and the thread
says so. (Until 2026-12-06 only leaving key frames was such a wait. On bagel a clip with key
frames 8.3 s apart, moved from the card to software, still had every packet sent to the
reopened decoder and its program was told nothing: no picture for a second, then the slate
for 5 s; a standby moved so lost its run, and its program showed the slate with the standby
delivering. `decode::tests::a_move_between_the_card_and_software_waits_for_a_key_frame`.)
The program then shows the input's last picture until the key frame: a freeze of up to a
key-frame interval, not the slate.

An input admitted to the card whose stream the card's decoder does not take (its profile, its
size, no decoder session left) is decoded in software by libav's fallback, which the worker
says in every picture. The governor counts it in software from the first such picture
(`decode::Place::decoded_in_software`): its late pictures are a software decoder's, so late
by itself it goes to key frames, and it is not moved up to the card again while its input
runs. (Until 2026-12-06 it stayed a card input for the governor. On bagel a relayed MPEG-2
stream that VA-API refuses (profile 4), late in software under load, read as "the card's
decoder is behind", and the governor moved the clips of other programs off the card, one
every 4 s, each a reopened decoder and a wait for a key frame; one program on another
carrier went to its slate. `live::tests::a_stream_the_card_does_not_take_is_counted_in_software`.)

Measured on nixark, 50 inputs on looping clips (a third of 1080 lines), eight to a worker: all
start on the card, whose decoder is at 100 %; after 90 s and 15 moves 36 are on the card and
14 in software, none at key frames, the decoder at 75 %, and no picture is decoded late after
that (19,237 were in the first 90 s). An input that has just moved is not counted for ten
seconds: the first version judged it at the next step, by the pictures of its own move, and
sent half of the moved inputs on to key frames as "late in software", though every one of
the clips decodes in software at five times real time or more on one thread.

A picture decoded in software by a worker that has the card's context does not come through
host memory: the worker uploads it into its input's region itself (as NV12 or P010), on that
input's own thread, and the hub binds it like one decoded on the card. A device pool with
every slot taken (the pictures the parent has yet to show) is waited for, 100 ms at most,
before the host path takes a picture. Through host memory, the hub's one thread copied every
such picture into its upload area, 32 MiB a tick at most. Measured on nixark with the same 50
inputs (13 in software), 60 s after settling, next to a Plex library scan: ticks late 9.6 %
before and 1 of 3,598 after; pictures not coded 2.74 % before and 0.04 % after; pictures
that waited a tick for upload room 14,306 before and none after; the hub's own work before
the tick's kernels 2.7 ms before and 0.4 ms after.

An input's packets are decoded in their order by one thread of the worker, and its time line
is that of its decoded pictures: a decoder that cannot keep up takes the input's sound with
it. So a decoder that delivers a picture with less than 60 ms to spare gets key frames only
until one comes with 150 ms to spare, and then every packet from the next key frame; the
packets it is spared count as late pictures for the governor
(`decoder_behind_packets_total`). A key frame sent with nothing after it (this, and the
governor's lowest place) is handed out at once (`PacketRef::alone`: the worker drains the
decoder and starts it and the stream's parser anew); left to the decoder's delay it came out
seconds late, which moved the input's time line and left its sound outside the sample
clock's buffer: an input at key frames had no sound for as long as it stayed there. Every
such key frame must give its picture with its own time, since those pictures are the only
measure of whether the decoder is ahead again. (With the parser flushed and fed again, every
other key frame of an H.264 input gave no picture and the rest came with no time or the time
of a key frame one or two before: each read as late, so an input once behind or at key
frames was never found ahead. On nixark, 64 inputs: one of 16 in software was behind for a
moment two seconds after the start, was moved to key frames for the packets it was spared,
and stayed for the twenty minutes of the run, with six minutes of its sound filled in.)

The sound that is missing is counted: `audio_underruns_total` and `audio_fill_samples_total`
(samples sent as fill because the source on air had none). Measured on nixark with the 50
inputs, 240 s from the start, next to Plex transcodes: fill 48.9 M samples before (20 s a
track, most of it in the first 90 s while the card's decoder is overloaded and inputs are
moved off it) and 4.9 M after (2 s a track); pictures decoded late 22,223 before and 2,746
after; audio blocks given up from a backlog 166 before and none after. In the 100 s after
settling the fill is 0.9 M before and 0.8 M after; what that remainder is has not been
found (the clips loop every 20 s, and a new session's sound waits for its first picture).

That remainder was the loop itself: each pass of a file was a session of its own (the
decoders opened anew, the time line started again from the first decoded picture). An
input's time stamps now run on across a jump (`continuity`): a decoding time that goes back
by more than 0.5 s, or forward by more than 1 s beyond what the wall clock explains, is a
splice, and the stamps after it are moved so that the first picture follows the last one by
one picture's time, the sound with it. The decoders, the time line and the sample clock see
one input that never stopped; streams announced again unchanged in a session that has not
ended leave the decoders open. A file input no longer ends its session at the loop point and
paces each pass on from the end of the one before. Each stretch between jumps is a run, by
which subtitles are timed. Measured as above, 100 s after settling: 250 jumps carried over
(`input_time_jumps_total`), new time line sessions 5 where there were about 250, fill 0.09 M
samples where there were 0.84 M (2 s over 50 programs); over the whole 240 s, 1.7 M where
there were 4.9 M.

## 11. Monitoring
Three layers watch the output, from nearest to furthest: a checker on each mux's own output
before it is sent, the modulator's status pages (§10.2), and a tuner on the RF output. A
fault is located by which layers see it.

### 11.1 RF probe

An HDHomeRun with clear-QAM support, fed from the modulator's output through about 30 dB of
attenuation **[decided]**. The box delivers about +40 dBmV per carrier and a tuner wants
roughly 0 to +10 dBmV; with 16 carriers the total is about 12 dB above one carrier
(design-inputs "Monitoring probe"). The unit has been bought and has not arrived; its model
and tuner count are [unknown].

Control is by running `hdhomerun_config` as a subprocess (software-survey §7.1). The probe
driver rotates one tuner through the configured carriers:

| Step | Command | Checked |
|---|---|---|
| Tune | `set /tunerN/channel auto:<frequency_hz>` (or `qam256:<frequency_hz>`) | — |
| Status | `get /tunerN/status` | `lock=qam256`; `ss`, `snq`, `seq` (100 means no uncorrectable errors); `bps` |
| Lineup as received | `get /tunerN/streaminfo` | Each program's `major.minor name` equals the configured service |
| Capture | `save /tunerN <file>` for 10–30 s, into a memory-backed directory | The tool's own overflow, transport-error and sequence-error counts |
| Analysis | Our parsers, then TSDuck (`continuity`, `pcrverify`, `analyze`, `tables`) on the same capture | Continuity, table cycles and CRCs, PSIP cross-checks of §15, PCR interval |

Carrier frequencies come from the RF plan (device §4 lists the current channels and center
frequencies). One rotation of 16 carriers is estimated at 5–8 minutes with one tuner; extra
tuners shorten it. Captures are deleted after analysis unless a check failed, in which case
the capture is kept (bounded count) as evidence.

The probe sees the stream after the modulator's null handling and PCR correction, so PCR
accuracy there measures the box, not our mux; our mux is checked before the pacer (§15). What
the box rewrites is [unknown] until M0.

Probe loss never affects output. It raises an alarm, because with the probe gone the system
is running without independent verification.

### 11.2 Continuous self-checks

The stream checker of §15 (layer 3) runs in production on a tap of every carrier's slot
stream, taken after the mux and before the pacer. It evaluates the transport indicators and
PSIP cross-checks of standards-digest §11.1 and §11.2 continuously: sync, continuity per PID,
PAT, PMT and PSIP table intervals, section CRCs, PCR interval and PCR value against slot
index, PTS interval, the decoder buffer models, unreferenced PIDs, and the TS rate and null
share over one-second windows. Findings are counters (§11.3) and log lines with the carrier,
PID and slot index. The checker is a separate implementation from the mux's own scheduler
model, so that one error cannot hide in both **[proposed]**. It costs one pass over about
25,800 packets per second per carrier. It also checks a requirement of this plant's modulator,
not of a standard: `EQAM-VIDEO-DRY` (S1, §6.6, §10.5), every video PES begun at least 50 ms
before the largest DTS of the PES before it on its PID (or, back to back, not after it).

**[fixed 2026-12-06]** The tap shows a null packet for each slot the mux skips because the
pacer sent nulls there (§4.3), so the checker sees the slot stream as it goes out (a datagram
a stall of the pacer thread itself leaves out, `skipped_datagrams_total`, is still shown with
the mux's content). Before, the skipped slots were missing from what it saw, and after every
skip it reported PCRs off their byte positions by hundreds of µs (`PCR-ACCURACY`) that the
written stream did not have. **[fixed 2026-12-07]** The checker and the wire begin at the
same slot, the mux's first (§4.3: a carrier starts with its mux's first block). Before,
the checker began there while the wire began with the nulls the pacer gave up before the
mux came, or after the mux's first blocks, which a pacer that came up late skipped.

### 11.3 Metrics and logs

`tracing` with spans per carrier, program and input. Metrics are atomic counters and gauges
per component, rendered by hand as Prometheus text at `/api/metrics`. The names below are the first set.

**Nothing measured is not a number [built 2026-12-01].** A value that may not exist (a
margin over a window with no PES in it, the least margin before the first PES, the longest
PCR interval before two PCRs, the card's decoder use where the card does not say, a passed
stream's hold slack, drift, lip-sync, dialnorm and loudness before they are measured,
the decoder's spare time before its first picture, any modulator series before the box
reported it) is a `metrics::Reading`, whose value is an `Option`. A series whose reading is
`None` is left out of every export (`Registry::samples`: `/api/metrics`, `/api/state`,
OpenTelemetry, the summaries), so "no data" never reads as 0. Counts, commanded rates and
flags stay gauges: they always have a value.
With `[telemetry]` the same series, the log lines and one wide event per unit of work go out
over OTLP/HTTP **[built]** (SERVER.md §6 "Telemetry").

| Area | Metrics (labels) |
|---|---|
| Carrier | `ts_packets_total{carrier,class}` with class = video, audio, psi, psip, pcr_only, null; `null_share{carrier}`; `mux_underrun_slots_total{carrier}`; `mux_lead_seconds{carrier}` |
| Conformance (self-check) | `cc_errors_total{carrier}`; `pcr_interval_seconds_max{carrier,program}`; `table_interval_seconds_max{carrier,table}`; `tstd_violations_total{carrier,buffer}`; `late_au_total{carrier,program}`; `section_crc_errors_total{carrier}` |
| Pacer | `datagrams_sent_total{iface}`; `send_errors_total{iface}`; `send_lateness_seconds{iface}` (histogram); `null_datagrams_total{carrier}` |
| Program | `program_source{carrier,program}` (1 live, 2 standby, 3 slate); `source_switches_total`; `frames_repeated_total`; `frames_dropped_total`; `encoder_restarts_total`; `encode_seconds` (histogram); `video_queue_seconds`; `audio_queue_seconds` |
| Video hub **[built]** | `video_ticks_total`; `video_tick_microseconds_total` (the encoder's work per tick, summed: over an interval, its gain divided by the gain of `video_ticks_total` and by the period is the share of the frame period the encoder needs); `video_tick_max_microseconds` (the longest tick of the last second); `video_tick_period_microseconds`; `video_ticks_late_total` (ticks that ended after their deadline, 85 % of the period); `video_ticks_reduced_total` (ticks the deadline policy had coded at reduced effort, §12.1; per program `encoder_reduced_total` counts the pictures coded so, beside `encoder_shed_total`, the pictures given up) |
| Timeline | `timeline_resets_total{input}`; `skew_ppm{input}`; `jitter_buffer_seconds{input}`; `decode_errors_total{input}`; `input_connected{input}` |
| Video PID margin (§6.6) **[built]** | `video_buffer_dry_margin_microseconds`, `video_buffer_dry_over_total`, `video_repeats_total{cause}` and the others of §6.6; over the last minute `video_dry_margin_least_microseconds{stream}`, `video_dry_margin_p1_microseconds{stream}`, `video_dry_pes{stream}` with stream = passed, encoded **[built 2026-12-01]** |
| Statmux | **[built]** `statmux_pool_bps{carrier}`, `statmux_committed_bps{carrier}`, `statmux_complexity{service}` (the controller's estimate, bits × mean quantiser_scale per second of display, smoothed; a reading, none while it has none, §13.7); proposed: `rate_cap_bps{carrier,program}`; `delivery_rate_bps{carrier,program}`; `complexity{carrier,program}`; `avg_qp{carrier,program}`; `rate_changes_total`; `pool_unallocated_bps{carrier}` |
| Audio | `loudness_lkfs{carrier,program,track}`; `gain_db{…}`; `silence_frames_total{…}` |
| Clock | `clock_frequency_error_ppm`; `clock_synchronized`; `stt_utc_error_seconds` |
| Device | `device_reachable`; `device_uptime_seconds`; `device_drift_items`; `device_writes_total{form}`; `device_refused_total{rule}`; `device_input_present{carrier}`; `device_bitrate_bps{carrier}`; `device_overflow_total{carrier}`; `device_timestamp_errors_total{carrier}`; `device_ts_sync_errors_total{carrier}`; `device_rf_locked{module}`; `device_seconds_since_table_reset` (how long the program table can have gone uncleared, §10.4); `device_table_patch_enabled`; `device_table_patch_in_place`; `device_table_patch_seconds_since_check`; `device_table_patch_seconds_since_write`; `device_table_patch_writes_total`; `device_table_patch_runs_total{result}` (`in_place`, `written`, `refused`, `failed`); `device_table_patch_trouble{reason}` (1 for the reason standing now); `device_temperature_decifahrenheit`; `device_alarms_active`; `device_alarms_total` |
| Probe | `probe_reachable`; `probe_lock{carrier}`; `probe_ss{carrier}`; `probe_snq{carrier}`; `probe_seq{carrier}`; `probe_lineup_match{carrier}`; `probe_cc_errors_total{carrier}`; `probe_last_scan_age_seconds{carrier}` |
| Virtual tuner (§13.6) **[built 2026-12-06]** | `tuner_viewers`; `tuner_refused_total` (over `max_viewers`); `tuner_packets_sent_total{carrier,program}`; `tuner_packets_dropped_total{carrier,program}` (a viewer's ring full) |
| Process | CPU seconds per thread class; RSS; uptime |

## 12. Failure matrix

"Viewer" is what a TV on the affected channel shows.

| Failure | Viewer sees | System does | Detected by |
|---|---|---|---|
| Producer disconnects or goes idle | Freeze for `hold` (1 s), then standby or slate with silence. Other channels unaffected | Mapper session ends; selector moves down the chain at the next GOP; listener reopens; statmux pins the program to `Rmin` | Ingest state, `program_source` metric |
| Producer returns | Slate until the input has been healthy for `promote_after` (3 s), then a cut at a GOP boundary | New session, new offset; selector moves up | Same |
| Timestamp reset or jump, connection kept | Nothing if the buffer covers it; otherwise a freeze of under 1 s | Mapper starts a new session and re-anchors; output timestamps are unaffected | `timeline_resets_total` |
| Producer clock drift | One repeated or dropped frame at long intervals; audio unaffected | Skew estimate trims the audio resampler; frame clock repeats or drops | `frames_repeated_total`, `frames_dropped_total`, `skew_ppm` |
| Corrupt input | Freeze, then slate | Decode error burst ends the session | `decode_errors_total` |
| A passing input turns non-compliant (rate, format, loss, CRC, a stall) | The passed stream to its last good group, a gap of two or three frame periods (H.264; MPEG-2 about half a second), the encoder's picture of the same input | The gate refuses the group; the hub ends the passed stream with its end of sequence and starts the encoder at the plan's time; back to passthrough after `hysteresis` of compliance (§9.4) **[built]** | `passthrough_mode`, `passthrough_refusals_total`, `passthrough.mode` event |
| A passing input's producer clock drifts | A switch to the encoder and back (two gaps) when the hold has drifted by `max_drift` | The gate slips and the program anchors anew; back after `resume_after_slip` | `passthrough_slips_total`, `passthrough_hold_deeper_ms` |
| The statmux cannot grant a passing program's claim in time | Nothing if the mux catches up; else a late picture | Access units wait for the grant and go when their delivery must begin | `passthrough_grant_waits_total`, `passthrough_grant_late_total` |
| Video encoder stalls (or a GPU tick fails, a shed burst, a full carrier queue, the late drop) | Freeze | The mux sends repeats of the last picture on the cadence so the video PID never runs dry (§6.6; the carrier would drop otherwise, §10.5), and goes on at the next key frame; encoder restarted after `encoder_timeout` (2 s), resuming with a keyframe **[changed 2026-11-30]** | `video_repeats_total`, `video_buffer_dry_margin_microseconds`, `encoder_restarts_total` |
| Encoder thread panics or libav returns a fatal error | Freeze of a few seconds | Same restart path. A crash of the whole process inside libav is systemd's to restart; see next row | Same |
| Process crash or restart | All carriers lose input for the restart time (about 1 s on the plant, §5.6); TVs show their no-signal behavior or a frozen picture [unknown, M0] | systemd restarts the service; the new time base continues the old (each STC from the wall clock); each carrier starts with its preamble of tables and PCR, its programs' streams after it at a key frame (§5.6); table versions and `source_id`s continue from the state file | systemd, uptime metric, `start_first_datagram_milliseconds` |
| CPU overload, encoders late | First nothing a viewer can name: the pictures of the ticks that would not fit are coded with less effort (about 3 % more bits for the same picture, or as much less picture for the bits). Beyond that an occasional freeze of up to one GOP on the affected programs; under sustained overload programs re-sync one after another (about a second of freeze or black on each channel) and continue at a lower rung of their ladders | The deadline policy sheds effort before pictures **[built 2026-12-03]**: a tick that would not fit is coded without the second motion pass, and pictures are given up, lower priority first, only for what that does not cover (§12.1 "Reduced effort"). If at least 2 % of pictures are given up over 10 s, in at least half of its seconds, the governor steps down the programs that shed the work that did not fit for the least loss of picture, lowest priority first, and steps them back up one every 5 min without loss (§12.1) **[built]** | `video_ticks_reduced_total`, `encoder_reduced_total`, `encoder_shed_total`, `late_au_total`, `video_format_rung`, `video_format_switches_total` |
| H.264 encoder worker crashes, hangs or lies | The program's last picture for a moment (the pictures in flight are lost; the mux repeats it, §6.6), then a picture from an IDR | The client kills a hung or lying worker, restarts with back-off and an IDR; after repeated failures the circuit opens (ERROR log, `encoder.circuit_open`, `encoder_circuit_open` 1) and the program shows its last picture until it closes. Other programs are not touched **[built]** | `encoder_worker_exits_total`, `encoder_worker_restarts_total`, `encoder_failed_total` |
| CPU overload, H.264 encoders late | As for the GPU: freezes, then the program steps down | A picture with no free slot of its worker is given up (`encoder_shed_total`); an access unit that reaches the hub after DTS − D counts as late (`encoder_late_total`); both feed the overload governor **[built]** | `encoder_shed_total`, `encoder_late_total`, `encoder_delay_ms` |
| CPU overload, mux thread late | Brief glitch on that carrier | Pacer sends null datagrams for the missed slots; PCRs stay exact; mux skips ahead | `mux_underrun_slots_total` |
| Output socket error | Carrier content missing for the duration | Datagram skipped, socket reopened after repeated errors, timing unchanged | `send_errors_total` |
| Network path to the box lost | Carrier carries no programs; the box reports "assigned but not streaming" (device §11.4) | Nothing changes on our side; supervisor and probe alarm | Supervisor status poll, probe |
| Modulator reboots | All 16 carriers off for the boot time [unknown] | Supervisor sees uptime drop, runs a full comparison, re-applies, and writes the program-table patch again once the box has been up for 2 minutes (§10.4) | Supervisor, probe |
| Modulator configuration lost or changed | Depends on what changed: wrong or missing channels | Drift reported; re-applied within the write limits; alarm if it recurs | Supervisor |
| Modulator web UI unreachable | Nothing | Output continues; alarm | Supervisor |
| Probe lost | Nothing | Output continues; alarm for loss of verification | Probe driver |
| Host clock unsynchronized | TV clock and guide placement drift over time | STT still sent; alarm | Clock metrics |
| Control plane or SQLite failure | Nothing | Mux, encoders and pacer do not depend on either after start; guide data stops updating | Health endpoint |

### 12.1 Step-down under sustained overload **[built]**

A program has a ladder of formats, best first: its own, then those it may step down to;
`ladder = [...]` in its configuration lists them, or `[]` for none. Lowering the bit rate
saves no device time (the work per picture is set by its macroblocks), so only a smaller
format helps.

The rung a program is on is one cell, shared by every copy of its plan: the video hub steps
the program on it, and its decoder threads, the live document and the alarms read it. A
reload keeps it for each program it keeps (`reload::carry_rungs`): until 2026-12-08 the plan
that ran after a reload had a new cell at the top rung, so a stepped-down program showed its
own format while the wire stayed down, and no later step was seen
(`reload::in_place::a_reload_keeps_each_program_s_rung`).

**The default ladder [changed 2026-12-02]** is made from the formats' work
(`config::default_ladder`), where it was "then 480i" before. A format's *work* is its
macroblocks per second (`Format::work`). From the program's own format down, the next rung
is the candidate of the most work that the codec may code on cable, that is narrower than
the rung above, that has no shorter frame period than the program's own format (so the
captions' field rate stays as it is), and that sheds at least a fifth
of the work of the rung above (`LADDER_MIN_SHED`). A fifth, because a step is a switch a
viewer sees (about a second of freeze, below): a rung that sheds less is not worth one. The
candidates are the A/53 formats (1080i, 1080p, 720p, 480i), and 1440×1080 of the program's
own class only with `[overload] ladder_1440 = true`. The default is false: 1440×1080 MPEG-2
is legal on cable (SCTE 43 Table 3, §9.4.1) and codes a quarter less work at full height,
but it has not been shown on a real TV here. A ladder may name `"1080i1440"` or
`"1080p1440"` itself without the setting.

| Format | Work, macroblocks/s | Default ladder | What each rung sheds of the one above |
|---|---|---|---|
| 1080i, 1080p | 244,555 | 1080i → 480i | 83.8 % |
| 1080i, 1080p with `ladder_1440` | 244,555 | 1080i → 1440×1080 (183,416) → 480i | 25.0 %, then 78.4 % |
| 720p | 215,784 | 720p → 480i | 81.7 % |
| 480i | 39,560 | none | |

Not rungs by this rule: 720p under 1080i (11.8 % less work, and twice the pictures a
second); the narrower 480-line rasters (544×480 would shed 22.7 % of a 480i session's work
and 352×480 half, but they are not candidates: they are not A/53 formats, and a whole 480i
session is a sixth of a 1080i one). A program still codes them when its input has them
(§9.4.3).

**A rung is a ceiling [built 2026-12-02].** A program that follows its input's raster
(§9.4.3) codes, on each rung, the input's raster when it is legal for the rung's class and
no wider than the rung: the coded width is the smaller of the rung's and the input's
(`Format::ceiling`, `ProgramPlan::with_raster`). The width of a class's own format counts
as the widest raster of the class, so the 480i rung takes a 720×480 input as it is (704 is
the A/53 form of the same lines, eight columns less each side), as it did before; the
1440×1080 rung codes a 1920×1080 input at 1440 (it does not go back to 1920) and a
1440×1080 input as it is. The ceiling is of the raster, not of the display aspect: a 480i
rung is 4:3 or 16:9 as the input is (or as `aspect` fixes it, §9.4.3), so the 480i rung of a
program fed in HD is a 16:9 frame of 704×480. The governor counts each rung in the frame it
would code.

`overload.rs` decides, from each program's encoder counters sampled once a second and from
what each rung of each ladder costs and shows **[changed 2026-12-02]**. Until then one
program stepped one rung per window (10 s): the lowest priority, ties to the larger format.
On the plant on 2026-12-02 (64 programs: 16 × 1080i, 32 × 720p, 16 × 480i on one RTX 2000
Ada, coding about 12.5 ms of the 16.7 ms tick on late ticks) that rule stepped one 1080i
program to 480i every 10 s for three minutes, eleven programs, with faults on air the whole
time, and stopped with 40 % of ticks still late; and it stepped 1080i programs while the two
programs of each carrier that are fed by 480-line inputs and coded at 720p would have lost
nothing by stepping. Now:

- **When.** Over `window` (10 s) at least `threshold` (2 %) of all pictures were given up,
  and the loss is steady (in at least half of the window's seconds; below, "When a step is
  made").
- **How much.** The work that did not fit, the *deficit*, is each program's pictures given
  up per second times the macroblocks of one of its pictures, summed (macroblocks per
  second; `Governor::deficit`). The deadline policy gives a picture up when its tick would
  end late, so this is the work the device was asked for and did not get done by its
  deadlines; a late access unit counts as a picture given up, as before. The governor sheds
  the deficit plus `[tuning.overload] headroom_share` (0.1) of the work that was done
  (`Governor::need`). The headroom is there because the policy gives up just enough for a
  tick to end at its deadline: shedding the deficit alone leaves every tick ending there,
  and the next heavier picture is given up again. That reasoning holds where the ticks are
  full, which is why a decision needs a steady loss
  (below, "When a step is made"). The estimate has known limits, and on the plant they are
  why a start takes three or four decisions (below). It is an average over the window, so
  an overload that began inside the window is underestimated and a second decision follows
  the first: the first window of a start holds the start itself, the inputs coming on five
  to seven seconds into it. And a tick's time is taken as proportional to its work, while a
  tick has a fixed part (on the plant the mean tick at eight line-ups of one run, 34 % to
  85 % of the work, fits 2.1 ms and 8.8 ms times the share of the work: a fifth of a tick
  at the whole line-up), so a step sheds less time than its share of the work. 0.1 is a
  choice, not a measurement.
- **Which steps** (`overload::choose`). A rung's *work* is the macroblocks per second of the
  raster the program would code there (§9.4.3). A rung's *detail* is the part of the live
  input's picture it shows: `min(raster width, input width) × min(raster height, input
  height)` samples, from the size of the input's decoded pictures, where the raster's
  width and height are the part of the frame the picture is fitted into (§9.4.3: a 16:9
  picture in a 4:3 frame has three quarters of its lines, a 4:3 picture in a 16:9 frame
  three quarters of its columns; a 480-line rung is counted in the display aspect the
  program would code there, the input's unless `aspect` fixes it); with no live input
  picture, the raster's own samples. A step's *loss* is the detail of the rung it leaves
  less that of the rung it goes to. A 480-line input in a 720p program has the same detail
  at 720p and at 480i: its step loses nothing. The steps chosen are, exactly: priorities are
  strict (a program steps only when every program of a lower `priority` is on the rung of
  its ladder that sheds the most work, and that was not enough); within the priority that
  can cover what is left of the need, each program takes one rung at or below its own such
  that the work shed is at least the need and, in this order, the summed loss is the least,
  then the number of programs switched, then the work shed. Two sets that are still equal:
  the later program steps. The search is exact (a covering knapsack with one choice per
  program, by dynamic programming), with work counted in units of the greatest common
  divisor of the steps or one 20,000th of the priority's work, whichever is larger; a step
  is counted as shedding no more than it does. A program may go more than one rung in one
  switch. A program that passes its input through is not encoded: it is neither stepped nor
  counted (until 2026-12-02 one passing program stopped every decision).
- **How fast.** The steps are issued in the order of loss per work shed, least first, back
  to back: each as soon as the switch before it has ended (the hub makes one switch at a
  time; a film-mode program's step waits for a frame). When the last has ended, a whole
  window is measured before anything else is decided.
- **Back up.** When no picture was given up for `recover` (300 s) and nothing moved for as
  long, one program steps one rung up: in the highest priority that has a program below its
  top rung, the step that gives the most detail back for the work it adds (ties: the less
  work, then the earlier program), so steps that cost picture are undone first and steps
  that cost none last. **Only a step that fits [changed 2026-12-02].** The hub gives the
  governor, each second, its longest tick of that second (from the thread's wake to the
  tick's end) and the time of a tick at which the deadline policy begins to give pictures
  up (the tick's budget over the policy's safety factor, 1.1: 12.9 ms of a 16.7 ms
  period). The *load* (`Governor::load`) is the median over the window's seconds of that
  longest tick as a share of that time, at most 1. A step up is made only when the work it
  adds fits the *room* (`Governor::room`): the work that fits with one and a half times
  the headroom to spare, `done × (1 − 1.5 × headroom) / load`, less the work asked for;
  and only when it has fitted for all of `recover`, not in one window of it. So the
  programs come back as far as they fit and stop there, without a picture given up to
  find the end. All of `recover`, and one and a half times, because the load measured
  moves with nothing changed (on the plant between 0.83 and 0.93 at the same rungs): a
  step up made in a window that read low was stepped down again, with three more, in one
  that read high. For the same reason a step down is not sized by the load (a build that
  did so made six decisions in three minutes, each at a load read as 0.95). "No picture
  given up for `recover`" is "no loss that called for a step for `recover`": a stalled
  tick does not put the steps back up off. A step up the hub cannot place yet (step 1
  below: it asks for an extent, which it keeps half a minute) is as if not issued and is
  decided again a window later, then two, doubling up to `recover`
  (`Governor::refused`); decided again only after `recover`, it found the extent gone
  each time. A decision to step down within two windows of a step up doubles `recover`
  (at most an hour), as before.

Checked by tests of the governor alone (`overload/tests.rs`, a plant model that gives up the
work that does not fit, lowest priority first): with the line-up and the overload of the
plant test (the work of eleven 1080i steps too much), one decision at the first whole
window steps the sixteen programs fed by 480-line inputs first, then three 720p programs
(the need: 2,255 thousand macroblocks a second that did not fit and a tenth of the 9,196
thousand that did), one switch after another; nothing is given up afterwards and nothing
else moves; after `recover` a 720p program fed in HD comes back first. Random line-ups: the
need is covered whenever it can be, priorities are strict, no step of the set can be taken
back. Each selection the governor makes is checked, before a step of it is made, against the
rule of selections proven in `tb-pool` (`overload::sound`; §13.4, objective 6): one real step
a program, a program stepping only when every program of lower priority steps to the rung
that sheds its most and that does not cover the need, the need covered or everybody at the
rung that sheds its most. (Until 2026-12-02 the proven check had only "nobody stepping
while those of lower priority could have covered the need": a selection that spared the
programs of lower priority altogether passed it. `choose` never made one.)

**Work that did not fit [changed 2026-12-02]** is counted in two ways, added
(`Governor::deficit`): the pictures given up, as before, and the **ticks that ran over**
(`Governor::overrun`). The hub counts, of each tick, the time from the thread's wake to the
tick's end beyond its budget (85 % of the period). A tick that ends late only because the
thread was woken late did not run over: no step cures that. Over a window whose ticks had
`budget` between them and ran over by `over` in all, the device did in `budget + over` what
it was given `budget` for, so `over / (budget + over)` of the work asked for did not fit.
The estimate takes the ticks that ran over to have carried as much work as the others;
they carried more, so it reads low, by less than the headroom while overruns are under a
tenth of the budget, and the next window measures again.

**A late start is not work that did not fit [changed 2026-12-06].** A tick begins late when
the thread is woken late or the tick before ran into its time; the deadline policy then has
that much less time and gives up pictures it would have coded on time, every picture when
the tick begins past its deadline. No step gives that time back. The pictures given up in a
tick that began late are not counted as work that did not fit when the tick's pictures
would have fitted had it begun on time (`overload::Ticks::count`: the policy's own test, the
tick's macroblocks against its throughput times the time it had plus the lateness, over the
safety factor); where they would not have fitted either, they are counted, as before. The
lateness is the late wake and the time the thread waited for a CPU after it, before the
tick's coding began (`Tick::waited_before`, in the hub's preparation of the tick: on bagel at
a start with every CPU busy, preparations of 14.6 ms with 19.6 ms waited; test
`a_wait_for_a_cpu_before_the_coding_is_a_late_start`). They
stay in `encoder_shed_total` (the viewer lost them) and are counted apart for the governor
(`Counters::late_start`). The tick that ran into the next one's time is counted as having
run over, by its own time. (This section said of the ticks that ran over that a late wake
is not counted, and was silent on the pictures given up for one: the code counted them.
Found on bagel, an RX 7900 XTX, 2026-12-06: four programs (1080i, 720p, two 480i) with their
ticks at a quarter of their limit; at every start, and with a decoder worker stopped and
started, single ticks waited 100 to 400 ms for the device, and the eight to twenty ticks
after each began past their deadline and gave every picture up. With four programs a few of
those are 2 % of a window's pictures: the 720p and the 1080i program were stepped to 480i
within 30 s of every start. Tests through a model of the hub tick by tick, `overload/tests.rs`:
`a_late_start_is_not_work_that_did_not_fit`, `a_late_start_counts_what_would_not_have_fitted_on_time`,
and the other direction, `work_that_does_not_fit_steps_down_still`.)

**Nor is a wait for a CPU [changed 2026-12-06].** The time the hub's thread was ready to run
in a tick and not run (another thread had the CPU: after a wake from its wait for the
device, or taken from it) is not the device's: no step gives it back. The hub reads it of
its thread (the kernel's `run_delay`, `/proc/thread-self/schedstat`;
`tb_sandbox::sched::Waited`) at the wake and at the tick's end, and the tick is counted, as
running over and as the longest tick of its second, by its time from the wake less that wait
(`Tick::waited`); where the kernel does not count it, by its whole time, as before. The
line `video tick: where its time went` says it (`waited_us`). (Until then the whole time was
counted. On bagel, 2026-12-06, the server's start with every CPU busy: ticks of 41.9 ms with
34.7 ms waited, 47.6 ms with 43.5 ms, a preparation of 17.8 ms with 18.2 ms; what
`plans_wait_us` had read as waits for the device. Test `time_waited_for_a_cpu_is_not_overrun`:
4 ms waited in every tick, the work at 80 % of the budget.) The deadline policy plans with
its throughput in wall time (`tb_m2v_encoder::shed`), waits and all, and so it should: a
tick is to end by its deadline whatever the thread waited. Under CPU contention it gives
pictures up that the device had time for; those are not work that did not fit either
**[changed 2026-12-06]**: the test of a late start above is made at the better of the
throughput the policy planned with and the device's own in the last three ticks that coded
something (`Ticks::rates`: macroblocks coded over the tick's coding less the thread's waits
for a CPU in it, `Tick::coded`, `Tick::coding`), on time or not. (On bagel with 16 busy
loops and the two changes above: `steps decided deficit=12575 overrun=0 seconds=6`, the
1080i program to 480i, all of the deficit pictures given up in ticks that did not run over.
Test `pictures_given_up_for_a_wait_for_a_cpu_are_not_work_that_did_not_fit`.)

When a step is made: only for a loss that is **steady** (below), and then a step that
**costs the viewer picture** (the input is larger than the rung below) when the pictures
given up, or the ticks that ran over, are also `threshold_share` of all (2 %); a step that
**costs nothing** (the input is no larger than the rung below, §12.1's `detail`) for less,
there being nothing to weigh it against: a steady loss under the threshold is not a
resting state. **A burst is not sustained overload [changed 2026-12-06]:** until then the
threshold's share alone made a step that costs picture, in however few of the window's
seconds it was lost. With a few programs 2 % of a window is a second's burst: on bagel
(an RX 7900 XTX, 2026-12-06), four programs with the usual second's longest tick at a tenth
of the limit, the device slow by 20 to 50 ms a tick for two to four seconds while other
processes held it at 100 %, and the 1080i program was stepped to 480i (`seconds=4
load=99`); the burst was over before the step was made, and the step lasts `recover`.
(This section's heading said "sustained", its rule did not: rule 22.) The log line of a
loss that is not steady says whether it was the threshold's share (`threshold`). Test
`a_burst_is_not_sustained_overload`: the device 12 ms slower a tick in two seconds of ten,
a tenth of the ticks running over: no step; in six seconds of ten: steps. **Steady [changed 2026-12-02]**
(`Governor::steady`): something was lost, a picture given up or a tick that ran over, in
at least half of the window's seconds. Until then any loss in the window made a decision,
sized like every decision by the deficit and a tenth of all the work done: on the plant
one tick that ran over stepped four programs (below). One tick stalled in a window is not
lack of room: the ticks beside it had room, and the log says so
(`overload: lost, not steadily; no step`, once a window, with the deficit, the seconds
and the load). The selection is made among the free steps only (`choose_of`), and checked
by the same rule. Why: the plant, 64 programs on inputs of 480
lines, 2026-12-02. The governor of that day stepped 16 programs (8 on the build with
extents) and stopped, with 0.25 % (0.9 %) of pictures given up every second and 1,381
(126) of 42,000 ticks late in the 700 s after, every further step free. Test
`ticks_that_run_over_are_work_that_did_not_fit`: with those shares the governor goes on
until nothing is left to step for free or no tick runs over and no picture is given up;
`steps_that_cost_picture_wait_for_the_threshold`: with HD inputs it waits for the 2 %.

**Reduced effort [built 2026-12-03].** Until then the deadline policy had one tool: a tick
that was predicted not to end by its deadline gave whole pictures up, each a frozen frame
on its channel. Now it sheds effort first (`tb_m2v_encoder::shed`):

- **The step.** One: the second pass of the motion search (`k_mvsmooth`, the motion
  neighbors, `SessionConfig::smooth`, §14.x). A tick at *reduced effort* is coded without it, in every batch
  of the tick; its pictures are all coded, with the vectors the search left. Measured, the
  pass is 5 % of a tick's time on the RTX 2000 Ada and on an RX 7900 XTX, and its vectors
  save 2.9 % of the bit rate when every picture has them (STATUS §1.6p, §1.6q).
- **The prediction.** The policy counts a tick's *work*: a macroblock is one unit, and the
  second pass on it `pass_cost` more (P and B pictures of sessions configured with the
  pass; a key frame has none). The throughput, work per second, is the best of the last
  three ticks, as before. `pass_cost` is learned, not set: a tick at full effort and a
  tick at reduced effort at most eight ticks apart, with macroblocks within an eighth of
  each other (and the pass on a quarter of the full one's at least), are taken to have
  run at one throughput, and what the full one took beyond its macroblocks is the pass
  (`ShedState::observe`); each tick gives one sample at most, and the policy plans with
  the median of the last five, each within 0 and 0.5, so one stalled tick does not move
  it. It differs by card and by format, which is why it is not a constant: learned on an
  RX 7900 XTX at 0.02 to 0.06 on line-ups of one format and 0.06 to 0.10 on a mix.
- **The decision**, per tick, for all batches: if the candidates' work at full effort fits
  the time left (over the safety factor, as before), nothing changes. If not, the tick is
  coded at reduced effort, and pictures are given up in the policy's order until the work
  left, now the macroblocks alone, fits. Until the first sample `pass_cost` is 0: the first
  tick that does not fit drops the pass and gives up what the policy gave up before. For
  the same ticks seen and the same candidates the policy never gives up a picture that
  the policy before it kept (`tests/shed.rs`, `effort_never_gives_up_more`, against the
  text of the policy as it was). One step for the tick and not a step per batch or per
  priority: the policy has one throughput and learns one cost, and priorities keep
  deciding whose picture is given up, which is the loss a viewer sees.
- **On the device** nothing is laid out or uploaded for it: `k_mvsmooth` takes its `Geo`
  by value with the launch, and a tick at reduced effort launches it with `smooth` 0, as a
  session configured without the pass has it (the kernel then copies the search's
  decisions to where the rest of the tick reads them). The batches, their memory and
  every other operation of the tick are the same (`tick_model.rs`,
  `a_tick_that_does_not_fit_drops_the_second_motion_pass`). After a tick at reduced
  effort, as after one that gave a picture up, no session is moved between extents
  (§13.4): the encoder is behind.
- **Counted**: `video_ticks_reduced_total` (ticks) and `encoder_reduced_total` (per
  program, the P and B pictures coded so), beside `encoder_shed_total`.
- **The governor's rule.** Reduced effort is a loss, a smaller one than a picture given
  up: the picture is there. (a) It is *not work that did not fit*: it adds nothing to the
  deficit and nothing to the shares that make a step that costs the viewer picture. A
  format is never given up for the pass. (b) An encoder that codes **at least half of a
  window's ticks** at reduced effort *rests* there (`Governor::eased`): the usual tick is
  coded so, the viewer has the lesser picture as a rule, and the ticks are at their
  limit. Then the steps that cost nothing are made (the input is no larger than the rung
  below), as for a steady loss, sized by the deficit, if any, and the headroom; and no
  program steps up. (c) Under half, nothing: a burst, a heavy picture, a stalled tick are
  what the effort step is for. Why half and not any: at the limit some tick is predicted
  not to fit in most seconds, and a rule of "any" would step for what costs a few
  thousandths of the bit rate; why not "never": the encoder would then sit at reduced
  effort for good with the governor believing all is well, where a step that loses nothing
  ends it. With inputs larger than every rung below (HD into HD), an encoder at its limit
  stays at reduced effort, and the two counters say so. Tests
  (`overload/tests.rs`): `reduced_effort_steps_what_costs_nothing_and_nothing_else` (a
  third of the ticks: no step; half: the free steps, one decision of the headroom's
  size, and none once the effort is back; HD inputs: none at any share, and the
  threshold of ticks that run over is what it was), `no_step_up_at_reduced_effort`.
- **Measured [2026-12-03, an RX 7900 XTX; not the RTX 2000 Ada]** (STATUS §1.6q): at
  loads just past what fits, no picture given up a run where there were 24 (74 × 1080i),
  17 (312 × 480i) and 46 (a mix of 68); further past, 2 for 728, 4 for 1,462 and 158 for
  802; no more late ticks; 0.05 to 0.12 dB on the pictures coded without the pass, where
  the frozen frames cost a run's mean 0.2 to 0.95 dB at 74 × 1080i.
- **Not built** (further steps of effort; each needs its own measurement of time and of
  picture before it is one). What a step can save is bounded by its kernel's share of a
  tick's device time, measured on an RX 7900 XTX (`tb-m2venc --profile-kernels`, 32
  sessions, 1080i / 720p / 480i): `k_me` 34 / 28 / 30 %, `k_xf` 25 / 25 / 20 %, `k_recon`
  9 / 12 / 9 %, the bit packer 9 / 13 / 17 %, `k_mvsmooth` 7 / 6 / 4 %, `k_pyr` 5 %,
  `k_mbstat` 2 %. The shares on the RTX 2000 Ada are not measured. Estimates from those
  shares, none measured:
  1. B pictures searched in one direction (the nearer anchor): a B picture has two
     searches and ten of a GOP's fifteen pictures are B, so about 40 % of `k_me`, 11 to
     14 % of a tick, the largest step there is; it costs bits on every B picture
     (no interpolated prediction), not measured.
  2. No field-based candidates for the tick (`field_pred` off) on 1080i and 480i: perhaps
     a third of `k_me`, 10 % of such a tick, nothing at 720p; it costs most on the
     interlaced motion it exists for.
  3. The search range at quarter resolution (`range2` 8 → 4): a quarter of the coarse
     level's candidates; the coarse level's share of `k_me` is not measured (a few
     percent of a tick at most), and it loses fast motion, where the second pass loses a
     little everywhere.
  4. The half-sample refinement of `k_me`: its share is not measured either.
  5. The correction passes of the quantization capped at one: nothing on average (0.02
     passes a picture), a millisecond on the tick that has one.
  The frame or field DCT choice and adaptive quantization are in `k_mbstat`, 2 % of a
  tick: not worth a step. The transform, the reconstruction and the bit packer have no
  effort to shed. Steps 1 and 2 need a per-tick field the kernels read (`SessPar`, which
  is uploaded every tick: no layout changes either).

**On the plant, 2026-12-02 [measured]** (64 programs on 704×480 inputs, every step free;
STATUS §1.6m has the decision lines). The governor as it was made ten decisions and 43
steps in 20 minutes. The first shed 605 thousand macroblocks a second that did not fit
and a tenth of the rest, nine steps. From the fifth on, each followed a single tick that
ran over or a few pictures given up (a deficit of 67 to 2,721, at most 0.04 % of the
work) with the mean tick at 45 % to 65 % of its limit, and each stepped three or four
programs: the need was the headroom, a tenth of all the work done, bought again for
every window with any loss in it. With the rule of a steady loss, in an hour (a Plex
analysis ran on the host throughout, which the runs before did not have): four decisions
in the first 68 s (9, 6, 5 and 4 steps, each with something lost in 5 to 9 of its
window's seconds), then none in 59 minutes with 152 windows that lost something in one to
three of their seconds, no source switch, and 1,035 pictures given up and 96 ticks late
in the 58 minutes the gate counts. (It counted 20 and 6 in 18 minutes of the governor as
it was, which had 23 to 40 of its 48 programs stepped by then and so shorter ticks, with
21 switches in that time and 8 programs sent to the slate by them.) Tests:
`a_stalled_tick_steps_nothing_where_the_ticks_have_room` (that run's line-up, its first
deficit and its three single ticks: nine steps, as on the plant, and none after, where
the rule before chose five for each); `steps_back_up_stop_where_the_room_ends`,
`a_step_up_waits_for_room_that_lasts`, `a_step_up_refused_is_decided_again_soon`.
**Open:** a start still takes several decisions, because the first estimate is about
half of what ends the steady loss (the two limits under "How much"); the pictures given
up at single ticks (a tick held 1 to 21 ms before the encoder is called) are neither
stepped away nor explained; a step up by the room measured was made once on the plant,
by a build before the room had to last (refused, decided again 17 s later, made), and
none was due in the hour.

The hub carries a switch out (`video.rs`):

1. It opens the session of the new format first, in a slot of an extent of its kind
   (§13.4). A step down is opened whenever the encoder can place it, and one extent that
   holds nothing is kept ready for it (`DEFAULT_SPARE_EXTENTS`); a step up only when
   placing it leaves that spare. If there is no room, or the open fails for another reason,
   nothing changes: the event says why, an extent is asked for, and the step is decided
   again.
2. It closes the old session: its queued frames are coded and its last access unit ends with
   `sequence_end_code`.
3. MPEG-2: it leaves a gap of `D_new` plus three frame periods before the new session's first
   picture, so the first access unit of the new stream enters the decoder's buffer (no earlier
   than its DTS − `D_new`, the mux's rule) only after the old stream's last DTS: nothing of
   the old stream, coded at another level, is in the buffer when the new one arrives. H.264
   **[changed 2026-11-30]**: the new stream's first picture follows the old one's last, its
   encoder started with the buffer the time to it allows, and the mux holds its bytes until
   the old stream's last DTS (`VideoReconfig::not_before`; the splice of §9.4), so the random
   access points stay within SCTE 128-2 §6.4.2.3's interval.
   **[Changed 2026-11-30: the video PID never runs dry, §6.6.]** MPEG-2: the old session goes
   on with repeats of its last picture (host-made all-skipped P pictures), one each frame
   period, until the frame before the new session's first picture, then ends its sequence;
   the gap is filled, the new stream still enters only after the repeats' bytes have left the
   buffer. H.264: the mux may deliver the new stream from 76.7 ms and a frame period before
   the old stream's last DTS (`SPLICE_MARGIN`; §9.4). Measured on the plant before the change:
   every MPEG-2 switch without the fill dropped the carrier (§10.5).
4. The new stream's first access unit carries the mux parameters of its format (Rx, `D`, the
   delivery rate; `tb_mux::VideoReconfig`), applied when it reaches the head of the queue,
   after every access unit of the old stream. With the statmux, `Controller::restart` gives the
   program its new limits at a rate never above what it had committed.
5. The program's providers redraw the slate and rebuild their frame clocks at the new size and
   rate; its decoder threads give the worker the new spec and announce the streams again, and
   the worker converts at the new size from the next key frame. Captions carry over (every
   format has the same field rate).

An H.264 program steps the same way **[built 2026-11-30]**: a new worker at the new format
first (at the rate the statmux restarts it with), the old one drained (its last access unit
with `end_of_seq`), the splice of step 3, and the mux's parameters of the new stream from
`VideoTstd::h264` of its level.

**Film mode across a switch [built 2026-12-01].** A film-mode program's pictures (of two and
three fields, `tb_timeline::film`) are placed on the program's grid of display units, whichever
session codes them: each picture's presentation time is that of its first unit since the
program's start, and its first field the parity of that unit. A new session's pictures start
where it starts; a session that missed frame periods (the gap of a switch, passthrough) starts
anew where it is (`FilmTrack`, video.rs). Until 2026-12-01 a new session counted its pictures
from 0: their times were the program's start, the mux refused them all, and a film-mode
program showed nothing after its first switch (with §6.6, the PID was kept alive with repeats:
3,674 in 150 s). The MPEG-2 switch fill of a film session starts where its last picture ended,
each repeat with the parity of its unit, and is made three fields long where needed to end
where the next session starts (`tb_timeline::film::bridge_units`): no gap in display time, the
fields alternating into the next session (before, its frame-period repeats, top field first,
were refused by the encoder after a picture of three fields, and the mux filled). A step of a
film-mode program waits for a frame period at which its pictures end on a frame (about every
other one with 3:2; a governor's step to its next decision), so that the next session, which
starts on one, follows with the other field where nothing fills between (H.264).

Viewers see the program freeze or go black for the gap and the TV's re-sync (about a second,
depending on the TV), then the new format. Not updated: the `wide_aspect_ratio` flag of the
caption service descriptor in the PSIP stays as configured.

Measured on nixark (2026-11-27): 96 programs of 1080i on the RTX 2000 Ada, beyond its
capacity: the lowest-priority program stepped to 480i after 7 s, then one program every 5 s
(the test's window). The switched program's stream: a 1080i sequence ended by
`sequence_end_code`, then a 704×480 4:3 sequence; `tb-m2v-verify --profile a53` and
`tb-ts-verify` find nothing at the switch.

## 13. Operator interface and stored state

### 13.1 Control API

Plain HTTP/1.1 on `[control] bind`, default `0.0.0.0:8090`: the server's **one listener**
(2026-12-07; before, the control API on `127.0.0.1:8090`, the guide's own listener on
`guide_bind` and the viewing listener on `[tuner] bind`, all three gone). It serves the API,
the web UI (`/ui/`, §13.8), the guide (`/guide.xml`), `/healthz` and viewing (§13.6), which
is always on (`[tuner] enabled` is gone). The NixOS module's `openFirewall` opens its port.

**Who may ask: a bearer token** (2026-12-07; `control::Access`, `control::needs_token`,
`token.rs`). Every route under `/api/` except `GET /api/channels` and `GET /api/auth`, and
every method other than `GET` and `HEAD` on any path, needs `Authorization: Bearer <token>`.
The token is compared in constant time (every byte looked at; the length, 43 for a token the
server makes, is not a secret). Without it, with a wrong one, with another scheme, with no
credentials or with two `Authorization` fields, the answer is the same: 401, `WWW-Authenticate:
Bearer` (RFC 6750 §3, no `error` attribute, so a guess is not told from no try), and the
API's JSON error `unauthorized`; nothing is done. A request that is no route but needs the
token by the rule (any path under `/api/`, any method but `GET` and `HEAD`) is 401 before it
is 404 or 405, so nothing that is not open is listed without the token. **Open**, with no
token: `/`, `/ui`, `/ui/*`, `/player`, `/player/*`, `/stream/*`, `GET /api/channels`,
`/guide.xml`, `/healthz`, and `GET /api/auth`, which answers `{token_file}`, the file's path
(the UI's sign-in says where the token is), never the token. Each route of `control::ROUTES`
names its access (no default), and `control::tests::every_route_is_open_or_needs_the_token`
holds the table to the owner's list of open routes and to the rule stated apart from it; the
OpenAPI document's per-operation `security` is held to the same field (§13.5.6).

*The token file* (`[control] token_file`; default `$XDG_CONFIG_HOME/totalblonder/api-token`,
else `$HOME/.config/totalblonder/api-token`; the NixOS module sets
`/var/lib/totalblonder/api-token`, the unit's state directory, as the unit has no home). At
start, before anything else is started (`token::load_or_make`): a file that does not exist is
made from 32 bytes of the operating system's random source (`getrandom`), written as
unpadded base64url (43 characters) and a newline, whole, under a name of its own (created
new, mode 0600, synced) and then hard-linked to its path, which fails if a file is there: no
reader sees part of a token, and a file another process made meanwhile is read, never
replaced. Its directory is made with mode 0700 where missing. A file that exists is read and
its trailing newline (`\n` or `\r\n`) taken off. An empty file, one that cannot be read,
or one whose key is not text a header can carry (visible ASCII, one line, no space) stops the
start with an error that names the path. No `token_file` and no `$XDG_CONFIG_HOME` or `$HOME`
also stops it. The path is logged at start, never the token; `GET /api/config` names the
path. A change of `token_file` is a reload (§13.4, class *beside*: the new file is read, or
the token made there, before anything changes; then the old token is refused). To make a
new token, delete the file and restart, or name another file and reload.

**Any name** (2026-12-07; the check of the `Host`'s name, 421 `misdirected`, and `[control]
hosts`, built 2026-12-06 against DNS rebinding, are gone by the owner's decision). Why it is
not needed: a page of another site whose name was made to resolve to this server is
same-origin to the browser with the server, so it could read whatever the server answers it.
But the API's token goes in an `Authorization` header, which a browser never adds by itself
(it is not a cookie), and the rebound page's origin never holds it: the web UI keeps it in
its own origin's `localStorage`, which another origin cannot read. So such a page reaches
only what is open to anyone anyway: the UI's files, the streams, the channel list, the guide
and `/healthz`. Pinned by `http::tests::a_request_is_answered_whatever_name_it_gives` and
`control::tests::a_page_by_a_rebound_name_reaches_only_what_is_open`. An HTTP/1.1 request
with no `Host`, or with two, is still 400 (RFC 9112 §3.2; an HTTP/1.0 request with none is
answered).

**The server** (2026-12-06; `http.rs`): hyper's HTTP/1.1 server, no framework, on a tokio
runtime of its own: two worker threads and at most 16 for the handlers, all named `http`, at
the default policy, kept to the CPUs that take the card's interrupts, which the threads that
keep the stream's time stay off (`crew::keep_beside`; with no such CPUs, anywhere, below every
`SCHED_FIFO` thread). It serves the server's one listener. Each request is answered by the
control API's synchronous handler on a thread of the runtime's, so a reload's request, which
waits for the main thread's report (60 s at most), holds that thread and no other request.
What a handler reaches is what it reached before: atomics, snapshots, the registry, the
reload transaction's bounded queue to the main thread, a viewer's ring; nothing on a mux, pacer
or video thread waits on this server (ARCHITECTURE §1, rule 7, pinned by
`http::tests::a_stalled_server_holds_up_no_mux`). Limits, per connection: keep-alive, a head
within 10 s (and 10 s at most between two requests), a head over 8 KiB is 431 `too_large` (over
64 KiB, or with more than 128 fields, hyper's own 431 with no body), a body over 1 MiB is 413
`too_large` (by its `Content-Length` before any of it is read, or as it comes when chunked),
and after either the connection closes, what the client still sends being read and dropped
for 0.5 s so that it reads the answer and not a reset; a body that is not whole within 10 s
is not handled at all (the connection closes with no answer); a client that takes nothing of
an answer for 10 s is cut off; at most 512 connections per listener, one more answered 503
`busy` by the listener and closed. A request hyper cannot parse (a request line that is none,
a `Content-Length` that is no number) is hyper's own 400 with no body. Until 2026-12-06 the
server was hand-rolled: one thread, one request per connection, every answer closing it, 2 s
read timeouts; a chunked body reached the handler empty, and a request line that was none
was a 404 of a path. The move is pinned by `http_answers::the_answers_are_the_captured_ones`:
121 requests to every route and error path, their answers captured from the hand-rolled
servers, compared with the new server's, each difference listed with why (`intended`). **Not from another site's page** (2026-12-06): a request that
changes something (`POST`, `PUT`, `PATCH`, `DELETE`) and that a browser marks as from another
origin, by `Sec-Fetch-Site: cross-site` or `same-site` or an `Origin` that is not `http://`
or `https://` and the request's `Host`, is 403 `cross_origin` and changes nothing
(`control::cross_origin`). `https://` is the UI served through a TLS reverse proxy that passes
the `Host` on (a secure context, which the player needs for H.264, §13.6).
A page of any site can send a `POST` with no preflight to the server: until then it could
force a program to its slate, start a GPU timing or add a lineup element. (Since the token,
such a request is also 401, as the page has no token; the check stays as a second wall.) A
client that is not a browser sends neither header and is answered as before; the web UI
(§13.8) is same-origin. A `GET` changes nothing and its answer is not readable by another
origin (no CORS header). The address, and whether the API is on, change by a reload (§13.4).

**Who may reload.** A reload has three doors: the API's `POST /api/reload` (with the token),
`SIGHUP`, and the reload socket `totalblonder --reload` asks through (§13.4). The rule is one,
and the socket is made to agree with the other two (`control::may_ask`):

| Who | May reload |
|---|---|
| The server's own user | yes: socket, API (it can read the token file), `SIGHUP` |
| root | yes: socket, API, `SIGHUP` |
| Any other local user | **no**: the socket refuses them, and the API without the token |
| Another host | only through the API, with the token |

Why. The socket takes no token, so it answers only those who could read the token file (mode
0600, the server's) or send `SIGHUP`. Until 2026-12-07 it answered every local user while the
API was served, because the API took no credential and they could reload through it anyway;
with the token that would have opened what the API keeps shut. A user who is refused is told
so and why; `--reload` then asks nowhere else and fails. `sudo totalblonder --config FILE
--reload` works in every case; the NixOS unit's `ExecReload` runs as its own user. Where no
server answers on the socket at all, `--reload` asks the address the file names, with the
token from the file `[control] token_file` names when it can read it. **Built:** the lineup through the API and the OpenAPI document (§13.5; its §13.5.8 is the
list of endpoints), `GET /healthz`, `GET /api/metrics`, `GET /api/state`
and `GET /api/config` (the plan the server runs, as `--check --explain` prints it, §13.2, with
its reload generation and the last reload's report), `POST /api/reload` (§13.4),
`POST /api/program/<id>/source?force=standby|slate|auto` (§9.5),
`POST /api/modulator/pause` and `/resume` (§10.1), `POST /api/gpu/calibrate` (§5.6), and
`GET /guide.xml` (the guide as XMLTV, §7.5; `xmltv.rs`) (`control.rs`). **One origin**
(2026-12-06): viewing (§13.6) is routes of this API, in `control::ROUTES` and the OpenAPI
document (tag `viewing`): `GET /api/channels`, `GET /stream/{program}` and the player's files
under `/player/`, so the web UI embeds the player and its streams from its own origin. **The API that exists is §13.5.8's table** (and the OpenAPI document). The list below is
**an old proposal, not the API**: nothing in it but the lines marked [built] is served, and
its configuration endpoints are replaced by §13.5's. Kept as the record of what live state
the web UI may need (§13.5.7), not as a reference.

```
# PROPOSED, NOT BUILT (but the lines marked [built]); the API is §13.5.8
GET   /api/state                         everything below in one document
GET   /api/carriers                      per carrier: rate, null share, programs, pacer stats
GET   /api/carriers/{c}/programs/{p}     source in use, encoder, rate cap, queue depths
POST  /api/carriers/{c}/programs/{p}/source   { "force": "live" | "standby" | "slate" | null }
GET   /api/services                      lineup: name, channel, source_id, placement
GET   /guide.xml                         the guide as XMLTV [built]
GET   /api/services/{id}/events          guide schedule for one service
PUT   /api/services/{id}/events          replace the schedule (title, start, length, text, rating)
POST  /api/services/{id}/now             "now/next" update from a live producer
GET   /api/statmux/{c}                   complexities, allocations, pending rate changes
GET   /api/device                        desired vs observed modulator state, drift, last writes
POST  /api/modulator/pause?minutes=30    hold writes and Administrator logins [built]
POST  /api/modulator/resume              go on [built]
POST  /api/modulator/writes/resume       lift a halt of the writes; retry at once [built]
POST  /api/device/reconcile              run one comparison now; written within the guards
GET   /api/probe                         last result per carrier
POST  /api/probe/scan                    start a rotation now
POST  /api/reload                       reload the configuration file (§13.4) [built]
GET   /api/config                        the plan as loaded: derived values, defaults, budgets
GET   /api/metrics                       Prometheus text format
GET   /healthz
```

### 13.2 Configuration

One TOML file, path from `--config` or `TOTALBLONDER_CONFIG`; or that file (the host file) and
the lineup file it names (`[lineup] file`), each key in one of the two, joined as one document
before anything else reads them (`config::source`, §13.5.1). Every table refuses unknown keys
(`serde`, `deny_unknown_fields`). The example file
[`totalblonder.example.toml`](../crates/totalblonder/totalblonder.example.toml) lists every key
the schema accepts, set or in a commented line, with its default; a test holds it to that
(`config::tests::the_example_lists_every_key_with_its_default`, which walks the schema's types).

**Shape.** The operator's tables come first: `[[carrier]]` with its `[[carrier.program]]`s (one
table per channel: its identity, its inputs, its video and audio), `[defaults]`, the inputs
(`[[input.rtmp]]`, `[[input.udp]]`, `[[input.srt]]`, `[[input.hls]]`, `[[input.file]]`, each
with only its own keys), `[output]`, `[guide]`, `[gpu]`, `[statmux]`, `[overload]`,
`[control]`, `[tuner]` (§13.6), `[state]`, `[telemetry]`, `[modulator]` (how the box is
reached and kept), `[modulator_plan]` (what it should hold),
`[input_secrets]` (the inputs' credentials by input id: an RTMP stream key, an SRT
passphrase), `[[rating_system]]`. Internal tuning, restated standards and values measured on one machine are under `[tuning.*]`, each with a
default. A program inherits `video` (key by key), `audio` (whole), `standby_input`,
`captions`, `passthrough` and `importance` from its carrier and from `[defaults]`; the
nearest level that gives a key wins.

**Conventions.** snake_case; every quantity names its unit (`_ms`, `_s`, `_h`, `_kbps`,
`_bps`, `_mib`, `_dbmv`, `_share` for a fraction); on/off is a bool; enumerations are
lower-case strings, and "off" is always `"off"`; a feature table is switched by `enabled`. No
key is an alias of another.

**Derived values.** What the server can know, it derives, and a key overrides it: the GPU's
kind (from the host), each carrier's rate (its RF module's payload less 0.54 %, §10.5), the
interface a carrier leaves on (its modulator port), `carriers_on` (the carriers configured),
x264's frame threads (what Δ leaves), an audio track's rate (its layout), the passthrough hold
(the gate's limits and Δ), a program's statmux floor.

**Loading.** `config::load_with(text, host)` turns the file into the plan the server runs: a
function of the text and of `config::Host` (the state directory, the GPU seen, the cores),
with no global state. The plan (`Plant`) is immutable and comparable, so two plans can be
diffed. Every value is checked there, so `--check` refuses what the runtime would refuse;
what depends on the host is `--check --env` (GUIDE §2). An error names the full key
(`carrier.2.program.1.audio[2].rate_kbps`), the program's id, the line and column, what is
legal and what to change; an inherited value says where it is set. What loads but has no
effect is a warning that names the key. `--check --explain` and `GET /api/config` print the
resolved plan: every derived value and default with why, each carrier's budget line by line,
secrets redacted by their types. The configuration is read at start, and again by a reload
(§13.4), which applies what it can live and refuses, whole, what needs a restart.

Validation at load, all fatal: unique TSIDs, channel numbers, source ids, program ids (across
the plant, not per carrier: a stream's URL is its program's id, §13.6), input ids and
destinations; at most 6 programs per carrier and 3 audio streams per program; PIDs
inside 0x0030–0x1FEF; the sum of the video rates (floors with the statmux, ceilings without)
plus audio, tables and the null floor within the carrier rate; the carrier rate within its RF
module's payload; video formats legal for the codec (§8.2) and `max_kbps` within the codec's
buffer limit; with the statmux, an MPEG-2 program's `min_kbps` at least the rate at which the
first picture of a session is certain to fit its buffer, in every format the program may open
a session in (`tb_m2v_encoder::tick::start_floor`: the statmux may grant a session its floor
before its first picture, which can be neither skipped nor replaced; 2,051 kbit/s for 1080i
at an 8 Mbit/s ceiling, 2,367 where the program may pass its input's video and keeps §6.6's
margin of its buffer free; the default, a quarter of `max_kbps` and 1000 at least, is raised
to it) **[changed 2026-12-02]**; every mode an audio track may send buildable by the encoder at its rate; audio
and caption languages that are ISO 639-2 codes; a network input feeding one program; each
carrier's mux configuration accepted by `tb_mux`.

### 13.3 Persistence

One JSON file, `[state] file`, by default `state.json` in `$STATE_DIRECTORY` (systemd sets it
for a unit with `StateDirectory=`, as the NixOS module's has). It is replaced atomically and
holds only what must survive a restart:

- `versions`: each carrier's table versions and content digests, so versions increment across
  restarts and stay unchanged when content is unchanged (§7.3).
- `source_ids`: the service each source_id was given to. A source_id that served one service
  is never given to another (§7.1); the server refuses to start on one.
- `transform_blocks`: per card, the transform kernel's thread blocks and the motion kernels'
  form (`motion_sums`) the last timing chose, with the key it was measured under (§5.6). An
  entry without `motion_sums` (kept before 2026-12-01) is not used. A start uses it only under the same key. Only
  `totalblonder --calibrate` and `POST /api/gpu/calibrate` write it.

Without a state file nothing is kept; the server warns and exports `state_persisted 0`. The
TOML files are the source of the lineup and of all settings; the state file never overrides
them. The lineup file (§13.5.1), when the host file names one, is the other file the server
writes: the lineup, for the control API, replaced atomically as the state file is.
A reload moves the state file with nothing lost, or stops or starts keeping one (§13.4,
"Beside the signal path").
No media is written to disk except failed probe captures (§11.1).

### 13.4 Reloading the configuration **[built 2026-12-01]**

**Trigger.** `SIGHUP`, `POST /api/reload` on the control API, or the reload socket: the
same transaction, run by the server's main thread, one at a time. `totalblonder --config
FILE --reload` asks the server that runs FILE and prints the report; it fails unless the
reload was applied or changed nothing. It finds the server by the file's path, not by what
the file says: the server listens on a Unix socket in the abstract namespace whose name is
made from that path (`control::ReloadSocket`: `totalblonder/reload/` and a hash of the
absolute path, links not resolved). So `--reload` works when the file names a control
address the server does not have yet, and when it turns the control API off. The socket
takes one word: `reload` or `dry-run`, answered with the API's status and report, or
`config`, answered as `GET /api/config` is (by it `--reload` follows a reload in steps to
its end, also when one of the steps moves the control API). Who is answered is §13.1's
table: the server's own user and root always, any other local user while the control API
is served, nobody else while it is off. `--reload` tells three outcomes apart
(`control::Asked`): an answer; a refusal by the server that runs the file, which it
reports and after which it asks nowhere else; and no server on the socket at all (it was
started with another path to the file), the one case in which it asks `POST /api/reload`
on the control address the file names. (Until 2026-12-03 the socket refused every other
user and `--reload` took the refusal for "no server": it then asked the address in the
file, which a reload that moves the control API does not hold yet. Seen on nixark.) A reload the server makes in several
steps is followed to its end, by the same way it was asked ("A reload in several steps",
below). The NixOS module runs the file from a stable path
(`/etc/totalblonder/config.toml`), lists it in `reloadTriggers` and makes `--reload` the unit's
`ExecReload` (whatever `[control]` says), so `nixos-rebuild switch` with a change of the configuration alone reloads the
server, and a refused reload fails the switch (GUIDE §15). Offline, `--reload-at SECONDS FILE`
reloads at a stream time, for tests.

**The transaction** (`crate::reload`):

1. Read the file. Load it (`config::load_with`: every check `--check` makes), and check the
   host as `--check --env` does, the ports this server already holds counted as its own, and
   the state file's source ids. Any failure: *invalid*, with the located error. The host is
   read again (its GPU, `$STATE_DIRECTORY`), but for its count of cores: what is derived from
   it (the default of `[tuning.decode] spare_cpu_cores`) would move with every change of the
   count, so a reload counts the cores the server started with (`Reloader::start_cpus`). (Until 2026-12-06 it
   counted them again, and the count a process sees changes under it: on bagel a control
   group whose `AllowedCPUs` systemd sets and clears at run time refused every reload while
   it was narrowed, "spare CPU cores: the decoder placement is set up at start".)
2. Diff it against the running file, key by key (`reload::changed_keys`: list elements matched
   by their `id`), each key with its class from the table below; and diff the plans
   (`reload::plan::plan`, one function from a plan diff to the actions).
3. If any key or any part of the plan needs a restart: *refused*. Nothing is applied; the
   report names every such key and why.
4. Else apply, in this order: the video hub (programs, statmux, overload governor), the
   programs' importance for their decoder threads, the tables. Only the first can fail (its
   thread gone): then nothing has been applied, *failed*. A file that gives the running plan
   is *unchanged*. A change beside the signal path (class *beside*, below) has two steps
   around this one: what it needs is made first, while the old part serves, and a failure
   there is *failed* with nothing applied; it is put in use last, by a step that cannot
   fail.

The plan diff is safe by construction: it copies into a copy of the running plan only what an
action applies, and compares the copy with the new plan. Whatever still differs (a key it does
not apply, a value derived from one, a host that changed) is a refusal. So a change is never
half applied, and a key the actions do not cover cannot slip through.

**A reload in several steps [built 2026-12-03]** (`reload::Flight`, `reload::stage`). Some
changes cannot go on air at once: a guard time must pass first, or a change before it is
still going on air, or one thing must have left before another may come. Until 2026-12-03
such a reload was refused, and the operator reloaded again a few seconds later, or made the
change in two files. Now the operator reloads once, and the server owns the sequence.

- *The steps.* The reload is a list of steps, each a whole configuration: the last is the
  operator's file, and each one before it is a file the server writes from it
  (`reload::stage::stages`: the operator's file with what must come later left out). Every
  step is the transaction above on its file: loaded and checked as a file is, diffed and
  planned against the plan the step before leaves. All steps are loaded and planned before
  anything is applied; if any step is refused or invalid, the reload is refused and nothing
  is applied. A reload that needs no file in between has one step, and is the transaction
  above.
- *The waits.* Before a step is applied the server asks what holds it
  (`Reloader::blockers`): a change of the program's tracks still going on air, a PID or a
  program number inside its guard time (`PID_GUARD_S`: 5 s from the reload that took it
  off, as before), a carrier with the same id,
  tsid or destination whose stream has not ended, and for every step after the first, the
  video hub not yet done with the step before (`reload::HubProgress`: the hub says which
  reload it has taken, and counts its switches, joins, leaves and passthrough ends still to
  carry out). While something holds the step, nothing of it is applied, and the main thread
  asks again ten times a second (`Reloader::poll`). There is no sleep: each wait ends on the
  state it waits for. A step that waits longer than `WAIT_LIMIT_S` (60 s) fails.
- *Safe by construction, step by step.* Each step's plan is compared with its file as
  every reload's is, so no step is half applied. The plan that runs between two steps is the
  plan of a whole file, with a generation of its own (`config_generation` steps once per
  step). The last step's file is the operator's, so when the reload has ended the running
  plan is the operator's file, by the same comparison as before.
- *The report.* `--reload` answers at once. A reload whose every step was applied in the
  call is `applied`, as before. Otherwise it is `started` (HTTP 202): the report lists the
  steps applied, the steps to do, and what the next step waits for. `GET /api/config`'s
  `reload` member has `in_flight` and the report as it stands; when the reload ends, the
  last report is its end: `applied`, or `failed`. The command `totalblonder --reload`
  follows a started reload to its end, prints each step as it is applied, and exits 0 only
  if the reload ended `applied`. `/healthz` is not degraded while a reload is in flight.
- *The plan.* `--reload --dry-run` prints every step with its actions (`step 1 of 2: …`) and
  what the first step waits for now. It changes nothing, also not a reload in flight.
- *A second reload while one is in flight.* It is planned from the plan that runs now, which
  is the plan the applied steps left. If it is refused or invalid, nothing changes and the
  reload in flight goes on; the report says so. If it is accepted, it takes the place of the
  reload in flight: the steps not yet applied are dropped, and the report says which steps
  stay applied. The file on disk is the operator's last word. Reloading the same file again
  mid-flight therefore plans the rest of the same change.
- *A step that fails.* If the first step fails, nothing was applied. If a later step fails
  (its wait ran out, or a thread did not take it), the steps before it stay applied: the
  report is `failed`, names the step and the reason, and says that the server runs the plan
  the applied steps left. That plan is a whole configuration, so the server is in a state a
  file could have given, and `/healthz` is degraded because the file on disk is not what
  runs. A new reload goes on from there.
- *The modulator.* The supervisor is given the last step's desired state only, so a carrier
  that leaves and comes back inside one reload is never a drift to write. If a reload fails
  after a step, the supervisor is given the desired state of the plan that runs.
- *Not proven.* That every wait ends: the limit is the guard. That the server's files in
  between always load: when one does not, the reload is refused with the loader's error.

**Classes.** *tables*: rebuilt into the PSI/PSIP at the table thread's next second; each table
whose content changed takes its next version (`tb_psip::version`: by content, stored), so a
version steps by exactly one per change, and the changed table goes out at once (the carousel
sends a changed table as a new one, so the MGT never names a version that is not on air).
*in place*: the thread that uses it takes it now, with no viewer impact. *switch*: the program's
encoder is switched to its new plan through the step-down's machinery (§12.1): the new
session first, the old stream ended cleanly with repeats to the new one (MPEG-2) or the splice
(H.264), the mux's parameters with the new stream's first access unit, the statmux's
`Controller::restart` (never above what the program had). One program switches at a time, when
no other switch is in progress; a program whose switch is refused (no room) tries again a
second later. *track*: a program's audio tracks change one track at a time, each at its
frame (below). *input*, *gates*, *member*: below. *carrier*: a carrier added or taken off
(below). *modulator*: the supervisor's desired state, taken in place, or the supervisor
started again with its new settings; the box is written only as `--reload --dry-run` says
(below). *beside*: a part beside the signal path is made anew and replaces the old one
whole; no carrier, table or stream is touched (below). *restart*: refused.

**What is live, and its limits.**

- Names and labels (`short_name`, `long_name`, an audio track's `label`), the guide's settings,
  the schedule file and the rating systems: tables.
- **A staying program's identity on air [built 2026-12-03]**: its channel number
  (`virtual_channel`), its `source_id` and its `service_type`: tables (refused before, with
  "take it off and add it in two reloads"). All three are fields of the channel's entry in
  the CVCT (A/65 §6.3.2), and the `source_id` keys the EITs and ETTs. A/65 lets the entry
  change with a new version of the table. No stream of the program carries any of them, so
  the program does not leave: its PIDs, its PMT and its streams are not touched, and the
  tables are rebuilt at the table thread's next second (`ProgramChange::identity`). Beside
  the tables: the hub writes the new number on the program's slate and in its events
  (`FrameProvider::retitle`); the summaries take the new number; a new `source_id` is
  claimed in the state file, and the old one stays claimed, so it is never given to another
  service (the reload's checks refuse a `source_id` that another service had, as at start).
  A track's plan names the service type only for what a passed access unit may be, so a
  program whose track passes has its passthrough made anew when the type changes. **With a
  change of the tracks** the lineup's rules tie the type to the tracks (an AC-3 main track
  on an ordinary service), and the tables and the tracks change at different instants. So
  the reload has two steps (`reload::stage`): the tracks first under the old type, then the
  type; or the type first where the old type does not allow the new tracks; and where
  neither order is legal the program is taken off and joins again. A change of the type
  waits while a change of the program's tracks is going on air. **What a viewer sees**: the
  picture and the sound go on. A TV learns the new number from the CVCT: some at once, most
  at the next tune or scan. A new `source_id` starts the channel's guide anew in the TV. A
  TV that does not know service type 0x07 stops listing the channel. Not updated: the
  channel number in the log context of the program's other threads (it is the number at
  the program's start).
- A program's statmux floor and weight (`Controller::set_limits`: a raised floor is funded as an
  inelastic need is, others lowered first, so `Σ mux rates ≤ pool` holds at every command), the
  statmux's tuning (`set_tuning`), the overload governor's settings, a program's importance
  (the MPEG-2 session's shed priority, the governor, the decoder placement through a shared
  `decode::Priority`) and its captions, its live file input's subtitle files among them:
  in place.
- A program's format, ceiling, film mode, raster, ladder and x264 preset and threads: a switch.
  Nothing of the start bounds it **[changed 2026-12-03]**: a format of any frame period will
  do ("The hub's tick", below), the MPEG-2 programs take as many extents as the card has
  memory for, and an H.264 program takes a picture slot when it becomes one ("The card's
  memory", below: no number of extents and no picture memory is set at start). What a
  reload still refuses of a program's video is a format one session of which fits no
  extent (`reload::Limits`: `extent_mib` too small). For a program that passes its input through (its gates are
  made for its format): in three steps, below ("Passthrough").
- **The PMT's video entry [built 2026-12-01]**: the codec (MPEG-2 to H.264 and back), an
  H.264 level. (The caption services are not: since 2026-12-07 they change in the running
  stream, "Captions" above.) A switch as above, whose PMT changes at the new stream's first access unit
  (§7.8). The reload first holds the entry on air in the carrier's tables
  (`on_air::CarrierTables::hold_video`), so no table build makes the new entry public early;
  the hub's switch stamps the new PMT and ties it to the new stream's first access unit
  (`switch_video`, under the tables' lock, as the audio mode switch does). The held entry is
  the program's video as on air (`tb_psip::build::OnAir::video_entry`): the PMT and the CVCT
  describe it, the EIT the lineup's (the event as planned, A/65 §6.9). The CVCT's
  service_location_descriptor names the video's stream_type, and the MGT names the CVCT's
  version, so both change with the PMT. The switch builds them itself, under the tables'
  lock, for exactly the entry it puts on air: from the table thread's last build's inputs
  (`on_air::BuildInputs`: the lineup, the schedules, the guide's settings, the ratings, the
  time) on a copy of the versions, whose MGT and CVCT stamps it keeps (the versions the
  table thread's next build gives the same content). It hands them to the mux with its PMT
  (`tb_mux::Mux::pmt_at_with`), and the mux sends them right after the PMT and keeps a table
  set's MGT and CVCT back while the switch waits. A PMT never goes without them: the hub
  starts a new entry's stream only when they can be built
  (`on_air::CarrierTables::can_switch`, false before the table thread's first build), and
  waits for as long as they cannot, with the old stream and the old tables on air; there
  is no timeout that goes without them. (Until 2026-12-01 the table thread prepared the
  tables for the lineup's newest entry, and the switch waited up to 2 s for them, then went
  alone: a second reload during a switch's flight made the prepared tables those of the
  other entry, the switch went without, and the table thread's next CVCT, not held back,
  went up to the PMT's wait early. A storm found one such `VCT-SLD` in 62 switches; the
  offline test `a_switch_never_goes_without_its_tables` made it at once with a second reload
  0.2 s after the first.) The mux sends a video PMT switch only once
  its access unit may start, and sends no repeat of the old stream after it (that repeat
  would go under the new PMT): with repeats running, the new stream's first PES then waits
  the PMT's validity, about 20 ms, inside the margin (`tb-mux` test
  `a_video_pmt_switch_goes_after_the_last_repeat`); the server's own codec switches are
  filled and make no repeat. A codec change is filled
  from either codec (x264 codes its last picture again), the fill ending the new stream's
  reordering earlier for H.264; the new stream starts once the old has ended, so the two never
  share the decoder's buffers. The PID is the same: H.222.0 lets a PMT change a stream's
  stream_type at a byte (§2.4.4), the receiver re-initializes its video decoder there (it
  re-acquires at the new stream's key frame), and keeping the PID keeps the channel's PCR PID,
  the CVCT's service location and what a receiver cached for the channel. A program made H.264
  takes a picture slot ("The H.264 programs' pictures", below); one made MPEG-2 takes a slot of an extent
  (below).
- **The hub's tick [changed 2026-12-03]** (`video::HUB_TICK`). The tick was the shortest
  frame period of the formats at start. A plant that started without a 59.94 Hz program had
  a tick of 1/29.97 s, and a reload that brought 720p was refused: the plant had to be
  started again. The tick is now 1001/60000 s for every line-up. Every format the server
  codes is at 59.94 or 29.97 Hz, so a frame period is one tick or two
  (`video::extent_tests::every_format_is_a_whole_number_of_ticks`).

  *The hub does not work at every tick.* It works at the ticks of its **stride**, the
  shortest frame period of the programs it codes now, in ticks (`video::stride`), and at
  any tick a program is due at (`video::works_at`). At the other ticks it does not wake,
  and a reload is taken at the next tick it works at. The programs' grids are laid out as
  before, by the line-up's shortest frame period (`video::grid_period`, `grid_origin`): the
  29.97 Hz programs of a plant without a 59.94 Hz program are all due at the same ticks,
  and those of a plant with one take the two ticks in turn. A tick's work has the time to
  the next tick a program is due at, and at most a stride (`video::span`): the deadline is
  85 % of that after the wake, the governor's budget is counted from it, and the hub may be
  three strides behind its clock before it makes the periods up (`MAX_BEHIND`).

  *So a plant changes nothing until a 59.94 Hz program is there.* A plant of 29.97 Hz
  programs works at every other tick, with the deadlines of 1/29.97 s, as it did. Run
  offline with the build before and with this one, a plant of two 1080i and three 480i
  programs and a plant of two 1080i, two 720p and two 480i programs (two carriers each,
  the statmux on, 8 s) gave the same carriers byte for byte (bagel, RX 7900 XTX, HIP).

  *A 59.94 Hz program by reload.* The stride is one from the tick that adds the program
  (or switches a program to 720p). The programs that were there keep their grids: no
  picture of theirs moves, and their streams are those of a run without the reload
  (`tests/reload.rs`, `a_720p_program_joins_a_plant_that_had_none`: a 720p program added
  to a plant of 480i and 1080i programs; `reloads_change_only_what_they_name`: a 480i
  program switched to 720p).

  *Not done.* After such a reload the programs that were there are all due at the even
  ticks, where a plant that started with a 59.94 Hz program has them in turn over both
  (`grid_origin`: 11.8 ms against 6 ms a tick at 64 programs on the plant, 2026-12-02). The
  even ticks then carry more work than the odd ones until the server is started again. A
  29.97 Hz program added later takes its turn. A program's grid could be moved at a switch
  of its own. That is not built.

  *What it costs, measured [2026-12-04]* (nixark, RTX 2000 Ada; STATUS §1.6s): 64 programs
  of 29.97 Hz (31 at 1080i, 33 at 480i, at the slate) and one 720p program, three runs of
  each. Joined by reload, the 64 are all due at the even ticks (12.9 ms of work there,
  6.5 ms a tick on average, where the limit is 16.7 ms); started together, they take the
  ticks in turn (6.2 ms). In the 60 s after the join the 64 programs gave up 20, 165 and
  91 pictures of 115,200 and the hub had 1, 6 and 5 late ticks; started together 49, 31
  and 0 pictures and 4, 3 and 1 late ticks. The late ticks of the joined plant are 24 s
  and 54 s after the join, not at it: what a tick of 6 ms absorbs, one of 13 ms does not.
  So the uneven load is not free at this size on this card, and it is not much. No
  carrier of either had a finding at S1 to S3 (`tb-ts-verify`, two carriers of each run).

  *Why a grid is not simply moved.* A program's time stamps are its grid: a 29.97 Hz
  program moved to the other tick has its next picture one and a half frame periods
  after the last, which a decoder sees. What a decoder does not see as a fault is a
  picture of three fields (`repeat_first_field`, as in the film cadence, `video.rs`
  `film_unit`): the next frame then begins a field later, with the other field first
  from there on. That asks the encoder for one such picture outside a film cadence, the
  other field order for the rest of the program's life (its source read a field later),
  the same in the H.264 worker (`pic_struct`), and the checker's rules for it. Not
  begun. Where a grid is given: `runtime.rs`, the two calls of `video::grid_origin` (a
  plant's start, a program a reload adds).

  *What was not chosen:* a hub that works at every tick, with the 29.97 Hz programs of
  every plant in turn over both. A plant without a 59.94 Hz program then launches every
  batch's kernels twice a frame period, each time for half of its sessions, and a tick has
  half the time. Measured on bagel (RX 7900 XTX, HIP,
  2026-12-03; programs at the slate, the carriers over UDP to the host itself, 60 s from
  20 s in, two runs of each build in turn, while other builds and GPU tests used the
  machine): with sixteen 1080i and sixteen 480i programs the ticks' work was 237 and
  254 ms a second where the build before had 158 and 166, and the hub's thread used 61
  and 63 ms of CPU a second where it had 40; with 32 of each, 347 and 392 ms against 245
  and 256, and 135 and 160 ms of CPU against 71 and 102. Ticks that ended late: 14 and 15
  against 1 and 4, and 115 and 45 against 59 and 12. Not measured on the plant's card,
  whose launches cost less.

- **The card's memory [built 2026-12-02: the encoder's sessions, the decoders' admission]** (`tb-pool`,
  `tb_m2v_encoder` `tick/extents.rs`, `memory`, `video`). The pool of 2026-12-02 laid every batch out
  at start with a slot of its own for every program in every format of its ladder. On the
  plant (64 programs: 16 × 1080i, 32 × 720p, 16 × 480i, every input a 704×480 H.264 clip) it
  held 3,628 MiB in 184 slots for 64 sessions, each decoder was given a 66 MiB picture region
  and budgeted at 144 MiB where the workers were measured at 37 MiB a decoder, and 19 of 64
  inputs were decoded in software while 6,000 MiB of the card were free. Static budgets
  waste what they do not use. Memory is now taken for what is in use, moved when it is
  scattered, and granted from what the driver says is free.

  *The memory, by who allocates it.*

  | Memory | Whose | Sized by | When |
  |---|---|---|---|
  | The base arena | the server | the picture converter's staging area (32 MiB, whatever the line-up: until 2026-12-08 none for a server started with no program, whose converter then could not be made, so the live inputs a reload added were never shown and their programs carried the slate while the UI said live; found by the end-to-end walkthrough, and on bagel a program added to an empty server by `PUT /api/lineup` shows its RTMP input) | at start |
  | The H.264 programs' **picture slots**: one picture of the largest format in host memory (3.0 MiB), and one on the card where pictures are converted there (an extent of 256 MiB holds 86) | the server | the programs that are H.264 now | a slot is taken when a program becomes H.264 and given back when it is not; its host memory is locked by the memory thread, and unlocked 30 s after nobody holds it **[2026-12-03]** |
  | **Extents**: blocks of `[tuning.gpu] extent_mib` (256), each a driver allocation of its own | the server | the sessions that are open; one for the picture converter's classes | mapped and unmapped at run time, by the memory thread (the converter's at start) |
  | An extent's **host slab**: page-locked host memory for its batch (24.8 MiB at 256 MiB) | the server | the largest batch of any format the server codes | locked when its extent is made and given back with it, by the memory thread **[2026-12-03]** |
  | Picture regions: one per input decoded on the card (CUDA) | the server, written by the worker | the inputs: what their pictures needed in the last run (size, bit depth, the pictures the pipeline holds), at start one size for all; on air each input's own need | at start, and on air when an input is let on, outgrows its region or has needed less than half of it for 60 s; given back when its input leaves or moves ("Picture regions on air") |
  | The decoders' own memory | the driver, inside the worker processes | not ours to size: measured, and admitted by the measurement | when a worker opens a decoder |

  *Extents and kinds.* A batch is still arrays over its sessions, and the kernels still run
  once per batch: that is what makes the encoder fast (below), and it means a batch cannot
  grow and a slot of one format serves no other. So the unit that is traded is the **extent**:
  one size for all, so any free extent serves any format and none is ever too small or in
  the wrong place. An extent in use is formatted for one **kind** (the sessions that may
  share a batch: `SessionConfig::same_format`) as one batch of `q` slots, the kind's
  **quantum**: the most sessions whose batch fits the extent and its slab of the pinned host
  arena. A session holds one slot. A program holds a slot for the format it codes now, and a
  second one, of the new format, while it switches. An extent whose last session has closed
  holds nothing: the next session of any kind takes it, or it goes back to the driver.

  *Moves.* Sessions close where they are, so a kind's sessions end up thin over more extents
  than they need. A session can be moved between two batches of its kind: what it keeps on
  the device from tick to tick is its ring of input frames, its two reference pictures with
  their reduced copies, and the motion of its previous coded picture (the search's temporal
  candidate), 19 ranges, copied device to device on the kernel stream at the
  head of a tick's first plan (after the frames the caller wrote, before any kernel of the
  tick reads them). From the encoder's side the move is one step between two ticks: the tick
  before used the old slot, this tick and all after it use the new one, and no tick sees
  both. The other state of a slot is rewritten every tick and is not copied. What is in
  host memory is not moved: a frame the caller wrote into the old slot's host region is
  uploaded from there. A tick moves at most `DEFAULT_MOVE_MIB` (64) and at least one
  session when it moves at all, and none while the encoder is behind (the tick before gave
  a picture up, or failed): a move is never worth a picture. A plan that fails with moves in
  it leaves the moved sessions to start again with a key frame, as a lost device does: what
  it copied is not known. Moving is what
  makes scattered free slots usable: when a kind's free slots in its occupied extents add up
  to an extent, sessions are moved out of its emptiest extent, fewer than `q` of them, until
  that extent holds nothing.

  *The driver, off the tick.* The rule was "no driver allocation on air", because an
  allocation can stall a tick. The rule now is **the tick thread never calls the driver for
  memory**: a memory thread with its own stream allocates, clears and frees extents and
  picture regions and reads the free memory, and the hub only adopts an extent that is
  ready (an entry in a table) and gives up one that holds nothing. **The card has one
  account** (`tb_pool::budget::Budget`: the floor that stays free, and what is promised to
  decoders that have yet to take their memory): the memory thread grants an extent only
  when the free memory it has just read holds the extent beside every promise and the
  floor, the same promises a decoder is let on beside. The promises are the decoders'
  ledger's (below); the hub publishes their sum to the memory thread whenever it changes
  (`Memory::set_promised`). (Until 2026-12-02 the memory thread had a budget of its own,
  with the floor and no promise ever, and granted an extent out of what was promised to
  decoders that were starting: `memory::tests::an_extent_is_not_granted_from_what_is_promised_to_decoders`.)
  An extent the budget refuses is asked for again a second later, as one the driver
  refuses is, and a session that waits for it has decoders leave the card ("Who gives",
  below). Measured beside a running
  encoder on an AMD card: below. To be measured on the plant's card before it is relied on:
  `ExtentPlan::at_start` maps a number of extents before the first tick for a plant where
  it turns out to disturb (a setting, `extents_at_start`, until 2026-12-08: none, now).

  *Decoders [built 2026-12-02; on NVIDIA not yet run]* (`admit`). The server cannot place
  a decoder's memory, so it measures it. What it can read is the card's free memory (the
  memory thread reads it once a second), and it knows what it holds itself: its arena, its
  extents, the picture regions it exported. What else is in use is other processes' (read
  once, before any decoder starts) and the decoders'. That remainder, divided among the
  inputs that decode on the card (each decoder thread reports its input's kind and place
  once a second; on the card means placed there and its last picture decoded there) in
  proportion to their kinds' estimates, is the **measurement** of each kind: with one kind
  on the card, as on the plant, its mean, the workers' contexts included. The memory is
  read now and the reports are up to a second old, and a decoder has its memory some time
  before its first picture says so. So the remainder is taken only from a time in which
  the reports did not change: when no input has come onto the card, left it or changed its
  kind there for 20 s (`admit::SETTLE`), the measurement is made from the **least**
  remainder read in those 20 s (the read at which a change was first seen is not among
  them: it may be from before the change), and again after another 20 s like them. A
  decoder that opens or closes between its report and a read raises some of the reads, or
  shows as a change and starts the time over; it does not raise the least. (Until
  2026-12-02 the memory read now was divided by the reports of the last second whenever no
  promise stood: one decoder that opened in between made two decoders of 40 MiB measure
  60, and that was kept: `a_decoder_that_opens_is_not_measured_as_the_others`.) What a
  thread's report cannot show still errs: if another process takes memory of the card
  during a quiet time, the decoders are measured too large (toward software). With several
  kinds on the card the estimates the remainder is divided by are all read before any is
  changed, so the kinds' measurements, each times its decoders, add up to the remainder
  (less the rounding; until 2026-12-02 a kind never measured was read after the kind
  before it had been, and on a first start beside an input whose pictures were not seen
  yet a kind got a quarter of what its decoders take:
  `a_kind_first_measured_beside_another_gets_its_share`).

  A kind (codec, coded size in macroblocks, bit depth) has an **estimate**
  (`tb_pool::budget::Estimate`): the first measurement of this run, then the most measured
  in this run; and a **margin**: the most a measurement of this run exceeded the estimate
  made before it. Before a kind's first measurement of the run its estimate and margin are
  the prior: what the last run kept in the state file (`decoders`), so a start admits by
  what the last run measured; with nothing kept for the kind, the largest measured for
  any kind in this run, and until the run has measured, the largest that was kept for any
  (so a value kept for an input that is gone weighs on no other once the run has
  measured: `a_kind_kept_and_not_seen_weighs_on_no_other`); with nothing at all, the constant (`surface::worker_device_bytes`:
  144 MiB a decoder of a worker of eight, the constant the plan used before). **How an
  estimate comes down: what is kept is this run's.** The first measurement of a run takes
  the place of what was kept, estimate and margin, lower or higher, and what the run then
  writes to the state file is its own. So an estimate that one run measured too high is
  gone after the next run's first measurement, twenty seconds after its decoders are on
  the card (`an_estimate_kept_too_high_comes_down_with_the_run_s_first_measurement`), as a
  region kept too large is replaced by the next run's (below; that one was the fault of
  2026-12-03). What is read from the state file is bounded (`Saved::from_json`): an
  estimate, a margin or a region above 64 GiB is not taken (no card holds it: it is not a
  measurement), nor a kind listed twice, nor more than 256 kinds; what is not taken is as
  if not kept. And the ledger's sums do not rely on it: they are counted up to what 64
  bits hold (until 2026-12-02 the sum of what leaving decoders give wrapped:
  `what_the_leaving_give_does_not_wrap`). Within a run the estimate does not fall: it is a most, and a measurement is
  already the least of twenty reads. (Until 2026-12-02 neither estimate nor margin fell in
  any run: a kept value counted as measured.)

  An input's decoder is let onto the card (`Budget::grant`) when the free memory read holds
  its estimate and margin, its picture region if it gets one, everything promised to
  decoders that have yet to take their memory, and the floor (512 MiB: what stays free for
  the driver). What is granted is a **promise**: bytes of the free memory that are the
  input's from then on, held in the ledger by the input (`tb_pool::ledger`: the budget's
  promises are exactly what the inputs hold, and each is settled once, by its holder). A
  promise ends on evidence, not by its age: when the input's thread has reported its
  decoder on the card for two seconds (`admit::TAKEN`: it has decoded a picture there, so
  the driver gave it its memory, and the free memory has been read since), or when the
  input gives it up (it is told to leave the card, "Who gives" below). Until then it
  stands: an input let on after the start is moved up by the placement governor, which
  takes a minute or more (§10.7), and through that time the bytes are in the free memory
  and are not granted to anyone else. (Until 2026-12-02 a promise ended when it was 20 s
  old, and the same free bytes were granted to the next input that waited every 20 s:
  `free_memory_is_granted_once_while_a_decoder_let_on_has_not_started`.) At start the inputs are granted in their order as far as that goes and the rest
  are decoded in software, as before: never refused. Every second after, the inputs that
  wait are granted as far as the budget goes (after a measurement that came out below the
  estimate, or when a decoder has left): the hub marks them (`surface::Regions::allow`),
  their decoder threads raise the best place they may have (`placement::Governor::set_top`),
  and the placement governor moves them onto the card as it moves any input up. An input
  let on after the start asks for its picture region then ("Picture regions on air",
  below): it is decoded on the card and its pictures come through host memory until the
  region is granted and made.

  *Picture regions* are as large as the inputs' pictures need: a second of pictures and
  sixteen (`admit::pictures_held`) of the input's coded size and bit depth
  (`admit::region_need`: 23 MiB for 704×480 at 29.97 Hz, 137 MiB for 1080i, 101 MiB for
  720p at 59.94 Hz, twice that at 10 bits). The decoder threads report what their inputs
  need, by the pictures they have decoded and by nothing else; the largest need of the
  run's inputs is kept in the state file, and the next start asks for regions of that size
  (at most `[tuning.decode] decode_pool_mib`; 64 MiB when nothing is kept). **Decoders come
  before regions** (`Decoders::start`): a decoder that does not fit sends its input to
  software, a region too small only sends pictures through host memory, so a region is at
  most each input's share of the free memory less its decoder's promise (and at least
  16 MiB). **A region is not a promise**: at start an input is let on when the free memory
  holds its decoder's promise and its region beside those of the inputs before it and the
  floor, the server makes the regions at once (they are in the next read of the free
  memory), and what the input holds in the ledger is its decoder's part. (Until 2026-12-02
  the region was in the promise, and was counted twice from the next read until the
  promise ended.) And at start a decoder is promised no more than the prior, whatever was kept.
  So what a run keeps never lets fewer inputs onto the card at the next start than a start
  with nothing kept would (`what_is_kept_never_admits_fewer`, over random states).

  *Picture regions on air [rule settled and built 2026-12-04]* (`tb_pool::regions`). Until
  2026-12-04 this section said only "at start (not yet: on air, when an input's format
  changes)" and "until the next start gives it one": what an input that outgrows its
  region, or one a reload adds, gets on a running server was not decided. It is decided by
  the plant's standing rule, that a full card degrades an input and never refuses it:

  1. **Who asks, and for what.** An input that is let onto the card (it holds a decoder's
     promise or its decoder is there) asks for a region of its **need**: `admit::region_need`
     of the pictures it has decoded, in whole MiB (rounded up), at most
     `[tuning.decode] decode_pool_mib`. It asks when it holds no region, and when the one
     it holds is smaller than its need. An input that is not let onto the card asks for
     none, and one that has decoded no picture yet has no need.
  2. **When an ask is granted.** Once a second, after the decoders (decoders come before
     regions, as at start), the asks are taken in the inputs' order. An ask is granted
     when the free memory just read holds the region beside everything promised on the
     card's account (to decoders and to regions), what a session's extent waits for, and
     the floor: `free >= region + promised + waited + floor`. Otherwise it is not granted,
     nothing changes, and it is asked again a second later. An input has one ask at a
     time. An input whose ask is not granted stays as it is: on the card with its pictures
     through host memory (no region), or in the region it has with the pictures that find
     no slot through host memory. It is never refused and never taken off the air.
  3. **A grant is a promise.** The granted bytes are the input's from the grant on, in the
     same account as the decoders' promises (an extent and a decoder are granted beside
     them). The promise ends once: when the memory thread has made the region **and** a
     read of the free memory taken after that is in (from then the region is the server's,
     counted with what it holds: its arena, its extents, its regions), or when the driver
     refuses to make it (nothing is held; the input asks again).
  4. **The move.** A region whose promise has ended as made (3) is held, and is handed to
     the input's decoder. The decoder's
     worker takes its next pool of pictures from it (it asks within two seconds); pictures
     decoded until then come as before. The region the input had is **leaving** from that
     moment.
  5. **When a region is given back.** A leaving region goes back to the driver (the memory
     thread, between ticks) when no picture in it is held any more, and counts as the
     server's until a read of the free memory taken after that is in. A region is leaving
     when its input's decoder has moved to another (4); when its input is gone (a reload)
     or is told to leave the card ("Who gives"); and when its input has needed less for
     long enough: an input whose need has been at most half of its region for 60 s without
     a break (`admit::REGION_LESS`) asks for a region of its need, and moves when that is
     granted (so a region is made smaller only where the smaller one has room beside it
     for the time of the move).
  6. **The ledger.** Every region has one holder, an input, and is in one of three
     states: promised, held, leaving. The promised regions sum to the regions' part of the
     account's promises; the held and the leaving ones sum to what the server counts as
     its regions. An input holds at most one promised region and at most one held one.
     Each promise ends once, each region is given back once, and a region is given back
     only from leaving.
  7. **At start** the regions are granted as before (one size, the need kept by the last
     run), and are held by their inputs from the first tick; rules 1 to 6 hold for them
     from then. An input a reload adds is an input like any other: it is let onto the
     card by the decoders' ledger when its promise fits, and then asks.

  *What the contract's reader found the rule not to decide, and what is decided* (the
  list is in `tb_pool::blind_regions`, "VAGUE"; each was settled as the reader took it):
  the account's promises are the decoders' (`Budget::promised`) and the regions'
  (`Regions::promised`) added by whoever grants (the table's grant adds them itself; the
  hub adds the regions' to what a decoder is held back by, `Decoders::set_hold`, and to
  what an extent is granted beside, `Memory::set_promised`); a region of zero bytes is no
  region; the 16 MiB least is the start's alone; a region taken over for an input that
  holds one makes the one it held leaving; the sums are exact (a region that would take
  what the table counts past 64 bits, or the names past 32, is not taken); a promise whose
  input leaves stays a promise until it is made, is held for a moment and leaves at the
  next second; an input asks for nothing when the region it would get is no better than
  the one it has (its need above the configuration's largest, with that largest held);
  and an input not let on that holds a region keeps it until the hub says it leaves,
  which it does every second.

  *How it is built [2026-12-04]* (`tb_pool::regions`, `admit::Air`, `memory`,
  `surface::Shares`, `tb-decoder-client`, `tb-avworker`). The table is verified against the
  contract written from the rule (`blind_regions`; Verus, no precondition on any
  function: its being a ledger is the type's invariant). The hub drives it once a second
  after the decoders' sample and does no arithmetic on bytes of its own. A region is made,
  cleared, exported and freed by the memory thread between two ticks (0.3 to 1.9 ms each
  on the plant's card), and each answer comes with a read of the free memory taken after
  the driver's call; the hub's device only takes a made region and hands one back, with
  no driver call on the tick thread. A decoder is given its region while it runs
  (`Decoder::set_region`): its worker is told to ask for its pools anew
  (`ToWorker::Repool`), keeps a region open for each pool that is in it, and a frame names
  the region it is in (`Place::Region`), so pictures of the region before are shown from
  where they are; the hub gives that region back when no picture, no pool and no decoder
  thread holds it. Until a region is there, and for what does not fit one, pictures come
  through host memory as before. On a device that does not export (HIP) none of this is
  switched on, and its pictures stay in the workers' surfaces as before. What ran on the
  plant's card: STATUS §1.6u. Settled since (STATUS §1.6w): no region is freed on the
  tick thread, the start's among them (the device hands every region back to the memory
  thread); the memory thread makes and frees none for 1.5 s after a decoder worker has
  started or ended (the driver's calls take tens of milliseconds then); an input a
  reload adds waits for the hub's word, given at the next tick, and starts on the card
  or in software by it; no picture is queued for a program the hub does not ask yet;
  the buffer of a picture in host memory is kept for the next and never freed in a tick;
  and the account's two sums (what decoders are held back by, what an extent is granted
  beside) are the table's, verified.

  *The fault of 2026-12-03, and the rule above.* The first build with this reported each
  input's need from the kind its thread held before any picture was decoded: what the
  stream announces, or what is assumed of an input that says nothing, 1080 lines at 59.94
  Hz, 226 MiB. The largest need ever reported was kept and never lowered, the next start
  on the plant gave every input a region of 226 MiB, 49 of 64 decoders fitted where 61 had
  with nothing kept, and the card was left with 1.5 GiB free. Fixed three ways: the need
  is reported only from decoded pictures (`live.rs`); what is kept is this run's inputs'
  need, so a kept value that is wrong is replaced by the next run; and a region is never
  taken at a decoder's cost. Tests: `the_plant_s_inputs_all_come_onto_the_card` (nothing is
  kept before a picture is decoded; the kept need of that line-up is 23 MiB; the second
  start admits all 64), `a_region_kept_too_large_costs_no_decoder` (the plant's state
  file as it was). (Built since, 2026-12-04, "Picture regions on air" above; what follows
  is how it was until then.) Not built: a region of its own size for each input, and a
  region made or resized on air: the region is exported when the hub starts and handed to the decoder
  when its thread starts, and an input whose pictures outgrow it gets the ones that find
  no slot through host memory, as before (it costs CPU time, never pictures). (2026-12-03:
  still so (and on 2026-12-04: what was established since is in STATUS §1.6s, "Picture
  regions"), where the hub's tick, the extents and the H.264 pictures are no longer held to
  the start. A region belongs to its decoder for the decoder's life
  (`tb_decoder_client::DeviceRegion`), so a larger one means a second decoder made before
  the first is broken, at a key frame, or a change of the worker's protocol; the regions
  are granted at one size by the ledger's `start`; and the path is CUDA's alone, so nothing
  of it runs on the AMD card the rest was built on. STATUS §1.6s.)

  With the plant's numbers (`admit::tests::the_plant_s_inputs_all_come_onto_the_card`: a
  16,380 MiB card, 4,450 MiB of the server's, 300 MiB of the driver's, 64 inputs of
  704×480 whose decoders take 37 MiB): the first start takes a decoder for 144 MiB, all 64
  fit beside regions cut to 29 MiB, and once all have been on the card for twenty seconds
  they are measured at 37 MiB; the
  next start
  admits all 64 with regions of 23 MiB, and 7,790 MiB of the card stay free (7,534 MiB
  with the spare extent mapped), where 19 inputs were in software with 6,000 MiB free.
  (The test's 4,450 MiB are the server's arena and extents as they were before the
  picture converter moved into an extent; with that, the server holds 34 MiB of base arena
  and ten extents at that point, 2,594 MiB, and about 9,650 MiB stay free with all 64
  decoders on the card, 9,390 MiB with the spare extent.)

  *On the plant, 2026-12-02* (the RTX 2000 Ada, the 64 inputs of 704×480 of the run that
  showed the fault, sixteen carriers to the modulator; five starts, `decoder_inputs` and
  `nvidia-smi` read every two seconds beside the log; STATUS §1.6m). With the state file of
  the fault, 226 MiB kept: all 64 decoders on the card (`decoders=64 on_card=64`), the
  regions cut to 159 MiB, 15,307 MiB of the card's 16,380 in use (the server 11,900 MiB,
  the eight workers 257 MiB each: 32 MiB a decoder), and the run kept 23 MiB in its place.
  With nothing kept: all 64, regions of 55 MiB (the server holds less than the test's
  4,450 MiB, so an input's share is more than its 29 MiB), 8,649 MiB in use, the decoders
  measured at 34 MiB, 23 MiB kept. With that kept, three starts: all 64, regions of
  23 MiB, 6,601 MiB in use 45 s after the start (the server 4,476 MiB) and 6,345 MiB a
  minute on: 10,035 MiB free, where the test's arithmetic above has about 9,650. No input
  was in software or at key frames in any sample of the five runs (two of 20 minutes, one
  of an hour, two stopped after 16 and 8 minutes). What a region kept too large costs is
  the card, not a decoder: 1,073 MiB were free in that run.

  *Who gives when memory is short [built 2026-12-02; on NVIDIA not yet run].* Sessions come first: a program that is on air is coded,
  and a decoder on the card is a saving of CPU time. When a session needs an extent and the
  driver or the card's account has no room for one, decoders are taken off the card (to
  software) for the bytes an extent needs: the least important first, and no input while
  less important ones together could have covered the need (the same rule, and the same
  check of it, as the overload governor's steps, §12.1). **What must come free** is the
  extent and the floor, and what is still to be taken out of the free memory read (the
  promises of inputs whose decoders are not on the card yet), less what is free and what
  the decoders already told to leave will give. A promise whose holder's decoder is on
  the card is not counted: that memory is already out of the free memory read, and the
  promise ends two seconds on. **What each gives:** an input whose decoder is on the card
  gives its kind's estimate, when its decoder has left (until its thread says so it is
  *leaving*, and counted as about to give); an input that was let on and whose decoder is
  not on the card yet gives the promise it holds, at once. **Only as many as needed:**
  they are taken in the order of importance, the least first and among equals the one let
  on last, until the need is covered; of the importance of the last one taken, one whose
  leaving the need does not take stays (a small decoder taken before a large one that
  covers the need alone: `nobody_leaves_whom_the_need_does_not_take`; until 2026-12-02 it
  left too). Those of less importance all leave: that is the rule. (This paragraph said until
  2026-12-02: "the extent, the floor and what is promised, less what is free". While
  decoders were starting that counted their memory twice, once as taken and once as
  promised, and their regions with it: an extent 56 MiB short took all eight decoders of
  the test `an_eviction_while_decoders_start_takes_what_is_short` off the card. And only
  decoders on the card could give, so one that ran left for the promise of a less
  important one that had not started.) A step **up** a ladder, or a raster followed, is granted when,
  and only when, the session of the new format can be placed now (`Pool::can_take`: a free
  slot of its kind, or an extent that holds nothing, mapped or grantable by the budget
  without taking a decoder off the card) with `DEFAULT_SPARE_EXTENTS` (1) left over. A
  step **down**, a reload's switch and a program's start may take the spare, and may take
  decoders off the card. If even that leaves no room, the switch is not carried out and is
  tried again (the event says so): the program keeps the session it has.

  *The objectives, and what proves each.* The state machine is `tb_pool::extents::Pool`
  (which extent is mapped, its kind, who holds each slot, the move in flight), with the
  steps `map`, `unmap`, `take`, `give`, `plan_move`, `begin_move`, `note_copied`,
  `commit`, `abort`; the encoder drives it and does what it says. The decoders' side is
  `tb_pool::ledger::Ledger` (who is let on, what is promised to each, who was told to
  leave) with the steps `start`, `report`, `sample`, `set_hold`, `evict`, which
  `admit::Decoders` calls and nothing else does. Verus checks the source
  the server compiles (flake check `proofs/x86_64-unknown-linux-gnu/variant-verus/check`,
  which fails on any proof that does not go through; no `assume`, no `admit`, no
  `external_body`; trusted are `vstd`'s specifications, Verus and Z3, and the erasure of
  the `verus!` macro). A count of verified items says little: the table says which
  objective is proven, of which steps, under which preconditions, and what is not. Every
  step of `Pool` requires `wf` and keeps it, from `Pool::new`; every step of `Ledger`
  that needs it requires that the budget counts what the inputs hold (`counted`), which
  `Ledger::new` gives and every step keeps. The callers are not verified: that they call
  nothing but the steps is by reading (`tick/extents.rs`, `admit.rs`), and tests run the
  preconditions over random sequences (`tb-pool` `tests_dyn`,
  `admit::tests::the_ledger_keeps_its_invariants`).

  | # | Objective | Statement | How it is known |
  |---|---|---|---|
  | 1 | Regions apart | Two extents share no byte; a session is held in one slot, a slot holds one session | Proven: of the extents, as a postcondition of `extent_range` (every extent before extent `k` ends at or before its start), from which the encoder takes the place of every extent and of every host slab (`Encoder::extent_range`, `ext_take`); of the slots, `wf` kept by every step (`lemma_one_place`). Not proven, left to the encoder's tests: the layout of a batch inside its extent: that each array is given its planes times slots times stride bytes, that the arrays lie apart (`BatchLayout`, a cursor over its buffers), that the elements of two slots share no byte (`Batch::kept_of` and the kernels index by plane times slots plus slot). Until 2026-12-02 `tb-pool` had a proven layout function and a lemma on that indexing which no code called; they said nothing of the encoder's own arithmetic and are deleted. Checked at run time: that a batch fits its extent and slab (the quantum is found by laying the batch out) |
  | 2 | A move keeps the contents | `commit` makes the destination the session's slot only if it contains what the source contains; until then only the source is read, and the destination is nobody else's | Proven on the model: `commit` succeeds only after `note_copied`, and `begin_move` reserves the destination. By construction, not proven: that the copy is queued ahead of everything that follows when the encoder calls `note_copied` (it is queued, not yet made: the model's contents are the device's when it has done what was queued), and that nothing writes the source between the copy and the commit: the encoder queues the copies, notes and commits in one function, between two ticks (`run_moves`). The model had a step for such a write (`wrote`) and the proof that `commit` then refuses; no code called it, so it proved nothing of the server, and it was deleted 2026-12-02. Tied to the device by tests: coded streams with moves equal those without, byte for byte, on the reference device and on a card |
  | 3 | No refusal with room | `take` is refused only when no extent of the kind has a free slot and no mapped extent holds nothing; `can_take` says beforehand exactly what `take` will do | Proven: one predicate, `has_room`, in the postconditions of both |
  | 4 | No loss by scattering | When `plan_move` has nothing to move for a kind, the free slots of its occupied extents are fewer than its quantum: under one extent per kind is tied up. Otherwise it gives a move that is accepted | Proven (`slack`, `MovePlan`). That an extent is emptied in fewer than `q` moves: proven as the step of the induction (`lemma_source_again`: the source holds fewer sessions than the quantum, a committed move leaves it one fewer, and it is the source again until it holds none); the test `consolidation_empties_an_extent_in_fewer_moves_than_the_quantum` runs the whole |
  | 5 | A move ends; a switch completes or leaves the old session | With a move in flight `abort` always succeeds, `commit` succeeds after a copy, and either leaves the session held in exactly one slot. A `take` for the new session of a switch changes no occupied slot, and giving it back changes only it | Proven (`kept` in every postcondition). That the encoder ends every move it begins within the tick: by construction (one function), and tests |
  | 6 | Who gives | A selection under a shortage picks somebody only when every less important one gives its most and together they do not cover the need (§12.1: priorities are strict), picks each at most once and for a real step, and covers the need or takes everything | Proven of `tb_pool::select::sound`, in both directions: what it passes keeps the rule, and what keeps the rule it passes unless a sum does not fit in 64 bits. The overload governor runs it on every selection it makes (`overload::sound`, from `Governor::decide`) and makes no step of one that fails it; its random test runs it on every random selection, and on the same with a step taken out or doubled, which it rejects. For memory, `tb_pool::ledger::Ledger::evict` (the decoders that leave the card for an extent) runs it on its selection and carries out none that fails it: proven, as a postcondition of `evict` (`by_the_rule`). Not proven: that the need the selection is made for is the one of "Who gives" (tests, `admit::tests`); that the selection is the one of least picture lost: tests (`overload::tests`) |
  | 7 | One account | What admission promises is what the allocator places: admission asks `can_take`; the budget grants only what the free memory read holds beside every promise and the floor, for an extent as for a decoder | Proven (`has_room`; `Budget::grant`, and of the decoders' ledger that the budget's promises are exactly what the inputs hold, `ledger::tight`, kept by every step). By construction and a test: the memory thread's grant of an extent is `Budget::grant` on the ledger's promises as the hub last published them (`memory::serve`; they are up to a second old). Not provable: that the driver's free memory is still free when the allocation is made (another process may take it; the allocation then fails and is tried again), and that a decoder takes no more than its estimate and margin (the floor is what is left when it does) |
  | 8 | No stall | The tick thread makes no driver call for memory | By construction: the adapter's `extent_adopt` and `extent_release` touch a table; the driver calls are in `ExtentMaker`, which the memory thread owns. Measured, below |
  | 9 | The promises are a ledger | Every promise has a holder, an input that is let on; the budget's promises are the sum of what the inputs hold; a promise ends once, by its holder: when its decoder has been on the card for two seconds, or when the holder gives it up; one told to leave is not let on; when an input is let on, the free memory read holds every promise (at start every region too), what is held for the server, and the floor | Proven (`tb_pool::ledger`: `tight`, `left`, `after_taken`, the "one account" clauses), of `start`, `report`, `sample` and `evict`, each under `counted`. Not proven: that a waiting input is let on when there is room, and in which order (tests); the measurement, and what must come free for an extent (tests; the arithmetic is in the verified file, without a contract); that only as many leave as the need takes (a test); that a decoder the thread reports on the card has its memory (the report is made once a picture was decoded there); that an input let on which leaves the card by the placement governor's move and comes back is counted again (it is not: open, below) |

  *What was not chosen.*

  - *A batch per session*, so that memory is a row of equal session blocks: the kernels then
    run once per session. Twelve 720p sessions on the AMD card here: 1.91 ms a tick in one
    batch, 2.71 ms in three batches of four, 6.57 ms in twelve batches of one.
  - *One arena with batches of any size and compaction.* Free memory is made usable by
    sliding batches together, which needs a spare range as large as the largest batch and
    copies whole batches (530 MB for sixteen 1080i sessions) in one gap between ticks; and
    one arena cannot grow or shrink against the driver, which the decoders need.
  - *Sessions addressed through a table in the kernels*, so that a batch is only scratch
    and a session's pictures lie anywhere: every kernel's indexing and the golden records
    change, for the same result that moving sessions between batches gives.
  - *The driver's virtual memory* (`cuMemAddressReserve`, `cuMemMap`): one address range
    with physical chunks mapped into it. HIP has none.
  - *Extents of several sizes* (halves and quarters, so that a kind with few sessions takes
    less): more batches for small formats and fragmentation between sizes. The cost of one
    size is under one extent of free slots per kind in use (objective 4).

  *Sizes.* An extent of 256 MiB holds 4 sessions of 1080i, 9 of 720p or 25 of 704×480
  (`video::extent_tests`). The mix of 64 sessions above (16 × 1080i, 32 × 720p, 16 × 480i) takes
  4 + 4 + 1 = 9 extents, 2,304 MiB, a tenth for the picture converter and an eleventh kept
  ready: 2,816 MiB mapped, where the pool held 3,628 MiB and the converter 2,112 MiB beside it. The 13 slots free in those extents
  (4 of 720p, 9 of 480i) serve switches into those formats without another extent; a
  program stepping to a format none is coding takes the spare extent, and another is asked
  for. Until 2026-12-03 the hub had 24 extents there (twice the ten and four), each with a
  host slab of 24.8 MiB of pinned memory set aside at start (595 MiB in all); the device
  memory of the 13 extents not mapped was the driver's, for decoders.

  *No number of extents is set [changed 2026-12-03].* That number (`[tuning.gpu]
  max_extents`; by default twice what the programs at start needed, and four) was a limit
  of the start: a reload whose MPEG-2 programs needed as many extents or more was refused,
  and the plant had to be started again. What made it a limit was the host slabs: pinned
  memory cannot be had for extents nobody may ever map. Now:

  - *On a card there are as many extents as 64 GiB hold* (`video::EXTENTS_SPAN`: 256 at
    256 MiB; more than a card has). The card's memory bounds what is mapped: each extent
    is asked of the driver and granted by the card's one account, as before. The key
    `max_extents` is gone.
  - *The host arena is address space until it is used*
    (`tb_device_gpu::GpuDevice::new_lazy`). It is a mapping of the process's own. Its
    head (the tables, the converter's scratch and staging area, the H.264 programs'
    pictures) is page-locked when the device is made, as the whole arena was. Its tail
    is the slabs, one for every extent there may be (`video::hub_arena_sizes`,
    `Encoder::reserve_host_tail`). The memory thread locks a slab when it makes the
    extent (`cuMemHostRegister`, `hipHostRegister`: `ExtentMaker::pin`) and, when the
    extent goes back to the driver, ends the lock and gives the slab's pages back to the
    system (`ExtentMaker::unpin`, `MADV_DONTNEED`). The tick thread makes none of these
    calls. On CUDA a slab is whole huge pages (2 MiB; the arena begins at one; on HIP,
    where huge pages made every tick late, small ones: `Runtime::HOST_HUGE`), and the memory
    thread puts its pages under it before the lock (`HostRange::populate`:
    `MADV_HUGEPAGE`, then a write to each page): the runtime's lock holds up the hub's plans
    while it runs, and it took 8 to 11 ms for a slab of small pages that it brought in
    itself, 0.8 ms for one of huge pages that were there (nixark, 2026-12-04).
    *The pages come in without holding up the process [fixed 2026-12-07].* Each page is
    brought in by a fault of its own, under the lock of the slab's own mapping (the
    kernel's per-VMA lock), never under the process's memory map (`mmap_lock`). Before,
    `MADV_POPULATE_WRITE` held the map for reading for its whole run, which on nixark,
    where each huge page had to be compacted first, was up to 276 ms a slab (bpftrace on
    the `mmap_lock` tracepoints: `do_madvise`, the memory thread). Every thread that
    changed the map meanwhile (an allocator growing its heap: `mprotect`, `mmap`) waited
    for the end of it, and the page faults of every other thread queued behind that
    writer, real-time scheduling or not: the video hub waited 56 ms in `mprotect`, and on
    the plant's start of 2026-12-07 17:27:21 carrier 1's mux made nothing for 118 ms while
    extent 2's lock ran 189 ms (3,045 underruns, the self-check's PCR and PAT findings,
    §4.3). What still holds the map is the runtime's lock itself, for reading, over pages
    that are there (`os_lock_user_pages`): no hold of the memory thread's over 5 ms in 10
    starts on nixark, where the madvise had held it 11 to 95 ms four times a start; well
    within a mux's lead of 20 ms. The slab's lock as the log gives it (`lock_us`) is no
    shorter, since the pages still come in (and are compacted) first; it is the memory
    thread's own time, and the start does not wait for it any longer than before.
    Pinned by `tb_device_gpu::tests::populating_a_range_does_not_hold_up_the_memory_map`;
    STATUS §1.6zc has the measurements. A slab is
    a holding of its extent: locked once, held while the extent is
    mapped, given back once, with the word whether the lock was taken
    (`memory::tests::a_slab_is_locked_with_its_extent_and_given_back_with_it`). A lock the
    runtime refuses is said once in the log, and the slab is used all the same: copies
    from memory that is not locked go through the runtime's own, more slowly.
  - *The slab is the same for every line-up*: what the largest batch of any format the
    server codes needs (`Format::all`). It was sized for the formats of the programs at
    start, so a plant of 480-line programs gave a 1080i program that a reload brought a
    smaller batch, or none.
  - *The reference device* has its memory in the process: as many extents as 4 GiB hold
    (16 at 256 MiB), or twice what the programs need and four if that is more
    (`video::REF_SPAN`). Tests and offline runs.
  - *A reload does not count extents.* It refuses only a format one session of which fits
    no extent (`video::formats_fit_extents`: `extent_mib` too small, which no memory
    cures). A session that finds no room waits for an extent and says so, and decoders
    leave the card for it ("Who gives", below): that was so for a switch, and is now so
    for every program a reload adds.

  *The driver between ticks [built 2026-12-04]* (`memory::CardMemory::window`,
  `Memory::quiet`). "The tick thread never calls the driver for memory" was not enough:
  a call of the driver for memory on another thread holds up the plans the hub submits
  while it runs. Beside sixteen 1080i sessions on the plant's card (ticks of 10.0 ms,
  10.7 ms at most) an allocation of 256 MiB made a tick of up to 16.4 ms and a lock of
  26 MiB of small pages one of up to 20.2 ms (STATUS §1.6s). So the hub says when a tick's
  plans are done and when the next tick it works at wakes, and the memory thread makes
  each call (an extent's allocation, its slab's lock, a picture slot's lock, a free, an
  unlock) in such a time, one call that fits at a time: 4.5 ms are asked for an
  allocation, 2 ms for a lock or a free. A call that finds no such time in 400 ms (ticks
  that leave none) is made all the same. Before the first tick and in an offline run
  nothing waits.

  *What else a reload did on the tick thread [fixed 2026-12-04].* An H.264 program's
  encoder worker was started (8 to 28 ms: the sandbox) and reaped (31 ms) on the thread
  that called, the hub's. `tb-encoder-client` now starts a worker on a thread of the
  pool's and reaps it on a thread of its own; the encoder is there at once and takes
  pictures when its worker is ready, as after a worker's restart.

  *A worker's start is not a copy of the server [fixed 2026-12-04]* (`tb-sandbox`,
  `spawn.rs`). Every sandboxed worker (a decoder's, an H.264 encoder's; at a start, a
  reload, a restart after a crash) was made by `clone3` without `CLONE_VM`, as `fork`
  makes a child: the system copied the server's page tables with the address space
  locked, and every thread of the server that took a page fault or mapped memory in that
  time waited. On the plant's host the call took 5 to 10 ms for a child alone and 12 to
  49 ms when a reload started sixteen decoders three at a time, and the tick thread stood
  for as long (it woke up to 38 ms late; STATUS §1.6v). A child is now made with
  `CLONE_VM` and `CLONE_VFORK` on a stack of its own, as `posix_spawn` makes one: it runs
  in the server's memory until its `execve` (system calls only, on data prepared before;
  every signal blocked until it has given each handled signal its default), the thread
  that made it waits for that, and nothing is copied (0.1 ms in the call without
  namespaces, 3 ms with the six). The sandbox's layers, the process tree and who reaps a
  worker are as before. No tick of the server takes a page fault for a worker any more,
  and none waits for the address space.

  **Decoder workers made ahead [built 2026-12-04]** (`tb_decoder_client::warm`,
  `crate::ready`; STATUS §1.6x). A worker that decodes on an NVIDIA card makes a CUDA
  context of its own (`cuCtxCreate`, inside libav's `av_hwdevice_ctx_create`). For about
  25 ms near the end of that call, which ends 27 to 35 ms before the call returns, the
  card's compute engine is shared with the new context in slices of 1 to 3 ms. A tick of
  the hub that falls in that time ends later than it would have: by up to 11 ms beside
  twelve decoders, by 22 to 24 ms beside 28 (measured with `tb-m2venc ctxtime` beside
  seven plants). No other step of a worker's life holds a tick: not `cuInit`, not the
  decoder's making (`cuvidCreateDecoder`), not the region's opening, not the context's end.
  The time cannot be placed between two ticks from outside: it begins 215 to 245 ms into
  the call, and it is longer than a tick period at 59.94 Hz. So no context is made at the
  moment an input needs a decoder.

  1. *The pool.* The decoder pool keeps `[tuning.decode] ready_workers` workers ready (4;
     0 to 64; 0: none). A ready worker is started, confined (the strict policy, every
     layer reported and checked, as for any worker), configured, has its hardware device
     open, has said `Ready` and has used its device once (the check of 2: a new context's
     first use takes the driver 90 ms, in a part of it that serves one process at a time). It is the same for any input and holds nothing of any. An
     input that needs a worker takes the oldest and has it at once (3.6 ms on CUDA and under 1 ms with VA-API, with the
     check below): an input a reload adds, a decoder whose worker ended (a crash, a kill by the
     watchdog), the circuit breaker's retry. A move between the card and software starts no
     worker and takes none. A worker that has served an input ends with it and is never
     given to another. A decoder takes a worker only when its supervisor says to start
     one, so a worker that fails again and again takes ready workers no faster than it was
     started before, and the circuit breaker ends both.
  2. *Checked when handed out.* A ready worker may have waited for hours. Its exit is
     looked for, and it is asked to do a little work on its device (protocol 6,
     `CardCheck`: 4 KiB of the context's memory allocated, set and freed on CUDA, one
     surface made and destroyed with VA-API; the 4 KiB are kept from the first check, so
     a later one asks nothing of the driver's kernel part). A worker that has ended, does not answer in
     250 ms or says that its device does not answer is discarded, and the next is tried;
     with none left the input starts a worker as it did before there was a pool. The
     pool's thread also looks for the exits of the waiting workers once a second, while
     its refill waits for the rule of 3 as well, takes out those that ended (the gauge
     says what is alive) and replaces them when it may.
  3. *The refill, and its rule.* One thread makes the workers, one at a time. A worker
     opens its device only while **every tick the hub worked at in the last four seconds
     would have ended before its deadline (85 % of its period) had it ended later by
     `min(25 ms, 2 ms + 1 ms for each input that has a decoder)`, with 5 % of the period
     to spare** (`ready::CardGate`). Until then the worker is a confined process that has
     opened nothing. The cost of the rule: with a 59.94 Hz program on the plant the period
     is 16.7 ms and the rule holds only for a few inputs (a tick of 2 ms and nine
     inputs); without one the period is 33.4 ms and it holds up to about twenty inputs.
     On a larger plant the pool is filled at start and is not refilled while the plant is
     on air. The server then says so (`decoder_ready_refill_waiting`, a WARN line every
     30 s), and it never makes a picture late to refill. *At a start the rule has no
     part:* the workers are made before the plant's time base is set
     (`runtime::decoders_ahead`), one for each input the plant starts with and those the
     pool keeps, three at a time. The plant's inputs take theirs as they start, no device
     is opened in the plant's first seconds on air, and the pool is full. A start takes
     about a tenth of a second longer for each worker (on an NVIDIA card).
     *The picture regions' calm* (above, "no picture region is made or freed while a
     decoder worker starts or ends", `memory::card_context_event`) counts the pool's
     workers as it counts the decoders': a refill that opens its device is a worker that
     starts, a ready worker that is discarded (it ended, was unfit or one too many) is a
     worker that ends, and a hand-out is a worker that starts, since its decoder is made
     then (the decoder's thread says so, as for any worker). The pool looks at the
     workers that wait once a second; it does not see the end of a worker in use sooner
     than that worker's decoder does.
  4. *More inputs than ready workers.* A reload that adds more inputs than the pool holds
     gives the ready workers to the first. The others wait for the pool's next worker
     while the pool is making workers (the rule of 3 holds), each taking the next one as
     it is ready, about three a second and 20 s at most; so devices are still opened one
     at a time. While the refill waits for the rule, or cannot make workers, an input
     that finds no ready worker starts one of its own, as before there was a pool (that
     start can make a tick late on an NVIDIA card). None is refused, and each is on its
     fallback chain until its decoder delivers, as any input is.
     Two more rules keep a worker's first calls of the driver (its decoder's making, 26 ms,
     52 at the most) away from the server's own. *The inputs of a reload that adds
     programs take their workers when the hub has taken the programs in* (15 s at most):
     the hub makes an extent for a program that needs one and waits for that call, which
     took 110 and 250 ms where it takes 2 when sixteen workers were handed out in the same
     moment. *Two ready workers are handed out 100 ms apart.*
     `totalblonder --reload --dry-run` and every reload's report say how many ready
     workers there are and how many of the reload's inputs take one. The key changes by a reload, in place:
     with a higher number the pool makes more (under the rule), with a lower one the
     newest go.
  5. *The card's account.* A ready worker holds about 90 MiB of an NVIDIA card (its
     context; no decoder is open: 88 MiB as `nvidia-smi` lists it, 93 MiB of the card's
     free memory; the account counts 96) and nothing of an AMD card. The hub counts that as the server's
     own in the account that admits decoders and regions (`ours`, beside the extents and
     the regions), so it is not measured as the inputs' decoders. When the card is short
     the ready workers go before any input leaves the card: all of them when a session's
     extent finds no room, one a second while an input waits to be let onto the card. One
     is kept again every 30 s once every input is on the card and the card has room for
     two contexts beside what is promised. No holder kind was added to the verified
     ledger: a ready worker is not an input.
  6. *What it is not for.* Inputs that share workers (`inputs_per_worker` above 1: a
     decoder joins a worker that runs, and nothing is opened for it; the number is taken
     as 0). The H.264 encoder workers (`tb-encworker`): they use no card, and their start
     and their end made no tick late (STATUS §1.6v: two restarts beside 28 inputs).
  7. *Settings.* A pool's workers are made from the pool's settings. `[input] decode`, the
     other keys of `[tuning.decode]` and the worker's path need a restart, which makes
     the pool anew; a pool that ends takes its ready workers with it.
  8. *A ready worker does not go stale* (measured, STATUS §1.6x). A worker that had waited
     3,700 s was checked and taken in 3.4 ms on the NVIDIA card (0.8 ms with VA-API on an
     RX 7900 XTX) and decoded every picture of its input on the card, equal to the
     software decode. One that ends while it waits is seen by its pidfd, at the latest
     when it is handed out, and replaced. One whose device does not answer is discarded
     when it is handed out (tested with a fault injected in the worker: no way was found
     to make the driver lose a context without resetting the card). No maximum age is
     set. While it waits a ready worker costs about 90 MiB of an NVIDIA card, about 95
     MiB of host memory (89 MiB its own, 5 MiB its namespace's init), six descriptors of
     the server and no decoder session (its decoder is made with its first packet). It
     does not keep the card from its idle power: 3.6 W with nothing on the card, 12.7 W
     in the ten seconds after three contexts were made, 3.5 W half a minute later with
     the three idle.
  9. *Starts that fail are said [built 2026-12-06]* (`warm::Starts`,
     `DecoderPool::starts_failing`, `ready::ReadyWorkers::health`). On nixark every
     worker ended before its `Hello` for two days (the unit's hardening kept the worker's
     sandbox from mounting its /proc, 264df6e7) while `/healthz` said `ok`. The pool now
     follows every start of a worker: those made ahead (the keeper's and the start's
     fill) and those a decoder that found none ready starts for itself, so it holds with
     `ready_workers = 0`. A start *ends well* when its worker has said `Ready` with the
     confinement required (made ahead: and its device's first check answered); it
     *fails* when the worker cannot be made, ends or is killed before it is ready, or
     lacks a required layer. A worker that ends after it was ready (a crash, a kill by
     the watchdog) is not a failed start, nor is one its decoder stops. **`/healthz` is
     degraded while the last two starts or more failed and none has ended well since,
     or the last failed and nothing tries again (a decoder's fatal failure)**:
     `decoder workers: none could be started since 2026-12-04T21:00:00Z (5 starts
     failed; the last: the worker ended before its Hello); see the log` (the error cut
     at 160 characters). The next start that ends well clears it; the gauge
     `decoder_workers_failing` is 1 meanwhile. One failure is not said: a worker's start
     can fail once for a passing reason (a start-up that took longer than its time on a
     loaded machine), and the next start comes soon, 1 s later from the keeper, 100 ms
     (the first restart's backoff) from a decoder; a start that cannot succeed is said
     that much later. A pool that has started nothing is not degraded. The pool's
     record is the pool's: a pool made anew (settings changed by a restart) starts with
     none.

  *The H.264 programs' pictures [changed 2026-12-03]* (`pictures`). An H.264 program has
  one picture in host memory (the slate is drawn into it, a converted picture is
  downloaded into it, the worker's copy is made from it) and, where live pictures are
  converted on the card, one on the card. Both were parts of the arenas laid out at
  start: one for each H.264 program of the start and `[tuning.gpu] spare_sessions` more
  (1), each of the plant's largest format then. A reload that made more programs H.264,
  or one with a larger picture, was refused. Now:

  - *A program holds a slot*: room for one picture of the largest format the server
    codes (1920×1080, 3.0 MiB in whole pages), the same for every program. So a slot
    serves any format, and a program keeps its slot through every switch of its format.
    It takes the slot when it becomes H.264 (at start, when a reload adds it, when a
    reload switches it from MPEG-2) and gives it back when its H.264 encoder has gone (a
    switch to MPEG-2, the program taken off).
  - *Who holds which slot* is `tb_pool::extents::Pool`, the state machine of the
    encoder's extents, used a second time: a slot has one holder, a program is in one
    slot, and a slot is given back by its holder, once (proven there; its `requires` is
    the pool's own invariant, which `Pool::new` gives and every call keeps). Its
    "extents" are here groups of slots.
  - *Host memory.* The slots lie in the host arena's tail, below the extents' slabs:
    address space for 946 programs on a card (`pictures::SLOTS_CARD`: eleven groups of
    86 at the usual extent; more than a host's cores code), for 64 on the reference
    device. A slot is
    page-locked by the memory thread when a program takes it (`Memory::pin`), and the
    slot is not handed out before the thread has answered: the program's encoder is
    opened at a later tick (an offline run, and the start, wait for the answer). A slot
    nobody has held for 30 s is unlocked and its pages go back to the system.
  - *Device memory*, where pictures are converted on the card: a group's pictures lie in
    one extent of the encoder's (`Encoder::reserve_extent`), taken when the group's
    first slot is taken and given back (`Encoder::release_extent`) when the group has
    held nothing for 30 s, to be another kind's or the driver's. The first H.264 program
    with a live input on a card so costs one extent (256 MiB) where it cost its picture;
    the next 85 cost nothing more.
  - *When there is no memory*: no extent for the group, or every slot held. The program
    waits and says so, and is tried again a second later, as a session that waits for an
    extent is. `spare_sessions` is gone from the configuration.

  Run on bagel (RX 7900 XTX, HIP, 2026-12-03): `tests/reload.rs`
  `h264_programs_join_past_the_pictures_of_the_start` (a plant of three MPEG-2 programs
  of 480 lines: one of them made H.264, and a carrier added with H.264 programs of
  1080i, 720p and 480i, four where there was memory for one and a picture six times the
  plant's; taken back, and made again); `an_h264_program_made_by_reload_shows_its_input`
  (a program fed by an input switched to H.264: its pictures are converted on the card
  into its slot's picture, in the group's extent, and downloaded into the slot; the
  carriers are byte for byte those of the build before the slots); `pictures::tests`.
  **Not run on NVIDIA**, and not with a decoder's region or surface as the conversion's
  source: the tests' inputs are synthetic (pictures in host memory, uploaded and
  converted on the card).

  Run on bagel (RX 7900 XTX, HIP, 2026-12-03). `tb-device-gpu` `tests/plumbing.rs`
  `hip::a_lazy_host_arena_is_locked_by_range`: copies to the card and back are right from
  the head, from a locked range and from a range that is not locked; a host arena of
  1 GiB adds nothing to the process until a range is used; a range of 32 MiB locked,
  written and given back twenty times is in the process while it is locked and not after
  (381 MiB against 348 to 361 MiB of the process), and reads as zeros; HIP refuses a copy that crosses
  the end of a locked range (status 1), which no buffer of the hub does (a batch lies in
  its slab, the head is one range). `tests/reload.rs`
  `programs_join_past_the_extents_of_the_start`: a plant of three 480i programs in
  extents of 64 MiB (two extents in use; it had eight) takes two carriers with five
  1080i and four 720p programs by reload, nine extents; every new program is on air and
  `tb-m2v-verify` clean, and the two carriers that were there are byte for byte those of
  a run without the reload. On the plant's card since 2026-12-04 (STATUS §1.6s): the lazy
  arena's test, the reload tests and a large reload in real time. (Written on 2026-12-03:)
  **Not run on NVIDIA:** `cuMemHostRegister` beside the encoder,
  what a lock of 25 MiB takes there, and whether a copy from a slab whose lock was refused
  holds up a launch.

  *Measured* (bagel, RX 7900 XTX, HIP, 2026-12-02; `tb-m2venc --driver-churn`, `tb-m2venc
  memtime`). Beside twelve 720p sessions coded in real time, a second thread took, cleared
  and freed 256 MiB five times a second: an allocation with its clear took 0.75 to 1.46 ms
  on average over five runs (the first of a thread, which enters the context, 13 to 29 ms;
  worst seen 70 ms), a free 0.6 to 1.35 ms (worst 63 ms), and the ticks' median was the
  same with and without it (2.9 ms); their tails (p99 4 to 18 ms either way on a desktop
  that was doing other things) overlap. A device-to-device copy between extents ran at 365
  to 390 GiB/s (32 MiB in 0.08 ms, 128 MiB in 0.34 ms) and a fill of 256 MiB took 0.33 ms:
  a tick's 64 MiB of moves is under 0.2 ms, and the clearing of a batch laid out in an
  extent on air under half a millisecond. One batch against several, for the cost of
  extents smaller than the line-up's formats would fill: above ("What was not chosen").
  On the plant's card (nixark, RTX 2000 Ada, driver 595, 2026-12-02, `memtime cuda`): a
  device-to-device copy runs at 89 to 96 GiB/s (32 MiB in 0.33 ms, 128 MiB in 1.31 ms), a
  quarter of the AMD card's rate, and a fill of 256 MiB takes 1.27 ms. So there a session
  of 1080 lines moves in about a third of a millisecond, a tick's 64 MiB of moves is at
  most 0.66 ms of a 16.7 ms tick whose work took 10.0 ms on average with the 64-program
  line-up, and the clearing of a batch laid out on air 1.3 ms. `DEFAULT_MOVE_MIB` (a setting,
  `move_mib`, until 2026-12-08) is not derived from the card's rate: it bounds a tick's moves in bytes, and the time is the
  rate's; 64 is right for both cards measured, and a slower card wants it lower. The
  64-program line-up ran 900 s on the plant with extents (22 extents of 256 MiB, slabs of
  24.8 MiB; the server's process 7,804 MiB where it was 8,664 MiB with the pool; no error,
  no late access unit). **Not measured on NVIDIA yet:** the allocation beside the encoder
  (`--driver-churn 256`: `cuMemAlloc` in the context the kernels run in; `ExtentPlan::at_start`
  is the way around it if it holds up a launch), and `moves cuda::`. A move on air says so
  in the log ("sessions moved together on the card").

  *The picture converter [built 2026-12-02]* had 64 MiB and 32 MiB for every program
  with a live input in the base arena (2,112 MiB for 64 programs), for the tap tables and
  intermediate planes of its conversion classes. A class is one conversion (a source size
  and crop into a destination rectangle), shared by every program that makes it, and takes
  about 3 MiB for a source of 1080 lines; what a plant needs is the classes of the
  pictures at hand, a few dozen megabytes, whatever the number of programs. The converter
  now takes one whole extent (`Encoder::reserve_extent`, made before the first tick like
  the first sessions', `Memory::spare_now`): 256 MiB, the unit the card's memory is traded
  in, and the same for two programs as for sixty-four. A converter whose memory is full
  starts over with the classes of the pictures at hand, as it always did
  (`video_card_converter_resets_total`). A converter that could not be made at start
  (2026-12-08) sets `video_card_converter_missing` to 1, and `/healthz` is degraded ("the
  picture converter could not be made at start: no live input's picture is shown"), which
  the web UI's strip shows: until then the log alone said so, while every program showed
  live. Its kernels read and write across segments (a
  source in a decoder's memory, tables in its extent, the destination in a batch's
  extent), which the adapters resolve buffer by buffer. Not built: a converter that takes
  less than an extent, or a second one when the first is full. Run on the AMD card (the
  reload and film tests convert live pictures there).

  *What is built* (this list is kept current).

  - Built: the model with its proofs and tests (`tb-pool`: `extents`, `select`, `budget`,
    `ledger`; nine seeded faults, each rejected by Verus). The adapters' extents (`tb_device::ExtentMap`,
    `Plan::validate_in`, `GpuDevice::set_extents`, `extent_adopt`, `extent_release`,
    `ExtentMaker`; the reference device's). The encoder's (`Encoder::set_extents`, `has_room`,
    the moves in `tick/extents.rs`), with tests that a session's stream is the same with and
    without moves on the model device, frames in host memory and the overlapped upload
    included. The hub's (`memory::Memory` and its thread, with its taking, keeping spare and
    giving back tested on the reference device, `memory::tests`; `video::extent_setup`,
    `reload::Limits` by extents (until 2026-12-03); `[tuning.gpu] extent_mib`, `spare_extents`,
    `extents_at_start`, `move_mib`). The pool of 2026-12-02 is gone (`tb_pool::Class`,
    `tb_m2v_encoder::pool`, `[tuning.gpu] raster_sessions`; `spare_sessions` was the H.264
    pictures' alone). The server's reload and film tests on the AMD card with it: 16 passed (`TB_RELOAD_TEST_GPU=hip`, `TB_FILM_TEST_GPU=hip`, 2026-12-02).
  - Built: the decoders' admission (`admit::Decoders`, driven by the hub once a second;
    `Regions::report`, `allow`; `Governor::set_top`; the state file's `decoders`). Tested as
    a ledger with the plant's numbers, and the governor's part in `placement::tests`. **Not
    run on a card:** regions and the admission are NVIDIA's path (CUDA exports regions; on
    AMD the hub maps the workers' own surfaces and admits nothing), so on the AMD card
    here only "nothing changes there" was run (the reload and film tests). The estimator's
    assumption to check on the plant: that the card's memory in use, less the server's own,
    less what was in use before any decoder started, is the decoders'.
  - Open in the decoders' ledger (2026-12-02), each known and not decided. (a) An input
    that was let on and whose decoder has been on the card holds no promise any more; when
    the placement governor moves it to software and later back, its decoder takes its
    memory again without one, and in between those bytes may have been granted to an input
    that waited or to an extent. The floor is what covers it. A promise made again when the
    input is seen off the card would keep the account, and would keep a waiting input off
    for one that may not come back. (b) An input that is let on and never comes onto the
    card (no signal, or a stream the card's decoder does not take) holds its promise for
    the run: the bytes stay reserved, until memory is short and it gives them, in the order
    of importance. (c) Within a run an estimate does not fall; a measurement made too high
    by another process's memory lasts until the next start. (d) `lemma_source_again` and
    `lemma_one_place` are lemmas of `extents` that no step's contract uses: the first is
    the step of an induction over moves that only the test runs.
  - Built 2026-12-04: a picture region made, moved and given back on air, of a size of
    its own per input ("Picture regions on air", above).
  - Not built: the measurement per worker process (the driver's per-process figures: NVML),
    which would tell kinds apart when several are on the card at once.
  - Built: the moves against the real kernels (`tb-engine` test `moves`): seven sessions,
    interlaced with field prediction, B pictures and the temporal candidate, one of them
    moved, every session's bytes equal to the run without the move; on the reference adapter
    in every test run, and on the AMD card with the move at eight places of the GOP. Eight
    seeded faults of the move (a frame of the ring, either reference picture, their chroma,
    their reduced copies, the motion, the frame waiting in host memory, the frames' ticks)
    each fail a test: seven change the bytes on the card, the eighth the ticks on the model
    device (`a_moved_session_s_frames_keep_their_ticks`).
  - Built: the overload governor's selections checked by the proven rule (`overload::sound`).
  - Built: decoders leave the card for an extent (`admit::Decoders::evict`, from the hub
    when `Memory::starved`: a session waits for an extent and the driver or the account
    refused it). What must come free and what each gives: "Who gives", above; the inputs
    of the least important programs leave first, and the selection is carried out
    only if `tb_pool::select::sound` passes it (objective 6: nobody leaves while less
    important ones together could have covered the need). One that leaves gives up the
    promise it still holds: the ledger settles it there (until 2026-12-02 it stayed, was
    written over when the input was let on again, and the budget counted it for the life
    of the process; test `a_promise_is_not_lost_when_its_holder_leaves_and_comes_back`).
    Their threads are told
    (`Regions::allow(i, false)`), the placement governor has them in software at once
    (`set_top`), and while the extent is waited for nobody is let on (`set_hold`); they
    come back when the card has room. One let on again before its thread has reported
    that it left is no longer leaving: the word is taken back and its decoder stays where
    it is (until 2026-12-02 it stayed marked as leaving for good, could not be told to
    leave again, and every later eviction counted its decoder as memory about to come
    free; test `one_told_to_leave_and_let_on_again_can_leave_again`). Tested as a ledger
    (`decoders_leave_the_card_for_an_extent`); not run on a card (above). **Not built:** a
    program of lower importance stepping down to make room (when no decoder is left on the
    card to give, the session still waits, and the log says so); the picture regions of
    decoders that left stay exported.
  - Not proven or modeled, and why. That the overload governor's selection is the one
    of least picture lost: `choose` is a knapsack over floating thresholds and sorted
    vectors, and what must hold of its result whatever it finds is the checked rule. The
    placement governor's liveness (no place an input cannot leave; an input that keeps up
    goes back up): the governor is a clocked machine over `Instant`s, running means and
    doubling holds (`placement.rs`), and a model of it small enough to prove would be
    another machine than the one that runs; it stays with `placement::tests` (an input at
    key frames goes back up; one always late in software is tried at its doubling hold; one
    the card has memory for again goes up, `set_top`).
  - Device loss: an encoder with extents is not restored in place
    (`Encoder::device_restored` leaves it lost: the new adapter has none of the extents its
    batches lie in, `GpuDevice::restore` forgets them). The hub ends when its device is
    lost and the process starts anew, so the state "restored, with batches in extents that
    are not there" cannot be reached (`an_encoder_with_extents_stays_lost`).
  - Not run: anything on NVIDIA; the plant.

- **Audio tracks [built 2026-12-01]** (`audio`: a track added or taken off, a track's codec,
  layout, rate, language and `input_track`; class *track*). Tracks are matched by PID (a
  track's PID is its place: `base + 4 + k`). Each track that changes is a step
  (`reload::plan::audio_steps`): added, coded anew, or taken off. The steps go on air one at
  a time, at least 4 frames (128 ms) apart, in an order in which every state on the way
  passes the lineup's rules (`tb_psip::lineup::Carrier::new`: one primary track, a complete
  main track, an AC-3 complete main track on an ordinary 0x02 service, so that rule holds at
  every instant, not only before and after) and needs no more audio rate than the old or
  the new tracks (the steps that lower the rate first, then each other order; none fits:
  refused). The reload holds the program's tracks as on air in the tables
  (`on_air::CarrierTables::hold_audio`, `tb_psip::build::OnAir::audio_entries`: the PMT and
  the CVCT describe them, the EIT the lineup's); the audio thread makes each step at a frame
  (`audio::AudioChange`): the new track is made then (its encoders, its loudness state, its
  silent frames, its own PMT switch if it is an auto E-AC-3 track), and
  `CarrierTables::switch_track` stamps the PMT with the MGT and CVCT of the same tracks (the
  CVCT's service location descriptor lists every elementary PID, A/65 §6.9.5; a
  parameterized service's component list its codecs) under the tables' lock. A new track's
  stream is added to the mux with the PMT tied to its first frame, which the mux sends only
  once that frame may start (`tb_mux::Mux::add_audio`); a recoded track's PMT is tied to its
  first new frame on the same PID, which carries the mux's new buffer and lead
  (`AudioAu::reconfig`); a removed track takes no more frames, and its PMT goes once its last
  frame has gone whole, then the stream is gone (`Mux::end_audio`; its continuity counter
  is kept for the PID). A removed PID is not given to a new track for `reload::PID_GUARD_S`
  (5 s) after the reload that took it off, once that change is done: by then its PMT
  without the PID has been repeated more than a dozen times and the old stream's last frame
  has been presented, so no receiver joins the old stream to the new. **Rate**: with the
  statmux every track is in the carrier's flexible budget (`audio::CarrierFlex`; a fixed
  track holds its rate, and a track that may pass its input its ceiling, so the pool is
  unchanged without a reload), so a step that needs more rate waits until the statmux has lowered video and
  granted it, and one that needs less gives its rate back once its frames at the old rate
  have left the mux and `FLEX_RELEASE` (1 s) has passed (§8.5). A track taken off is
  forgotten by the budget once it holds nothing (its ceiling stays in the pool's base), so
  the budget holds the tracks on air and those giving their rate back (`video` test
  `tracks_added_and_taken_off_do_not_accumulate`: 50 rounds, one entry). The carrier's budget is
  checked for the new file by the load, as at start. **Routes**: a new track's routes from
  the program's inputs are added when the reload is applied (`live::AudioWiring`; its queue
  fills while it waits for its frame) and the old track's retired with it; the decoder
  thread announces the streams again. **Series**: a track's metric series are added and
  retired with it (`control::SeriesGroup`). A program that passes anything through (its gates
  and queues are made with its tracks) changes its tracks in three steps, below
  ("Passthrough"). A change while the program's last one is
  still on its way, and a new track on a PID inside its guard time, wait until they may go
  (2026-12-03, "A reload in several steps"; refused before). (Video and audio of one program in one reload were refused until
  2026-12-01; each step now holds its carrier's table slot, below.)
- **Inputs [built 2026-12-01]** (class *input*): `[[input.*]]` added, removed or changed (any
  key but `[input] decode`), and a program's `live_input` and `standby_input`,
  through the input set (§9.6): runners started and stopped, programs attached to running
  inputs and detached, each program whose input changed down its fallback chain and back up
  on the new input (§9.5). A network input may feed several programs, also by reload
  (attached without disturbing the programs it feeds: offline, their every packet is the
  same). Programs a change does not touch are not touched. **`[input] clock`** (2026-12-01;
  a restart before): a program's mapper session follows or locks to the producer's clock
  from its start (`MapperConfig::lock`, §5.3), so a change starts every runner again with
  sessions of the new kind (`InputSet::apply`, `inputs::LOCK_PERIOD`), and every program
  with an input goes down its fallback chain and back up, as for a new input. Programs
  without an input are not touched (offline: their carrier byte-identical,
  `tests/reload.rs` `the_input_clock_changes_through_the_fallback_chain`).
- **Passthrough: opting in and out, and the gates' settings [built 2026-12-01]** (class
  *gates*): `passthrough` on a program's video and on each track (and at the levels it is
  inherited from), `video.vbv_delay`, a track's `trusted_dialnorm` and `[tuning.passthrough]`.
  A program whose passthrough changes has it **made anew**, always on new queues
  (`reload::Reloader::pass_programs`; with a change of `[tuning.passthrough]`, every program
  that opts anything in before or after). What is made before anything is applied
  (`reload::ProgramFactory::pass`, the runtime's `pass_parts`): the gates' setup for what the
  program now opts in, the hub's end of its video's queue, each track's end, its link on the
  state board and its metric series (not yet registered). Then:
  1. *The input set* (`inputs::InputSet::set_pass`) takes the new setup; its generation is in
     the runner's key, so the program's live runner is started again with it, and with the
     decoder's hold of what it now opts in (`pass::decoder_hold`, or `live::HOLD`). The new
     runner waits until the old one's threads have ended (§9.6). The old runner ends the
     input's session through its gates first: a passing stream leaves passthrough through its
     normal switch (§9.4 "Switching"), which releases its statmux claim with the
     lower-before-raise order of every switch out of passthrough (`Controller::set_elastic`
     once the passed stream's last access unit has left the mux, §8.5). The old queues'
     senders go with the old threads.
  2. *The timeline moves through the fallback chain.* The program's live role is marked
     rewired (§9.5): it goes down its chain as from a failed input (its picture held for
     `hold`, then the standby input or the slate at the next GOP) and comes back up on the
     new runner's session once it has delivered for `promote_after`. That session's map puts
     the program `latency` behind its input when it opts anything in, and `Δ + J` behind
     when it opts nothing in (with the defaults 2.85 s and 2.1 s: opting in moves the
     program 0.75 s later, opting out 0.75 s earlier). The jump is inside the fallback: no
     picture is shown twice and no hole is on air (the slate or the standby input covers
     it). A file input is read from its start again (one reader per program).
  3. *The hub* (`video::HubReload::pass`) takes the new end at once where the program had
     none, else once the old one is idle: its sender dropped, everything it sent carried out
     and the program back on its encoder (`HubSession::pass_next`). A reload's encoder switch
     of the program waits for that. An MPEG-2 program whose video opts in or out switches its
     encoder (`ProgramChange::video`): its session keeps `VIDEO_DRY_MARGIN` free while its
     video may pass (`video::session_config`). Where a passed MPEG-2 stream's coded
     vbv_delay may come (`vbv_delay = "accept"`), the PMT carries an STD_descriptor
     (leak_valid_flag 1): opting in or out, or `vbv_delay`, changes the PMT's video entry,
     which changes at the new stream's first access unit (as a codec change, below). An
     H.264 program's encoder is not switched (its buffer plan is the same).
  4. *The audio thread* (`audio::AudioPass`, `Track::set_pass`): every track is in the
     flexible budget, a track that may pass holding its ceiling (what its input sends is
     known only once verified). A track that opts in wants its ceiling from now (an auto
     track keeps its mode until it is granted) and takes its new syncframes once the
     statmux has granted it (lower before raise: video is lowered first); one that opts out
     goes on with its old syncframes, holding its ceiling, until their gate has left
     passthrough and gone (`PassFrames::idle`), and its modes take their rate from then
     (given back after `FLEX_RELEASE`).
  5. *The book* (`pass::PassBook::put`): the program's old link leaves the state board and
     its old series are retired, the new ones are registered. A program taken off takes
     its own away (`PassBook::forget`, with its other series). So a program has one link
     and one set of passthrough series however often it opts in and out.
  The program passes again once the new gates have seen `settle_ms` of compliant input with
  its live input on air (`PT-SOURCE` until then), and a track with the default dialnorm
  policy once its loudness is measured (at least 3 minutes of gated sound, §9.4). The
  statmux's worst case (every program that may pass funded at its `max_kbps`, the others
  at their `min_kbps`) is checked for the new file by the load, as at start: a file that
  fails it is *invalid*, with the arithmetic (`tb_statmux::check_worst_case`). Still
  refused: a change of a passing program's experiment block. A change while the program's
  last change of tracks is on its way waits for it (2026-12-03).
  **A passing program's video and tracks [built 2026-12-03]** (its format, ceiling, codec
  and other video settings while its video passes before or after; its tracks while
  anything of it passes: `reload::plan::passing_change`). Refused before, with "turn its
  passthrough off in one reload and make the change in the next". The gates are made for
  the program's format and its tracks, and the plan still refuses the change in one step.
  One reload makes it in three (`reload::stage`), each a change described above:
  1. The running file with the program's passthrough off (its video, each track, the
     program: `stage::pass_off`). Its passthrough is made anew with nothing opted in: a
     passing stream leaves through its switch, the program goes down its fallback chain
     and comes back transcoded.
  2. The new file with the program's passthrough off: the video's switch and the tracks'
     steps, on a program that transcodes. This step waits until the hub has taken the first
     step's end of passthrough and made its switch (`HubProgress`), and until every track
     has left its old syncframes (`audio::AudioPass::busy`).
  3. The new file: the program opts in again, its gates made for the new format and
     tracks. This step waits for the hub's switch and for the tracks' steps of step 2.
  A step is left out when the program does not opt in before (no step 1) or after (no step
  3). **What a viewer sees**: what the three reloads showed. At step 1 a freeze of about a
  second, then the standby input or the slate, then the input transcoded; inside or just
  after it the encoder's switch of step 2 (a short freeze) and each track's step (a click on
  that track); at step 3 down the chain and back up once more, 0.75 s later, and the
  program passes again after `settle_ms`. **Not the minimum.** One trip down the chain
  would do if the gates for the new format were made while the old ones leave. That is one
  step in which the hub holds a passthrough end for a format its encoder has not switched
  to yet. It is not built: passthrough cannot be exercised offline (synthetic inputs have
  no gates), and the three steps use only paths that the real-time storms have run.
- **Programs added, taken off and moved [built 2026-12-01]** (class *member*:
  `carrier[].program`, `carrier[].program[]`, its `id` and `number`). Programs are matched by
  their `ProgramId` (`ids::carry`: a program keeps its id while it stays on its carrier at its
  number); one the new file lacks is taken off, one it adds is added, and a program moved to
  another carrier or number is one taken off and one added, its service (channel,
  `source_id`, guide) the same (`reload::plan::Member`). What is made before anything is
  applied (`reload::ProgramFactory`, the runtime's): the new program's ends of its inputs,
  its hub session (its pictures from its input's ends, or its slate), its tracks' feeds and
  plans, its wiring and series. Then: the tables hold the new program out of every build
  until it is announced and the program taken off in every build until it is retired
  (`on_air::CarrierTables::hold_add`, `hold_remove`); the input set attaches the new
  program's ends and detaches the old one's; the audio thread makes the new tracks once
  their flexible rate is granted (`audio::AudioJoin`), holding back their frames (coded, not
  sent) until the program is announced (`CarrierTables::held_out`; until 2026-12-01 the mux
  refused them, 2 to 38 a carrier in the membership tests), and ends the old ones, the mux told of
  each end (`AudioLeave`, `tb_mux::Mux::audio_done`); the hub takes both (`video::Join`,
  `HubReload::remove`). The hub makes one change at a time, when no switch is in progress,
  every program taken off before any added (a new program on its carrier then finds its
  budget free). **Taken off**: the hub takes the carrier's table slot (below), closes the
  encoder (its last GOP whole, its end code), delivers its last access units, ends the
  stream (`CarrierMsg::VideoEnd`: no repeat after it, the PID kept from running dry to the
  last picture), removes it from the statmux with its last DTS as the release time
  (`Controller::remove_program`: the share returns to the pool once its last access unit has
  left the mux), and retires it (`CarrierTables::retire`: the PAT without it and the tables
  that change, stamped under the lock, `Mux::remove_program`). The mux sends them once
  every byte of the program's streams has gone (the audio's end, or 1 s), keeps the PCR
  until the PAT has gone whole, then drops the program and its PMT and keeps its PIDs'
  continuity counters; then the hub releases the encoder, gives back its H.264 pictures,
  and retires its series (`HubSession::on_gone`). **Added**: with the statmux the hub adds
  it to its carrier's controller (`Controller::add_program`) after the carrier's overhead
  counts it (the pool shrinks first): its floor is funded as an inelastic need is, the others
  lowered first, so `Σ mux rates ≤ pool` holds throughout (`tb-statmux` property test
  `the_pool_holds_across_random_membership_changes`). Once its floor is granted and the table
  thread has built with it, the hub takes the carrier's slot, opens its session (a slot
  of an extent of its kind, or for an H.264 program a picture slot; a program that finds
  no memory for either waits and is tried again a second later, and says so),
  and with its first access unit, a key frame, announces it (`CarrierTables::announce`, the
  mux's `add_program`): the PAT, its PMT and the tables that change are valid before its
  first packet. A program added that passes its input has its passthrough made with its
  ends (`runtime::pass_parts`), its tracks that may pass joining the flexible budget at
  their ceiling; one taken off that passes leaves passthrough through its gates' end first
  (its runner stops, §9.6), and the hub takes it off only once it is back on its encoder
  (2026-12-01; refused before). **The PID guard** (§7.1): a program's number on a carrier is
  not given to another program within `PID_GUARD_S` of the reload that took the program
  there off. The server waits the guard out (2026-12-03; refused before). A program
  replaced by another service at its number in one file is two steps: the first file lacks
  the new program (`reload::stage`), and the new program joins when the old one's PIDs have
  rested.
  **What a viewer sees** (GUIDE §15): a new channel appears in the tables at once but most
  TVs list it after a scan; one taken off shows its last picture, then nothing; a moved one
  is lost where it was and found where it goes by a TV that re-reads the tables there.
- **One table change in flight per carrier [built 2026-12-01]**. A video entry's switch,
  an audio track's step and a program announced or retired each stamp the MGT and the CVCT
  (a membership change the PAT too) and wait in the mux for their frame. Two in flight could
  air in another order than stamped (a version going back). So each takes the carrier's slot
  (`on_air::CarrierTables::reserve`), held from the stamp until the mux reports the change in
  effect (`tb_mux::Mux::tag_last`, `take_done`; the carrier thread's
  `CarrierTables::ack`); a change that finds it taken waits (the audio thread tries again at
  its next frame and makes a stepped track only once it holds the slot; the hub starts no new
  stream). So a program's video and its audio tracks may change in one reload (refused until
  then): the steps go one after the other.
- **Carriers added and taken off [built 2026-12-01]** (class *carrier*: `carrier`,
  `carrier[]`; matched by id). The plan (`reload::plan::plan`): a carrier the new file adds
  is in `Plan::carriers_added` and each of its programs in `added`; one it lacks is in
  `carriers_removed` and each of its programs in `removed`. What is made before anything is applied
  (`reload::CarrierFactory`, the runtime's): the carrier's mux with no program, its queue and
  tables (`on_air::CarrierTables` with no program; its versions from the state file by tsid),
  its socket (timed by the kernel as at start), its place on its interface's pacer, or a
  pacer of its own where the interface has none (`tb_output::pacer::group`, `Joiner`; a pacer
  that sends ahead of time gives an untimed carrier back, so the reload fails with nothing
  applied rather than send early), its self-check, and its mux thread, waiting for its
  start. Dropped unstarted, nothing of it remains. Applied: the carrier starts (its stream
  begins 100 ms later with nulls and its tables: its start preamble, §5.6), the programs'
  factory, the audio thread's targets and the
  tables learn its link (`reload::CarrierLink`), its programs are held out of its tables
  and join it as programs added, the table thread takes its target
  (`tables::TableJoins`), and with the statmux the hub makes its controller with no program
  (`video::sm_carrier`; its pool is its video pool with its tracks' ceilings, since each
  track joins the flexible budget with none) and its series. **Taken off**: its programs are
  taken off as programs are; its lineup in the tables becomes empty (the programs held in
  until each is retired); the carrier is told to end (`CarrierMsg::End`). It ends once it
  has no program and its tables have no change waiting (`CarrierState::finished`,
  `on_air::CarrierTables::settled`), after `CarrierState::TAIL` (0.5 s) more of its tables
  (the PAT with no program among them): the mux thread finishes its feeder
  (`pacer::Feeder::finish`), the pacer sends what was queued at its times and then takes the
  carrier out and closes its socket (no null datagram after the end), its series are
  retired, the table thread drops its target when its queue is closed, and the hub drops
  its statmux controller once none of its programs is left. Its table versions stay in the
  state file (`StateFile::save` keeps every tsid's), so a carrier that comes back goes on
  from them. A carrier with the id, tsid or destination of one still ending is added once
  that one has ended: the server waits (2026-12-03; refused before). **The modulator** (`Plan::modulator`): the supervisor's desired state
  follows (its slot filled or emptied, the programs Stream Info should list, the RF plan's
  `carriers_on`, which the load derives from the carriers), as does
  `[modulator.program_table]`, whose settings the supervisor's thread takes in place
  (§10.4). Any other change of `[modulator]` or `[modulator_plan]` starts the supervisor again ("Beside the
  signal path", below). The supervisor keeps every guard of §10.2: after `confirm_polls`
  polls of drift, within the write limits, nothing while paused.
  `--reload --dry-run` lists the exact writes first (`reload::modulator_lines`). **What the
  box sees when a carrier's input goes away**: its stream's last packets (the programs'
  ends, then the PAT with no program for half a second), then nothing, as at a stop of the
  server. Its slot is then empty in the desired state, as every slot no carrier is sent to
  is (§10.1.1): the supervisor clears it on the box, and turns its RF carrier off with the RF
  plan's `carriers_on` unless the file sets `carriers_on` itself (changed 2026-12-06: the
  slot was left as the box held it unless listed in `clear_slots`, and the RF plan written
  only with `write_rf_plan`). **Stays restart-only**:
  `[output]`'s interfaces and pacing (every pacer and socket of an interface is made with
  them). Evidence: STATUS §1.6.
- **A running carrier made anew [built 2026-12-03]** (class *carrier*: a carrier's
  `destination` and `tsid`; `[tuning.output]` `carrier_rate_bps`,
  `pcr_interval_ms` and `null_floor_share`). Refused before, with "take the carrier off and
  add it in two reloads". A carrier's socket, its place on a pacer, its mux's clock and rate
  and its tables' transport stream id are made with it, and the plan still refuses to
  change them on a running carrier. The obstacle to one transaction was that everything of
  a carrier is keyed by its `CarrierId`, and the carrier taken off lives until its programs
  have ended and its last tables have gone: both at once would be two carriers with one id
  (and, for a rate change, two streams to one address). So the two are never at once. One
  reload makes two steps (`reload::stage`):
  1. The new file without the carrier: it is taken off as any carrier is (its programs end
     cleanly, its PAT with no program for half a second, its stream stops).
  2. The new file: the carrier is added as any carrier is. This step waits until the old
     stream has ended (its end flag), until the hub has let its programs go, and until its
     programs' PIDs have rested (`PID_GUARD_S` from the reload: the guard is kept, since
     with a new tsid alone the stream is on the same RF channel).
  A carrier the new file adds with the tsid or the destination of one that goes, or of one
  made anew, is held back with it (before, two such carriers could be on air together for
  a moment). **The PCR interval and the null floor** are every carrier's (`Plant::output`),
  and the hub and the programs' factory count transport rates with the interval. So every
  carrier is made anew: step 1 is the new file with no carrier and with the old interval
  and floor; step 2 changes them while no carrier runs (`Plan::output`: the hub's statmux
  and step machinery and the factory take the interval) and adds every carrier. The step
  waits until every carrier taken off has ended. **The carrier rate** is each carrier's
  own (`CarrierPlan::rate`), so with `carrier_rate_bps` every carrier is made anew too, and
  a carrier the file adds besides starts in step 1 at the new rate. **The modulator**: the
  supervisor is given the last step's desired state only, so the slot is never seen
  unmanaged in between; a new `destination` is a new URL for the slot, written as
  `--reload --dry-run` says. **What a viewer sees**: what the two reloads showed,
  without the operator's time between them. Every channel of the carrier ends with its
  last picture; the stream stops; 5 s after the reload the new stream starts and its
  channels join it, each with its first picture (offline, a 480i program: no video packet
  for 4.1 s). A TV must tune again, and after a new
  tsid or on a new RF place it needs a scan. The other carriers are not touched (offline:
  byte-identical), except for the PCR interval, the null floor and the carrier rate, where
  every carrier leaves and comes back: that is all channels off for those seconds, with the
  inputs, the decoders and the GPU kept, where a restart takes them down too. **Not the
  minimum for `destination`**: the stream itself need not change,
  only where it is sent, and a socket swapped under a running mux would lose nothing in
  the stream. It is not built: the carrier's place on its interface's pacer and its timed
  socket are made with the carrier (`tb_output::pacer`), and the modulator takes a new
  input for the new address in any case.
  **The ports its inputs hold** (fixed 2026-12-08). Each step is checked against the host
  as a reload is (`check::environment_while_running`), and a step's own plan may hold fewer
  ports than the server does: step 1 takes the carrier off, and with it the programs of an
  input it alone uses, so that input's port is free in step 1's plan while the server's
  socket still has it (it closes as the input ends, after step 2 may be studied). Step 2 is
  checked with the ports of the plan that ran when the reload was asked for (`Flight::began`)
  and of the plan that runs now as the server's own. Until then a carrier with a network input
  was never made anew: step 2 found its port "in use", and the report gave the file's own
  refusal ("carriers are changed only at start") in place of the step's; a refusal in steps
  now gives each step's reason, then the file's as "in one step: …"
  (`check::tests::a_step_keeps_the_ports_the_server_holds_now`; on bagel, a `tsid` change of a
  carrier whose program's live input is UDP: planned and applied in two steps).
- **Beside the signal path [built 2026-12-03]** (class *beside*, `reload::beside`,
  `crate::beside`). Some parts of the server carry none of a carrier's bits. A reload
  replaces such a part whole, and no carrier may notice. The rule for each: the new part
  is made while the old one serves (`Beside::prepare`: the one step that can fail, and then
  the reload is *failed* with nothing changed); it is put in use by a swap that cannot fail
  (`Commit`), after the rest of the reload is applied; the old part is ended beside the
  server. Both steps run on the main thread. No thread that keeps the stream's time (the
  video hub's tick, the muxes, the pacers, the audio thread) takes a lock or waits for
  either.
  - *Telemetry* (`[telemetry]`, `[tuning.telemetry]`: the endpoints, on and off, the level,
    the intervals, the resource, the headers). The process has one tracing subscriber,
    installed once (`tb_telemetry::init`); it cannot be replaced, and it is not. Its layer
    reads where records go (the sink and the level) through one lock-free load per event
    (`tb_telemetry::layer::WideLayer`, `arc_swap`). A reload builds the new OpenTelemetry
    exporters beside the old ones (`Telemetry::prepare`; no network is used), swaps the
    pointer (`Telemetry::replace`), registers every series on the new meter, and sets the
    summaries' interval, which their thread reads. The old exporters go to a thread of their
    own (`telemetry-retire`), which flushes what they had queued to the old endpoint and
    stops them. The reload's answer does not wait for that flush, and neither does any
    thread that logs. A record made at the moment of the swap goes to the old or the new
    exporters; the old ones are kept 100 ms before their flush for it. The reload's own
    `config.reload` event goes to the new ones. When the level changes, `tracing` is told
    to ask each call site again (`rebuild_interest_cache`): a call site keeps its interest
    in an atomic, so an event at a call site that has run before waits for nothing. Cost
    of the load: STATUS §1.6t.
  - *The control API* (`[control]`: `bind`, `enabled`; `control::Api`). The new address is
    bound and served first (`Api::prepare`): for a moment both addresses answer. Then the
    old listener is retired (`http::Listener::retire`): it closes its socket at once, and
    each of its connections finishes the request it has and closes (a viewer's stream on
    it ends). A reload asked through the API is such a request, so the reload that moves
    the API is answered on the connection it came on. An address that
    cannot be bound is found by the host checks (*invalid*) or, if it was taken since, by
    the bind (*failed*); nothing is applied and the old listener serves on. One limit: the
    new address is bound while the old one is, so another address on the port in use
    (`0.0.0.0:8090` for `127.0.0.1:8090`) is not free. Move to another port, or restart.
    Turned off, nothing listens; `--reload` (the reload socket) and `SIGHUP` still reload,
    and can turn it on again. The web UI's directory and the token (`ui_dir`,
    `token_file`; `control::Doors`) change in place, on the listener that serves: the new
    token file is read, or the token made there, at the first step (a file that holds no
    token fails the reload); the swap puts both in use, and from then the old token is
    refused. A file that names no token file keeps the token that runs.
    (`control::tests::a_reload_changes_the_ui_and_the_token_in_place`, made 2026-12-08;
    restart-only until then.)
  - *The state file* (`[state] file`; `tables::StateSlot`). No user of the file keeps its
    path: the table thread, the video hub's memory thread, the kernel timing and the
    reload ask the slot for the file when they write, and hold the slot's lock while they
    do. The move has two steps. First the new file is checked as a start checks it (none
    of the running source ids is another service's there), takes in everything the old
    file holds, member by member (`StateFile::adopt`: the versions of each transport
    stream, each source id, the card's measurements), and records the running source ids.
    What the new file already held and the old one does not is kept. A source id that the
    two files give to different services is refused. This step shows that the new file
    can be written; on an error nothing has changed, and a file the step made is removed.
    (It is the last thing a reload makes: only the video hub's thread being gone can fail
    the reload after it, and then a file that was already there keeps what the step wrote.)
    Then, under the slot's lock, the old file's content is taken in once more (a save
    between the steps) and the slot names the new file. No write goes to the old file
    after that, and the table thread saves every version it holds to the new file at once
    (within 50 ms). The old file is left as it is. The source ids of programs the same
    reload adds are recorded in the new file once the reload is applied. A plant that had
    no state file gets one the same way (every version on air is saved at once); one
    that names none any more keeps nothing from then on (`state_persisted 0`). The hub's
    tick thread takes no lock for this: it hands its write to the memory thread as before.
  - *The modulator's supervisor* (`[modulator]`, `[modulator_plan]`, `[tuning.modulator]`: `url`,
    `credentials_file`, `level_dbmv`, the RF modules, `status_interval_s`, `enabled`; class
    *modulator*; `device::Supervision`). The
    supervisor is beside the signal path: it reads the box's pages and posts two forms. A change of these settings replaces it whole. First the new one is
    made as a start makes it (`runtime::supervisor_job`, the one function of both: the
    credentials file read, the Administrator's account required, the address resolved; nothing is sent). Then its thread, which runs for the life of
    the server, ends the running supervisor between two requests (its session logged out
    of the old address) and starts the new one. With the modulator turned off the thread
    waits, and the supervisor's series leave the registry.
    **The rule: a reload makes no write to the box that a restart with the same file
    would not make.** It holds by construction: the new supervisor is the supervisor of
    a start (`device::run` with a new `tb_eqam::controller::Controller`). It has read
    nothing and confirmed no drift, so every guard of §10.2 stands before any write as
    at a start: it writes the box back to the file, all of it, after `confirm_polls` polls
    have shown the drift, within the write limits, and nothing while paused.
    The write limits count from the new supervisor's start, as they do at a restart.
    `--reload --dry-run` lists the writes first (`reload::beside::supervisor_lines`):
    since the new supervisor compares the box with everything the file asks of it, the
    lines name every slot of a carrier, the slots cleared and the RF plan, not a
    difference from the running plan; what the box already holds is not
    written. `--check --device` reads the box and gives the values. A change of the RF
    modules that changes a carrier's rate is still refused (the carrier's rate needs a
    restart). A pause asked through the API (`POST /api/modulator/pause`) holds for the
    new supervisor too.
  - **In a reload of several steps** ("A reload in several steps", above). The promise is
    the same: a part that cannot be made fails the reload before its first step is
    applied. The rules that keep it:
    - *Every step's file says of telemetry, the control API and the state file what the
      new file says* (`reload::stage::beside_as`: the first file is the running one with
      something turned off, and these sections are put in it as the new file has them; the
      second is the new file already). So they are in the first step's plan and in no
      other: they are replaced once, at step 1, and never flip back. Step 1 makes them
      before anything of it is applied, and puts them in use when it is. An address that
      cannot be bound or a state file that cannot be written is found by every step's
      checks when the reload is planned (*invalid*), or at step 1 (*failed*, "nothing was
      applied"). None of these sections bears on any other part of a plan, so each file is
      as legal with the new ones as with the old. A change of them alone makes no step.
    - *The state file moves at step 1, the steps after it write to the new one.* The
      source ids a later step claims, the versions each step steps and the versions of a
      carrier that comes back are saved there; the old file takes no write after step 1.
      `config_generation` steps once per step applied, as for any reload of several steps.
    - *The supervisor is the last step's, started at the last step, once.* `[modulator]`
      bears on the carriers (their slots, their rates), so each step's file keeps its own,
      and the steps' plans are not what the supervisor follows: the reload keeps the plan
      the running supervisor was made from (`Reloader::device_running`). When that
      supervisor cannot take the last step's plan in place (`plan::supervisor_differs`),
      the last step's supervisor is made before step 1 is applied (its credentials read,
      its address resolved: a failure there is *failed* with nothing applied) and started
      when the last step is applied. Until then the old supervisor runs on with the
      settings and the desired state it had, and is given nothing of the steps' plans: a
      desired state of a step's file never reaches a supervisor made for another file. So
      it agrees with "the last step's desired state only" (above), and the
      rule stands: the only supervisor that may write for the new file is the one a restart
      with that file would start, with that file's whole desired state. Between step 1 and
      the last step `GET /api/config` shows the modulator's new settings while the old
      supervisor still runs.
    - *A reload that stops on its way* (a step failed, or waited too long): the steps
      applied stay; telemetry, the control API and the state file are the new file's
      (step 1 is applied) and the running plan says so. The supervisor made for the last
      step is dropped unstarted and the old one runs on; the report says so. The next
      reload compares its last step with the supervisor that runs, not with the running
      plan, and replaces it then, also when its file gives the running plan (such a reload
      is *applied*, not *unchanged*).
    - *A second reload while one is in flight* is planned from the plan that runs, which
      has what step 1 of the first put in use. Its own changes beside the signal path are
      made and put in use at its first step, which may wait for what the first left
      undone. The supervisor the first reload made is dropped unstarted (nobody spoke to
      its box); the second's last step starts its own.
    - *`--reload` across a move of the control API*: it asks and follows through the
      reload socket, which does not move. Asked over the control address the file names
      (no socket), it follows at that address, which is the new one from step 1 on.
    Shown on a running server: `tests/reload_beside.rs`
    `a_reload_in_steps_carries_what_is_beside` (STATUS §1.6t).
- Refused, needing a restart: the output's time base and its interfaces' sockets
  (`output`, pacing, interfaces), the GPU, the decoder pool,
  turning the statmux on or off, `[input]
  decode` (the first HLS input of a plant with no schedule file until 2026-12-08). (An experiment is not configuration:
  its own file, `--experiment`, is read again at each reload and applied at once, but for a
  passing program's passthrough block; GUIDE §13.)
- **Restart-only keys removed (2026-12-08).** Internal constants now, the keys gone (the
  loader refuses them as unknown): `[tuning.output] packets_per_datagram` (7),
  `mux_lead_ms` (20), `start_preamble_ms` (200), `pacing` (the kernel where the interface
  has fq, else the pacer thread); `[tuning.gpu] motion_neighbors` (the encoder's default,
  1), `time_at_start` (on), `spare_extents` (1), `extents_at_start` (0), `move_mib` (64);
  `[tuning.decode] keep_decoded_on_gpu` (on); `[tuning.guide] gps_leap_seconds` (18: none
  announced since 2017, and none after 2035, CGPM 2022 Resolution 4). Nothing set them but
  their tests. Changed by a reload since that day: `[guide] daylight_saving` (class
  *tables*), `[control] ui_dir` and `token_file` (class *beside*), `[tuning.decode]
  spare_cpu_cores` and `[[output.interface]] multicast_ttl` (*in place*).
- **The restart-only keys, reviewed (2026-12-01; again 2026-12-03).** Moved: `[input]
  clock` (above); telemetry (2026-12-03, "Beside the signal path" above: the reasons given
  for it in 2026-12-01 were the work to do, a load without a lock in the event's path and
  the old exporters' shutdown on a thread of its own); the control API (2026-12-03, above:
  the old listener answers the request it has before it closes, and `--reload` finds the
  server by the file's path); the state file and the modulator's settings (2026-12-03,
  above). Each that stays, and why:
  - *`statmux.enabled`*: it is every carrier's rate model, not a setting of it. The
    configuration's budget counts each program at its `min_kbps` or at its `max_kbps`
    (`config::load`), each mux sends video at the controller's rates or at the program's
    static ceiling (`carrier::program_config`), the flexible audio budget and the
    passthrough worst case exist only with it. Changing all of that on running muxes means
    every program's rate and every carrier's pool changing at once, which no step order
    keeps within the pool (`Σ mux rates ≤ pool`) without a gap.
  - *A running carrier's `destination`, `tsid` and interface* stayed, on 2026-12-01, because
    one taken off and one added in one transaction would be two carriers with one
    `CarrierId`. Since 2026-12-03 one reload makes the two steps, with the server's wait
    between them (above, "A running carrier made anew").
  - *`[input] decode`* and `[tuning.decode]`: the decoder placement (`decode::Admission`) is
    made with the policy and holds every running decoder's seat and the governor's moves;
    the decoder pool is made with its configuration. A new policy means every seat
    released and taken again, every decoder worker started again: a fall back of every
    program with an input at once, which a restart does in less time.

**The rules every applied change keeps**, and where they are shown: programs the change does
not touch are undisturbed (offline, every packet of their PIDs is identical to a run without
the reload: `tests/reload.rs`, also for carriers added and taken off,
`carriers_join_and_leave`); the mux never stops and no video PID runs dry (the switch
machinery, §6.6, and `tb-ts-verify`'s `EQAM-VIDEO-DRY` on every reload test); the statmux
never overcommits (`set_limits`' test checks the sum after every command); PSI/PSIP stay
consistent (`tb-ts-verify` S1 to S3, the in-process self-check); versions step by one
(`tests/reload.rs` reads the CVCT's); source_ids are never reused (the state file's check, made for every
step's file; a program given a new source_id keeps its old one claimed); the modulator is written only as `--reload --dry-run` says,
under the supervisor's guards (the supervisor's test
`a_reloaded_desired_state_writes_only_the_slots_it_names`; for a supervisor a reload
starts again, `tests/reload_beside.rs`: the form posts of a reload are those of a server
started with the same file); no input
is refused or slated for capacity (an input a reload adds, or gives another program or a
new one, is placed as at start: on the card's decoder, in software, or at its key frames,
never refused). Programs added and taken off (`tests/reload.rs`
`programs_join_and_leave_running_carriers`): an untouched carrier byte-identical, the other
programs of the carrier whose programs change identical in every transport packet (no
statmux; with the statmux their rates move to fund the new floor), the new tables before the
first packet, `tb-ts-verify` clean, strict decodes of the new and the ended streams. For an input change, offline runs play every input as a synthetic
source on the virtual clock (`live::run_synthetic`, `runtime::Mode::Offline`
`synthetic_inputs`): the program side (the input set, the taps, the fallback chain, the audio
routes, the hub, the mux) byte for byte, without the socket and the decoder, which a
real-time storm covers (STATUS).

**The report as items** (`Report::json`). Beside the lines for a person (`keys`,
`actions`, `refused`, `error`), the report says the same as items a program reads, in the
control API's own paths (segments, and the URL's form under `/api/lineup/`): `changes`, one
per key the reload changes (`{path, url, key, class, change, program, impact}`: `change` is
`added`, `changed` or `removed`, `program` the program's id, `impact` what viewers see in a
few words, from GUIDE §15's table; a carrier's or `[defaults]`' value of a key a program
inherits that no program takes, in the old file or the new one, is "nothing on air; no
program uses this carrier setting now" (or "this default"), whatever its class: until
2026-12-08 such a carrier's format read "that program freezes or goes black for about 1 s",
`reload::keys::changed_keys`); `errors`, why it is invalid (`{path, url, message, file,
line, column}`: the loader's key path, which names a program by its number, is given by the
program's id); `refusals`, why it is refused (`{step, path, url, subject, message}`). In
`keys` an element added or taken off is said first: `removed: carrier[1].program[news]
(member)`. A refusal that a key's own refusal already says is said once (`[input] decode` is
`input.decode`); an input stopped names the programs it fed. The loader stops at its first
error, so `errors` has one item: collecting every error would take each of its rules going
on past a failure, which is not done. (The review of 2026-12-06, its tenth and eleventh
findings: the report was lines in three path syntaxes, the program's number among them, with
nothing that said a removal.)

**Each reload has an id** (`Report::id`: 1, 2, … from the start; a dry run is no reload and
has none), in its report, its event and its answer. The server keeps the last 32
(`reload::Status::kept`, `reload::KEPT`), each as it stands: `GET /api/reloads` lists them,
the newest first, and `GET /api/reloads/{id}` gives one, `{id, in_flight, report}`, its
report changing while it is in flight. A reload that starts (202, by `POST /api/reload` or a
write of the lineup) answers with `Location: /api/reloads/{id}`. (Added for the review of
2026-12-06, its fourteenth finding: a 202 said to follow `GET /api/config`, whose last
report the next reload replaces.)

**Reported** as one wide event, `config.reload` (`result`, `generation`, the steps done and
in all, each `key.N`, `action.N`, `pending.N`, `waiting.N`, `note.N`, `refused.N`, the
error), in `/healthz` (degraded while the files on disk are not what runs, read at each
`/healthz`: the host file changed, the lineup file edited or missing, with why the files'
last reload was refused, invalid or failed when it was; `lineup::health`), in `GET
/api/config`'s `reload` member (the generation, when
it was loaded, whether a reload is in flight, the last report) and in the metrics
`config_reload_total{result}`, `config_generation` and `lineup_seed_differs`. A started reload has two events: one
when it starts and one when it ends, and it is counted once, by how it ended.

**What a plant fixed at start assumed**, and how each assumption is now safe:

| Assumption | Now |
|---|---|
| Programs and carriers are vectors indexed by place, in threads and metric labels (the hub's sessions, the statmux's programs, the mux's programs, the audio tracks, the table thread's lineups) | **Keyed by id** (`crate::ids`, 2026-12-01): a program is a `ProgramId` (given once per process; kept by a reload for a program that stays on its carrier at its number, `ids::carry`), a carrier its `CarrierId`, a track its `TrackId` (program and PID). Every `CarrierMsg`, every call into `tb-mux` (`ProgramKey`, audio by PID) and `tb-statmux` (`ProgramKey`), the audio tracks, the PMT switches (by program number and PID), the hub's statmux (per carrier id), the overload governor and the live wiring use them. Metric labels say the program number. Programs join and leave by reload (below) |
| The hub's tick is the shortest period of the formats at start | **Fixed** (2026-12-03): 1001/60000 s for every line-up, of which every format's frame period is a whole number; the hub works at the ticks of its stride and at those a program is due at ("The hub's tick", above). No format is refused for its frame period |
| The hub's extents and its H.264 picture slots are counted at start | **Neither is counted** (2026-12-03): there are as many extents as the card has memory for, each with its host slab locked when it is made, and an H.264 program takes a picture slot when it becomes one and gives it back; whether the card has the memory is asked of the driver when a session opens, and a program that finds none waits ("No number of extents is set", "The H.264 programs' pictures", above). `Limits::fit` refuses only a format one session of which fits no extent. A reload's switch is serialized, and a program is not switched again until its last switch's stream has been on air half a second |
| A program's PMT video entry (stream_type, AVC level, caption service descriptor) is fixed | **Dynamic** (2026-12-01): held in the tables, switched at the new stream's first access unit |
| The statmux controller's program list, floors and weights | Limits through `set_limits` (floors checked against the pool), tuning through `set_tuning`; membership through `add_program` (funded as a need, others lowered first) and `remove_program` (the share back at the last access unit's DTS), 2026-12-01 |
| The overload governor exists only with a ladder and `enabled` | It is always made (off, or with nothing to step, it decides nothing), and takes new settings (`set_plan`) |
| A program's importance is copied into the decoder placement at the input's first admission | A shared `decode::Priority`, read at each placement decision |
| The table thread's lineups, guide settings, ratings and schedule file | Replaced by a reload (`tables::TablesMailbox`); `on_air`'s programs follow the table thread's build, so an audio thread's PMT switch uses the new names |
| A changed table keeps its carousel schedule (an EIT-4 30 s late against its MGT) | A changed table is sent at once |
| A switch fill ends one old frame period before the new stream | It ends one period of the longer format before it (720p to 480i was refused as out of order) |
| `/api/config` prints the plan at start; `/healthz` its reasons at start | Both read the running plan and the reload status when asked |
| The audio thread's tracks, a program's tracks in `on_air`, the flexible budget's tracks, the decoder threads' audio queues and routes, the tracks' metric series | **Change with a reload** (2026-12-01): the audio thread takes `AudioChange`s; `on_air` holds a program's tracks as on air until each step; `CarrierFlex` takes new tracks (every track is in it) and forgets one taken off once it holds nothing, its ceiling kept in the hub's base so the pool does not move (`CarrierFlex::forget`; until then every track a reload ever added kept an entry); `live::AudioWiring`; `control::SeriesGroup` |
| A switch's MGT and CVCT are prepared by the table thread, and the switch waits up to 2 s for them | **Built by the switch** from the table thread's last build's inputs (`on_air::BuildInputs`), under the lock; the hub waits, with no timeout, until they can be built (`can_switch`) |
| Two table sets kept back while a switch waits: the later replaces the earlier | Every kept version airs, in order (`tb_mux` `settle`, `Carousel::send_now`) |
| Inputs, their ingest and decoder threads, a program's inputs: one ingest and one decoder thread per program and role, started once, with the process's stop flag; a program without an input has a slate provider and no audio routes | **Run by the input set** (`crate::inputs`, 2026-12-01): runners keyed by `InputId` (and program and role for a file), each with its own stop flag, started and stopped by a reload; every program has its ends (a video queue and routes per role, its source state) from the start; the decoder feeds taps that a reload changes (`live::Taps`) |
| An input feeds one program | A network input feeds several (§9.6): one decode, a mapper session and routes per program; refused with passthrough |
| The conversion path's device memory and the 720×480 raster reserve are for the programs with a live input at start | For every program (a reload may give any program an input): 32 MiB of conversion memory and one 480i720 session per 480i MPEG-2 program that follows its input's raster |
| Programs and carriers are fixed: the mux's programs and its carousel's PMTs and Bsys, the statmux's controllers, the hub's per-program vectors, the tables' lineup on air, the audio thread's tracks, the input set's ends, the per-program series | **Change with a reload** (2026-12-01): `Mux::add_program`, `remove_program` (the carousel's dormant PMT, its Bsys by index renumbered); `Controller::add_program`, `remove_program` (and a controller for a carrier with no program at start); the hub's `Per` (one push and one remove naming every field), `Join`, `Leave`; `on_air` `hold_add`, `hold_remove`, `announce`, `retire` and `members`; `AudioJoin`, `AudioLeave`; `InputSet::add_ends`, `remove_ends`; series retired by value (`SeriesGroup::retire_values`), the carrier's per-program gauges following the mux's programs, the summaries' service list |
| Table changes that wait for a frame (a switch's MGT and CVCT) are only ever one per program, and the table thread's sets wait behind them | **One per carrier in flight** (2026-12-01): the carrier's slot, taken at the stamp and given back by the mux's report |
| Carriers: the muxes, their threads and sockets, the pacers' carriers, the self-checks, the table thread's targets, the statmux's controllers, the state file's versions, the supervisor's desired slots | **Change with a reload** (2026-12-01): `reload::CarrierFactory` (the runtime's `RtCarriers`, offline `OffCarriers`), `tb_output::pacer::Joiner` and a carrier that leaves its pacer when its feeder is finished, `tables::TableJoins` (a target dropped when its queue closes), `video::sm_carrier`, `StateFile::save` keeping every tsid's versions, the supervisor's `set_desired`; each mux thread has its own flag, set by itself when it ends, so a carrier taken off is no fall (`crew`) |
| A track added by a reload has no ceiling in the flexible budget, and the pool was the base plus what each track left of its ceiling (saturating): an added track's rate was not taken from video | The pool is the base plus every ceiling less every holding (`FlexState::pool_ts`): an added track's whole rate comes from video, which a new carrier's pool (its video pool with its tracks' ceilings) relies on. Without a reload every track holds no more than its ceiling, so nothing changes |
| A program's passthrough is made at start: its queues to the hub and the audio thread, its gates' setup in its input's ends, its decoder's hold, its MPEG-2 encoder's reserved margin, its tracks outside the flexible audio budget, its link on the state board and its series registered once; the factory of programs a reload adds has no board | **Made anew by a reload** (2026-12-01): `ProgramFactory::pass` makes new queues and gates; `InputSet::set_pass` (a generation in the runner's key: the runner starts again with the new gates and hold); `HubSession::pass_next` (taken once the old end is idle); `Track::set_pass` (taken once idle and granted); every track in `CarrierFlex` (a track that may pass at its ceiling); `PassBook` (one link and one set of series per program, put and forgotten); a carrier a reload adds counts every track's ceiling in its pool |
| passthrough's program map, the offline virtual clock's workers, the stop order | Unchanged by a reload by construction: a program's map lives in its runner's gates, made anew with them; telemetry's exporters are replaced beside it (class *beside*); the offline clock's workers come and go with synthetic inputs (each registers when it starts and lets time go when it ends); the stop waits for every mux thread and pacer, those a reload started among them |

**The classes of every key.** `totalblonder --reload-classes-md` prints the table; the check
`reload-classes` holds this copy to it, and a test (`config::tests::every_key_has_a_reload_class`)
holds the table to the schema. A key ending in `.*` covers every key under it; a program's
inherited keys are named under `defaults`.

<!-- generated: totalblonder --reload-classes-md -->
| Key | Class | Why a restart |
|---|---|---|
| `output.delay_ms` | restart | it moves the output time base |
| `output.self_check` | restart | each carrier's self-check is made with its mux thread |
| `output.interface` | restart | the output's sockets and pacers are made at start |
| `output.interface[]` | restart | the output's sockets and pacers are made at start |
| `output.interface[].address` | restart | the output's sockets and pacers are made at start |
| `output.interface[].modulator_port` | restart | the output's sockets and pacers are made at start |
| `output.interface[].multicast_ttl` | in place |  |
| `guide.schedule_file` | tables |  |
| `guide.length_h` | tables |  |
| `guide.daylight_saving` | tables |  |
| `gpu.index` | restart | the GPU and its arenas are set up at start |
| `control.enabled` | beside |  |
| `control.bind` | beside |  |
| `control.token_file` | beside |  |
| `control.ui_dir` | beside |  |
| `state.file` | beside |  |
| `lineup.*` | in place |  |
| `listen.*` | in place |  |
| `tuner.*` | in place |  |
| `statmux.enabled` | restart | turning the statmux on or off changes every carrier's rate model |
| `overload.enabled` | in place |  |
| `overload.recover_s` | in place |  |
| `overload.ladder_1440` | switch |  |
| `modulator.program_table.patch` | in place |  |
| `modulator.program_table.check_interval_min` | in place |  |
| `modulator.program_table.alarm_after_h` | in place |  |
| `modulator.*` | modulator |  |
| `modulator_plan.*` | modulator |  |
| `input_secrets` | input |  |
| `input_secrets.*` | input |  |
| `telemetry.*` | beside |  |
| `defaults.video.format` | switch |  |
| `defaults.video.codec` | switch |  |
| `defaults.video.max_kbps` | switch |  |
| `defaults.video.min_kbps` | in place |  |
| `defaults.video.weight` | in place |  |
| `defaults.video.preset` | switch |  |
| `defaults.video.threads` | switch |  |
| `defaults.video.raster` | switch |  |
| `defaults.video.aspect` | switch |  |
| `defaults.video.film` | switch |  |
| `defaults.video.ladder` | switch |  |
| `defaults.video.passthrough` | gates |  |
| `defaults.video.vbv_delay` | gates |  |
| `defaults.audio` | track |  |
| `defaults.audio[]` | track |  |
| `defaults.audio[].language` | track |  |
| `defaults.audio[].codec` | track |  |
| `defaults.audio[].layout` | track |  |
| `defaults.audio[].rate_kbps` | track |  |
| `defaults.audio[].label` | tables |  |
| `defaults.audio[].input_track` | track |  |
| `defaults.audio[].passthrough` | gates |  |
| `defaults.audio[].trusted_dialnorm` | gates |  |
| `defaults.standby_input` | input |  |
| `defaults.captions.from` | in place |  |
| `defaults.captions.services` | in place |  |
| `defaults.captions.services[]` | in place |  |
| `defaults.captions.services[].language` | in place |  |
| `defaults.captions.services[].input_track` | in place |  |
| `defaults.passthrough` | gates |  |
| `defaults.importance` | in place |  |
| `carrier` | carrier |  |
| `carrier[]` | carrier |  |
| `carrier[].id` | carrier |  |
| `carrier[].destination` | carrier |  |
| `carrier[].tsid` | carrier |  |
| `carrier[].program` | member |  |
| `carrier[].program[]` | member |  |
| `carrier[].program[].number` | member |  |
| `carrier[].program[].id` | member |  |
| `carrier[].program[].short_name` | tables |  |
| `carrier[].program[].long_name` | tables |  |
| `carrier[].program[].virtual_channel` | tables |  |
| `carrier[].program[].source_id` | tables |  |
| `carrier[].program[].service_type` | tables |  |
| `carrier[].program[].live_input` | input |  |
| `input.file[].subtitles` | in place |  |
| `input.file[].subtitles[]` | in place |  |
| `input.file[].subtitles[].path` | in place |  |
| `input.file[].subtitles[].language` | in place |  |
| `input.decode` | restart | the decoder pool and its placement are set up at start |
| `input.clock` | input |  |
| `input.*` | input |  |
| `rating_system` | tables |  |
| `rating_system.*` | tables |  |
| `rating_system[]` | tables |  |
| `rating_system[].*` | tables |  |
| `tuning.output.carrier_rate_bps` | carrier |  |
| `tuning.output.null_floor_share` | carrier |  |
| `tuning.output.pcr_interval_ms` | carrier |  |
| `tuning.gpu.*` | restart | the GPU and its arenas are set up at start |
| `tuning.decode.ready_workers` | in place |  |
| `tuning.decode.spare_cpu_cores` | in place |  |
| `tuning.decode.*` | restart | the decoder pool and its placement are set up at start |
| `tuning.statmux.*` | in place |  |
| `tuning.overload.*` | in place |  |
| `tuning.passthrough.*` | gates |  |
| `tuning.guide.ett_unique_extension` | tables |  |
| `tuning.guide.service_location` | tables |  |
| `tuning.guide.placeholders` | tables |  |
| `tuning.telemetry.*` | beside |  |
| `tuning.modulator.*` | modulator |  |
<!-- end generated -->

### 13.5 The control surface: the lineup through the API **[built 2026-12-06]**

**Goal.** Everything of the configuration that shapes what goes on the air is readable and
changeable through the control API: the carriers, their programs (identity, inputs, video,
audio, captions, passthrough, importance), the inputs, the defaults the programs inherit,
the guide's settings and ratings, the statmux and the overload governor, and what the
modulator should hold. A change goes through the reload transaction (§13.4) and is written
to a file the server owns, so it survives a restart. Host plumbing is not exposed for
writing: interfaces and addresses, listen addresses, telemetry endpoints, the state file,
the GPU, the tuning, and credentials. **Credentials are never readable or writable through
the API.**

**The reference is the OpenAPI document.** `GET /api/openapi.json` serves an OpenAPI 3.1
document of every endpoint of the control API, the ones built before this section among
them, with the schemas of every request body, response body and error. A reader of the API
needs this section and that document only.

#### 13.5.1 Two files, each key in one

The configuration is split in two files by who owns each key. Nothing is merged and nothing
is layered: **every key lives in exactly one of the two files**, and the loader refuses a
key in the other one.

- **The host file** (`--config FILE`; on NixOS `/etc/totalblonder/config.toml`, generated
  from the module's `settings`, read-only). It says what the machine is and how it is
  reached: `[output]` (interfaces, Δ, self-check), `[control]`, `[state]`, `[telemetry]`,
  `[gpu]`, `[tuning]`, `[modulator]` (the box's address, its credentials file and the
  program-table patch), `[input_secrets]`, `[listen]` and `[lineup]` (below). The server
  never writes it.
- **The lineup file** (`[lineup] file`; on NixOS `/var/lib/totalblonder/lineup.toml`, in
  the unit's state directory). It says what goes on the air: `[[carrier]]` with its
  `[[carrier.program]]`s, `[defaults]`, `[input]` and its `[[input.KIND]]` lists, `[guide]`,
  `[statmux]`, `[overload]`, `[[rating_system]]` and `[modulator_plan]`. The server writes it
  for the API; a person may edit it too and reload.

A host file with no `[lineup]` table holds every key itself, as before: the **single-file
mode**. The API then reads the lineup and refuses every write (409, `no_lineup_file`): the
server writes only a file it was told it owns. Tests, `tools/scale` and the example run in
this mode; so does a NixOS host whose lineup Nix owns (§13.5.4).

**The split by table, and the schema changes it takes.** The split is by top-level table, so
that each table is wholly in one file and the two texts can be put together as they are
(below). Two tables of the old schema had keys of both kinds, and are changed (the owner
allows breaking the format; no aliases):

- `[modulator]` keeps what reaches and maintains the box: `enabled`, `url`,
  `credentials_file`, `[modulator.program_table]`. What the box should hold and how the
  supervisor makes it so moves to a new lineup table, **`[modulator_plan]`**:
  `level_dbmv`, `[[modulator_plan.rf_module]]` (`owner`, `clear_slots` and `write_rf_plan`
  were removed on 2026-12-06: the box is the server's whole, §10.1.1; `mode` on 2026-12-08:
  the supervisor always applies, §10.2). The
  supervisor runs when `[modulator] enabled`; it then needs `level_dbmv` and the four RF
  modules of `[modulator_plan]`, as it needed them in `[modulator]` (corrected while
  building: the design said it would run without the table, on defaults; the box's level and
  RF plan have none).
- An input's secret (`[[input.rtmp]] key`, `[[input.srt]] passphrase`) moves to the host
  file's **`[input_secrets]`**, by input id: `[input_secrets] studio = "…"` is the stream
  key of the RTMP input `studio`, or the passphrase of the SRT input `studio`. An RTMP input
  with no entry there is refused ("credentials are never set through the API: add
  `[input_secrets] studio` to the host file"); an SRT input with none takes callers without
  a passphrase, as before. A secret whose id names no RTMP or SRT input is a warning.
- **Keys the server makes [built 2026-12-08]** (`crate::secrets`). Until then an input that
  needs a credential could be added through the API only once the host file held its secret,
  so the web UI could not add a working RTMP input. Now, beside a lineup file, the server
  makes a key for each RTMP and SRT input the host file gives none: 24 random bytes as
  base64url (32 characters, within SRT's 10 to 79), kept in `input-secrets.toml` in the
  lineup file's directory (mode 0600, written atomically), made before each load of the plan
  (a start, a reload: `Host::made_secrets`), and dropped when the input goes or the host file
  gives one (whose key wins). A dry run of the control API (the review before Apply) makes
  the key of each new input [built 2026-12-08: until then it had a stand-in, and the web UI
  could say the key only after Apply]: kept pending in `input-secrets-pending.toml` beside
  the store (mode 0600, kind and key by input id), said by `GET /api/inputs/{id}/publish`
  for the input not applied yet, and taken unchanged into the store by the reload that
  applies the input. Each dry run writes the pending file anew with its own new inputs'
  keys; each reload and start empties it (taking the keys it applies). `--check` makes
  none: each input that would need one has a stand-in that names it, never written. In the
  single-file mode there is no store,
  and every key is the host file's, as before. The key is said to whoever holds the API's
  token (one token has every right, §13.5.7): `GET /api/inputs/{id}/publish` answers the
  listener's port, the RTMP application or the SRT stream id, and the key when the server
  made it (`key_from`: `server`, `host`, which is not said, or `none`). `POST
  /api/inputs/{id}/key` makes a new one and reloads the files, so the input is made anew with
  it and a producer with the old key is refused; when that reload is not accepted the old
  key is put back, still in force; a key the host file gives is changed there (409
  `host_key`). Note the change for an SRT input that ran open: from this version it has a
  passphrase of the server's unless the host file gives one. Tested by
  `secrets::tests::the_server_makes_a_key_for_each_input_without_one` and
  `lineup::tests::the_api_says_an_input_s_key_and_makes_a_new_one`. A step of a reload in
  steps (§13.4) finds the store by the host's `[lineup] file` (its file is written from the
  parsed tables, without the mark that names the lineup file); until 2026-12-08 every step
  lost the server's keys and a carrier made anew was refused ("no stream key", for an input on
  no carrier of the change): `reload::in_place::a_reload_in_steps_keeps_the_server_s_keys`.

Nothing else moves. The API's shapes are the file's (§13.5.2), so there is no second schema
to converge: the JSON of a resource is the TOML table it is, in another encoding.

**Putting the two together** (`config::source`). The server reads the host file; if it has
`[lineup] file`, it reads that file (or the seed, below), checks that each file holds only
its own top-level tables, and loads the host text followed by the lineup text as one
document with `config::load_with`, unchanged. Because each top-level table is in one file
only, the joined text is the same TOML as the two files. The lineup file must not have
top-level values written inline (`guide = { … }`): they would join the host file's last
table; the loader refuses them and says to write `[guide]`. An error names its file and the
line in it (`line 12 of /var/lib/totalblonder/lineup.toml`). The reload transaction diffs
and plans the joined documents, so its classes, its steps and its report are those of §13.4
with no change.

**`[lineup]`** (host file):

- `file`: the lineup file's path. The server writes it (§13.5.5).
- `seed`: a lineup file to start from. When `file` does not exist at a start or a reload,
  the seed is used, and copied to it (atomically, §13.5.5) once it is taken: by a start whose
  plan loads, by a reload that is accepted (`config::source::make_seeded`). A reload that is
  refused or invalid applies nothing and makes no file; its report says the file is missing
  and was not made. (Until 2026-12-06 the file was made as the reload read it, refused or
  not: the server then ran one lineup and the new file held another, and every API write
  was 409. The review's fifth finding.) When `file` exists the seed is
  not read for the lineup. Whether it differs from the lineup in use is compared parsed
  (keys and values: a comment or the layout is no difference) and kept in the gauge
  `lineup_seed_differs` (1 or 0, as the last reload of the files read them). The start's
  log, and the report of the reload that first reads a seed that differs (the seed changed
  since the last reload, by its ETag), carry a note (`the seed … differs from the lineup in
  use; the lineup file is the API's: PUT the seed to /api/lineup to take it`); the reports
  after do not repeat it. `/healthz` is not degraded by it: a lineup changed through the API
  differs from its seed by design, until it is exported to the flake (§13.5.4). (Until
  2026-12-06 the comparison was of bytes and every report said it: the review's twentieth
  finding.) `--check` reads the seed when
  the file is missing and writes nothing, so a build sandbox checks the host file and the
  seed together. With no seed and no file the lineup is empty: no carriers (a valid plant;
  the API adds them).
- `file_dirs`: the directories the lineup's paths may name. A lineup file is written by
  whoever reaches the API, and its paths make the server read files and put them on the air
  (`[[input.file]] path` and `subtitles[].path`, `[guide] schedule_file`) or write
  them (a carrier's `file://` destination). Each such path in the lineup file must be
  absolute, without `..`, and inside one of these directories; the default is none, so a
  lineup file names no path until the host allows one. (Without the fence an API client
  could name the modulator's credentials file as a schedule and read it back in the
  loader's error.) A symbolic link inside such a directory is followed: the directories
  are the host's to keep clean. The single-file mode has no fence: its one file is the
  host's.

**`[listen]`** (host file; 2026-12-08: one listener per protocol where the protocol can tell
streams apart): `rtmp`, the address of the one RTMP listener every `[[input.rtmp]]` is
served on (default `0.0.0.0:1935`), told apart by application and stream key; `srt`, the
one SRT listener every `[[input.srt]]` is served on (default `0.0.0.0:9000`), told apart by
stream id, which is the input's id; and `udp_ports`, the ports an `[[input.udp]]` may take,
one input each (UDP has no way to tell two streams on one port apart that survives NAT or
two encoders on one machine). The NixOS module opens exactly these in the firewall. RTMP and
SRT inputs have no `bind`, so adding one is never a firewall change. A UDP input whose port is
not in `udp_ports`, is another UDP input's, or is the SRT listener's (while an SRT input
runs) is refused at load ("port 5006 is not open on this host for UDP inputs ([listen]
udp_ports = …)"); without `udp_ports`, any port. Two RTMP inputs with the same application
and key are refused. Until 2026-12-08 each RTMP and SRT input had its own `bind` and
`[listen]` listed `tcp_ports` too, so every push input added through the API needed a port
opened in the host's configuration first. This replaces the module's derivation of the
firewall from the inputs at evaluation, which the API would leave behind (§13.5.4).

**A reload that changes `[lineup]` or `[listen]`** applies it in place (§13.4): no thread
holds these keys, and the reload that changes them is the first to use them. It reads the
lineup from where the new host file says (`file`, or the seed when that file does not exist,
made into the file once the reload is accepted, as above), so a new `file` makes the new
file's lineup the one that runs, diffed against the lineup that ran as any reload's is; the
old file is left as it is and no longer read. It checks that lineup against the new
`file_dirs` and `[listen]`, and so does every load after it (each later reload, each write
of the API). The API reads and writes the new `file` from then on. The reload is reported
`applied` with a line that says the new places and fences, the generation steps by one, and
`GET /api/config` shows the new `lineup` and `listen`. (Until 2026-12-06 such a reload was
reported `unchanged` with the key listed, the generation stayed, and `/api/config` kept the
old values, while the API already wrote the new file: `reload::in_place`.)

#### 13.5.2 The resource map

**One model, two encodings.** A resource is a part of the lineup file, addressed by its key
path, and its JSON is the TOML of that part (tables are objects, arrays of tables are
arrays, values keep their types). Under `/api/lineup`, a path segment is a key, and the
segment after an array of tables selects one element: by its id where the elements have one
(`carrier` by `id`, `program` by `id`, each `input.KIND` by `id`, `rating_system` by
`name`), else by its place, from 1 (`audio`, `rf_module`, a rating system's `dimension`). So
`/api/lineup/carrier/1/program/news/video` is the `video` table of the program `news` of
carrier 1, and `/api/lineup/carrier/1/program/news/audio/2` its second track. A key path
is sent with its slashes plain, each segment percent-decoded alone (`program/a%2Fb` is the
program `a/b`), or as one segment with its slashes encoded (`carrier%2F1%2Fprogram%2Fnews`),
which is how a client generated from the OpenAPI document expands `{path}` (RFC 6570 simple
expansion); in that form every `%2F` separates, and an id with a slash is reached only with
plain slashes. The two are told apart by whether the path has a plain slash after
`/api/lineup/`; no key of the lineup's top level has a slash, so one segment that holds
`%2F` is never one key. (Until 2026-12-06 the encoded form was 404: the review's seventh
finding.) An error names a path in the first form, an id's slash encoded.

| Method | On | Does |
|---|---|---|
| `GET` | any path | the part as JSON; `GET /api/lineup.toml` the whole file as TOML; `?resolved=1` the value in force and where it is set |
| `PUT` | a table, a value, an element | replaces it; an element that does not exist is added (its id is taken from the path, or must agree with it) |
| `PATCH` | a table, an element | a JSON merge patch (RFC 7396): keys set, `null` removes a key (back to its default or inherited value); arrays are replaced whole |
| `POST` | an array of tables | appends the element in the body; 409 `exists` when its id is taken |
| `DELETE` | a key, an element | removes it |
| `PUT` | `/api/lineup` | replaces the whole lineup (JSON, or TOML with `Content-Type: application/toml`) |
| `PATCH` | `/api/lineup` | a merge patch of the whole lineup; or, with `Content-Type: application/json-patch+json`, a JSON Patch (RFC 6902) over the key paths: several changes, one reload |

What the key paths are is the schema's: the OpenAPI document's `Lineup` schema lists every
key, and a test holds it to the loader's schema (§13.5.6). A path the schema does not have
is 404 on `GET`, and a write that names an unknown key is refused by the loader (422, with
its located error). A program is moved to another carrier by one JSON Patch, `[{"op":
"move", "from": "/carrier/1/program/news", "path": "/carrier/2/program/news"}]`, or one `PUT
/api/lineup` (the reload makes it a move, §13.4 *member*); a `DELETE` and a `POST` would take
it off the air in between, and a `PUT` of the program under the other carrier is invalid
("this program id is used twice"), its report then giving that JSON Patch.

**Inherited values** (`lineup::resolve`). The keys a program inherits from its carrier and
from `[defaults]` (`video.*`, `audio` as a whole list, `standby_input`, `captions.*`,
`passthrough`, `importance`) are in the file only where they are set, so a `GET` of one at a
program that does not set it is 404, whose message says it is inherited and to ask with
`?resolved=1`. `GET …?resolved=1` answers `{value, from}`: the value in force and the level
that sets it, `program`, `carrier`, `defaults`, or `default` when none does (the loader's
default applies; `value` is null, and `GET /api/config` has the plan's value). A table is
resolved key by key, its `from` an object of the same keys. (Added for the review of
2026-12-06, its twelfth finding: GUIDE §15.1's own example `…/audio/1` was such a 404.)

**A JSON Patch** (`PATCH /api/lineup`, `application/json-patch+json`; `lineup::patch_op`) is
the way to make several changes of parts in one transaction without sending the whole
lineup. Its paths are JSON Pointers whose segments are the URL's: an element of a list by
its id, else its place from 1, `-` after a list its end. `add` sets a key, adds an element by
its id (409 `exists` when it is there), inserts one at a place or appends at `-`; `remove`,
`replace` (it must be there), `move` and `copy` (from `from`), and `test` (409 `test_failed`
when the value differs). The operations are made in order on the lineup's JSON, then on the
file by the least change (§13.5.5), and the result is one reload, with the dry run,
`If-Match` and the guard of what goes off the air as any write; an operation that cannot be
made applies nothing, and its error names it (`op 2 (test)`). Only the whole lineup takes a
JSON Patch (a part is 415). (Added for the review of 2026-12-06, its ninth finding: a move
took a whole `PUT`, built from a whole `GET`.)

**Every key of the schema, and where it is.** "Lineup" means readable and writable under
`/api/lineup` at its key path, with every verb of the table above. "Read" means readable only,
resolved with its default and why, in `GET /api/config` (the explained plan, §13.2).

| Keys | Through the API | Why |
|---|---|---|
| `carrier[]` (`id`, `destination`, `tsid`) | lineup | the lineup; the interface is the one of the carrier's modulator port (removed 2026-12-09: `interface_address`, a choice whose only other values left the slot dark) |
| `carrier[].program[]` (`number`, `id`, `short_name`, `long_name`, `virtual_channel`, `source_id`, `service_type`, `live_input`) | lineup | the services |
| inherited keys at each level: `video.*` (`format`, `codec`, `max_kbps`, `min_kbps`, `weight`, `preset`, `threads`, `raster`, `aspect`, `film`, `ladder`, `passthrough`, `vbv_delay`), `audio[]` (`language`, `codec`, `layout`, `rate_kbps`, `label`, `input_track`, `passthrough`, `trusted_dialnorm`), `standby_input`, `captions.*` (`from`, `services[]`: `language`, `input_track`), `passthrough`, `importance` | lineup, under `defaults`, `carrier/{id}` and `…/program/{id}` | resolution, format, rates, sources and standby |
| `input.decode`, `input.clock`, `input.srt_buffer_ms` | lineup | the operator's choice (`decode` needs a restart, and is refused live as in §13.4) |
| `input.rtmp[]` (`id`, `app`), `input.udp[]` (`id`, `bind`, `sender`), `input.srt[]` (`id`), `input.hls[]` (`id`, `url`, `max_variant_kbps`, `speed`), `input.file[]` (`id`, `path`, `subtitles[]`: `path`, `language`; `speed`, film mode §5.4) | lineup | the sources; a UDP port within `[listen] udp_ports`, a path within `file_dirs` (RTMP and SRT inputs are on the host's one listener of their kind) |
| `guide.*` (`schedule_file`, `length_h`, `daylight_saving`), `rating_system[]` (`region`, `name`, `dimension[]`: `name`, `graduated`, `values[]`: `abbrev`, `text`) | lineup | guide data |
| `statmux.enabled`, `overload.*` (`enabled`, `recover_s`, `ladder_1440`) | lineup | statmux and overload settings |
| `modulator_plan.*` (`level_dbmv`, `rf_module[]`: `first_rf_channel`, `modulation`, `channel_plan`, `carriers_on`) | lineup | the modulator's lineup sync |
| `input_secrets.*` | **not exposed**: not in `GET /api/config` either (it names the ids, never the values) | credentials |
| `modulator.credentials_file` | read (the path) | a credential's place, host plumbing |
| `modulator.enabled`, `modulator.url`, `modulator.program_table.*` | read | the box's address, and the firmware patch's upkeep: host plumbing |
| `output.delay_ms`, `output.self_check`, `output.interface[]` (`address`, `modulator_port`, `multicast_ttl`) | read | interfaces and the output's time base: host |
| `control.*` (`enabled`, `bind`, `token_file`, `ui_dir`) | read (the token file's path, never the token) | the listen address and the API's credential; an API that moves itself is a reload of the host file |
| `state.file` | read | host plumbing |
| `tuner.*` (`max_viewers`, `ring_packets`, `player_dir`) | read | viewing's limits and the host's player files: host (§13.6) |
| `telemetry.*` (`enabled`, `logs_url`, `metrics_url`, `log_level`, `service_name`, `instance_name`, `resource`, `headers`) | read, `headers` redacted (§13.2) | telemetry endpoints and their credentials |
| `gpu.index` | read | the machine |
| `tuning.*` (every key) | read | restated standards and values measured on one machine: an engineering change, made and reviewed where the host's configuration is kept, not an operator's |
| `lineup.*`, `listen.*` | read | where the lineup is kept and what the host allows it |

Nothing else is in the schema; the test of §13.5.6 fails when a key is added without a row
in the OpenAPI document. `GET /api/config` is data (`config::explain::json`): the file's spellings (`digital_tv`,
`256b`, `udp`), times in seconds or named `_ms`, each input, the GPU, the decoder (with
`ready_workers`), the statmux, the overload governor, the guide, `lineup` and `listen`, the
modulator (with `program_table` in the file's keys and units) as objects, a carrier's
budget and the defaults and derived values as items (`{bps, what}`, `{key, value, why}`); no
value is a Rust `Debug` text. `--check --explain` prints the same, the budget and the
defaults one line each. (Until 2026-12-06 several members were `Debug` texts, the overload
governor's times in 27 MHz ticks, and `lineup.*` and `listen.*` were missing: the review's
eighteenth finding. Until 2026-12-06 `[tuning.decode] ready_workers` and
`[modulator.program_table]` were missing too, though a reload changes them in place, so
`/api/config` showed neither the value nor its change: `reload::in_place`.)

**The other endpoints** keep their paths and answers (§13.1):
`GET /healthz`, `GET /api/metrics`, `GET /api/state`, `GET /api/config`, `POST
/api/reload`, `POST /api/program/{id}/source`, `POST /api/modulator/pause` and `/resume`,
`POST /api/gpu/calibrate`, `GET /guide.xml`, and the new `GET /api/openapi.json`. The
"Proposed" endpoints of §13.1 that read live state (per carrier, per program, the statmux,
the device, the probe) and the guide's event endpoints are not part of this work.

**Why resources and not one TOML patch endpoint.** A client changes one program without
sending, or racing on, the whole file; a 404 names what does not exist; the path says what
is changed and the report says what it did. The whole-document `GET` and `PUT` are kept
because two things need them: a change of several parts in one transaction (a move, a new
carrier with its programs and inputs), and the export to the flake (§13.5.4). Both are the
same model, so neither is a translation of the other.

#### 13.5.3 How a write applies

A write is carried out by the server's main thread, one at a time, as every reload is
(§13.4). The API's thread hands it the change and waits for the answer.

1. Read the lineup file on disk. If it is not the lineup the server runs (it was edited and
   not reloaded, or it is missing), refuse: 409 `lineup_edited`, whose message gives both
   ways on: reload it, or `PUT` the whole lineup with `If-Match` the ETag of the lineup that
   runs. That one write is taken: it replaces the edit (or makes the missing file) and the
   lineup that runs with what it sends, and the edit is gone knowingly, by a client that
   names what it replaces. An API write never carries a hand edit along unseen. (Until
   2026-12-06 the whole `PUT` the message offered was refused as well: the review's sixth
   finding.)
2. If the request has `If-Match`, it must be the lineup's ETag (below), else 412
   `precondition_failed`. Without `If-Match` the write applies to the lineup as it is.
3. Make the new lineup: the lineup's JSON with the addressed part replaced, patched, added
   or removed, and the parsed file (`toml_edit`) made to hold it by the least change
   (§13.5.5). A body that is not JSON (or TOML for the whole document), a
   path into nothing, an id that disagrees with its path: 400 or 404 or 422 with an error
   object, nothing applied.
4. Run the reload transaction on the host text and the new lineup text, exactly as a reload
   of the files would (`Reloader::reload_text`): every check of `--check` and `--check
   --env`, the classes, the plan, the steps.
5. If the transaction **applied**, **started** (a reload of several steps, §13.4) or found it
   **unchanged**, write the new lineup file (§13.5.5); otherwise write nothing. The file is
   written for `started` too: the file is the operator's last word, and the server is on its
   way to it, as after a reload of an edited file.

**The answer.** The status is the reload's (§13.4): 200 applied or unchanged, 202 started,
409 refused (a key needs a restart), 422 invalid (the loader's located error, or a host
check), 500 failed. The body is `{ "report": <the reload's report>, "etag": <the lineup's
ETag after it>, "written": <whether the file was written> }`. A refused or invalid write
changes neither the server nor the file. Errors of the request itself (400, 404, 405, 409
`exists`, 409 `lineup_edited`, 409 `no_lineup_file`, 412, 413, 415) are `{ "error": {
"code": …, "message": … } }`.

**Dry run.** `?dry_run=1` (or `true`) on any write runs the same steps up to the
transaction's plan and answers as `POST /api/reload?dry_run=1` does: result `planned`, the
steps and their waits, the modulator writes it implies; nothing is applied or written;
`written` is false. `0` or `false` is a write. **A query is never ignored**: each route has
its parameters in `control::ROUTES` (held to the OpenAPI document's by a test), and a key the
route does not take, a key given twice, or a value a parameter does not have is 400
`bad_query`, with what the route takes. (Until 2026-12-06 only `dry_run=1` was a dry run,
and `?dry_run=true`, a bare `?dry_run`, `?dryrun=1` or `?DRY_RUN=1` applied the change: the
review's first finding.) `/healthz` and `/guide.xml`, outside `/api`, do not look at their
query: a monitor or a DVR may add one to defeat a cache, and they change nothing.

**What takes something off the air names what it replaces.** A write that takes a carrier
or a program off the air, by any verb (a `DELETE` of it, a whole `PUT` or a merge patch that
leaves it out; a program moved to another carrier is not off the air), that removes a whole
list (`DELETE /api/lineup/input/rtmp`), or that removes an element by its place (an audio
track, an RF module: the places move as the list changes, so a retry would remove another)
must carry `If-Match` (any tag; a stale one is 412 as always). Without it the answer is 428
`precondition_required`, saying what would go off the air, with the `ETag` to send; nothing
is changed. A dry run needs none. (Until 2026-12-06 any of these applied at once: the
review's thirteenth finding, and the sixteenth's for removal by place.)

**Retrying a write.** There is no `Idempotency-Key`; the recipe is `If-Match`. A client
that sends every write with the ETag it read can retry it whatever happened to the first
attempt: if the first was applied the lineup changed, the retry is 412 and changes nothing,
and a `GET` shows whether the lineup is what the client asked for; if it was not applied the
retry is the same request on the same lineup. A `POST` of an element with an id is safe
even without it (the second is 409 `exists`). Why not keys: a stored answer would have to
live as long as a client may retry (across a restart of the server, so in the state file),
it would replay a report of a plan that may no longer run, and two keys for one change
would still apply it twice; the lineup's own version, which every write already checks,
says the same thing without a store. An element by its place is named from 1 everywhere: in
the path, and in the report's keys (`carrier[1].program[news].audio[2]`, the second track;
until 2026-12-06 the report counted from 0, the review's sixteenth finding).

**Conditional requests** (RFC 9110 §13). `If-Match` and `If-None-Match` compare weakly:
`"x"`, `W/"x"` and a bare `x` name the same tag (a write's body gives `etag` bare, the `ETag`
header quoted; either is taken back). A 412 says that the lineup changed and carries the
current `ETag`. `GET /api/lineup`, its parts, `/api/state` and `/api/config` have an `ETag`
(the lineup's under `/api/lineup`, else a hash of the body) and answer 304 with no body to an
`If-None-Match` that names it. Every `GET` route also takes `HEAD`: the same head, no body.
(Until 2026-12-06 `If-Match` took the exact quoted tag only and the body's `etag` held the
quotes, there was no `HEAD` and no 304: the review's fifteenth finding.)

**Concurrency.** The ETag of the lineup is a hash of the lineup that runs, its text (the
lineup file's bytes while nobody has edited it since the server read or wrote it; the strong
`ETag` header of every `GET` under `/api/lineup` and of every write's answer). Two API
writers are serialized by the main thread; one that sends `If-Match` with the ETag it read
gets 412 when the other wrote first, and reads again. A person who edits the file and an API
write race as follows: an edit not yet reloaded makes every API write 409 `lineup_edited`
until it is reloaded (step 1); an edit made while a write is in its transaction is found
when the server compares the file again just before it replaces it, and the write then
fails with 409 `lineup_edited` after the transaction applied: the server runs the API's
lineup, the file holds the person's, and `/healthz` is degraded ("the lineup that runs is
not the file on disk") until the next reload, which takes the file. A reload by `SIGHUP`
while an API write waits runs before or after it, never inside.

**Health.** `/healthz` compares the files on disk with what runs each time it is asked
(`lineup::health`): the host file not the host text that runs, the lineup file edited and
not reloaded, or missing, each degrades it and says how to go on; while they differ it also
says why the files' last reload (`SIGHUP`, `POST /api/reload`) was not applied, if it was
not. A write of the API that is refused or invalid changes nothing and degrades nothing.
(Until 2026-12-06 it was the other way: a refused API write said "the configuration file's
last reload was invalid", and a lineup file edited or deleted said `ok`. The review's
second finding.)

#### 13.5.4 NixOS, and getting the lineup back into the flake

The module (`nix/module.nix`) has two modes, `lineup.owner`:

- **`"api"`** (the default). `services.totalblonder.settings` is the host file only; a lineup
  key there fails evaluation, naming `lineup.seed`. `lineup.seed` (a path to a TOML file, or
  `lineup.settings` as an attribute set) is the seed. The module sets `[lineup] file =
  "/var/lib/totalblonder/lineup.toml"` and `seed = "/etc/totalblonder/lineup-seed.toml"`
  and checks the host file with the seed at build time (`--check`). **`nixos-rebuild
  switch` never touches the lineup file.** A change of the host file or of the seed is a
  reload (`reloadTriggers`): the host file's changes apply, the lineup stays the API's, and a
  seed that differs from the lineup in use is said in the reload's report, which the switch
  prints. Nothing of the operator's work is overwritten, and nothing is overwritten
  silently: the one way the seed replaces a lineup that exists is a `PUT` of it.
- **`"nix"`**. `lineup.settings` (or `lineup.seed` read at evaluation) is joined into the
  one file at `/etc/totalblonder/config.toml`, as before this section: the single-file mode.
  The API reads the lineup and refuses writes (409 `no_lineup_file`). A file the server
  wrote in an earlier `"api"` period stays in the state directory, unread.

**What the module no longer derives at evaluation, and why.** In `"api"` mode the lineup is
not known at evaluation, so nothing may be derived from it there:

- *The firewall.* It was opened for the ports of the inputs in `settings`. Now it is opened
  for `inputPorts.rtmp` (TCP, 1935), `inputPorts.srt` (UDP, 9000) and `inputPorts.udp` (the
  UDP inputs' ports), which the module also writes into the host file's `[listen]`, so the
  server refuses a UDP input on a port the firewall does not open (§13.5.1). An RTMP or SRT
  input added through the API needs no port; a UDP input takes one of the list. The same in
  both modes.
- *TasksMax.* It was derived from the carriers, inputs and programs. Now the server
  derives what a plan needs (`check::tasks_needed`, the same count: four, one per carrier
  and per interface, two per input a program uses, the decoder workers' limits, 16 per H.264
  program, the HTTP runtime's 18 threads (§13.1; a viewer takes none), 128 for the driver
  and telemetry) and compares it with the limit of its own
  control group (`pids.max`) at `--check --env` and at every reload: a plan that needs more
  is refused with both numbers. A start over the limit runs, with a warning (a server that
  is up degrades rather than refuses). The module's default is a fixed 16384, about
  what the largest plant the modulator takes needs (16 carriers of 6 programs, each with a
  live and a standby input, decoded on the card, every program H.264: 15,452). It still
  bounds a runaway; the server's check is what stops a lineup that would not fit.
- *The GPU's device nodes* come from `gpuVendor` or `tuning.gpu.kind`, and *the credentials
  path* and *telemetry* from host options: all in the host file, still derived at
  evaluation, with no change.

**Off NixOS** (GUIDE §2) the same two choices: one file (no `[lineup]`, the API read-only),
or a host file with `[lineup] file` at a path the server's user may write, and a seed if
wanted. With no `[listen]` table the server checks no port (there is no firewall it knows
of); without a control group limit it checks no task count.

**Getting the API's changes back into the flake.** `GET /api/lineup.toml` (or
`totalblonder --config FILE --lineup`, which asks through the reload socket and works with
the API off) prints the lineup file the server runs, comments and all. Save it in the flake
(`hosts/nixark/totalblonder-lineup.toml`) and point `lineup.seed` at it: the flake then holds
exactly what runs, the next switch is a reload that changes nothing, and a reinstalled host
starts from it. To push an edited seed onto a running server: `curl -X PUT -H
"Authorization: Bearer $(sudo cat /var/lib/totalblonder/api-token)" -H
'Content-Type: application/toml' --data-binary @/etc/totalblonder/lineup-seed.toml
http://127.0.0.1:8090/api/lineup`, which is a reload with its report.

**Alternatives considered.**

- *One file that the API writes, seeded by Nix.* The host's plumbing (an interface, the
  telemetry address) would then be the API's too, and a change of it in the flake would
  never reach the server. Rejected: host changes must come from the host's configuration.
- *A layer of the API's changes over Nix's file* (Nix the base, the API's keys win). Every
  list (carriers, programs, inputs) needs merge rules by id, a removal needs a tombstone, and
  a change in the flake of a key the API has set is shadowed with no word. Rejected: the
  rule "each key in one place" has no merge and no shadow.
- *Nix owns everything, the API is read-only.* That is the `"nix"` mode; it does not meet
  the goal alone.
- *The server writes the change into the flake* (a commit to the repository). It would need
  the repository and a credential to push, on the production host. Rejected; the export is
  one command.

#### 13.5.5 Writing the lineup file

The server writes the file as a whole each time: a temporary file in the same directory
(`.lineup.toml.<pid>.tmp`, mode 0600, the unit's `UMask` gives the same), the text written
and `fsync`ed, `rename` over the file, and the directory `fsync`ed, so a crash leaves the
old file or the new one, never a part. **Comments and layout survive.** A JSON write is made
on the lineup's JSON (the part replaced, patched, added or removed), and the parsed file
(`toml_edit`) is then made to hold the result by the least change (`lineup::sync_table`): a
key whose value is as wanted is not touched, with its comments, its place and its layout; a
value that changes keeps its own decoration (the comment after it on its line); a table, an
inline table and an array of tables are changed in place, and an inline table stays
inline; an element of a list is matched by its id (else its place; an element whose id is
new takes the place of one whose id is no longer wanted, so a rename keeps its layout); a
key no longer wanted goes, with the comment above it; a new key goes after the last key the
schema has before it (`config::schema_order`, the loader's own types walked), indented as
the key-value line next to it, and a new table is inline when its neighbors are, or when it
holds values only and is not at the top (`video = { … }` among a carrier's keys, as the
example writes it; until 2026-12-08 such a table had no place in the file and was written
after every table that had one, `[carrier.video]` after the carrier's
`[[carrier.program]]`: `lineup::tests::a_new_element_s_table_is_written_among_its_keys`). So a whole
JSON `PUT` that changes one value changes one line, as a `PATCH` of that value does. Only
elements of a list put in another order lose their places in the file (they are laid out in
the new order). The result is read back and must be the lineup asked for; if it ever is
not, the file is written from the JSON, its layout lost, with a warning in the log. A write
whose lineup is the one that runs (the lineup `PUT` back as `GET` gave it, a part `PUT`
back, an empty merge patch) writes nothing: the reload says `unchanged`, `written` is
false and the ETag stays. A whole TOML `PUT` is the file, byte for byte. (Until 2026-12-06 a
whole JSON `PUT` or a merge patch of the root wrote the file anew from the JSON, comments
gone, keys sorted, inline tables made tables, and a write that changed nothing rewrote the
file and moved the ETag: the review's third and fourth findings.) A seed is copied the
same way. If the rename fails after the transaction applied, the server runs a lineup that
is not on disk: the answer is 500 with the report, and `/healthz` is degraded until a reload
or a write succeeds.

#### 13.5.6 The OpenAPI document, kept true

The document is written by hand and checked in (`crates/totalblonder/openapi.json`); the
server serves the file it was built with. Tests bind it to the code in both directions:

- *Every route.* The control API dispatches through one static table of routes
  (`control::ROUTES`: method and path template), and a handler registered at run time for a
  path not in the table is refused at registration. A test holds the table to the
  document's `paths` both ways: a route without an operation, or an operation without a
  route, fails.
- *Every key.* A test walks the loader's schema (`schema_keys`) for the lineup's tables and
  the document's `Lineup` schema, and holds the two sets of key paths and their JSON types
  equal.
- *Every answer.* The tests of the API validate every response body they get, and every
  request body they send, against the document's schema for that operation and status (a
  small validator of the JSON Schema keywords the document uses: `type`, `properties`,
  `required`, `additionalProperties`, `items`, `enum`, `$ref`, `oneOf`), so an answer that
  the code builds by hand (`serde_json::json!`, in `control.rs`, `config/explain.rs`,
  `reload.rs`) and the document cannot drift apart unseen.

**For a client generated from it** (the review of 2026-12-06, its seventeenth finding; the
UI reviewer's `openapi-typescript` client, redocly and spectral). The lineup's parts are
components a client names: `Carrier`, `Program`, `Video`, `Audio`, `Captions`, `Defaults`,
`Input` and each input kind, `Guide`, `Statmux`, `Overload`, `RatingSystem`,
`ModulatorPlan`, `RfModule`, with the loader's `required` keys, enums and bounds (a
program's `number` 1..=6, `short_name` at most 7 characters, the formats, the codecs) and
the example's words; a merge patch of each is typed (`…Patch`: every key nullable, nothing
required). The carriers and their programs have typed routes beside `{path}`
(`/api/lineup/carrier[/{carrier}[/program[/{program}]]]`, in `control::ROUTES` before
`{path}`, the same resources and handler). `GET /api/lineup` is JSON only, and the lineup
file is `GET /api/lineup.toml` (`?format=toml` is gone: the 400 says where it is). There is
one error shape, `{error: {code, message}}`, its `code` an enum that a test holds to every
code the code sends (the dispatch's 404 and 405, and a reload's 503, were text or another
shape); `servers`, tags, a description and a 4xx (431 at least) on every operation. Since
2026-12-07 the document has a bearer security scheme (`bearer`, HTTP `Bearer`), the default
`security: [{bearer: []}]`, and on each operation the `security` of its route's access (`[]`
on an open one) with a 401 `Unauthorized` (its `WWW-Authenticate`) where the token is needed;
`openapi_check::each_operation_s_security_is_its_route_s` holds them to `control::ROUTES`
both ways. redocly and spectral lint it clean, and the reviewer's client compiles against
the types generated from it.

**Why not generated from the code.** Generation (utoipa, schemars) needs a typed struct for
every answer, and the answers of `/api/config`, `/api/state` and the reload's report are
built by hand from the plan; the lineup's schema types hold `toml::Spanned` values and
defaults that the loader applies, which a generator would describe wrongly. Typing all of
them first is a large change of code that works, for a document that would still need its
prose written by hand. The checked-in document with the three tests is true by the same
measure a generated one would be, for the routes and keys, and stronger for the answers,
which are checked as sent.

#### 13.5.7 Not proven, open

- Liveness of a write: a write waits for the main thread at most 60 s, as `POST
  /api/reload` does.
- The race of a hand edit inside a write's transaction (§13.5.3) leaves a window of one
  comparison and one rename; it is detected after, not prevented.
- Authentication (§13.1, built 2026-12-07; open until then: the bind address was the access
  control): every route under `/api/` but `GET /api/channels` and `GET /api/auth`, and every
  method but `GET` and `HEAD`, needs the server's bearer token, made at the first start in
  `[control] token_file`. `file_dirs` and `[listen]` still bound what a client with the token
  can make the server read, write or listen on; an `[[input.hls]]` URL still makes the server
  fetch any address it reaches. Not proven: the token's secrecy outside the server (a
  browser's `localStorage`, a shell's history, a copy given to Prometheus); there is one token,
  with every right, and no expiry: a token is withdrawn by deleting the file and restarting.
  Plain HTTP: the token crosses the network in the clear, so the listener belongs on a network
  the operator trusts (a TLS proxy in front, if not).
- A page of another site in the operator's browser is refused writes (§13.1, 403
  `cross_origin`) and every route that needs the token (401: it has none). DNS rebinding
  reaches only the open routes (§13.1, "Any name"); the `Host` check of 2026-12-06 is gone.

- *What the web UI's drafts need beyond this section* (2026-12-06), none built. Covered
  here: writing the configuration with a dry run first (§13.5.3), and the lineup as
  structured JSON (§13.5.2: programs with their channel, names, carrier, format, rates, live
  and standby inputs). Not covered, all live state rather than configuration: the source a
  program uses now as structured data (today the gauge `program_source` in `/api/state`'s
  series); the modulator's desired and observed state per slot, the drift items, why a write
  is held back, the mode and the time left on a pause (the proposed `GET /api/device`); per
  carrier the statmux's state, per program complexity, granted and produced rate, the pool,
  what is committed, the null share and the audio and table bits (the proposed `GET
  /api/statmux/{c}`; today `encoder_rate_bps` is the granted rate, the delivery rate in
  force, and the produced rate is the rate of `encoder_bits_total`); an input's presence as a
  gauge; an alarm model (key, severity, origin, raised, new, acknowledged, cleared, and an
  acknowledge endpoint; the server's own conditions, a program on standby or the slate, the
  GPU at its limit, a step-down, are not alarms today); and the recent event log over the API
  (logs go over OTLP only). **Built since, in §13.7** (`/api/live`, `/api/alarms`, `/api/events`), but the
  modulator's desired and observed state, in §13.7.1 (`/api/modulator`).

#### 13.5.8 Endpoint reference

The OpenAPI document (`GET /api/openapi.json`, `crates/totalblonder/openapi.json`) is the
reference; this is its index. Every route is in `control::ROUTES`, and nothing else is served.
Every route here needs the token (§13.1) but `/healthz`, `/api/auth`, `/guide.xml`, the web
UI's, `/api/channels`, `/stream/{program}` and the player's; without it, 401 `unauthorized`.

| Method | Path | What | Answers |
|---|---|---|---|
| GET | `/healthz` | `ok`, or `degraded: ` and why | 200 text |
| GET | `/api/reloads`, `/api/reloads/{id}` | the last 32 reloads, one by its id, as they stand | 200 JSON, 404 |
| GET | `/api/metrics` | Prometheus text | 200 |
| GET | `/api/state` | every series as values, and the parts' documents | 200 JSON |
| GET | `/api/config` | the plan that runs, explained (the host's keys read-only), with `reload` | 200 JSON |
| GET | `/api/openapi.json` | the OpenAPI 3.1 document | 200 JSON |
| GET | `/api/auth` | where the token is: `{token_file}` (open, no token) | 200 JSON |
| POST | `/api/reload[?dry_run=1\|true]` | reload the host file and its lineup file | 200, 202, 409, 422, 500: the report |
| POST | `/api/program/{id}/source?force=standby\|slate\|auto` | force a program's source (every program that runs) | 200, 400, 404 JSON |
| POST | `/api/modulator/pause[?minutes=N]`, `/api/modulator/resume` | the supervisor's writes and Administrator logins are held, and go on (§10.2 "Pause") | 200, 400, 404 text |
| POST | `/api/modulator/writes/resume` | halted writes go on (why: `/api/state` `modulator_writes`) | 200, 400, 404 text |
| POST | `/api/gpu/calibrate` | time the kernels now (disturbs the output) | 200, 409, 500 text |
| GET | `/guide.xml` | the guide as XMLTV | 200, 503 |
| GET | `/api/live` | the plant now (§13.7): carriers, programs, inputs, the GPU, health, alarms | 200 + `ETag`, 304, 503 |
| GET | `/api/alarms` | the alarms (§13.7) | 200 + `ETag` |
| GET | `/api/modulator` | the box's 16 slots, desired against observed, drift, mode, pause, held-back reasons (§13.7.1) | 200 + `ETag`, 404 |
| POST | `/api/alarms/ack[?through=N]`, `/api/alarms/{key}/ack[?seq=N]` | acknowledge all, or one | 200, 404, 409 `changed` |
| GET | `/api/events[?since=N]` | the event log after an id | 200 |
| GET | `/`, `/ui`, `/ui/`, `/ui/{path}` | the web UI (§13.8): `/` and `/ui` 308 to `/ui/` | 200 text, 308, 400, 404 |
| GET | `/api/channels` | the programs on the air (§13.6) | 200 JSON |
| GET | `/stream/{program}` | a program's stream, by its id, as it goes out on the cable (§13.6) | 200 chunked `video/mp2t`, 404, 503 |
| GET | `/player`, `/player/`, `/player/{path}` | the player's files (§13.6): `/player` 308 to `/player/` | 200, 308, 400, 404 |
| GET | `/api/lineup` | the whole lineup, JSON | 200 + `ETag` |
| GET | `/api/lineup.toml` | the lineup file as it is (TOML) | 200 + `ETag` |
| GET, POST | `/api/lineup/carrier` | the carriers (`Carrier[]`); add one | 200; write answers |
| GET, PUT, PATCH, DELETE | `/api/lineup/carrier/{carrier}` | one carrier (`Carrier`, `CarrierPatch`) | 200, 404; write answers |
| GET, POST | `/api/lineup/carrier/{carrier}/program` | its programs (`Program[]`); add one | 200; write answers |
| GET, PUT, PATCH, DELETE | `/api/lineup/carrier/{carrier}/program/{program}` | one program (`Program`, `ProgramPatch`) | 200, 404; write answers |
| PUT | `/api/lineup` | replace the lineup (JSON, or TOML with `Content-Type: application/toml`) | write answers |
| PATCH | `/api/lineup` | merge patch of the lineup | write answers |
| GET | `/api/lineup/{path}` | a part: table, element, list or value | 200 + `ETag`, 404 |
| PUT | `/api/lineup/{path}` | replace a part; add an element named by id | write answers |
| PATCH | `/api/lineup/{path}` | merge patch of a table or an element | write answers |
| POST | `/api/lineup/{path}` | append an element to a list of tables | write answers |
| DELETE | `/api/lineup/{path}` | remove a key (its default) or an element | write answers |

*Write answers*: 200 applied, unchanged or planned (201 with `Location` for a `POST` that made
an element); 202 started; 409 refused, or `exists`,
`lineup_edited`, `no_lineup_file`; 412 `precondition_failed`; 428 `precondition_required`; 422 invalid, `id_mismatch`,
`id_needed`; 400 `bad_body`; 404 `not_found`; 405 `not_a_table`, `not_a_list`, `method`; 413;
415 `unsupported_media_type`; 500 failed or `lineup_not_written`; 503 `busy`; 400
`bad_query`; 201 a `POST` that made an element, with `Location`. A reload's outcome is the body
`{report, etag, written}`; a request's own error is `{error: {code, message}}`. Every write
takes `?dry_run=1` (or `true`) and `If-Match`; a query key a route does not take, or a value
it does not have, is 400 `bad_query`. `GET /api/lineup` takes `format=json|toml`, a part
`format=json` only. A body with no `Content-Type`, or curl's default for `-d`
(`application/x-www-form-urlencoded`), is read as JSON (found in use: `curl -d` alone was
refused 415). A body that is not JSON is 400 `bad_body` placed by line and column of the
request body; one that reads as TOML sent with no type gets the hint to send `-H
'Content-Type: application/toml'`, a word not quoted the hint to quote it. A whole lineup in
TOML that does not parse is 400, the request's fault (it was a reload's 422). The loader's
messages name no Rust type (`expected a whole number 0..=65535`, not `expected u16`), and a
short name's limit is in characters. An error located in the lineup names the line of the lineup the request would
make, which is not on disk when the write is refused.

**Built as designed, with these findings.** The validator of §13.5.6 found two answers of the
first document missing (415, and the dispatch's own 405 for a method a route does not take,
now described in the document's introduction). A mutation of each binding was caught: a
route dropped from `ROUTES`, a key dropped from the document's `Lineup` schema. An RTMP input
added through the API with no `[input_secrets]` entry was refused with that reason before its
port was checked (the loader's order); since 2026-12-08 the server makes its key (above).

### 13.6 The virtual tuner **[built 2026-12-06]**

A desktop browser picks a channel of the headend and watches it live. The browser is sent
the program's transport-stream packets as they go out on the cable, and decodes them itself
(a WASM MPEG-2 and AC-3 decoder and a JavaScript player, served as static files). The server
side is routes of the control API (§13.1, one origin), always on and open, with no token
(`tuner.rs`; the tap is
`tb_output::tap`).

**Where the packets come from.** Each carrier's mux thread shows every packet it makes to its
tap, beside the self-check (§11.2), after the mux and before the pacer
(`Feeder::pump_tap`). The tap keeps one viewer per stream being watched: a PID filter and a
ring of `ring_packets` packets that the viewer's own thread empties into its socket. What the
mux thread does for the tap never waits and allocates nothing per packet:

- The ring has one producer (the mux thread) and one consumer (the viewer's thread) and holds
  its packets in atomic words, with no lock. A push reads the consumer's position, writes one
  slot and publishes it, or counts a drop when the ring is full. Nothing in a push waits on
  the reader. A viewer that never reads costs the mux thread one count per packet.
- The ring and the filter are made on the viewer's thread when it connects. The mux thread
  takes a new viewer from a bounded channel once per pump (`try_recv`) and lets go of one
  whose reader has gone, or whose program has left the carrier, once per pump.
- Tests pin both: a million pushes into a ring nobody reads, two threads that push and pop
  with no packet torn, lost uncounted or repeated, and a counting allocator over 180,000
  packets through a tap with two viewers, one of them with a full ring (`tests/tap_alloc.rs`:
  no allocation). The end-to-end test runs a carrier of the example plant in real time, with
  its tables, its pacer and the self-check, and a viewer over HTTP.

**Which packets.** The filter follows the tables on the wire, as a receiver does (H.222.0
§2.4.4): the program's PMT PID is the one the last PAT on the wire gives it, and its PCR PID
and elementary streams are the ones its last PMT lists, each from the packet it arrives in. A
section is followed only when it is whole, its CRC holds and `current_next_indicator` is 1. So
a reload that moves the program's PIDs, or a PMT that changes (a codec switch, a track added,
§7.8), is followed with nothing told to the tap, at the same packet as a TV follows it. The
other way, from the carrier's plan, would have to be kept in step with each PMT change at the
access unit where the mux makes it, and would trust the plan where the wire is what the
viewer must decode.

Kept: the PAT (rewritten, below), the PMT PID, the PCR PID, the elementary streams, and PSIP
made from the carrier's (below): the MGT, the VCT, the STT and the RRT on 0x1FFB, and EIT-0
to EIT-3 of the viewed channel, which give a player the channel's name, the time and 12 hours
of its guide. Left out: the other programs' PMTs and streams, the null packets, the other
channels' EITs, EIT-4 and later, and the ETTs. Each kept PID's packets begin at a packet that starts a section
or a PES packet (`payload_unit_start_indicator`), and nothing of a PID goes before that
packet: a packet with no payload (a PCR alone) waits for its PID's first unit. Such a packet
carries the continuity counter of the last payload packet of its PID (the counter does not move
without payload, H.222.0 §2.4.3.3), which before the first unit is a packet left out, so the
viewer's first payload packet would follow it with a jump (fixed 2026-12-06; it was one
CC-ERROR on the PCR PID at the start of a viewer stream). Setting discontinuity_indicator on
the first packet instead would announce a new time base on the PCR PID (§2.4.3.5). The first
PCR the viewer gets comes with or after the PCR PID's first unit (on the video PID, at most one
picture later); the player takes no time from the PCR. The stream begins with the PAT, and every packet but the PAT goes out byte for byte
as it went out on the cable. A whole PAT without the program, after one that listed it, ends
the stream (the program has left the carrier); so does the carrier's end.

**The PAT is rewritten.** The tap sends a PAT that lists the program alone: the carrier's
`transport_stream_id` and `version_number`, one section, its CRC made anew, and a continuity
counter of its own on PID 0 (the tap makes these packets, so it counts them). Why: the stream
carries one program, and its PAT should say so (H.222.0 §2.4.4.3: the PAT lists the programs
of the stream). With the carrier's PAT, a player looks for the other programs, whose PMTs and
streams never come: ffmpeg probes every program the PAT lists before it plays, and VLC offers
them as programs to choose. With a single-program PAT, the URL plays in VLC or ffplay too. The
cost is one table that is not the cable's byte for byte; the PMT, the streams and PSIP are.

**What the stream is, and how to check it** (settled 2026-12-06). "Byte for byte" is said of
each packet, not of the stream's timing. The viewer's stream is a *partial transport stream*
(ETSI EN 300 468 §7.0: a subset of the data streams of the original, which may have temporal
discontinuities). Its PCRs are the carrier's, unchanged, but the bytes between them are
fewer, and H.222.0 defines each byte's arrival time from the PCRs and the count of bytes of
the complete stream between them (§2.4.2.2, equations 2-4 and 2-5). So the viewer's byte
positions do not give the schedule the mux built, and read as a complete transport stream the
viewer's stream breaks the T-STD that the carrier keeps: its packets arrive, by its own
positions, in bursts the mux never sent (TSTD-TB-OVERFLOW on the video PID, the audio's
buffers, the PAT and PCR intervals). H.222.0 says that turning a multi-program stream into a
single-program one "may necessitate the correction of PCR values" (Introduction, Figure
Intro. 3); the tap does not correct them, and over HTTP no receiver clocks the stream by
them: the player paces by the audio's PTS. The stream is therefore not held to the T-STD as
sent, and is checked with `tb-ts-verify --partial`, which leaves out the 37 rules that
measure arrival times (each listed with what it measures in
`docs/notes/ts-conformance-rules.md`), keeps every rule of content (continuity, sections and
CRCs, the PMT and descriptors, PES syntax, PTS and DTS, PCR values, PSIP and the cross-checks
between the tables), and adds that the PAT lists exactly the programs present
(PARTIAL-PAT-PROGRAM), that every PID is one the tables reference
(PARTIAL-PID-UNREFERENCED), and that every PID the MGT lists carries packets
(PARTIAL-MGT-PID). Measured 2026-12-06 on bagel: the carrier of a two-program plant
(1080i and 480i from one file input) passes as a complete stream; program 1 filtered out of
it by a script written from H.222.0 (not from the tap) fails the T-STD with the other
packets taken out (25 TSTD-TB-OVERFLOW on the audio PID, MB, EB and B findings), and passes
it with them replaced by null packets, every kept byte at its place; the server's own viewer
stream of the same program at the same time fails the same rules in the same numbers, and is
99.96 % the carrier's packets in order. Run on viewer streams, `--partial` finds no fault of
timing and two of content, both the tap's and both fixed (above): the continuity error at
the start, and PSIP that described the carrier.

**The PSIP is made for the viewer** (2026-12-06; before, 0x1FFB went byte for byte, and
its VCT named the carrier's other programs as channels of the viewer's stream, and its MGT the
carrier's EIT PIDs, none of whose packets the viewer got). A/65 asks of a transport stream's
PSIP that it describe that stream: the VCT "at a minimum" the programs embedded in it
(§1.1.1, §1.1.2), a channel "not currently present in the Transport Stream" with
program_number 0 (§6.3.1), the MGT the PSIP tables included in it (§1.1.2, §6.2). The tap
(`tb_output::tap::Psip`):

- **VCT** (current; TVCT or CVCT): cut to the viewed program's channel (its program_number
  and the stream's channel_TSID), one section, with ETM_location 00 since no ETT goes to the
  viewer (A/65 Table 6.6). Dropping the other channels, rather than keeping them with
  program_number 0, is what §1.1.2's minimum asks; channels marked inactive would still be
  offered by a receiver as channels that do not play. Next VCTs are not sent.
- **EIT-0 to EIT-3**: the viewed channel's instances (its source_id) alone, on their PIDs,
  each event's ETM_location 00 (Table 6.12). The first four EITs are A/65's minimum for a
  terrestrial stream (§5.1, Requirement 4); on cable none is required (§1.1.2), but an MGT on
  cable lists 2 tables or more (§6.2), and a VCT alone is 1. EIT-4 and later, and every ETT,
  are left out: the guide's 12 hours are what a player shows first, and the ETTs would need
  their ETMs found per event.
- **MGT**: the carrier's entries on 0x1FFB (the current VCT, RRTs) and EIT-0 to EIT-3, each
  with number_bytes of what the viewer gets; the rest left out. It goes only once the viewer
  has the VCT and every section of each EIT it lists, at the versions it lists; until then the
  carrier's MGT is held, not sent (at a join, up to an EIT-3 cycle). An EIT goes only on a PID
  that an MGT the viewer was sent names, so nothing in the viewer's stream is unreferenced.
- **STT, RRT**, and any other section on 0x1FFB: as they are.
- **Versions**: each made table takes its source's version_number, so it takes a new one when
  its source does and not otherwise (A/65 §6.2, §6.3.1, §6.5: content changes with a new
  version). A change to another channel gives the viewer the same VCT under a new version:
  legal, a needless reload. The MGT's sizes change only with the versions of the tables they
  measure, which the carrier's MGT lists anew under a new version of its own, and the held MGT
  keeps one version to one content. The CRCs are made anew.
- **Packets**: each section from the start of a packet of the tap's own (pointer_field 0, so
  the MGT starts a packet as A/65 §6.2 asks), stuffed with 0xFF, with the tap's continuity
  counters on 0x1FFB and on each EIT PID.
- **Cost on the mux thread**: buffers made with the viewer (on its thread); per packet of
  0x1FFB and EIT-0 to EIT-3 (a few dozen a second), a copy into a section; per VCT, MGT or EIT
  section of the viewed channel, one table made (one CRC over at most 4 KiB). Measured on
  bagel (`tests/tap_cost.rs`, 22 s of a two-program carrier, release build): 28.3 ns per
  carrier packet with one viewer and 36.7 with two, against 28.0 and 37.6 before: no change
  that a measurement shows. No allocation (`tests/tap_alloc.rs`, now with an MGT, a CVCT and
  EITs in its carrier).
- **Measured** on bagel, 2026-12-06, the live server with two programs (1080i and 480i from
  one file input): eight viewers joined at random moments, 20 s each, alternating programs,
  all pass `tb-ts-verify --partial --fail-on S4 --psip-pid-timeout 10` with no finding; each
  stream's MGT lists its CVCT and EIT-0 to EIT-3 (number_bytes 65 and 50 each), its CVCT the
  one channel. In headless Chromium the player played both programs, 20 s each, four times,
  with no continuity error, transport error, concealed macroblock or syntax error; its first
  frame came 1.27 to 2.00 s after the start (mean 1.62 s), against 1.36 to 1.81 s (1.54 s)
  with the tap before this change, a difference within the spread of where in the GOP a
  join lands.

**The routes** (2026-12-06; before, a listener of its own on `[tuner] bind`, port 8092 by
default, with the player at `/`). Viewing is routes of the control API (§13.1, §13.5.8, the
OpenAPI document's tag `viewing`), served wherever the API is, by the server's HTTP runtime; a
viewer takes a task of that runtime, not a thread. Open (§13.1): no token, so whoever reaches
the listener may watch every channel (the owner's decision, 2026-12-07). The viewing
listener (`[tuner] bind`) and `[tuner] enabled` are gone since 2026-12-07. `[tuner]` is a
host table (§13.5.1).

| Request | Answer |
|---|---|
| `GET /stream/{program}` | The program whose id (the lineup's `id`, unique across the plant, §13.2) is `{program}`, percent-encoded as one path segment, from the carrier it is on in the plan that runs, as a chunked `video/mp2t` response, from its PAT on; every chunk is whole 188-byte packets. 404 for an id not on the air; 503 over `max_viewers` (counted in `tuner_refused_total`) or when the carrier's mux thread is not running |
| `GET /api/channels` | JSON, one element per program of the plan that runs, in carrier and program order, its keys the lineup's names (as `/api/live` has them): `{"id": <the program's id>, "carrier": <the carrier it is on now>, "number": <program_number>, "virtual_channel": "<major>.<minor>", "short_name": <the VCT's short name>, "url": "/stream/<id>"}` (the schema `Channel`; `virtual_channel` is written as the lineup and the UI write it, `"50.1"`) |
| `GET /player/…` | The player's files from `player_dir`: `/player/` is `index.html`, `/player` is 308 to it; `text/html`, `text/javascript` (`.js`, `.mjs`), `application/wasm`, `text/css`, `application/json` and a few image types by extension. Only a regular file whose real path is under the directory's real path: no listing, no `..` or `.` segment, no percent-encoding (refused, 400), no symbolic link out (404). Without a directory, 404 with a message that says the player is not installed |

They answer as every route of the API (§13.5.6): an error is the API's JSON form with its codes
(`not_found`, `bad_query`, `bad_request` for a path the player's files refuse, `method`,
`too_large`, `busy` for every 503); `HEAD` is a `GET`'s head (a stream's `HEAD` checks the
program and takes no viewer); a query on `/api/channels` or a stream is refused (400
`bad_query`), never ignored, while a player file takes any (the page reads its own,
`?embed&stream=/stream/<id>`, `bench.html?file=…`); another method is 405 with `Allow: GET,
HEAD`; the limits are the API's (§13.1).

The player's files have `Content-Security-Policy: default-src 'self'; script-src 'self'
'wasm-unsafe-eval'; worker-src 'self'; style-src 'self'; img-src 'self' data:; connect-src
'self'; frame-ancestors 'self'; base-uri 'none'; form-action 'none'` (`tuner::PLAYER_CSP`: its
own scripts, the WebAssembly decoder compiled, its decode worker and audio worklet, framed
only by its own origin, which the web UI's viewer is), `X-Content-Type-Options: nosniff`,
`Referrer-Policy: no-referrer` and `Cache-Control: no-cache`. The listener of the tuner sent
`Cross-Origin-Opener-Policy`, `-Embedder-Policy` and `-Resource-Policy` with every answer, for a
cross-origin isolated page; the player is single-threaded and uses no shared memory, and
isolation would stop the UI from framing it, so they are gone. `player_dir` is the build's
`TB_PLAYER_DIR` (read at compile time, for the Nix package to set) unless the file names one.

**A stream names its program, not its place** (2026-12-06; before, `/stream/{carrier}/{program_number}`).
The URL is the program's id, looked up in the plan that runs at each request, so a program
that a reload moves to another carrier, or gives another number, keeps its URL. A stream
that runs across such a reload **ends**: every 100 ms it asks whether the plan that runs
still has its program at the carrier and number it joined, and when not, its body is closed
whole (the last chunk, then the chunked body's end) and the log says why. It ends too when
another program takes its place (the same carrier and number, another id), whose packets
would otherwise go on under this program's URL: the carrier's PAT then lists that number
throughout, so the tap (which ends a viewer when the PAT stops listing its number) does not
see it. A client asks the same URL again and gets the program from its new carrier. The
stream does not follow the program in place: the new carrier's packets are another transport
stream (its own PAT version and transport_stream_id, continuity counters and PCR time base,
and the program's PIDs, which follow its number), which a player would see as errors
mid-stream without a `discontinuity_indicator` the tap cannot add byte for byte. The plan
that runs is replaced when a reload's step is applied, before the mux threads take it, so a
stream ends at most 100 ms after its program's move is decided, and a reload that holds the
program on the wire a while (§13.4) ends it early, never late by more than that.
(`tuner::tests::a_program_that_moves_keeps_its_url`.) The web UI's viewer and the player
then say "The stream ended."; Watch again plays the program from its new place.

**A slow viewer.** The viewer's stream is the response's body, fed by a task of its own
(`tuner::pump`): while the body has room for a chunk, it takes what the ring holds as one
chunk (at most 512 packets), looking every 10 ms; while the connection has not taken the last
chunk, it takes nothing from the ring, so the backpressure is the socket's. Its socket's send
buffer is 256 KiB, so a viewer that falls behind fills its ring soon and loses packets there
(counted in `tuner_packets_dropped_total`, every 10 ms while it is behind), never in a queue
another viewer, a request of the API or the mux shares. A viewer whose socket takes nothing
for 10 s, or whose stream has had nothing for 10 s, is closed.
The player sees a lost packet as a continuity error and resynchronizes at the next unit.

**Settings.** `[tuner]`: `max_viewers` (8, 1 to 256), `ring_packets` (8192, 64 to
1,048,576: 8192 packets are about 0.6 s of a 19 Mbit/s program, 1.5 MiB), `player_dir`.
Viewing is always on (2026-12-07; on by default since 2026-12-06): it costs nothing
without a viewer (each carrier's mux looks at an empty queue once per pump, the tap
allocating nothing) and at most `max_viewers` rings with one; and the web UI's viewer needs
it. A reload changes every key (§13.4): `max_viewers`, `ring_packets` and `player_dir` are
read from the plan that runs at each request (in place: a stream that runs keeps its ring; a
lower `max_viewers` refuses the next viewer, not those watching). Every carrier has a tap, so
that a reload can turn viewing on. The listener has no thread of its
own: its viewers and requests are tasks of the HTTP runtime (§13.1), whose threads are counted
once in the tasks a plan needs whatever `max_viewers` is.

**Metrics** (§11.3): `tuner_viewers`, `tuner_refused_total`, and per carrier and program
`tuner_packets_sent_total{carrier,program}` and `tuner_packets_dropped_total{carrier,program}`
(the streams of every viewer of the program summed; made at its first viewer).

**The player** (`crates/tb-player`, built by `nix/wasm.nix`, the Nix package `player` and
the server's `TB_PLAYER_DIR`). The page decodes the program itself, with this project's code
compiled to WebAssembly: the transport stream is demultiplexed by `tb-tsin` (the server's
own input demuxer), the video decoded by `tb-m2v-decode` (H.262 MP@ML and MP@HL: field
pictures, 16x8, dual prime, an IEEE 1180 IDCT, concealment of lost slices; it reads the
syntax with `tb-m2v-parse`, the parser the conformance verifier uses), the audio by
`tb_ac3::player` (AC-3 and E-AC-3 substream 0, Lo/Ro by A/52 §7.8.2, line-mode DRC by
§7.7.1.1). No libav anywhere: ffmpeg is only an oracle of the decoders' tests and of the gate.

The page chooses the video's decoder by the PMT's `stream_type`: 0x02 (MPEG-2) is decoded
in the module as above; 0x1B (H.264: the x264 programs, §8, and H.264 passthrough, §9.4) by
the browser's own decoder, WebCodecs `VideoDecoder` (the hardware decoder where the browser
has one; this project has no H.264 decoder of its own):

- The module demultiplexes as for MPEG-2 and makes the access units ready
  (`tb-player/src/h264.rs`, with `tb-h264`'s access unit assembler): each one's NAL units
  with 4-byte lengths, without its delimiter and parameter sets (ISO/IEC 14496-15 §5.3.2);
  the parameter sets in an `AVCDecoderConfigurationRecord` (§5.3.3.1), the decoder's
  `description`, with the codec string `avc1.PPCCLL` from it (RFC 6381 §3.3). Chrome,
  Firefox and Safari all take this form; Annex B only some of them. New parameter sets are
  a new configuration, taken at the next key access unit.
- Its time: the PTS of the PES packet it starts in (H.222.0 §2.4.3.7), else the one before
  plus its display duration. Key: an IDR picture, or an I picture with a recovery point SEI
  whose `recovery_frame_cnt` is 0. The decoder starts at a key access unit and starts again
  at the next one after an error. Two coded fields go to it as one access unit.
- Its display, in the terms the page shows MPEG-2 by: from the picture timing SEI's
  `pic_struct` (H.264 Table D-1: 3 and 4 an interlaced frame top or bottom first, 5 and 6
  with the first field repeated, 7 and 8 frame doubling and tripling), else progressive with
  `frame_mbs_only_flag`, else interlaced in the order of the fields' order counts. The
  server's interlaced H.264 is MBAFF with `pic_struct` (`tb-encworker`), which the decoder
  gives as a woven frame: the page shows it a field at a time, as an MPEG-2 frame.
- Each decoded `VideoFrame` goes to the page as it is (transferred), which uploads it into a
  texture (`texImage2D` takes a `VideoFrame` in Chrome and Firefox, whatever its format:
  I420 or NV12 from Chrome, BGRX from Firefox) and closes it at once; the browser converts it
  to R'G'B' by its colour space, and the deinterlacer picks its field lines from that texture
  as from MPEG-2's planes. The same clock and timing as MPEG-2. A frame holds one of the
  decoder's output buffers until it is closed, so the access units wait in the worker, coded
  (at most 600, 10 s at 60 Hz; the socket is not read past 150), and go into the decoder only
  while the page holds or has on the way fewer than 12 frames (200 ms at 60 Hz) and fewer than 16
  are inside it: decoded just in time, a bounded number held. (Copying each frame out of the
  `VideoFrame` instead, as the first version did, failed in Firefox, which decodes to BGRX,
  and cost 1.8 ms a frame in software and 5.4 ms a frame from the card in Chrome.)
- A browser without WebCodecs, or whose decoder fails three times without a frame between,
  shows "This browser can't show this channel's video." on the page, and the readouts carry
  it (the UI's viewer shows it, §13.8); the sound plays on. A page that is not a secure
  context (plain HTTP by a LAN address or a name; `http://127.0.0.1` and `localhost` are
  secure) has no `VideoDecoder`: WebCodecs' interfaces are `[SecureContext]` (W3C WebCodecs
  §4), and Chromium's and Firefox's IDL declare it so (Chromium 157 and Firefox 159 on bagel,
  2026-12-07: `typeof VideoDecoder` is `"undefined"` by the LAN address, `"function"` by
  `127.0.0.1`). There the page shows "This browser can't show this channel's video here: it
  needs HTTPS or localhost." and the sound plays on; MPEG-2, decoded in the module, plays.
  (Media Source Extensions are not `[SecureContext]` and could carry H.264 to a `<video>`
  element over plain HTTP, remuxed to fragmented MP4 and timed by that element: not built.)

- A worker fetches `/stream/...` as a `ReadableStream`, writes it into the module's memory,
  and posts frames and PCM to the page with their buffers transferred. It stops reading (the
  socket holds the stream) while the page holds more than 45 frames (66 where the sound plays
  through the script node, below).
- **Audio is the master clock.** An AudioWorklet plays a ring of PCM from a cushion of 0.4 s
  and counts the samples it plays; with the PTS of the PES packet each syncframe started in,
  that is the PTS being heard (less the output latency). A gap in the audio up to 2 s is
  filled with silence; a larger jump of its PTS re-anchors the clock. Without audio the
  page's own clock runs from the first frame.
- **Without a secure context** **[built 2026-12-07]**. `BaseAudioContext.audioWorklet` is
  `[SecureContext]` (Web Audio API 1.1 §1.1.1), so a page reached over plain HTTP by a LAN
  address has none. There the same ring (`web/audio-ring.js`, one implementation for both)
  runs on the page's thread in a `ScriptProcessorNode` of 8192 samples (`createScriptProcessor`
  has no such restriction; deprecated, in Chrome and Firefox), with the same cushion, flush,
  clock, A/V offset, buffer and underrun readouts and "Click for sound". Each buffer is filled
  before it is heard and reported as the samples before it with its `playbackTime`, so the
  clock counts the node's delay and the A/V offset does not see it. A buffer the page's
  thread did not fill in time (its `playbackTime` 1.5 buffers or more past the one before)
  is counted as an underrun. The readouts' `audioPath` is `"worklet"` or `"script"` (the UI's
  viewer shows it, §13.8).
  - *The buffer's size* (measured in headless Chromium 157 on bagel): with the page's thread
    held once a second, 2048 samples lost buffers at 40 and 70 ms, 4096 and 8192 none up to
    150 ms; with all 16 CPUs held by busy loops for 45 s, 4096 lost 287 buffers, 8192 lost
    38, the worklet (on the audio thread) none of its own (one underrun, the stream's).
  - *Its cost* is latency: a buffer is filled 170 ms before it starts to be heard and plays
    for 170 ms, so its samples leave the ring 170 to 340 ms before they are heard, where the
    worklet takes them as they are played. The sound, the picture timed by it, a click for
    sound and another audio track are that much later than by a secure context. The picture
    waits in the page for it (480i29.97, in two pairs of runs: 25 to 28 and 29 to 35 frames
    held, 15 to 17 and 23 to 26 through the worklet), so the worker is told to stop reading
    the socket only past 66 frames instead of 45 (two buffers' more at 60 Hz).
- **Video by PTS.** A frame is shown while the clock is within its display period: one frame
  period, or with `repeat_first_field` three fields (an interlaced sequence) or two or three
  frame periods (a progressive one, by `top_field_first`; H.262 §6.3.10). A frame whose time
  has passed is dropped (counted); a frame 5 s off the clock re-anchors the video.
- **Display.** WebGL2: the three planes as R8 textures, Y'CbCr to R'G'B' by the stream's
  `matrix_coefficients` (BT.709, or BT.601 for 5 and 6; without a colour description BT.601
  up to 576 lines, BT.709 above), limited range. An interlaced frame is shown a field at a
  time at field rate, in the order `top_field_first` gives (the first field a third time with
  `repeat_first_field`), motion-adaptive: a line the field lacks is the other field's line
  where the picture is still (the luma of the 3x3 samples about it differs from the frame
  before by less than 5 of the 255 code values; from 15, all motion), else interpolated from
  the field's own lines (bob). A bob alone moves every horizontal edge of a still picture by a
  line each field. A frame with `progressive_frame` (a still of the server's: the slate) is
  shown whole.
- **Display aspect.** The canvas is sized by the picture's display aspect: MPEG-2's
  `aspect_ratio_information` (4:3, 16:9, 2.21:1), H.264's sample aspect ratio as the
  browser's decoder applies it.
- **Audio the browser does not play yet** (no click on the page, its autoplay rule) is
  dropped, not queued, and the page's clock runs meanwhile; embedded, the page offers
  "Click for sound" until it plays.
- **Stats** on the page: the video codec, decode time per frame (MPEG-2: in the module;
  H.264: the worker's demultiplexing and copy, the decoding being the browser's, beside its
  latency from `decode()` to the frame), the upload time per frame, frames shown and dropped, the A/V offset (the clock
  less the PTS of each frame as it is first shown), the video and audio buffers, audio
  underruns, continuity and transport errors, concealed macroblocks, syntax errors,
  re-anchors.
- **Captions** **[built 2026-12-06]**. The module decodes every CEA-608 channel (CC1 to
  CC4) and every CEA-708 service the program's pictures carry, with `tb-captions`' decoders
  (`tb-player/src/captions.rs`): the `cc_data()` of MPEG-2 picture user data (A/53 Part 4
  §6.2.3, 'GA94' type 0x03; `tb-m2v-decode` hands each frame its picture's constructs,
  `Frame::cc_data`) and of H.264 `user_data_registered_itu_t_t35` SEI (SCTE 128-1 §8,
  `tb-h264`'s parser). A `cc_data()` with `process_cc_data_flag` 0 is discarded (CTA-708-E
  §4.3). The constructs are taken in display order (CTA-708-E §4.3.3 NOTE): MPEG-2 frames
  leave the decoder in that order; H.264 access units arrive in decoding order and wait,
  sorted by PTS, until the DTS of the access unit being decoded reaches their PTS (H.222.0
  §2.4.3.7: nothing decoded later can be shown earlier), or, with no DTS, while more than 17
  wait. Each change of the chosen service's screen goes to the page with the PTS of the
  picture that made it, and the page draws it when the frame on screen reaches that PTS: the
  captions follow the frame displayed, not their arrival. Drawn over the picture in the
  safe-title area (the middle 80 %, CTA-708-E §8.2): CEA-608 rows 1 to 15 of 32 columns in
  pop-on, roll-up and paint-on (the decoder's two memories); CEA-708 visible windows at their
  anchor point and position on the 210 by 75 grid (160 by 75 at 4:3) or in percent, their
  rows and columns, the pen's place in them and the window priority (§8.4.2 to §8.4.6).
  **Styles drawn** (2026-12-06), as the decoders model them: CEA-608 each character's color
  (the seven of PACs and mid-row codes, black from FA), italics, underline, flash (Flash On,
  turned off by a mid-row code, 47 CFR 79.101(h)(1)), and the background color and opacity
  of CTA-608-E §6.2 Table 3 (opaque, semi-transparent, transparent; cells never written and
  transparent spaces draw nothing). CEA-708 each character's pen (foreground, background
  and edge colors, their opacities solid, flash, translucent and transparent, edge type,
  font style as a CSS family, pen size, sub- and superscript, italics, underline; text tag
  15 not drawn, §8.5.9), and each window's fill color and opacity, border type and color,
  and justification (rows centered, right or full justified across the window); the
  predefined window and pen styles of §8.4.12 Tables 26 and 27; print and scroll in all
  eight directions of Table 24. A 708 level is drawn 0, 0x80, 0xE0, 0xFF per component
  (Table 31's dark, normal, bright: white (2,2,2) reads as white), CEA-608's colors as Table
  30's (the same white). Flashing text and fills blink once a second (79.101(h)(2): "at least
  once per second"), and stay on under `prefers-reduced-motion`. Not drawn: smooth
  scrolling, the display effects fade and wipe (snapped, §9.9.6), the 708 Delay command,
  CEA-608 text mode and XDS, and C.7's rule that a character takes the attributes of the one
  to its left. Checked in Chromium (2026-12-06, a local plant on bagel: a 480i MPEG-2
  program with a styled SubRip file, a 720p H.264 program with a styled WebVTT file): on CC1
  and service 1 the yellow, cyan, red underlined, magenta italic, blue and ASS-yellow words,
  the top, top-left and right-aligned cues (the right edge at column 32); on the WebVTT
  program the default classes, the style sheet's white on translucent blue, `bg_red`, the
  `line:0`, `align:end position:90%` and `line:50%,center position:20%` cues where the
  settings put them; flash blinking at 1 Hz on a test span. **Found:** a 480i program with
  `aspect = "input"` whose input is 16:9 keeps the 4:3 CEA-708 grid its captioner was made
  with (`video::captioner` takes `Format::aspect` of the configured format) while the
  pictures say 16:9, so a receiver places its windows on the 210-column grid by 160-column
  coordinates (centered windows left of center). Fixed since: the hub tells the captioner
  the aspect of each frame it codes, and when it changes (a new stream of the other aspect,
  §8.2) a new captioner on the other grid goes on from the same point of the cues' clock
  (`video::Subtitles::picture`; tests `the_708_grid_follows_the_frame_s_aspect`,
  `without_a_live_input_the_cues_go_on_over_a_grid_change`).
- **Caption choice.** The services offered are those the pictures carry (a CEA-608 channel
  once a command that starts a caption style, RCL, RU2 to RU4 or RDC, is sent on it,
  CTA-608-E Table 52; a CEA-708 service once a block of it comes, CTA-708-E §6.2) and those
  the PMT's `caption_service_descriptor` announces (the video's descriptor loop, A/65
  §6.9.2; a CEA-608 entry stands for CC1 until the pictures name the channels). A CEA-708
  service takes the descriptor's language and easy reader ("Service 1 (English)"); a CEA-608
  channel takes no language, because A/65 §6.9.2 says the language of a `digital_cc` 0 entry
  "has no meaning" and CTA-708-E §4.5 signals at most one CEA-608 data stream, whose channels
  the data itself names (the server writes "eng" there, which a receiver ignores). Off by
  default; the page's own choice stays across channels where the new one has the service.
- **Audio tracks** **[built 2026-12-06]**. Every AC-3 and E-AC-3 stream of the PMT is a
  track, in PMT order; the first is played at the start, as before. Named by its language
  (the AC-3 or E-AC-3 descriptor's `language`, A/52 Table A4.1 and Table G.1, else the ISO
  639 descriptor's) and its role: the AC-3 descriptor's `bsmod` (A/52 Table 5.7) or the
  E-AC-3 descriptor's `audio_service_type` (Table G.2), which A/53 Part 3 §5.8.1.2 tells
  receivers to use, else the ISO 639 descriptor's `audio_type` (H.222.0 Table 2-60). So the
  described-video track the server labels both ways (bsmod 2 and audio_type 0x03, standards
  digest §4.3) is "English (described video)", and a track whose two descriptors disagree
  goes by `bsmod`. A complete main track after the first is a second audio program
  ("Spanish (SAP)", A/53 Part 5 §7.1.1). A `component_name_descriptor` (A/65 §6.9.7, the
  lineup's `label`) is the name when there is one; equal names are numbered. Another track
  is chosen while playing: the module's audio decoder takes the new PID from its next PES
  packet and drops what it held of the old one; the page lets the audio already queued play
  out and cuts the new track's first PCM to follow on by its PTS (the tracks are
  frame-synchronous, SCTE 54 §7.7.1), so the clock keeps its anchor and the video is not
  restarted. A track that leaves the PMT gives way to the first one.
- **Embedded** (`?embed&stream=/stream/<id>`, in a frame of the web UI,
  §13.8): the picture alone, played at once; the page posts its readouts to the window that
  embeds it twice a second and takes `{type: "watch", url}`, `{type: "stop"}`,
  `{type: "audio-track", pid}` and `{type: "captions", service}` (`"cc1"` to `"cc4"`, `"s1"`
  to `"s63"`, or null for off) from it, both ways only with a window of its own origin. The
  readouts carry `audioTracks` (`{pid, codec, language, role, label}`), `audioTrack` (the
  PID playing), `captionServices` (`{id, kind, label, language, present, announced,
  easyReader, wide}`) and `captions` (the service shown, or null). The tuner page
  (`index.html`) has the two choices under the picture.
- **Captions and tracks, measured** (bagel, 2026-12-06, Chromium, a local plant: a 480i
  MPEG-2 and an H.264 program from one file input with an English 440 Hz and a Spanish 1 kHz
  audio stream, captions from a SubRip file): CC1 and service 1 drawn on both; the change from
  English to Spanish heard as 440 Hz to 1 kHz in the PCM with no re-anchor, underrun or
  dropped frame; the embedded messages and readouts both ways. The core's tests run two of
  these viewer streams (`tb-player/src/testdata/server_*_captions.ts`): the same cue appears
  and goes at the same PTS through CC1 and service 1 of both programs, each a picture's PTS.
  Not done: CEA-708 pen and window styles (colors, borders, sizes, fonts, justification);
  the operator UI's controls for the choices; Firefox and Safari not tried for captions. A
  viewer that joins while a pop-on caption is loading shows what of it arrived, as a TV
  does.

Decode speed, measured in Chromium 158 (headless, one thread, SIMD128; video and AC-3 decoded,
nothing drawn; `bench.html`) on ffmpeg-made 10 s streams: 480i at 5 Mbit/s 860 frames/s,
720p59.94 at 14 Mbit/s 406, 1080i at 16 Mbit/s 170. Natively (one core): 1174, 571 and 265.
So one thread decodes the heaviest cable format at more than five times real time: the module
is single-threaded, and the page needs no cross-origin isolation. Threads would need WebAssembly atomics and a standard library rebuilt with
them (`-Zbuild-std`, a nightly compiler), and SharedArrayBuffer, which needs the page
cross-origin isolated. End to end: a local server (two programs from file
inputs, transcoded on the card) played 30 s of each channel in headless Chromium with no
underrun, no continuity error and no concealed macroblock; headless Chromium draws in software
at under 50 frames a second, so its dropped-frame count says nothing about a desktop browser.

H.264, measured on bagel (AMD RX 7900 XTX, Linux), 2026-12-06, from a local server's tuner
(x264 from a 1080p59.94 file input). Decode speed in Chrome (the worker's `bench`, 16 s
recorded, decoded as fast as it goes, nothing drawn): 720p59.94 (High@4.0) 1753 frames/s,
on the card; 1080i MBAFF 283 frames/s, in software. Live in the web UI's viewer (§13.8),
30 s each, the audio clock, the page's own counts:

| | Chrome | Firefox 159, headless |
|---|---|---|
| H.264 1080i | 771 of 772 frames received shown, none dropped; A/V 0 to 18 ms (mean 9.5); upload 0.27 ms a frame; worker 0.4 ms | 369 shown, 138 dropped of 505 (20 s) at 28 animation frames a second; A/V mean 12 ms; upload 0.2 ms |
| H.264 720p59.94 | 1641 shown, 62 dropped of 1702 at 57.6 animation frames a second (as many as it had); A/V 0 to 17 ms (mean 8); upload 0.13 ms | 714 shown, 188 dropped of 904 (20 s) at 47 animation frames a second; A/V mean 6 ms; upload 0.2 ms |
| MPEG-2 1080i | 899 of 899 shown; A/V 0 to 21 ms (mean 9); decode 7.3 ms a frame; upload 0.24 ms | 465 shown, 116 dropped of 590 (20 s) at 38 animation frames a second; decode 27 ms; upload 9 ms |

No underrun and no continuity error in any. Every dropped frame is one the page had no
animation frame for: a page shows at most one frame per animation frame, and headless
Firefox on a loaded machine (load average 40 on 4 cores, other builds running) gave 28 to 47.
Received is below the program's rate (772 of 899 at 1080i) where the server's x264 workers
shed pictures on the loaded machine (`encoder_shed_total`); the player showed what came. A
decoder holding 12 to 16 frames out did not stall in either browser. Earlier, with the copy
out: the same 1080i program, 40 s at 138 animation frames a second, 1199 shown, none dropped,
A/V 0 to 8 ms.

**Not done, open.** A viewer joins at the next PAT
(every 90 ms, §7.2); the player skips pictures until an I-picture (`Stats::skipped`), and the
browser's H.264 decoder starts at the next key access unit (the server's IDR interval, 0.5 s,
§8.2). H.264 field pictures (PAFF) are handed over in pairs but were not tried: the server's
encoder makes MBAFF, and no passthrough input with field pictures was at hand. Firefox was
tried headless only (WebGL in a headless window); Safari was not tried. `/api/channels` lists
the plan's programs, which may run ahead of the wire for a moment while a reload adds or
takes off a program; a stream of a program not yet on the wire waits (10 s at most) for its
PAT entry. The server counts the HTTP runtime's threads (18) in the tasks a plan needs
(`check::tasks_needed`, §13.5.4), which it compares with the unit's `TasksMax`; a viewer
takes none.

A program whose PCR PID carries PCRs alone and no unit (the 1.5 s start preamble, §5.6)
gives a viewer no PCR until its first unit (above).

### 13.7 The operator's view: the plant live, alarms, events **[built 2026-12-06]**

**Goal.** What the web UI's overview needs (§13.5.7's list) as structured API, not Prometheus
text: the plant now, alarms a person acknowledges, and a log of what happened. All of it is
read by `watch.rs`, a thread of its own (`watch`), from what the server already counts: the
registry's series and the plan that runs. Nothing on the signal path is touched for it but
one reading added, the statmux's complexity per program (`statmux_complexity{service}`, set
by the hub at each statmux tick from `tb_statmux::Controller::complexity`; the float is shown
whole and used for nothing).

**`GET /api/live`** (`watch::Watch::step`, the `Live` schema). Made by the watcher every
500 ms and kept; a request copies it, with an `ETag` (a hash of the body) and 304 for
`If-None-Match`. Per carrier: its rate, TSID, destination, RF channel (by the modulator plan,
when there is one), whether the statmux runs, its pool and the sum of its programs' mux rates,
its audio tracks' rates, the tables' rate and the null packets' share (both over the last
2 s). Per program: its channel, name, codec, the format on the air and its ladder (`rung`
0 is its configured format), `max_bps` and the statmux floor `min_bps`, the rate granted
(`encoder_rate_bps`, the delivery rate in force) and produced (the rate of
`encoder_bits_total` over 2 s), the statmux's complexity, the source on the air as a word
(`live`, `standby`, `slate`; `none` before the first decision), the operator's force, its
live and standby inputs. Per input: whether it delivers (`present`: one of its counters,
`input_bytes_total` or `decoded_pictures_total`, moved within 2 s; `null` when no program
uses it, so it is not opened, or in the first 10 s before anything came). The GPU: the share
of the time the hub's ticks took over 2 s (`tick_use`), the share of ticks late (after 85 %
of the period, `late_at`) and coded with reduced effort, the pictures given up, the decoder
card's use. `/healthz`'s reasons, each apart (`Registry::health_reasons`). The alarms, and the
last event's id (`events_last`), so a client reads `/api/events` only when it moved, and when
the watcher started (`started_at_unix_ms`): the ids start again with the server, so a client
sees a restart by it. A program's first decision (from `none`) is not an event.

*Polling, not a stream.* (Decided when the control API was one thread that answered one
request per connection; since 2026-12-06 it is served by an async runtime, §13.1, where a
server-sent event stream would cost a task, not a thread.) Since the document is made by the
watcher anyway, polling it twice a second costs one short request and a copy of a few
kilobytes;
the UI keeps one request in flight and shows the data as stale when an answer is late. The
watcher's period is the statmux's tick (0.5 s), so a faster poll would see nothing new.

**Alarms** (`alarms.rs`, `GET /api/alarms`). An alarm has a key, a severity (`major`: off
the air or about to be; `minor`: on the air, not as configured; `info`), an origin, a
title and detail, the time it was raised, a `seq` per raise, a count, and a state of
ANSI/ISA-18.2 (§11.5): `new` (the condition stands, unacknowledged), `acknowledged`, or
`cleared` (the condition went before anyone acknowledged it). The transitions:

| From | Event | To |
|---|---|---|
| none | the condition comes | `new` (raised) |
| `new` | acknowledged | `acknowledged` |
| `new` | the condition goes | `cleared` (ringback) |
| `acknowledged` | the condition goes | none (off the list) |
| `cleared` | acknowledged | none |
| `cleared` | the condition comes back | `new` (raised again, count + 1) |
| `new`, `acknowledged` | the condition worsens (its severity rises) | `new` (raised again) |
| `new`, `acknowledged` | it stands, or eases | the same (detail and severity follow) |

`POST /api/alarms/{key}/ack[?seq=N]` acknowledges one; with `seq`, an alarm raised again since
that raise is 409 `changed` and nothing changes, so a person never acknowledges what they did
not see. `POST /api/alarms/ack[?through=N]` acknowledges all, or those whose `seq` is at most
`N` (what the page showed). Both answer with the alarms after it.

The server raises them from conditions it already knows (`watch.rs`), evaluated at each look:

| Key | Severity | Stands while |
|---|---|---|
| `source:{program}` | minor on standby, major on the slate | the program airs a source below the best its plan gives it (live when it has a live input, else standby when it has one; a program with no input airs the slate by plan, and is no alarm); the detail says whether the operator forced it, else which of its inputs are away |
| `format:{program}` | minor | the program is below its configured format (a step-down, §12.1) |
| `gpu` | minor, major with a picture given up | over the last 10 s (the governor's default window) half the ticks or more were coded with reduced effort (`overload::Governor::eased`'s rule), or a picture was given up; and for 60 s after the last such window (`GPU_HOLD`), at the worst severity seen in it, so a load that gives a picture up now and then is one alarm and not one per picture (seen on bagel: without the hold it was raised and cleared six times in two minutes). Its title is "The encoder is at its limit" and its detail names both causes, the GPU's load or the host's (CPU, the scheduling of the threads that keep the stream's time): until 2026-12-08 "GPU at its limit", which the end-to-end walkthrough saw with the card a fifth busy and the CPU the limit. A step-down that waits for room on the card (an extent asked for, decided again once it is there) is logged as `video.step` outcome `waits`, not as an error |
| `decoder:workers` | major | no decoder worker can be started (`ready::ReadyWorkers::health`, §13.4) |
| `config:files` | minor | the files on disk are not what runs (`lineup::health`, §13.5.3), on two looks in a row: an API write replaces the file a moment before the lineup that runs follows it, and one look caught that moment on bagel |
| `reload` | minor | the newest reload of the files (`SIGHUP`, `POST /api/reload`) was refused, invalid or failed, and no reload after it applied. A write of the API that is refused is not an alarm: its writer has the answer, and it changed nothing (§13.5.3); it is an event |
| `selfcheck:{carrier}` | major for S1 or S2, minor for S3 or S4 | the carrier's self-check (§11.2) found faults within the last 60 s; the detail names each check failed (the worst three), its PIDs or what it is about, and its clause |
| `output:{carrier}` | major | the carrier's sender lost datagrams within the last 60 s (`skipped_datagrams_total`: sent too late and skipped; `send_errors_total`), not counted while the plant settles: the stream on the cable has gaps the self-check does not see (it reads the mux's output before it is sent). Added 2026-12-08: the end-to-end walkthrough saw about 3,000 skipped per carrier and captures failing `tb-ts-verify`, with no alarm (`watch::tests::a_carrier_whose_stream_has_gaps`) |
| `modulator:…` | §13.7.1 | the modulator's supervisor's conditions |

*Settling.* For the first 30 s after the start, after a program is first seen (a reload
that adds it), its source raises no alarm; for 30 s after the start and after each new plan
(a reload), the encoder and the carriers' output none; and for 30 s after the start, a new
plan and a carrier's first look, its self-check none (`watch::SETTLE`): a program shows its
slate until its input has delivered for `promote_after` (3 s), the ticks give pictures up
while everything opens, and a carrier's first tables and PCRs are not yet in step. What is
counted while settling is the baseline, not a rise. Without it every start raised one major
alarm per program, each to be acknowledged after it had cleared; until 2026-12-08 it was 10 s
after the start only, and the second walkthrough saw a major self-check alarm (PCR-MISSING)
and the encoder's at every start, and S3 table findings at every new carrier
(`watch::tests::a_carrier_s_first_findings_are_not_alarms`).

*Kept in memory only.* A restart evaluates every condition again, so one that still stands is
raised `new` and must be acknowledged again; what a restart loses is acknowledgements and
`cleared` alarms not yet acknowledged. A restart is itself something the operator sees (an
event, and every program back on `auto`, §9.5), and the state file holds only what must
survive one (§13.3). Keeping alarms there would also keep acknowledgements of conditions a
person has not seen since the restart.

**Events** (`GET /api/events?since=N`). A ring of the last 512, each with an id that only
grows from 1, a time, a kind (`server`, `alarm`, `source`, `force`, `format`, `input`,
`reload`, `modulator`), a level (`info`, `ok` for a return to normal, `minor`, `major`), a
line of text and the key it is about. The watcher logs what changed between two looks: a
program's source (`NEWS 20.1: live → standby`), its force, its format (stepped down or back
up), an input away or delivering again (one never seen delivering is said away 10 s after the
start), each reload by id as it is kept and when its result changes (applied, started,
refused, invalid; API writes and files alike); the alarms log their raises, clears and
acknowledgements; the modulator's supervisor its writes (§13.7.1). The answer says `lost` when
events after `since` are no longer kept. The server's log still goes to OpenTelemetry as
before; an alarm's change is also a log line.

#### 13.7.1 The modulator: desired against observed

`GET /api/modulator` (`device/view.rs`, the `Modulator` schema; 404 while no supervisor runs).
The supervisor's thread makes it after each step from the supervisor's public state
(`tb_eqam::supervisor::Supervisor::last_status`, `drift`, `halted`, `alarms_active`,
`config`, `metrics`), the halt as `/api/state` shows it (`device::DeviceWrites`, §10.2) and
the plan's desired state, and keeps it in a slot the
control API and the watcher read (`device::view::ModulatorView`); neither reaches into the
supervisor, and it never waits for them. For each of the 16 slots: its RF channel by the plan,
what the plan wants (name, URL, carrier on; every slot, one no carrier is sent to empty), what the status page showed (name, URL, carrier
on, RF channel, input, average bit rate), its drift items, and a state: `in_sync`, `drift`
(it differs, by its stream table's items or the RF plan's about its carrier, and the
supervisor corrects it after `confirm_polls` polls), `held` (it differs and its write is held
back: paused, or writes halted; nothing else holds a write back, since every slot and the RF
plan are the plan's, §10.2) or `not_read`. For the box: whether it answers
and how old the last read is, a pause and its time left, why a drift's write is held back
(`held_back`), why the writes are halted (`halted`, the object of `/api/state`'s
`modulator_writes.halted`: the form, the error, each value the write meant against what the
box read back) and whether a resume is asked (`resume_asked`), the writes since the supervisor
started, the drift, the supervisor's own alarms, level, temperature, uptime, the RF modules
and their lock.

Its conditions (§13.7): `modulator:paused` (minor) while paused; `modulator:drift` (minor)
while any drift stands, its detail what happens to it next; `modulator:unreachable`,
`modulator:rf{n}` (a module not locked), `modulator:input{slot}` (no input seen on a slot the
plan feeds) and `modulator:halted` (writes halted, its detail the halt in words,
`device::view::halt_text`, as `/healthz` says it), all major; the supervisor's other alarms
minor: `modulator:not_mpts`, `modulator:not_manual`, `modulator:program_table` (the program
table not known cleared, §9.4), `modulator:table_patch`, `modulator:programs{slot}` (Stream
Info differs), `modulator:oversubscribed{slot}`, `modulator:no_login`. Each has a title and
detail in words (`device::view::alarm_words`, which names every `AlarmKey`, so a new one does
not build without words; before 2026-12-06 these were titled by the enum's name, "Modulator:
ProgramTableUncleared"); `/api/modulator`'s `alarms` lists the same keys. Each write to the box (`Action::WriteLogged`) and each pause
or resume, and a resume of halted writes, is an event (`modulator write statusedit.cgi
(stream table): written and read back (slot 3 url = …)`).

**Not proven, open.** A condition shorter than the watcher's period (500 ms) may be missed;
the event log is not a record of every switch (the metrics' counters are). Rates over 2 s lag
the statmux by up to 2 s. An input that delivers bytes that do not decode counts as present.

### 13.8 The web UI **[built 2026-12-06]**

**What.** An operator's page, served by the control API itself under `/ui/` (`/` and `/ui`
are 308 to it), same-origin with the API. It is laid out as an appliance's admin page (the
owner's choice, 2026-12-06: a home router's setup pages crossed with a server's management
console): a navy band with the uptime and the time of the last answer; under it one thin
strip with the carriers in use, the plant's output, and only what is not normal (each
`/healthz` reason as "Degraded: …", the inputs away, the alarms as a link); a tree of pages
on the left; the page in white boxes with gray title bars. The pages, on the URL's hash:

- *Status* (`#status`). The plant (its programs, how many are off their live input, the
  line-up's generation, the modulator's mode in a few words); the encoder (tick use, reduced
  ticks and the decoder card as small bars, the late ticks, the pictures given up, how many
  programs are stepped down); the alarms in a table, each with its acknowledge (or reset,
  for a cleared one), and an Acknowledge all that names the highest `seq` shown; per carrier
  a bar of its rate to scale (each program's produced rate in its key color, audio and
  tables gray, null white), the key with audio and tables and null in Mb/s, the pool, and a
  table of its programs with the same columns on every carrier: channel, name, format (a
  step-down shows the format on the air, marked, with the configured one beside it:
  `720p (1080i)`), source, the rate produced, the rate granted (the statmux's complexity in
  the rate's tooltip), the ceiling (the floor in its tooltip), Watch; the inputs; the last
  five events.
- *Event Log* (`#events`): the last 200 events, newest first.
- *Watch* (`#watch`): one channel live (below).
- *Line-up* (`#lineup`): the programs from `GET /api/lineup` in an editable table (channel,
  name, carrier, format, max rate in Mb/s, live and standby input; a key the program does not
  set shows its default in gray, or `Default (…)` in a select), the source on the air when it
  is not live, Edit and Watch. Edit opens one program's form (`#lineup/<id>`):
  sections Identity, Placement, Video and Sources with their labels on the left, a help
  column on the right, a changed field on a pale yellow row with what it was. The table and
  the form edit the same pending changes. Under them: the pending changes as a table
  (program, field, from, to); Check sends them as one JSON Patch with `?dry_run=1` and
  shows the report as the API gives it (result, changes with their classes and impact,
  errors placed by line, refusals, actions, waits, notes); Apply, enabled only after a Check
  of exactly these changes planned, sends the same patch with `If-Match` the ETag the table
  was read with, and follows a reload in steps through `Location` (`/api/reloads/{id}`)
  until it is no longer in flight; Cancel Changes; Re-read (the pending changes stay, to be
  checked again). The page says when the line-up changed under pending changes, by the live
  document's generation and the server's start (`started_at_unix_ms`): another client's
  write, or a restart. The source force is on the Watch page.
- *Programs added and removed, audio, defaults* **[built 2026-12-08]** (the end-to-end
  walkthrough found a fresh install could not make a program, or give one sound, through the
  page): under the programs' table an add row (a carrier and an id) adds a program with the
  first free number on that carrier, a channel after the carrier's last (a carrier with none
  takes a major number of its own, 20 on an empty plant), its id upper-cased as its short
  name, and a source id after every one in the line-up and every one the state file gave out
  (`GET /api/config` `source_ids_given`: never given to another service), then opens its
  form, where the number and the source id are its own to set while it is new; Remove and
  Keep as for inputs, a program removed with the patch's removals. The form has the long name
  and an Audio section (`audio.js`): up to three tracks, each a language, a layout and a
  codec, the keys it does not show kept; with none of its own, what it takes and from where
  (its carrier, the defaults) and Set tracks here, else Use the default. A box Defaults on the
  page edits `[defaults]` (format, max rate, standby input, audio tracks), what a program and
  its carrier leave unset takes. A program with no tracks anywhere is marked "no sound" (it
  went out video only, unsaid). Tested in Chrome on bagel against a server started empty: a
  carrier, an RTMP input, the defaults (480i, 4 Mb/s, one English track) and two programs
  (one with English and Spanish tracks of its own) in one Check and Apply; ffmpeg on the
  RTMP input; on the wire the first program's AC-3 eng and spa and the second's eng; one
  removed through the page.
- *Inputs* (`#inputs`) and *Carriers* (`#carriers`) **[built 2026-12-07]**: the same pending
  changes, Check, Apply and Result as *Line-up* (one section of the page, `lineup.js`, with
  `inputs.js` and `carriers.js`), so a change across them is one JSON Patch and one reload
  (an input added, a program pointed at it, the old input removed; a carrier added, a
  program moved onto it, the old carrier removed). *Inputs*: every `input.KIND[]` element in
  a table (id, kind, the key that says where its stream comes from, editable: `bind`, `url`
  or `path`; who names it once the pending changes are made, as links; *away* when the live
  document says so), one input's form (`#inputs/<id>`: its kind's keys, who uses it, and in
  the help column the ports `[listen]` opens for its kind or the `file_dirs` it may read,
  from `GET /api/config`), an add row (kind and id; the id must be new across kinds) and the
  settings of all inputs (`input.decode`, `input.clock`). *Carriers*: every carrier (slot,
  RF channel, destination, interface from the host's `[[output.interface]]`, TSID, its
  programs), one carrier's form (`#carriers/<id>`: also the `video.format`,
  `video.max_kbps` and `standby_input` its programs inherit), an add row (a free slot and a
  destination). An id and a kind do not change (a new element, then a removal). Remove is
  offered only once nothing names the input (programs, carriers, `[defaults]`) or no
  program is on the carrier, after the pending changes; a removed row is struck through
  until Apply, with Keep. The patch's order: the inputs' settings and new inputs, new
  carriers, edits, the programs' changes and moves, then removals, so nothing named is gone
  before what names it changes. An RTMP or SRT input's form says where to send (2026-12-08:
  `rtmp://HOST:PORT/APP/KEY`, `srt://HOST:PORT?streamid=ID&passphrase=KEY`, the host the
  page's own) with the key the server made, from `GET /api/inputs/{id}/publish`, and New
  key (`POST /api/inputs/{id}/key`, after a confirmation: the producer with the old key is
  cut off; its report in Result); a key of the host file's is not shown. A new input's key is
  made at Apply. Neither page sets a port: a UDP input takes the first free one of
  `udp_ports`, and a port the host does not open is the loader's refusal, which Check shows.
  An input runs (and a push input's listener takes its stream) only while a program uses
  it, so a push input no program on the server names is marked *not listening*, with why,
  in its row and on its page (2026-12-08: the walkthrough published to a new input's address
  and was refused, with nothing on the page to say why). An input is marked *away* only when
  a program uses it and it has not delivered.
- *Modulator* (`#modulator`): its state (running, paused, writes halted or unreachable),
  the drift count while there is drift, the last read's age when it is late; its 16 slots in
  one table by RF module, the plan against the box, each marked only when it drifts (being
  corrected, or the write held back) or was not read; the RF settings that differ, folded;
  pause or resume (at once; a pause holds the writes and the Administrator's logins).
  Halted writes (§10.2 guard 5) are shown only while they stand: when and why, a table of
  each value the write meant against what the box read back, and a Resume writes button
  (`POST /api/modulator/writes/resume`, disabled while a resume is asked and not yet
  taken); the mode reads "writes halted".

*Only what is not normal is marked* (the owner's rule, 2026-12-06: a flourish must say state or
hierarchy). Amber is a fault that stands, red one that takes something off the air, pale
yellow an edit not yet applied; a program's key color in a carrier's bar is a key to its
row and nothing more. A program on its live input has no mark; standby, slate, a force and
a step-down are marked. An input is marked only when it is away, a modulator slot only when
it differs or was not read, an RF module only when it is not locked; health is said only
when it is degraded. Rates are in Mb/s everywhere, the unit in each column's head. No label
names an endpoint, a key path or a reload class: a pending change reads its program, field,
from and to (the key path in its tooltip), a result's change reads the program, the field
and what viewers see (`that program's picture freezes or goes black for about 1 s`). Motion
is kept where it is state: an unacknowledged alarm's lamp flashes, a cleared one flashes
slowly, a slot whose drift is being corrected flashes its mark (one held back does not). The
rates are shown exact, as the 2 s averages the server gives, not gliding between polls: a
number in motion blurs the reading an operator compares with a limit.

*Watch* (`#watch/<id>`). A Watch link on each program (on *Status*, and in the line-up table
by where the program is on the air now) opens the Watch page, which plays that channel live
in a console window: a title bar (the channel, its carrier, RF channel and program number);
a toolbar with the channel (a select of every program `GET /api/channels` lists, and Prev
and Next through them), the audio track and the caption service (as the player's readouts
list them: every AC-3 and E-AC-3 track, captions Off by default; §13.6), Full Screen and
Stop; the picture, the tuner's player (§13.6) in a frame of the UI's own origin,
`/player/?embed&stream=/stream/<id>`; and a status bar (playing, tuning or stopped, the
picture format and codec, the audio track, the A/V offset against the audio clock or "no
sound" while the browser holds the audio, the frames dropped). Beside it, the player's
readouts as it posts them (frames shown and dropped, the audio buffer, the audio output,
"AudioWorklet" or "ScriptProcessor (plain HTTP)" where the page is not a secure context
(§13.6), decode time per frame, bytes received, continuity and transport errors, marked only
when not none, or "video not shown" when the browser cannot show the video; the player's
failure, "This browser can't show this channel's video." or, H.264 without a secure context,
"… here: it needs HTTPS or localhost.", or the stream's end as an error line) and the program as the
live document says it (format, with a step-down marked; the source and the input it comes
from; the rate against the ceiling; its audio tracks and caption services; Settings opens
its line-up form), with the source force (`POST /api/program/{id}/source`, at once: Automatic,
Standby or Slate, then Force; it is not part of the file). Under them, the other programs of
its carrier, each with Watch. One channel at a time: another channel switches the frame's
player by message (its decoder and audio stay open); Stop, or leaving the page, removes the
frame, and with it the stream. The Watch links are drawn only for the programs `GET
/api/channels` lists, read at the start and again when the live document's generation or
start moves: a server that does not serve viewing shows none, and no label names why.
*Origin.* The stream, the channel list and the
player are on the UI's own origin (the control API's listener), so the frame needs no
address of another listener, no cross-origin rule and nothing more over a tunnel than the
UI's own port. The player is single-threaded, so neither page needs cross-origin isolation
(COOP/COEP); the player starts its audio from the click on Watch, which the same-origin frame
shares (`allow="autoplay; fullscreen"` besides), and offers "Click for sound" when a browser holds it.
Messages both ways are taken only from a window of the same origin. What the player's files
need of the listener that serves them: framing by their own origin (`frame-ancestors 'self'`,
where the UI's own pages have `'none'`), and under a Content-Security-Policy also
`'wasm-unsafe-eval'` (the module is compiled by `WebAssembly.instantiateStreaming`) and
`worker-src 'self'`; their style is a file (`player.css`), so `style-src 'self'` holds.

**How it is made** (`crates/totalblonder/ui/`). Plain HTML, CSS and JavaScript modules, no
framework, no bundler, nothing built: `api.js` (requests, a poll kept with `If-None-Match`),
`overview.js` (Status), `lineup.js` (the pending changes and the programs), `inputs.js`,
`carriers.js`, `modulator.js`, `viewer.js`, `fmt.js`, `main.js` (the pages on the URL's
hash, the band and the strip, the alarms, the events, the polling). It polls `GET /api/live` every 500 ms with one request at
a time, reads `/api/events?since=` when `events_last` moves (and from 0 when
`started_at_unix_ms` says the server restarted), and `GET /api/modulator` every 2 s (the Status
page says its mode). An answer later than 3 s is said, and the values are shown as old. An error
of the API is shown as the API states it (`code: message`, or the report). Styles are a file
and the page sets widths through the CSS object model only (the bars), so `style-src 'self'`
holds; animation stops with `prefers-reduced-motion`. The tree of pages stacks above the page
at a phone's width; wide tables scroll in their own box; the page has no horizontal scroll
down to a phone's width. Keyboard: every control is a link, a button, a select or an input
with a label; focus is shown.

**Served** (`control::ui_file`, `files::find`, the tuner's rules, SPEC §13.6): regular files
under the UI's directory only, no listing, no `..`, no percent-decoding, no symbolic link out,
text only (a file that is not UTF-8 is 404); with `Content-Security-Policy: default-src
'self'` and no inline script or style, `frame-ancestors 'none'`, `X-Content-Type-Options:
nosniff`, `Referrer-Policy: no-referrer`, and `Cache-Control: no-cache`, so a new build is
seen at the next load. The directory is `[control] ui_dir`, else the build's `TB_UI_DIR` (the
Nix package `ui`, which `nix/rust.nix` gives the server's build, as the tuner's player is
given; a change of `ui_dir` is a reload, §13.4). A test holds the paths of the API the scripts
name to `control::ROUTES` (`control::tests::the_ui_calls_only_routes_that_exist`), and the
flake's check `ui-syntax` parses every module.

**Access** (2026-12-07). The UI's files are open; what it reads and writes is the API, which
needs the token (§13.1). `api.js` sends `Authorization: Bearer` with the token the browser
keeps in `localStorage` (key `totalblonder.token`; every access in `try`/`catch`, and the
token held for the page alone where storage is off). An answer 401 shows a sign-in box in the
page's style (a box with its gray title bar, above the page): a password field labeled "API
token", a line that names the token file (from `GET /api/auth`), Save, and "The server refused
this token." when the server refuses the one given. Polling stops while signed out; after a
Save the server takes, the page is shown again and polling goes on. "Forget token" at the
bottom of the tree on the left signs the browser out. The Watch page and its stream need no
token: the channel list is read when signed out too. The listener is on every address by
default; no SSH tunnel is needed (GUIDE §10).

**Tested in a browser** (2026-12-06, Chrome on bagel, the server on the RX 7900 XTX from a
host file and a lineup file with file inputs and a UDP input; the modulator's supervisor
against a stand-in serving `tb-eqam`'s captured pages): an edit of a name and a ceiling,
checked and applied (reload 1, generation 2, the lineup file changed by those two lines); a
refused edit (a ceiling over the codec's limit: 422 with its line and column, Apply stays off);
a stale `If-Match` (the lineup changed by `curl` after the Check: 412 as the API states it,
the pending change kept; Re-read, Check, Apply applied it); a forced slate raised a major
alarm, acknowledged from the page, cleared when set back to `auto`; the UDP input stopped
(away, its program to the slate then standby, alarm) and fed again (delivering, back to live,
the alarm cleared and waiting for a reset); the supervisor paused and resumed; no horizontal
scroll at 390 px. *Inputs and Carriers* (2026-12-07, Chrome on bagel, the server on the RX
7900 XTX, two carriers of one program each, two file inputs, `[listen] udp_ports = [5004,
5005, 9000]`): a UDP input added with a sender, a program pointed at it and its old file input
removed, checked and applied as reload 1 (the new input started, the old one stopped, the
file changed by those lines); a UDP port not in `[listen]` refused by Check with the host's
list, Apply off; carrier 3 added with a format and a ceiling, a program moved onto it and
carrier 2 removed, as reload 2; Remove off while an input is named or a carrier holds a
program, on once the pending changes move them; no horizontal scroll at 390 px. Two things
of the server seen there, not the UI's: a change of an existing carrier's `tsid` was
refused live ("carriers are changed only at start"), where §13.4 says a running carrier is
made anew in two steps (fixed 2026-12-08: §13.4, "A running carrier made anew"); and the new carrier's `video` table was written as `[carrier.video]`
after its `[[carrier.program]]` (valid TOML, the same lineup, but out of the file's order;
fixed 2026-12-08, §13.5.5).

*The viewer, tested* (2026-12-06, Chrome on bagel, the server on the RX 7900 XTX with three
programs from a 1080p59.94 H.264 file input: MPEG-2 1080i, x264 1080i, x264 720p; the UI, the
API, the stream and the player put on one origin by a small reverse proxy while the control
listener does not serve the tuner's routes yet): Watch on each program from *Plant* and from
the line-up table, switching among them and Close. Sound started from the click on Watch. Over
40 s of the 1080i H.264 program: 1199 frames shown, none dropped, 138 animation frames a
second, A/V offset 0 to 8 ms (mean 3 ms), no underrun, no continuity error; MPEG-2 1080i
300 shown, none dropped over 10 s, first frame 1.6 s after Watch; 720p H.264 594 shown, 1
dropped over 10 s, first frame 1.1 s after Watch. After Close `tuner_viewers` was 0; a switch
kept it at 1.

*The sign-in, tested* (2026-12-07, headless Chromium on bagel driven over the DevTools
protocol, the server on the RX 7900 XTX bound to `0.0.0.0:18090` with a host file, a lineup
file and a file input): opened by the LAN address, the sign-in box with the token file's path,
no `/api/live` answered while signed out; a wrong token "The server refused this token." and
nothing kept; the right one kept and the Status page filled; a short name changed in the
line-up table, checked (planned) and applied (reload 1, the lineup file changed); Watch;
Forget token (the box again, the token gone, no polling, the stream playing on). **Found:**
Watch does not play when the page is reached by a LAN address over plain HTTP: the player's
audio worklet needs a secure context (`audioWorklet` is undefined, the frame shows
`TypeError: … 'addModule'`). By `127.0.0.1` (a secure context) it plays (1280×720 59.94p
MPEG-2, frames shown). Fixed since (2026-12-07, §13.6 "Without a secure context"): the
sound plays through a ScriptProcessorNode there.

*Watch over plain HTTP, tested* (2026-12-07, headless Chromium 157 over the DevTools
protocol and headless Firefox 159 through geckodriver on bagel, the server on the RX 7900 XTX
bound to `0.0.0.0:18090`, a file input with two audio tracks (English 440 Hz, Spanish 1 kHz)
and captions from a SubRip file, an MPEG-2 480i program and an x264 720p program; bagel under
other work, load 4 to 17). By the LAN address (`isSecureContext` false), the script node of
8192 samples: in Chromium over 60 s 1918 frames shown, 23 dropped, no underrun or re-anchor,
A/V offset 12 to 19 ms, audio buffer 320 to 352 ms, 29 to 35 frames held; CC1 drawn; English
to Spanish with no underrun, re-anchor or dropped frame; "Click for sound" shown without the
autoplay switch, gone and the sound on after a click on it. Firefox played it the same way
(30 s: 1106 shown, 5 dropped, no underrun; it offers `VideoFrame` and `EncodedVideoChunk`
there but not `VideoDecoder`). The x264 program in both: the frame says "This browser can't
show this channel's video here: it needs HTTPS or localhost.", the Player box carries it, the
sound plays. By `127.0.0.1` the same run took the worklet: 1927 shown, 16 dropped, no
underrun, A/V offset 10 to 22 ms, 23 to 26 frames held, captions and the switch as above, and
the x264 program shown. At 720p59.94 MPEG-2 neither path kept up in headless Chromium
(software WebGL; through the worklet 711 of 1497 dropped), and the server's overload governor
stepped the program to 480i.

**Not done, open.** One token with every right, kept in the browser's storage (§13.5.7). H.264
from another machine over plain HTTP: WebCodecs is not offered there (§13.6); HTTPS or the
tunnel shows it. The sound's timing through the script node is the browser's `playbackTime`,
checked against the clock's own readouts, not against the sound heard (headless). The table edits the keys of the mockup only;
the rest of the lineup is the API's (or the file's). Moving a program to a carrier where its
number is taken gives it the first free number, said in the pending list. Several pages may
edit at once: each sends `If-Match`, so the second is 412. The page was not tested with a
screen reader.

## 14. Capacity estimates

**Every figure in this section is an estimate.** The per-channel costs were measured on
`bagel` (Ryzen 7 5800X), one thread, on synthetic test patterns, with decode and scaling
excluded (software-survey §9.4). `nixark` has different cores, its 8 CPUs may be threads
rather than cores, and real content is harder. M3 and M6 replace this table with
measurements.

Cost model: cores per channel = 2 × the synthetic encode figure (the survey's allowance for
real content) + 0.15 for decoding a 1080-line H.264 input [K] (software-survey §9.4). Scaling,
AC-3 encode and loudness measurement are not included and not yet measured. 1.5 cores are
reserved for muxes, pacers, audio and control **[proposed]**, leaving 6.5, 14.5 and 22.5.

| Output | Synthetic encode (cores) | Estimated cores per channel | Channels on 8 vCPUs | on 16 | on 24 |
|---|---|---|---|---|---|
| MPEG-2 480-line, 29.97 | 0.057 | 0.26 | 25 | 55 | 86 |
| MPEG-2 720p59.94 | 0.17 | 0.49 | 13 | 29 | 45 |
| MPEG-2 1080p29.97 | 0.30 | 0.75 | 8 | 19 | 30 |
| MPEG-2 1080i29.97 | 0.59 | 1.33 | 4 | 10 | 16 |
| H.264 x264 veryfast 480-line | 0.10 | 0.35 | 18 | 41 | 64 |
| H.264 x264 veryfast 720p59.94 | 0.44 | 1.03 | 6 | 14 | 21 |
| H.264 x264 veryfast 1080p29.97 | 0.55 | 1.25 | 5 | 11 | 18 |
| H.264 x264 medium 1080p29.97 | 1.14 | 2.43 | 2 | 5 | 9 |

Reading the table against the bandwidth budget (§6.5): a full plant of 96 programs fits in
CPU only as standard definition, and 96 mostly-HD channels need on the order of 100–130 cores
(software-survey §9.6). The first milestones need 2–4 programs, which fit on 8 vCPUs in every
row.

GPU (RTX 2000 Ada):

| Use | Possible | Limits | Source |
|---|---|---|---|
| MPEG-2 encode with NVENC | No | NVENC has no MPEG-2 encode | software-survey §9.2 |
| H.264 encode with NVENC | Yes, progressive only | No interlaced encode on Ada; every rate change forces an IDR; consumer cards are limited to 12 sessions, qualified professional cards are not, and whether this card qualifies is [unknown]; capacity per card not measured | software-survey §9.2 |
| H.264 decode with NVDEC | Yes | Saves the 0.1–0.2 core per input [K] | software-survey §9.2, §9.6 |
| Friend's CUDA MPEG-2 encoder | Unknown | Not seen: rate control, buffer compliance, interlace and quality all unknown | design-inputs "Facts from the owner" |

Other resources, estimated:

| Resource | Estimate | Basis |
|---|---|---|
| Network out | 16 carriers ≈ 58,000 datagrams/s, ≈ 620 Mbit/s payload, split over two ports | software-survey §8 |
| Threads | About 3 per program plus 1 per input, 1 per carrier and 1 per interface: about 400 at 96 programs | §3 |
| RAM | Dominated by raw-frame queues: a 1080-line 4:2:0 frame is about 3 MB; with queues bounded at 8 frames per stage, well under 100 MB per HD program | arithmetic |

### 14.x Our own CUDA MPEG-2 encoder (added 2026-11-25) [measured]

A CUDA MPEG-2 encoder was built and optimized as a C++ spike and ported to Rust (`docs/ARCHITECTURE.md`; the C++ was retired once
the Rust held its gate and capacity). It is separate from the friend's encoder, which is
still unseen. It changes the capacity picture: video encode moves off the 8 vCPUs.

Sessions held at ≥ 99 % of ticks on time on the RTX 2000 Ada in `nixark`, hard content, all
coding tools on, staggered GOPs, frames uploaded from host memory, card otherwise idle:

| Format | Card to itself | Shared, typical | Shared, worst case |
|---|---|---|---|
| 1080i29.97 | 67 | 65 | 58 |
| 1080p29.97 | 75 | 70 | 62 |
| 720p59.94 | 90 (86–88 sustained, estimated) | 80 | 71 |
| 704×480i29.97 | 400 | 365 | 325 |
| Mixed, units of 1×1080i + 1×720p + 4×480i | 24 | 23 | 21 |

**[decided 2026-11-25]** The card is shared with Plex and Jellyfin. The owner's stated load is
1–3 simultaneous transcodes, some from 2160p sources, tone mapping under 10 % of traffic
(design-inputs). "Typical" budgets the encoder's tick at 85 % of the frame period (up to
three real-time transcodes, no tone mapping; worst measured tick ratio 1.13). "Worst case"
budgets 75 % (a tone-mapped 2160p stream in the mix; 1.18–1.33). Source: the spike's
measurements on the card. An earlier version of this table divided by 1.6; most of
that slowdown was an ordering fault in the encoder's own upload, since fixed.

Not covered by either budget: a transcoder running unthrottled (a burst while it fills its
buffer, typically seconds). One unthrottled 2160p transcode takes about half the card
(ratio about 2.0), and every tick is late for the duration. Budgeting for that would halve
capacity, so the encoder needs a deadline-miss policy instead: repeat the previous picture
and count the event **[proposed]**. At the typical planning point, the real-time worst case
makes 2–4 % of pictures repeat, in runs shorter than a second (measured). The 720p, 1080p
and mixed shared figures are estimates; 1080i and 480i were measured next to competitors.

Limits of these figures: runs of at most three minutes; the card is thermally limited at
capacity (90–91 °C, clock reduced); quality is 0.54 dB luma PSNR below ffmpeg `mpeg2video`
on average at equal bitrate, of which 0.48 dB is adaptive quantization by design; nothing has
passed through a transport stream, the modulator or a TV; host CPU for decode, scaling, audio
and mux is not included and is now the binding resource on 8 vCPUs. The encoder enforces the
buffer model strictly and changes rate under a constant sequence header (§8.5).

**Two ideas from another GPU encoder, measured [measured 2026-12-02].** nepeat's `mpeg2_cuda`
codes each picture with the f_code of its largest vector and rounds its quantizer at +0.25
(intra) and −0.25 (the others). Both were written into this encoder and measured against
the encoder as it was (`f795405`): 13 clips (crowd_run, park_joy, pedestrian_area and
FourPeople at 1080i, 720p and 480i, made as `tools/gate/prep_media.sh` makes the corpus, 60
frames interlaced and 120 progressive, and football at 480i), four rates each (1080i 6, 9, 13,
18 Mbit/s; 720p 4, 7, 11, 16; 480i 1.5, 2.5, 4, 6), rate control on, on an RX 7900 XTX
(the streams are the reference adapter's), decoded by ffmpeg, PSNR and SSIM of the luminance
against the source, BD-rate over the four points.

| | BD-rate, PSNR-Y (SSIM-Y agrees within 0.1) | 1080i | 720p | 480i | Worst clip | Extra passes per picture | Ladder pictures of 4320 |
|---|---|---|---|---|---|---|---|
| As it was | 0 | | | | | 0.0204 | 58 |
| f_codes per picture | −0.20 % | +0.05 % | −0.62 % | −0.07 % | +0.20 % | 0.0213 | 57 |
| Rounding 0.375 / −0.125 | −3.26 % | −2.59 % | −4.78 % | −2.57 % | +0.10 % | 0.0160 | 36 |
| Both (built) | −3.47 % | −2.59 % | −5.24 % | −2.77 % | +0.10 % | 0.0167 | 36 |

- **f_codes per picture [built].** The row statistics say how far the vectors of each row
  reach, so the host knows the picture's four f_codes before it writes the picture header
  and gives them to the bit packer with the quantization pass: no round trip is added. The
  gain is small. At a fixed quantizer the streams are 0 to 0.9 % smaller (most on quiet
  720p and 480i) and the pictures are the same; on 1080i with motion nothing changes,
  because one vector of 8160 macroblocks always needs the largest code. Limiting the search
  to make the codes smaller costs more than it saves (range 3 instead of 8 on 1080i
  FourPeople: +0.2 % at a fixed quantizer). The vertical component of a field vector counts
  double (H.262 7.6.3.1, Table 7-8), so its predictor always stays in range: the encoder had
  no stream outside that rule before either (the fixed f_code left room for it), and the
  conformance verifier decodes every vector against it (MV-FIELD-HALF-RANGE).
- **Rounding [built: intra 0.375 as before, the others −0.125 instead of 0].** Swept over intra
  0.25, 0.3125, 0.375, 0.5 and the others −0.375 to +0.125. Intra: 0.375 is the best on average
  whatever the other is; 0.3125 costs 0.2 to 0.5 %, 0.25 costs 0.8 % and 0.5 costs 1.9 %. The
  others: +0.125 costs 7.4 %, −0.0625 saves 2.3 %, −0.125 3.3 %, −0.1875 3.8 %, −0.25 4.1 %,
  −0.375 3.6 %. −0.125 is built because no clip loses with it (the worst is pedestrian_area at
  1080i, +0.10 %, −0.12 dB at 6 Mbit/s and gains at 13 and 18); the rate model predicts as
  before (fewer extra passes and ladder pictures; a session's first B pictures take a correction
  pass more often, because the model starts from 6.5 bits per level and the levels that the
  larger dead zone leaves cost 7 to 9: in the golden cases 64 passes instead of 54 in 489
  pictures). More dead zone is a trade by content: −0.25 saves 20.6 % on FourPeople at 720p and
  9.5 % at 1080i, and costs 1.4 % on pedestrian_area at 1080i (−0.27 dB at 6 Mbit/s). By format
  the best value is −0.25 to −0.375 at 720p, −0.19 at 1080i, and anything from −0.125 to −0.25
  at 480i; by rate, pedestrian_area at 1080i wants less at 6 and 9 Mbit/s and no less at 13 and
  18. A value per picture type or per quantizer is the open question; a setting could not know
  the content.
- No cost in time was resolved on the RX 7900 XTX (free-running, builds alternating, the
  card to one run at a time; the runs of one build differ by more than the builds). Sixteen
  1080i sessions, 4000 pictures, ten runs each: 4145 pictures/s as it was, 4090 with the
  f_codes, 4124 with both (the walls of a build spread 4 to 8 %); device time per tick 3.353,
  3.373 and 3.376 ms. The one difference outside the spread is quantization and packing with
  the new rounding, 0.294 ms against 0.287 per tick: at the same rate the quantizers are finer
  (quantiser_scale of the P pictures 39.9 against 44.3), so more coefficients are stored and
  quantized, and the transform is repeated for 2.1 % of the pictures instead of 1.4 %. One
  1080i session, nine runs: median tick 0.791 ms as it was (sd 0.003), 0.802 (0.007) with
  the f_codes, 0.799 (0.006) with both; a line-up of 4 × 1080i, 4 × 720p and 16 × 480i:
  2.154 (0.009), 2.155 (0.012), 2.169 (0.011).
- Not measured on the RTX 2000 Ada: the speed (k_rowstat, k_xf and k_quant changed by a few
  instructions each; the finer quantizers at the same rate are the part that could show) and
  the capacity gate at 64 programs.

**The second motion pass with the f_codes and the rounding [measured 2026-12-02].** The
second pass of the motion search (the zero vector as a candidate, two neighbors costed by
their SAD and the bits of their vectors; GUIDE, "The motion search's neighbors") and the two
ideas above were each built and measured alone against `f795405`. Together, on the same 13
clips and the same card, BD-rate in percent as PSNR-Y / SSIM-Y, on each change's own ladder
of rates (the one above, and the second pass's: 1080i 8, 11, 15, 19 Mbit/s; 720p 6, 9, 12,
16; 480i 2, 3, 4, 6):

| Ladder | | 1080i | 720p | 480i | All | Least gain of a clip (PSNR-Y) |
|---|---|---|---|---|---|---|
| The one above | Second pass alone | −3.98 / −5.51 | −4.90 / −6.31 | −2.80 / −3.66 | −3.81 / −5.05 | −1.76 |
| | f_codes and rounding alone | −2.59 / −2.53 | −5.24 / −5.34 | −2.77 / −2.72 | −3.47 / −3.47 | +0.10 |
| | Together (built) | −6.08 / −7.47 | −8.68 / −10.10 | −4.74 / −5.56 | −6.37 / −7.54 | −2.36 |
| | The two alone, multiplied | −6.45 / −7.87 | −9.91 / −11.33 | −5.49 / −6.30 | −7.14 / −8.33 | |
| The second pass's | Second pass alone | −3.64 / −5.34 | −4.69 / −6.08 | −2.64 / −3.48 | −3.58 / −4.85 | −1.60 |
| | f_codes and rounding alone | −2.98 / −2.93 | −5.57 / −5.65 | −2.74 / −2.74 | −3.69 / −3.69 | −0.32 |
| | Together (built) | −5.86 / −7.50 | −9.42 / −10.77 | −4.85 / −5.84 | −6.57 / −7.87 | −2.36 |
| | The two alone, multiplied | −6.50 / −8.09 | −10.03 / −11.42 | −5.31 / −6.13 | −7.13 / −8.36 | |

- The gains add to about nine tenths: 6.4 to 6.6 % of the rate together against 7.1 % if they
  were independent. No clip loses on either ladder (the least is pedestrian_area at 480i,
  −2.4 %; the most FourPeople at 720p, −14.6 and −17.6 %).
- **The two tuned values under the combination: neither changed.** Swept on the built tree,
  each ladder, against the built values (3/8 of lam per bit of a vector, −0.125): the weight
  at 2/8 is +0.19 / +0.06 % and +0.11 / −0.05 %, at 4/8 +0.02 / +0.25 % and −0.06 / +0.24 %:
  within a quarter of a percent, and PSNR and SSIM do not agree on the sign. The rounding at
  −0.0625 costs 0.5 to 1.1 % (10 or 11 of the 13 clips lose). At −0.1875 the mean is −0.62 /
  −0.88 % and −0.28 / −0.46 %, as it was alone, and as alone it is a trade by content:
  FourPeople gains (−5.8 and −2.9 % at 720p, −0.4 to −1.8 % at 480i and 1080i), pedestrian_area
  loses 0.6 to 0.95 % at 1080i and 0.45 % at 480i, football 0.3 %; without FourPeople the
  mean of 1080i and of 480i is above zero, and on the second pass's ladder the mean of 1080i
  is +0.07 % by PSNR with FourPeople. The nine combinations of the two values show no
  interaction: every row of the grid orders the roundings the same way.
- The second pass counts the bits of a vector at the largest f_code of the batch
  (`Geo::f_code`): the picture's own f_codes are known only when the pass is done. Where a
  picture is then coded with smaller ones, its vectors divide into motion_code and
  motion_residual otherwise than the pass counted. The sweep of the weight above is with
  that.
- **The rate model [measured].** Extra passes per picture over the 52 runs of the first
  ladder (4320 pictures): 0.0204 as it was, 0.0213 with the second pass alone, 0.0167 with the
  f_codes and the rounding alone, 0.0178 together; pictures on the ladder 58, 35, 36 and 29;
  no picture skipped, no I picture replaced and no underflow in any run of any build on that
  ladder, the sweep included (least room of the buffer 0.20 of it together, 0.195 as it was). In the
  golden cases (489 pictures, 422 coded): 56 correction passes as it was, 57 with the second
  pass, 54 with the f_codes, 64 with the f_codes and the rounding, 68 together; 41 pictures on
  the ladder in each.
- **Time on the RX 7900 XTX [measured]**, `tools/gate/kernel_ab.py`, ten rounds, against
  `49a37a3` (the kernels after the speed work, which had made the old second pass cheaper than
  it was when the new one was measured alone). A desktop application (a game) was drawing on
  the same card during these runs: the builds took turns under it, so the differences stand
  and the absolute times may be long. The mix of 64 sessions (16 × 1080i, 32 × 720p and 16 ×
  480i): all kernels 3086 → 3230 µs per tick (+4.7 %), median tick 4.181 → 4.300 ms (+2.8 %;
  sd 0.06 and 0.13). `k_mvsmooth` 171 → 295 µs, `k_xf64` 653 → 668,
  `k_rowstat` 51.2 → 54.0; `k_me` (1001), `k_quant` (200), `k_recon` and the entropy kernels
  within their spread. One 1080i session: all kernels 393 → 416 µs (+5.9 %), `k_mvsmooth` 29.3
  → 47.7, `k_xf64` 41.8 → 44.4; median tick 0.552 → 0.567 ms, inside the spread of the rounds
  (sd 0.03). The second pass is nearly all of it: with the second pass alone the kernels take
  3230 µs in the line-up (a run of its own, six rounds). Its code on the card has no stack and
  no shared memory (private and group segment 0, no spilled register), reading the records as
  words where they lie: 302 µs against 307 with its own record copied into a variable.
- Not measured on the RTX 2000 Ada: `k_mvsmooth` first (its registers and whether nvcc keeps
  the four neighbor offsets in local memory), then `k_xf*`, `k_rowstat`, `k_ent_pack` and
  `k_me` (the zero vector as a candidate), the tick at the mix of 64 sessions, and the capacity
  gate.

## 15. Test strategy

Four layers, from fastest to slowest. The first two run in `nix flake check`.

1. **Unit tests on pure state machines.** The slot scheduler, carousel, buffer models,
   timeline mapper, frame and sample clocks, fallback selector, statmux controller (including
   the invariant `Σ r_p ≤ pool` under random rate requests and lags), device supervisor and
   refusal function, EIT window roll. Property tests where the input space is large: random
   input timestamp sequences with resets and gaps must always produce a frame per tick and
   monotonic output timestamps.
2. **Golden-table tests against TSDuck.** Each generator's sections are decoded by TSDuck
   (`tstabdump`, `tstables --atsc`) and the decoded form compared with the expected lineup.
   TSDuck has full serialize and deserialize for every table and descriptor we emit
   (software-survey §2.1). TSDuck is a test oracle only and never a runtime dependency
   **[decided]** (software-survey §2.5). `mpeg2ts-reader` re-parses our packets in Rust tests;
   `ffprobe` and libdvbpsi's `dvbinfo` are second opinions, because TSDuck has at least one
   known misreport (software-survey §2.3, §11 item 8).
3. **Stream self-checks, modeled on ETSI TR 101 290.** A checker module consumes a TS (the
   mux output in tests and continuously in production on a tap before the pacer; probe
   captures after the modulator) and evaluates the indicators of standards-digest §11.1 with
   the cable thresholds, plus the PSIP cross-checks of standards-digest §11.2. In CI the mux
   runs for 60 s of stream time against synthetic encoders with no real-time pacing and must
   produce zero findings; the same file then goes through `tsanalyze --atsc --json`, `tsp -P
   continuity -P pcrverify`, and the JSON is asserted on (software-survey §2.5, §2.6 b).
4. **Soak on hardware with the probe.** Each milestone names a duration. Pass conditions are
   counters, not impressions: continuity errors, underruns, late AUs, table intervals, probe
   lock and `seq`, lineup match, memory slope.

Fault injection is part of layers 1 and 4: input kills, timestamp resets, stalled encoders
(a test encoder behind the trait that sleeps), a mux thread paused with `SIGSTOP`, a pulled
network cable, a modulator reboot.

Final acceptance for anything a viewer sees (guide, captions, audio selection, ratings) is on
real TVs, recorded by model (software-survey §7.2).

## 16. Milestones

Each milestone ends in something observable on a TV or on the probe and is useful on its own.
The order retires the largest unknowns first: what the box tolerates (M0), whether our own
mux satisfies real TVs (M2), whether the timeline survives real producers (M3), and whether
the box can be kept configured (M4). Every exit criterion is a check that can be run and
recorded; "the M0 tolerance" in later milestones means the figure measured in M0 question 4.

### M0 — spike on real hardware

No Rust. The ffmpeg-plus-`tsp` pipeline of software-survey §2.6 sends one CBR MPTS with two
programs and minimal PSIP to carrier 1. Helper files (`psip.xml`, `eit0.xml`, `mgt.xml`,
`stt-loop.sh`, a `run.sh` with the command line, an `analyze.sh` with the checks of
software-survey §2.6 b, and a `README.md` with the procedure) go in `tools/spike/`. Injection
periods are tightened to MGT 100 ms and CVCT 250 ms, since the loopback run exceeded the
limits at 150 and 400 (§7.2).

Preconditions, all needing the owner: Configuration Mode set to Manual (§10.3); the data
network decided (§4.2); slot 1's stream URL entered by hand on the Status Edit page; a TV or
the HDHomeRun connected through attenuation.

Instruments: the box's own pages by bare GET (`status.cgi`, `streaminfo.cgi`,
`diagnostic.cgi`, `debug.cgi`, `errorlog.cgi`), the HDHomeRun if it has arrived, a TV, and
`tcpdump` on the sending interface.

| # | Question | How it is measured | Decision that depends on it |
|---|---|---|---|
| 1 | UDP or RTP? | Same stream sent each way with the matching URL; input-present flag and bitrate on `status.cgi`, error counters on `debug.cgi`, probe lock and continuity | Default `framing` (§4.1) |
| 2 | Packets per datagram | `tsp -O ip --packet-burst` at 7 (enforced), 4 and 1 | Whether 7 is required, and whether short datagrams are allowed |
| 3 | Unicast or multicast; what a unicast URL means | Multicast group with `tcpdump` watching for the box's IGMP reports; unicast to the GigE address; both readings of the unicast URL (manual §4.1) | Addressing plan (§4.2); whether the data network needs an IGMP querier |
| 4 | Jitter tolerance | `regulate --packet-burst` raised from 7 to 16, 64 and 256 at the same average rate; then `tc netem` delay jitter on the interface; overflow and timeout counters on `debug.cgi`, continuity on the probe | Pacer precision target; whether `SCHED_FIFO` or `SO_TXTIME` is needed (§4.3) |
| 5 | Behavior near the rate ceiling | Mux rate stepped through 37.0, 38.0, 38.5, 38.80, 38.81, 38.82 and 39.0 Mbit/s; Oversubscription column, overflow counters, probe continuity and null share | Confirms 38.80 Mbit/s or lowers it; the null floor (§6.5) |
| 6 | Do EIT sections pass in MPTS mode? | Probe capture decoded with `tstables --atsc`; guide entry on a TV | Whether the guide (M5) is possible on this unit |
| 7 | What does the box rewrite? | Bytes sent (tee to a file) compared per PID with the probe capture: table sections, continuity counters, PCR values, adaptation-field flags, null share | Whether probe checks may compare section bytes; how PCR checks after the modulator are interpreted (§11.1) |
| 8 | The program table's overrun (§10.4) with live input | Stream left running at least 48 h; every 10 minutes record uptime, `streaminfo.cgi`, event log, `status.cgi`; look for garbage rows, reboots, errors | Which mitigation and what interval (§10.4) |
| 9 | Loss and recovery | Stream stopped for 1 s, 10 s, 60 s and restarted; time for the box and the TV to recover; what the TV shows | Process-restart behavior (§12); whether a restart needs anything special |
| 10 | Does a TV show the channels? | Scan on at least one TV: numbers 50.1 and 50.2, names, clock, guide entry | Whether the minimum PSIP set is enough; whether RRT or ETT is needed (software-survey §12 item 2) |
| 11 | Reboot time of the box | With the owner's approval, one telnet `epcs -c`; time until carriers lock again; check that settings survived | Cost of §10.4's option 3 |
| 12 | H.264 through the box (optional) | The same pipeline with `libx264` | Early evidence for the codec mix (M7) |

Exit criteria: every question has a recorded answer, or a recorded reason it could not be
answered and who is blocked; at least one receiver (TV or probe) shows both programs with the
names from our CVCT; the stream ran 48 h; results are written into §2, §4 and §19.

### M1 — probe

The probe driver of §11.1 as the first Rust code: flake from the `rust-flake` template,
configuration, metrics, the TS checker module of §15 in its first form. It is built against
the M0 spike stream. If the HDHomeRun has not arrived, M1 and M2 swap, and M2's hardware
criteria are re-run when it does.

Exit criteria: one rotation covers all 16 carriers in under 10 minutes; lock, `ss`, `snq` and
`seq` are exported for each; the lineup read from `streaminfo` matches the spike's CVCT;
stopping the spike stream is reported within one rotation; our checker and TSDuck agree on
continuity errors and table intervals for 20 captures; 24 h unattended with no driver failure.

### M2 — one carrier from our own mux

In-process test sources (color bars with a frame counter, a tone) feed `mpeg2video` and
`ac3`; the mux, the PSI and minimum PSIP generators, the carousel and the pacer are ours. Two
programs on carrier 1 at static rates. CI with TSDuck from the first commit.

Exit criteria, in CI on a 60 s stream: tables decode in TSDuck to the configured lineup; 0
continuity errors; PCR interval ≤ 40 ms; PCR error against byte position ≤ 1 tick of 27 MHz;
table cycles within §7.2; TS rate 38,800,000 bit/s within one packet per second; 0 buffer-model
violations. On hardware: a TV scan finds both channels with the right numbers and names and
sets its clock; the probe's `streaminfo` lists both; over a 24 h soak the mux reports 0
continuity errors and 0 underrun slots, pacer lateness at the 99.9th percentile is inside the
tolerance found in M0 question 4, and every probe sample shows lock with `seq` = 100.

### M3 — a producer on a TV

RTMP ingest, decode, timeline mapper, frame and sample clocks, fallback chain and slate.
The producer appears as a TV channel with silent audio.

Exit criteria: the producer's picture on a TV for 24 h; each of these injected 20 times: the producer
killed, the producer restarted (timestamp reset), the producer stopped for 30 s with `SIGSTOP`,
the producer idle then woken. Every injection leaves 0 continuity errors, no PCR gap over 40 ms,
0 underrun slots and no discontinuity flag; the picture reaches the slate within 1.6 s (hold
plus one GOP) and returns within 3.6 s of the input being healthy; other programs on the
carrier show 0 errors throughout. Measured and recorded: skew in ppm, frames repeated and
dropped per hour, and cores per program on `nixark`, which replaces the first row of §14 that
applies.

### M4 — modulator client and supervisor

The typed client, refusal function, supervisor and the mitigations of §10.3–10.4.

Exit criteria: every saved page in `work/device/web/` parses into its type (golden tests);
unit tests show each refused request is rejected before a socket is opened; with the owner
present, the client saves the RF plan (four modules) and 16 stream URLs and reads back
identical values; a stream URL changed by hand is reported within 60 s and corrected within
120 s; a reboot is detected within one poll and the configuration is
verified afterwards; the program-table patch of §10.4 has been applied with the probe
watching and its result recorded; the server has kept it in place for 7 days with input on at
least 4 carriers and no configuration drift.

### M5 — program guide

EIT, ETT, the schedule API and placeholder events.

Exit criteria: a TV's guide shows titles and descriptions for the current event and at least
12 hours ahead on every channel of the carrier; `tstables` decodes every EIT and ETT from a
probe capture; each PSIP PID stays under 250 kbit/s with 0 smoothing-buffer violations; a
7-day soak crosses 56 window boundaries with 0 section CRC errors and the guide still correct
on the TV afterwards; both settings of `ett_unique_extension` have been tried on each TV
model and the result recorded.

### M6 — all carriers

Sixteen carriers on both GigE ports, a slate wherever there is no content, the NixOS module
(a hardened systemd unit), and real capacity numbers.

Exit criteria: 16 carriers for 72 h with 0 continuity errors and 0 underrun slots per
carrier; pacer lateness at the 99.9th percentile inside the M0 tolerance at about 58,000
datagrams/s; a probe rotation shows 16 of 16 locked with the expected lineup; a service
restart brings every carrier back within 10 s with table versions continuing; §14 is rewritten
from measurements with real content, including AC-3 and scaling costs.

### M7 — H.264 output

The `libx264` implementation of the encoder trait on one test carrier, with the H.264 PMT
descriptors and transport flags of §8.2.

**[built 2026-11-30, except the TV record]** Any program can be H.264 (`codec = "h264"`),
mixed with MPEG-2 programs on one carrier, with the statmux, captions, step-down and the
self-check. Checked offline and in real time on bagel (STATUS §1.1b); `tb-ts-verify` checks
the AUD, the SPS and PPS at each IDR, the IDR interval and both flags. The TV record and the
default per channel are open.

Exit criteria: our checker and `ffprobe` confirm an access unit delimiter in every AU, SPS
and PPS at every IDR, an IDR every 0.5 s, and the random-access and priority flags; each TV
model on the plant is recorded as decoding H.264 or not; the default codec per channel is
decided from that record.

### M8 — statmux

The controller of §8.4, first on `libx264`, then on `mpeg2video` by reopening at GOP
boundaries.

Exit criteria: on a carrier with 4–6 programs of mixed difficulty, over 24 h: `Σ r_p ≤ pool`
at every tick, 0 buffer-model violations, 0 late AUs; a step change in one program's content
is followed by a completed reallocation within the measured encoder lag + D + one tick; for
the same content and pool, the worst program's average quantizer is lower than with an equal
static split, by a margin that is recorded; for MPEG-2, 1,000 consecutive reopen rate changes
with 0 buffer-model violations and no visible fault on a TV.

### M9 — audio features

Needs a producer with audio (the producer's own audio milestone or a test input). Loudness
normalization, a second audio track with language signaling.

Exit criteria: for test inputs at −10, −24 and −35 LKFS, output measured over 10 minutes is
−24 ± 2 LKFS with `dialnorm` 24 in the bitstream; audio stays within one AC-3 frame (32 ms)
of video on a sync clip, with no trend over 24 h; a TV's audio menu offers both languages and
switches between them.

### M10 — ratings and captions

Exit criteria: a TV's parental lock blocks a test event rated TV-MA and passes one rated
TV-G; CEA-608 CC1 and CEA-708 service 1 text from a test source appears on a TV; captured
streams carry the per-frame caption counts of standards-digest §6.3 and the caption service
descriptor in PMT and EIT.

### M11 — alternative encoders

NVENC H.264 and the friend's CUDA MPEG-2 encoder behind the trait, each evaluated against the
CPU reference with the probe and TSDuck **[decided]**.

Exit criteria: for each candidate, a recorded table of the M2 and M8 conformance checks
(buffer compliance, fixed GOP, rate change behavior, captions), quality at equal rate
against the reference on recorded clips, and cores and GPU load per channel; a recorded
decision to adopt, restrict or reject.

### M12 — hardening and later inputs

Pass-through for compliant inputs, LL-HLS pull, and a long soak.

Exit criteria: 30 days with 0 unplanned process restarts, memory slope under 1 MB per day
after the first day, 0 continuity errors at the mux output, and every carrier locked in at
least 99.9 % of probe samples outside planned modulator restarts.

## 17. Code conventions and dependencies

The layout of the Rust workspace (crates, the sans-io rule, the device protocol, the Nix build)
is in `docs/ARCHITECTURE.md`; where that document and this section differ on build tooling
(breakbulk instead of Crane), that document is current.

Linked into the server (versions and licenses in software-survey §10): `ffmpeg-the-third`
(features `codec`, `format`, `software-scaling`, `filter`) over FFmpeg 9.0.x with libx264;
`tokio`, `tokio-util`, `crossbeam-channel`; `axum`; `serde`, `toml`, `humantime-serde`;
`anyhow` in `main`, `thiserror` in modules; `tracing`, `tracing-subscriber`; `bytes`;
`bitstream-io`, `crc`; `socket2`, `nix`; `rusqlite` (bundled); `reqwest` (device client);
later `cea708-types`, `cea608-types`, `h264-reader`, `m3u8-rs`. Dev-dependencies:
`mpeg2ts-reader`, `proptest`.

External tools, never linked: TSDuck (CI oracle and M0), `hdhomerun_config` from
`libhdhomerun` (probe), `ffprobe` and `dvbinfo` (second opinions).

Not used, with reasons in software-survey §4 and §6: FFmpeg's mpegts muxer at run time,
GStreamer, the recent DVB crate families, `srt-tokio`, UDP segmentation offload.

Nix: the `rust-flake` template through cruft, with Crane, and checks for build, clippy with
`--deny warnings`, fmt, nextest and coverage. FFmpeg with
x264, `pkg-config` and `libclang` for bindgen as build inputs; TSDuck in the check
derivation's inputs. `nixosModules.default` provides `services.totalblonder` as a hardened
systemd unit, sets the `fq` qdisc if `SO_TXTIME` is adopted, and grants real-time scheduling
only if M0 shows it is needed.

Lints and layout: no `unwrap` outside tests; `unsafe` only in named modules with SAFETY
comments, expected to be `codec::ffi` (raw libav context fields, §8.1), `ingest::avio` and
`output::sys` (`sendmmsg`, `clock_nanosleep`). Pure modules (`mux`, `psip`, `statmux`,
`timeline`, `fallback`, `device::supervisor`) take no clock or I/O handles.

## 18. Assumptions and open questions

### 18.1 Assumptions the owner has not confirmed

All of these are **[proposed]** working assumptions. Changing any of them changes sizing, not
structure.

| Assumption | Basis | What changes if wrong |
|---|---|---|
| The host is the VM `nixark` with 8 vCPUs, 31 GB RAM and an RTX 2000 Ada (16 GB). The vCPU count can be raised; the physical host has 2 × 16 cores (64 threads), and its vCPUs are already over-allocated to other VMs. | design-inputs "Host" (verified 2026-11-24) | §14 |
| Target lineup size and resolutions are not known. The design supports 16 carriers × 6 programs; the first milestones are sized for 1 carrier with 2–4 programs. | manual §4.2 (limits) | §14, milestone sizes |
| CPU cost per channel is taken from measurements on another machine (`bagel`, Ryzen 7 5800X) with synthetic input. It must be re-measured on `nixark` with real content. | software-survey §9.4; design-inputs "Host" | §14 |
| The TV models and their H.264 support are not known. MPEG-2 is the default output codec. | design-inputs "Codec choice per channel" | codec mix, §14 |

### 18.2 Open questions

For the owner:

1. **Data network. [decided 2026-11-26]** Network settings may now be changed (the earlier
   rule applied only during the investigation). GIGE1 is on the rack switch's sfp-sfpplus14
   and GIGE2 on sfp-sfpplus8, each module with its speed forced (neither links under
   auto-negotiation). Each GigE port gets a VLAN of its own, with no router interface:
   VLAN 20 `10.42.20.0/24` for GIGE1 and VLAN 21 `10.42.21.0/24` for GIGE2. `nixark` gets
   one SR-IOV VF in each, and the owner's VF policy pins each VF's VLAN. Each data VLAN has
   one receiver, so multicast reaches the box even if no switch acts on its IGMP joins. GIGE1
   answers ARP, so unicast is the fallback.
2. **Manual mode. [done 2026-11-27: Manual mode set and both GigE ports re-addressed by one
   save, verified by EEPROM dumps; notes/first-air-log.md §0]** What an `admin.cgi` save writes is now known (firmware §4.1).
   Only the fields present in the POST are applied, and a changed GigE address reboots the box
   right after the write. The plan is one POST, made by hand with the owner present, carrying
   only `configMode=1` and the six GigE fields. The box then reboots into Manual mode with both
   GigE ports re-addressed and GIGE2's mask and gateway overwritten. Take a fresh EEPROM dump
   before the POST and compare after. Deleting the flash config file stays an optional extra.
3. **Confirming Manual mode at run time. [done 2026-11-28: the one bare read is allowed]**
   A bare GET of `admin.cgi` shows the mode and was done safely once (device §11.3). A Guest
   gets "Unauthorized Access", so the read happens only in an Administrator session: each
   write's, and the hourly check's (§10.2 "Logins").
4. **The program table's overrun. [done 2026-12-02: patched by hand; the server keeps it]**
   The one-instruction patch was written into the running `mux_sync` on 2026-12-02 (§10.4
   option 1), and the server holds the Administrator telnet and FTP login to put it back
   after a boot (`[modulator.program_table] patch`, on by default).
5. **Host.** `nixark` is a VM with 8 threads (design-inputs "Host"). Should its vCPU count be raised, and to what, given contention with the other VMs?
6. **Lineup.** How many channels, at what resolutions, and how many carriers at first?
7. **TVs.** Which models are on the plant? Are integer frame rates and H.264 worth testing
   on them early?
8. **Guide content.** Where do event titles come from: a schedule the owner writes, a
   "now/next" call from producers, or placeholders only?
9. **Caption and audio sources.** No current producer has audio or captions. Which comes
   first?
10. **Supervisor login. [done 2026-11-28; changed 2026-12-08]** The supervisor's Admin session
    logs a human out of the web UI and the reverse. A Guest login reads every page the
    supervisor polls (status, QAM config, Stream Info, Diagnostics, Debug, event log, Status
    Edit) without ending the Admin session. The supervisor polls with the read-only account
    from lines 3-4 of its credentials file when they are there, and logs in as Admin only to
    write or to check the configuration mode, logging out after (§10.2 "Logins").
11. **Syslog. [done 2026-11-27: destination 10.42.0.10:514 (VictoriaLogs), all three
    categories on; takes effect at the next boot; notes/first-air-log.md §0]** The box sent syslog to
    10.42.0.53 with all categories disabled (device §4, §11.3).
12. **1080i.** Is interlaced MPEG-2 output wanted at all? It costs about 3.5 times a 720p
    channel (software-survey §12 item 5).

For the friend (design-inputs "Questions for the friend"): what set this unit up on
2026-09-07 and wrote the table at EEPROM 0xF10 (corruption-48 §8); what "corrupted" looked
like and how long it took to appear; what generates her streams and guide data; whether her
CUDA MPEG-2 encoder's source is available and what rate control it has.

To be measured (M0 unless noted): every [unknown] row of §2; the items in the M0 table;
whether the box passes every PID and flag untouched (standards-digest "Open questions" 10);
boot time of the box; the HDHomeRun's model, tuner count and control details when it arrives
(software-survey §12 item 7).

Standards and receiver behavior, to settle on real TVs: the ETT extension value; whether a
CVCT-only MGT is acceptable; the trailing bits of the caption service descriptor; described
video labeling; how many EIT windows TVs use; STT cadence; audio-only channels
(standards-digest "Open questions" 1, 2, 4, 5, 8, 9, 15).

Design points left open in this draft: whether to build FFmpeg ourselves to patch
`mpeg2video` rate control or adopt FFmpeg 9.1's reconfigure API (software-survey §12 item 4);
whether statmux is worth its complexity at six programs per carrier against tuned static caps
(software-survey §12 item 6); whether the producer should gain an MPEG-TS or SRT sink
(software-survey §12 item 8); the EAS trigger format on UDP 5050, which is not decoded
(device §11.4) and not needed by this design.

## 19. Verified so far

What has actually been done and verified. All dates are 2026-11-24. Nothing here involved
sending a stream to the modulator or writing its configuration.

- **Firmware on the device equals the published image.** All 96 non-empty files pulled from
  the running unit over FTP are byte-identical to the root filesystem extracted from
  `EPCS_1_1113.bin`, except the generated configuration export (device §1). The vendor's
  published files have the same SHA-256 as `docs/external/eqam-420b.zip`, and 1.1.13 is the only
  published build (research §1).
- **Flash safety copy.** The 2 MB configuration flash (`mtd0`) was read twice through a
  temporary copy in the device's RAM; both reads are identical (SHA-256 `85054757…f76df9`),
  saved as `work/device/flash/mtd0.bin` (device §11.1). The web configuration export is saved
  as `work/device/config_file.dat` (device §5).
- **EEPROM safety copy.** A 260-byte read-only program (`tools/eedump/`) was uploaded to the
  device's RAM, run twice and removed; both 8 KB dumps are identical (SHA-256
  `2f27ba03…5f55`), saved as `work/device/eeprom.bin` and not committed because it holds
  credentials (corruption-48 §8).
- **Defect A confirmed on this unit.** The dump holds exactly the bytes predicted for QAM
  saves of modules 2 and 3 made in SPTS mode: 10, 11, 12, 13 at 0xA91… and 6, 95, 96, 97 at
  0xC91… (corruption-48 §8). Defects B and D are proven in disassembly; their effects on this
  unit are not observed (corruption-48 §0).
- **Unexplained table in the EEPROM.** Offsets 0xF10–0x108F hold a structured table matching
  the 48-line flash file; no analyzed 1.1.13 program writes it, and it overlays GIGE2's mask
  and gateway and the stored channel-table settings (corruption-48 §8).
- **Live state recorded.** MPTS mode, IGMPv2, 16 carriers on and locked at 256-QAM, no inputs
  configured, Configuration Mode Automatic, uptime about 6 d 18 h (device §4;
  corruption-48 §8).
- **Spike pipeline run in loopback.** The M0 command line was run to a file (40 s, 186.6 MB)
  and to `127.0.0.1:5000`, captured with `tsp`. Measured: TS rate from PCR 36,999,998 bit/s;
  two services; 0 continuity errors; 2,848 PCRs with 0 jitter; MGT every 146 ms (maximum
  170); CVCT every 344 ms (maximum 440); STT advancing. Multicast was not sent
  (software-survey §2.6).
- **TSDuck as oracle.** A two-channel CVCT, an MGT, an STT and two ATSC EITs compiled and
  decoded correctly; the MGT byte counts must be supplied by hand; TSDuck 3.44 misreported a
  59.94 Hz MPEG-2 stream as 25 Hz (software-survey §2.1, §2.3).
- **Encode cost baseline.** Measured on `bagel`, not on the target host, with synthetic input:
  the first column of §14 (software-survey §9.4).
- **Target host.** `nixark` reports 8 CPUs (AMD EPYC 9124), 31 GB RAM and NVIDIA driver
  595.71.05 (design-inputs "Host").
