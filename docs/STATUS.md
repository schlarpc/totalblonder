# Status: what is built and what is needed

As of 2026-12-03.

The goal is a server that takes video from the network, makes compliant MPEG-2 transport
streams from it, and feeds a Blonder Tongue EQAM-420B so that cable-ready TVs show numbered
channels with a guide ([`SPEC.md`](SPEC.md)). How to use it is in [`GUIDE.md`](GUIDE.md).

**Where it stands.** The server runs in production on one plant: two carriers into an
EQAM-420B (one on each GigE port), with the statmux, `auto` audio and the modulator
supervisor in report mode. Every input type has been run end to end on the plant's GPU host
against real or simulated sources. The RF output has been checked with an HDHomeRun, beside
captures of the server's own output (§1.6d). What has not been checked yet is the picture on
real TVs.

Terms used below:

- **Elementary stream:** the coded video (or audio) of one program, with no container.
- **Transport stream:** the container a modulator and a TV expect.
- **Mux:** the component that builds a transport stream.
- **Gate:** our automated test run (`tools/gate/`), and `nix flake check` for everything without a GPU.
- **nixark:** the plant's host, with an NVIDIA RTX 2000 Ada; most real-time measurements are
  from it. **bagel:** a development machine without a GPU.

## 1. Built

### 1.1 Video encode (MPEG-2, on the GPU)

Crates: `tb-m2v-syntax`, `tb-m2v-rate`, `tb-m2v-encoder`, `tb-device`, `tb-device-gpu`,
`tb-device-ref`, `tb-kernel-abi`, `tb-engine`, `tb-m2venc`; kernels in `crates/tb-kernel-abi/kernels/`.

| Capability | State | Evidence |
|---|---|---|
| Formats | 1080i and 1080p at 29.97, 720p at 59.94, 704×480i at 29.97; others refused at open | tests and gate |
| Coding tools | I, P and B pictures, field and frame prediction, adaptive quantization | `docs/ARCHITECTURE.md` |
| Rate control | Constant rate, and a ceiling with a variable rate under it; the decoder buffer limit is never broken; rate changes mid-stream under one sequence | Gate torture cases |
| Film mode | 24 fps sources coded as film frames with display flags (`film = "auto"`; H.264 programs too, §1.1b) | tests and gate |
| Captions | Caption bytes per frame validated and written; text captions from SubRip/WebVTT through `tb-captions` | Gate caption case |
| Active Format Description and bar data | `DTG1` in every picture and `bar_data()` with every boxed one, from the rectangle the converter fitted the source into, numbered per SMPTE ST 2016-1 Table 2 (SPEC §7.7) | ST 2016-1 Annex B examples as tests; on nixark 4:3, 16:9 and 2.39:1 sources give 1001, 1010 and 0100 with their bars, `tb-m2v-verify` clean |
| Capacity, card to itself | 67 × 1080i, 75 × 1080p, 90 × 720p, 400 × 480i | `docs/SPEC.md` §14.x |
| Deadline policy | A tick that would not end by its deadline is coded at reduced effort first (without the second motion pass, its cost learned from the ticks) and gives pictures up, lower priority first, only for what that does not cover | SPEC §12.1; §1.6q: on an RX 7900 XTX at loads just past what fits, no picture given up where there were 24 a run (74 × 1080i), 17 (312 × 480i) and 46 (a mix of 68), and 2, 4 and 158 where there were 728, 1,462 and 802 further past; 0.05 to 0.12 dB on the pictures coded so. Not measured on the RTX 2000 Ada |
| Motion search | Three levels (1/4, 1/2, full sample) and half samples, with the previous picture's motion and the zero vector as candidates; then a second pass in which a macroblock takes a neighbor's motion where that is cheaper in prediction error and vector bits (H.262 Table B.10 against the left neighbor's vectors). `[tuning.gpu] motion_neighbors` (1; two: 3.6 % less bit rate at equal PSNR than the left neighbor alone by a fixed allowance, at no measurable cost on an RX 7900 XTX; 4 gives 4.7 % for 2 to 7 % of the tick. Not timed on an NVIDIA card | `docs/GUIDE.md` §14 ("The motion search's neighbors"); 13 clips, four rates each |
| Kernels chosen per card | The transform kernel's thread blocks (four sizes) and the motion kernels' sums (two forms: an RTX 3090 gains 8 to 9 % from the one an RTX 2000 Ada loses 2 to 3 % with) are timed on the card off the air and kept (`[tuning.gpu] transform_blocks`, `motion_sums`); same streams whatever is chosen | `docs/notes/gpu-load-and-power.md` §6.4, §7; `docs/SPEC.md` §5.6 |
| NVIDIA cards | One image for every card from the RTX 20 series on (PTX, compiled by the driver at load: 2.2 s once per build and driver on the RTX 2000 Ada, same tick times and streams as the sm_89 cubin before); loaded on the RTX 2000 Ada only | `docs/notes/gpu-load-and-power.md` §8 |
| AMD cards (HIP) | Same kernels, same output: golden cases and float parity identical on an RX 7900 XTX; a kernel fault is `Lost` as on CUDA (core files turned off for that); capacity not measured | `docs/ARCHITECTURE.md` §5.2, §7.3 |

### 1.1b Video encode (H.264, libx264 in a sandboxed worker)

A program's video may be H.264 (`codec = "h264"`) beside MPEG-2 programs on the same carrier.
Crates: `tb-h264`, `tb-encoder-proto`, `tb-encoder-client`, `tb-encworker`; in the server
`encode::x264` behind the same `ProgramEncoder` trait as the MPEG-2 sessions (`encode`).

| Capability | State | Evidence |
|---|---|---|
| Formats | The four of the server: High profile, level 4.0 (1080i, 1080p29.97, 720p59.94) and 3.0 (480i), SCTE 128-1 Tables 9A-9C; AUD in every AU, SPS and PPS with every IDR, VUI timing, no NAL HRD | config tests; offline runs below |
| Rate | Capped VBR (CRF 20 under a cap at D = 0.5 s); the statmux changes the cap at any picture; a ceiling within the level and what H.222.0 §2.14.3.1's MBn drains (11.49 Mbit/s at 480i, 23.24 at 1080 and 720p) | refused at load above; real time below |
| Pictures | Slate, black and live pictures (converted on the card by the MPEG-2 path's kernels, then downloaded), one copy into the worker | devconv test; real time with two live inputs |
| Captions, AFD, bar data | T.35 SEI on every picture | SEI test; offline: cc_data and AFD on every picture, the text read back in display order; ffmpeg reads the 720p program's captions with their times |
| Step-down | New worker first (at the statmux's restart rate), old one drained, `end_of_seq`, the splice of SPEC §9.4 (new stream from the old one's last DTS, x264 started with the buffer the time allows), `VideoReconfig` | real time: a 1080i program that could not keep up stepped to 480i; 181 frames of 1080i, `end_of_seq`, then 988 of 704 × 480; `tb_h264::verify` and ffmpeg's strict decode find nothing. 2026-11-30 with the splice (bagel, six 1080i programs, `medium`, one thread each): two stepped to 480i, each with a DTS step of 66.7 ms and one picture missing (before: D + 3 periods, 534 ms), SRAPs 167 and 234 ms apart, self-check nothing at S1-S3, `tb_h264::verify` no blocking finding on all six, ffmpeg strict 0 errors |
| Failures | Worker crash: pictures in flight lost, restart with an IDR; circuit breaker logged at ERROR and in `encoder_circuit_open` | real time: SIGKILL at 20 s, open again 128 ms later, 11 pictures lost, the other program untouched |
| Film mode | `film = "auto"` as for MPEG-2: `pic_struct` 5/6 (three fields) on 1080i and 480i, 7/8 (frame doubling and tripling) on 720p, each picture's field order given to x264; film with the NAL HRD refused (x264's CPB timing would contradict the PES times) | worker tests (`tb-encworker/tests/film.rs`); offline and real-time runs below |
| Not supported | NVENC and VA-API (the trait has room) | |

Measured on bagel (Ryzen 7 5800X, no GPU: the reference device, release builds), 2026-11-30:

- Offline, 8 s, carrier 1 H.264 1080i + MPEG-2 480i, carrier 2 H.264 720p59.94 + H.264 480i +
  MPEG-2 480i, subtitles on four programs, statmux off and on: `tb-ts-verify` finds nothing at
  any severity on any of the four carriers; every H.264 stream passes `tb_h264::verify` with no blocking
  finding (with its PES times; `VUI-CHROMA-LOC` is x264's and expected), has every picture
  (204 at 29.97, 408 at 59.94), an IDR every half second, AFD and `cc_data` on every picture,
  and ends with `end_of_seq`; ffmpeg 9.0.2 decodes each elementary stream with
  `-xerror -err_detect explode`: every frame, no error.
- MPEG-2-only configurations give byte-identical carriers before and after the change
  (static and statmux, 480i programs with subtitles, `TB_OFFLINE_UNIX0`).
- Real time, two H.264 480i programs from looping files, statmux on a 10 Mbit/s carrier: the
  statmux moved the rates (2.15 to 5.90 Mbit/s); no picture shed or late at the hub; x264
  holds 11 frames (367 ms) and the delay from submission to access unit is 491 ms at most
  (555 ms with the bound one frame period looser, which left too little room).
- ffmpeg reads the 720p H.264 program's captions with their times; it reads none from
  interlaced programs, H.264 or MPEG-2 alike (known, `tools/rfprobe/sync.py`).
- A worker killed offline (by accident, on another run): 13 pictures lost, the next worker
  started 81 ms later with an IDR; the stream still passes `tb_h264::verify`.
- Film mode, 2026-11-30 (bagel; the real-time runs on its RX 7900 through HIP):
  - Worker tests (`tb-encworker/tests/film.rs`): 1080i steady 3:2, 480i 3:2 with breaks from
    either field (top- and bottom-first sessions), 720p frames shown three, two and one
    times, ordinary pictures in film sessions, each with the cap lowered and raised: no
    blocking finding of `tb_h264::verify`, `pic_struct` and field order as asked, PTS and DTS
    on the field grid, the buffer model holds at the client's DTS, IDR pictures at most two
    fields (two frame periods at 720p) after each half-second point. Without the per-picture
    field order the verifier reports `SEI-PIC-STRUCT` on every bottom-first picture.
  - Real time, 30 s, one carrier with the statmux on, three programs from a 23.976 Hz H.264
    file (crowd_run): H.264 480i film, MPEG-2 480i film, H.264 720p film. `tb-ts-verify`:
    nothing at S1-S3. ffmpeg decodes all three with `-xerror -err_detect explode`: no error.
    ffprobe: H.264 480i 700 pictures, 389 of three fields (194 bottom first, 195 top first)
    and 311 of two, the same pattern as the MPEG-2 program beside it (391 and 308); H.264 720p
    308 frames shown twice and 390 three times. Both H.264 streams pass `tb_h264::verify` with
    no blocking finding, an IDR every half second (60 in 30 s), AFD and `cc_data` on every
    picture, and both captions read back in display order. The same run without film mode:
    895 and 1790 pictures, also clean.
  - Bits, at the same CRF with a cap that does not bind (11 and 18 Mbit/s, statmux off,
    20 s): 480i film 4.11 Mbit/s against 5.89 without film mode (30 % fewer); 720p 12.6
    against 11.8 (7 % more). x264 gives a picture shown longer a lower quantizer (its rate
    control weighs each picture by its display time), and without film mode 720p's repeated
    frames cost almost nothing, so at 720p film mode buys quality, not bits. Quality was not
    measured. (The host was loaded by other runs: the runs without film mode lost packets in
    the file writer, which `tb-ts-verify` reports as CC errors; the encoder's output is
    unaffected.)
  - Offline (`TB_OFFLINE_UNIX0` fixed; no live inputs offline, so the slate, which film mode
    shows as pictures of three fields or frames): H.264 1080i, 480i, 720p and 1080p film beside
    MPEG-2 480i film. H.264 1080i 92 pictures, alternately top-bottom-top and
    bottom-top-bottom, exactly as the MPEG-2 1080i film program; 720p 92 tripled frames.
    `tb_h264::verify` and ffmpeg's strict decode: nothing. `tb-ts-verify`: nothing at S1-S3 up
    to the last 0.5 s; at the very end `PTS-REPETITION` on the H.264 PIDs (no PTS for 732 ms
    before the file ends: the run's end, where the mux has sent the last access unit up to
    D early; without film mode the same gap is 697 ms, 3 ms under the limit).
  - Without film mode the H.264 output is byte for byte what it was (offline, four H.264
    programs of each format and two MPEG-2, the sha256 of both carriers equal before and
    after).
- Not measured: real time on nixark's CPU next to the live server, capacity (how many x264
  programs a host carries), H.264 on TVs (§3).

### 1.2 Input pipeline (on the GPU) and timeline

Crates: `tb-decode`, `tb-convert`, `tb-timeline`, `tb-pipe` (harness). The timeline's mapper,
frame clock and fallback selector are used by the server (`source.rs`).

### 1.3 Transport stream, tables, output

| Crate | What | Evidence |
|---|---|---|
| `tb-ts` | Packets, adaptation fields, PCR and 33-bit stamps, PES headers and cursor, sections with CRC-32/MPEG-2, packetizer and reassembler (H.222.0) | unit tests |
| `tb-psip` | PAT, PMT, CVCT, MGT, STT, EIT, ETT, RRT and descriptors (AC-3, ISO 639, caption service, content advisory, service location, extended channel name, AVC) from one validated lineup; guide windows; versions that change only with content; US ratings limited to CTA-766's permitted messages, plus rating systems of our own sent as RRTs (SPEC §7.7); GPS time and US DST | TSDuck decodes every table as intended; the RRT and multi-region advisories checked by `tb-ts-verify` |
| `tb-mux` | Constant-rate MPTS per carrier: slot clock with exact PCR, T-STD admission (transport, system, smoothing, AC-3 buffers), video by `DTS − D` through token buckets, audio by PTS, late-AU policy, no video PID ever runs dry (repeats, SPEC §6.6), table carousel with STT | 20 s simulations; TSDuck: 0 PCR over 1 µs jitter, rate exactly 38.8 Mbit/s, 0 continuity errors |
| `tb-output` | UDP and RTP framing, UDP (multicast with interface and TTL) and file sinks, the pacer that owns time and covers a late mux with nulls | real time on nixark: 99.8 % of datagrams within 50 µs |
| `tb-ts-verify` | Independent checker (148 rules, one of them this plant's modulator's: `EQAM-VIDEO-DRY`): TR 101 290, cable table rules, PSIP cross-checks, T-STD; library and CLI | agrees with TSDuck; finds nothing in our streams, offline or real time |
| `tb-statmux` | A carrier's video pool by complexity, lower before raise, never overcommitted; the pool moves for `auto` audio tracks (a smaller pool only once the mux fits it) | simulation tests; nixark, three live programs, 2026-11-28 |
| The card's memory (`tb-pool`, `tb_m2v_encoder` extents, `memory`; SPEC §13.4) | The encoder's sessions lie in extents of 256 MiB, each a driver allocation taken and given back at run time by a memory thread, never by the tick thread; an extent is the batch of one kind of session, and sessions are moved between batches of their kind (device copies at the head of a tick, at most 64 MiB a tick) so that scattered free slots come free as extents. A program holds memory for the format it codes, and for a second during a switch. The decoders are admitted to the card by what decoders are measured to take (the card's memory in use less the server's own), kept in the state file from start to start, with picture regions the size the inputs' pictures needed; inputs that did not fit are let on when a measurement or a departure makes room. When the driver has no room for an extent a session waits for, decoders leave the card for it, the least important programs' first. The picture converter's classes are in one extent (it had 64 MiB and 32 MiB a program). **Regions made on air: built 2026-12-04 (§1.6u)** | The state machine, the rule of selections under a shortage and the budget are proven with Verus on the source the server compiles (flake check `proofs/x86_64-unknown-linux-gnu/variant-verus/check`, 79 verified, 0 errors; nine seeded faults rejected); streams with and without moves are equal on the model device; allocation beside a running encoder measured on an AMD card (about a millisecond off the tick thread, the ticks' median unchanged). Computed for 16 × 1080i + 32 × 720p + 16 × 480i: 2,304 MiB in nine extents (2,816 with the converter's and the spare) against the pool's 3,628 MiB and the converter's 2,112 MiB. The reload and film tests on an AMD card: 16 passed (`TB_RELOAD_TEST_GPU=hip`, `TB_FILM_TEST_GPU=hip`, 2026-12-02); not run on NVIDIA. **On the plant (RTX 2000 Ada, 64 inputs of 704×480, 2026-12-02, §1.6m):** all 64 decoders on the card at each of five starts (with the fault's 226 MiB kept: regions cut to 159 MiB, 15,307 MiB of 16,380 in use; with nothing kept: 55 MiB, 8,649 MiB; with 23 MiB kept: 6,601 MiB, then 6,345), no input in software in any sample; a step up that found no slot asked for an extent and was made with it 17 s later. Not seen on the plant: decoders leaving the card for an extent (the driver never refused one) |
| Step-down: which programs (`overload.rs`; SPEC §12.1) | Since 2026-12-02 a decision estimates the work that did not fit (pictures given up, by their macroblocks; ticks that ran over), adds headroom (`[tuning.overload] headroom_share`), and chooses the steps that shed it for the least loss of the inputs' own detail, lowest importance first; a program fed by a 480-line input steps before one fed in HD. The steps go back to back, then a whole window is measured. A step that costs picture needs the threshold's share lost; a step that costs none needs a steady loss, something lost in at least half of the window's seconds (until 2026-12-02: any loss). Steps back up undo the costly steps first, and are made only into room the ticks have shown for all of `recover` (the hub gives the governor each second's longest tick); a step up the hub cannot place yet is decided again a window later | Tests of the governor alone, on a model of the plant test of 2026-12-02 (one decision, the sixteen upscaled programs first, nineteen switches in a row, no loss after) and on models of the plant runs of §1.6m (a single late tick steps nothing; steps up stop where the room ends, wait for room that lasts, and are decided again soon when refused). **On the plant (§1.6m, an hour, 64 programs on 480-line inputs):** four decisions in the first 68 s (24 steps), none in the 59 minutes after, no source switch; 1,035 pictures given up and 96 ticks late remain in the 58 minutes the gate counts, at single ticks. **Open:** a start takes several decisions (the first estimate is about half of what is needed); no step up was due in the hour; the costly path (HD inputs) was not run on the plant. **Reduced effort (2026-12-03, §1.6q):** ticks the deadline policy coded without the second motion pass are no deficit and never make a step that costs picture; half of a window's ticks and more make the steps that cost nothing and hold steps up back (tests only: not run on the plant) |
| Default ladders (`config::default_ladder`; SPEC §12.1) | A program's default ladder is made from the formats' work (macroblocks per second): each rung sheds at least a fifth of the work of the rung above. 1080i, 1080p and 720p step to 480i as before; with `[overload] ladder_1440 = true` (default false) a 1080-line program has 1440×1080 between. A rung is a ceiling for a program that follows its input's raster | Unit tests of the ladders and of the raster each rung codes. 1440×1080 MPEG-2 has not been shown on a real TV, which is why it is off |
| Step-down: the switch (`video.rs`) | Under sustained overload programs step down their ladders (default to 480i): new session opened first, the old one ended with `sequence_end_code`, a gap of the new buffer delay, the mux and statmux reconfigured with the new stream, the decoder worker re-specced; back up after 5 min without loss (SPEC §12.1) | 96 × 1080i on nixark: steps every window, the switched stream conformant at the switch |

### 1.4 Audio

| Crate | What | Evidence |
|---|---|---|
| `tb-ac3` | AC-3 encoder (A/52) in Rust: block switching, rematrixing, exact bit allocation; 1/0 to 3/2+LFE, 32–448 kbit/s; silent frame | 7,392 frames decoded by ffmpeg (strictest) and liba52 without error |
| `tb-audio` | Resampler with trimmed ratio, A/52 channel order and downmix (to 5.1, stereo or mono), BS.1770-4 meter, −24 LKFS normalizer, −2 dBTP limiter, the sample clock of exact 1536-sample frames | inputs at −10/−24/−35 LKFS out at −24.0 |
| E-AC-3 output (`codec = "eac3"`, `config.rs`, `audio.rs`) | A track may be E-AC-3 instead of AC-3: 32–640 kbit/s, mono, stereo, 5.1 or `auto` (the coding mode follows the source, SPEC §8.3), the E-AC-3 descriptor from the encoder's configuration, the 12,896-byte main buffer, the same budget, statmux give-back and metrics (`codec` label); a pre-encoded silent frame per mode for both codecs when the encoder fails. On an ordinary service (0x02) a program with sound needs an AC-3 main track beside its E-AC-3 ones (A/53-3 §5.1.3.1, which holds on cable too): since 2026-11-30 the load refuses E-AC-3-only audio there and names the two fixes (an AC-3 track, or `service_type = "parameterized"`); the lineup checks every on-air PMT the same way, and `tb-ts-verify`'s `PMT-AUDIO-AC3-CM` is S3 on 0x02 and 0x03 | bagel, 2026-11-30, offline on the reference device, statmux on, 9.4 s: one carrier, two programs, six tracks (AC-3 stereo 192 and auto 384; E-AC-3 stereo 160, 5.1 384, mono 96, auto 448). `tb-ts-verify` S1–S4 all 0; ffmpeg 9.0.2 with `crccheck+bitstream+buffer+explode -xerror` decodes all six with no error, 275 frames each, the right codec and channels (E-AC-3 auto 6 channels at 768 bytes, its stereo rate, on the slate); PTS step 2880 throughout. AC-3 output unchanged: same audio bytes and PAT/PMT before and after. Unit test: an auto track fed 5.1 then stereo switches 1792 → 768 bytes, ffmpeg decodes every frame. Not yet on the plant or a TV |
| E-AC-3 `auto` in its source's channels, PMT at the frame (`on_air.rs`, `tb_mux::Mux::pmt_at`, SPEC §7.8) | An auto E-AC-3 track codes 1/0, 2/0 and 3/2 + LFE as its source is (until now every mode was 3/2 + LFE). The PMT whose E-AC-3 descriptor says the new channels is stamped with the next version and tied to the first frame of the new mode; the mux sends it after the old mode's last packet and holds the frame until the PMT has left Bsys (H.222.0 §2.4.4). The EIT keeps the widest mode. `tb-ts-verify` judges each frame by the PMT valid when it arrives | bagel, 2026-11-30, `crates/totalblonder/tests/eac3_auto.rs` (the track, the table rebuild and the carrier's mux stepped as offline, a live source 5.1 → stereo → mono → 5.1, 240 frames): 4 switches, PMT versions 1, 2, 3, 4; each new PMT 0.08 ms after the old mode's last packet and 26.4, 30.2 and 31.7 ms before the new mode's first (it needs about 20 ms); every frame's acmod matches the PMT valid at it; no frame waited; `tb-ts-verify` S1–S3 0; ffmpeg strict decode of all 240 frames, ffprobe's channels 6, 2, 1, 6. `tb-ts-verify` tests: a PMT 0.2 ms before the first new frame, after it, or before the last old one each give one DESC-EAC3-STREAM. Offline (2 s, `TB_OFFLINE_UNIX0` fixed) with AC-3 stereo and auto and E-AC-3 5.1: byte-identical to main. Offline runs cannot switch (no live inputs); not yet on the plant or a TV |
| 7.1 E-AC-3 on parameterized services (`service_type = "parameterized"`, `layout = "7.1"`; `tb-psip` `tables::component_lists`, `config.rs`, `on_air.rs`, `audio.rs`, `tb_audio::limiter::Limiter::with_sums`; SPEC §7.9, §8.3) | A service may be service_type 0x07 (A/71): its CVCT entry carries the component_list_descriptor (primary: the video and each audio codec, E-AC-3 with A/53-6 Table 7.1 details and max_channels the tracks' most; an alternate video + AC-3 list when every E-AC-3 track has an AC-3 simulcast). On it a track may be 7.1 E-AC-3 (5.1 core + dependent substream, 64–1,152 kbit/s, descriptor `101`), and an E-AC-3 `auto` track goes up to 7.1 with the PMT switched at the access unit. The limiter holds the 5.1 core's downmix too. 7.1 sources reach a 7.1 track as 7.1 (`AudioLayout::SourceWide`). 7.1 is refused on 0x02 and in AC-3. E-AC-3-only audio is allowed here and nowhere else (A/53-6 §7.2) | bagel, 2026-11-30, offline on the reference device, 4 s (3.4 s of output), `TB_OFFLINE_UNIX0` fixed: one carrier, a 0x02 program (AC-3 5.1 384, E-AC-3 5.1 384) and a 0x07 program (E-AC-3 7.1 768, AC-3 5.1 448 of the same language). `tb-ts-verify` S1–S4 all 0 (with its new `VCT-CLIST-*` rules). ffmpeg 9.0.2 `crccheck+bitstream+buffer+explode -xerror` decodes all four tracks with no error, 88 access units each; ffprobe: the 7.1 track 8 channels, layout 7.1, 768 kbit/s, 3,072-byte access units. TSDuck 3.44 `tstables --atsc`: service type "unknown (0x07)" (TSDuck has no name for it), "ATSC Component List (0xBB)" decoded: primary 0x02, 0x87 (stream info byte 0x18: fscod 00, sourcefscod 0, reserved 1, max_channels 8), 0x81, all `GA94`; alternate 0x02, 0x81 (TSDuck prints the details as raw bytes); the PMT's E-AC-3 descriptor "Num. channels: Multichannel audio (> 3/2 + LFE) (0x5)". Offline runs have no live input, so the sound is the slate's (digital silence). `crates/totalblonder/tests/eac3_auto.rs` on a parameterized service, a live source stereo → 5.1 → 7.1 → 5.1, 240 access units: 3 PMT switches, each new PMT 0.08 ms after the old mode's last packet and 30.2, 23.4, 21.2 ms before the new one's first; every access unit under the PMT that says its number_of_channels; the CVCT's max_channels 8 in one version throughout; `tb-ts-verify` S1–S3 0; ffmpeg strict decode of all 240, ffprobe channels 2, 6, 8, 6. Limiter: 1 kHz bursts at −1 dBFS in SL and BL, 5.1 core downmix +2.05 dBTP in, −2.20 dBTP out. Passthrough (gate tests, 7.1 from the `tb-ac3` encoder): on 0x07 every release equals the input's access unit byte for byte, also from 1,000-byte packets; on 0x02 refused by `PT-A-BROADCAST` citing A/53-6 §7.1.5 and the parameterized service. With no 0x07 service and no 7.1 track, offline output (2 s, two programs, AC-3 and E-AC-3 auto and 5.1) is byte-identical to main (6,755,028 bytes). Not yet in real time with a 7.1 input, on the plant or on a TV |
| Second audio (`audio_routes`, `live.rs`) | Each track takes the input's audio stream in its language (or `input_track`), falling back to the main audio; one decode per stream, fanned out to the tracks it feeds | nixark, 2026-11-28: a TS input with `spa` 880 Hz listed before `eng` 440 Hz gave eng 440, spa 880, and a `fra` mono track the English audio; self-check silent |

### 1.5 Inputs and decoding

| Crate | What | Evidence |
|---|---|---|
| `tb-hls`, `hls_input.rs` | HLS and LL-HLS pull: playlists with parts, preload hints and date ranges, an fMP4 demuxer, the fetch planner (blocking reloads, live-edge start, whole-segment fallback, scheduled VOD by air time), audio renditions by language, the guide from `DATERANGE` | unit tests; nixark against a simulated live LL-HLS origin with a separate audio rendition, ffmpeg's live HLS (TS and fMP4), and a generated two-episode VOD channel |
| `tb-rtmp` | RTMP server for publishers (handshake, chunks, AMF0, publish flow, FLV and Enhanced RTMP v2: H.264, HEVC, AV1, VP9, AAC, Opus, MP3, AC-3, E-AC-3, multitrack audio as one stream per track) | ffmpeg, GStreamer and librtmp publishers; multitrack audio by unit tests (no local producer sends it) |
| `tb-tsin` | MPEG-TS over UDP or RTP: reordering, PAT/PMT/PES demux | ffmpeg streams checked against ffprobe |
| SRT (`ingest.rs`, `srt-tokio`) | MPEG-TS over SRT on one listener for every SRT input (by stream id, 2026-12-08), one caller per input at a time, optional AES-128 passphrase per input; through the same demuxer as UDP | ffmpeg as an encrypted caller (on a listener of its own, before 2026-12-08); srt-tokio callers in `ingest::tests::one_srt_listener_serves_every_input_by_its_stream_id` |
| `tb-sandbox`, `tb-decoder-proto`, `tb-avworker`, `tb-decoder-client` | libavcodec in a confined child process (user, mount, PID, network, IPC, UTS namespaces; Landlock; seccomp in kill mode; rlimits), shared-memory rings, supervision, restarts and a circuit breaker; scaling and resampling inside the worker; NVDEC inside the sandbox | 13 of 13 layers on bagel and nixark; H.264/AAC bit-exact against ffmpeg; every injected fault classified; in the server (2026-11-28): live inputs on NVDEC (nixark, 1080i H.264: 749 of 749 pictures on the device, no worker exits) and VA-API (bagel, RX 7900: 983 of 983), an H.264 4:2:2 input NVDEC does not take counted as 451 fallback pictures; pictures stay on the card (protocol 4): the worker hands them over in device memory and the hub converts them there. Worker tests (`tests/gpu.rs`): on bagel with VA-API, seccomp in kill mode, 60 of 60 pictures handed over as DMA-BUFs and read back through HIP equal to the software decode, also after a worker restart and after every device slot was held (`vaapi_*`, 5 of 5); on nixark with NVDEC and CUDA IPC the same in the server's exported region (`nvdec_*`, 6 of 6). In the server (2026-11-28, six programs from six looping files: H.264 1080p30, 1080i, 720p60, 480p 4:3, 10-bit HEVC, MPEG-2 480i): on nixark next to the live server for 86 s, every picture on the card but 78 of 2,617 of the 10-bit input (its region holds 41 pictures) and 23 of 5,246 of the 59.94 Hz one, no picture shed, no late tick, no self-check finding; against `decode_pictures = "host"` over 56 s the six workers used 7.6 s of CPU in place of 39.4 s, the server 10.8 s in place of 17.1 s, and the host mode shed 16 pictures where the card mode shed none. On bagel (VA-API into HIP, carriers over UDP) three runs of 50 s without a skipped slot; MPEG-2 is not taken by VA-API there and comes through the host. Not measured: a mid-stream change of size, film mode's woven fields on a card (the conversion is tested on the reference device), a worker killed while the hub maps its surfaces (AMD) |

### 1.6 The server (`totalblonder`)

Configuration (validated TOML), carriers, video hub on the CUDA, HIP or reference device, audio
thread, table builder with version persistence, the guide from a schedule file or from HLS
date ranges, slate, live and standby sources through mapper, frame clock and fallback (live →
standby → slate), film mode per program, statmux and step-down under overload, the modulator
supervisor, the continuous self-check (`tb-ts-verify` on every carrier, findings in the
metrics), control API (`/healthz`, `/api/metrics`, `/api/state`, `/api/config`, `/guide.xml`),
OpenTelemetry export, offline mode on a virtual clock, a clean stop on SIGTERM (the last GOP
whole, every queued access unit sent), and a NixOS module. Measured: [`SERVER.md`](SERVER.md)
§7.

The configuration (rewritten 2026-12-01, SPEC §13.2): one table per channel, `[defaults]`
inherited by every program, inputs one array per kind, `[tuning.*]` for internal tuning, unit
suffixes and lower-case enumerations, derived values (GPU kind, carrier rate from the RF
module, interface from the modulator port, x264 threads, audio rate, passthrough hold). Every
error names its key, program, line and column. `--check` (the file alone, run by the NixOS
module at build time), `--check --env` (the host), `--check --device` (what apply would write
on the modulator) and `--check --explain` (the resolved plan, as `GET /api/config`). Table
versions and the source ids given out are kept in `$STATE_DIRECTORY/state.json`; a source_id
is never given to another program. The modulator's apply mode (the default since 2026-12-06)
holds the whole box to the plan: every slot (a carrier's stream named `TB1` …, the others
cleared, Pro:Idiom off) and the whole RF plan (SPEC §10.1.1); `owner`, `clear_slots` and
`write_rf_plan` are gone.
Verified: the unit tests of the loader and the supervisor; offline output byte for byte the
same before and after the rewrite for four configurations (the example, nixark's production
settings, 16 carriers of 6 programs converted, and the same written by hand with [defaults]
and one shared standby file; TB_OFFLINE_UNIX0 fixed, the reference kernels). Not yet: control
endpoints other than the reload and the source force.

**Reload [built 2026-12-01]** (SPEC §13.4, GUIDE §15). `SIGHUP`, `POST /api/reload` and
`totalblonder --reload` run one transaction: every check of `--check` and `--check --env`, a
diff of keys and plans, all or nothing. Live: names, labels, the guide's settings, the
schedule file and ratings (tables); statmux floors, weights and tuning, importance, the
overload governor's settings, a subtitle file (in place); a program's format, ceiling, film,
raster, aspect, ladder and x264 preset (an encoder switch, within the formats, tick and memory
the hub was built for). Refused with the key and reason: everything else (at first codec, audio,
inputs, programs and carriers added or removed, identities on air; each built since, below
and §1.6r; telemetry, the control API, the state file and the modulator's settings since
§1.6t; still: the output's time base and interfaces, the GPU, the decoders, turning the
statmux on or off). The NixOS module makes a configuration-only `nixos-rebuild switch` a
reload. Evidence:

- `tests/reload.rs` (offline, HIP on bagel, 5.4 s): refused, invalid and unchanged reloads,
  importance and overload changes leave both carriers byte-identical to a run without them;
  a name change alters only the PSIP PIDs, the CVCT's version by exactly one; a ceiling
  change and switches 1080i → 480i and 720p → 480i alter only the switched program's video
  PID (and nulls), which passes `tb-m2v-verify` (SCTE 43) with no hole over 70 ms; a format the
  arenas lack is refused; a statmux floor and weight change and a storm of 16 mixed reloads
  leave the other carrier byte-identical; `tb-ts-verify` finds nothing at S1–S3 on any
  carrier. Without a reload, the files are byte for byte those before the change.
- Real time on bagel (RX 7900 XTX, HIP, no real-time priority; 2 carriers, a 720p program on
  a looping H.264 file, two 480i MPEG-2 programs, a 480i H.264 program, statmux on), 120 s
  with 52 reloads: weight and floor applied; codec, a program added, an input taken away, the
  output delay refused (409) and an invalid file (422), each with `/healthz` degraded until
  the next good reload; a ceiling switch, an x264 preset switch, 720p → 480i and back, a name:
  applied in 0.01–0.11 s. `tb-ts-verify` on both carriers' files: nothing at S1–S3 (S4:
  `SECT-VERSION-NOOP`, every EIT instance on a PID takes the PID's new version when one service's
  name changes, A/65 §6.2). The H.264 program decodes in ffmpeg without an error across its
  switches; the MPEG-2 programs show one concealed picture at each sequence end, as a run
  without reloads does at its end. The same threads (12) and worker processes (2) throughout.
  A first run, before the switch-fill fix below, had two `EQAM-VIDEO-DRY` (−44, −49 ms) on a
  480i program's ceiling switch, and a 720p → 480i switch lost its first access unit (fixed:
  the fill ended one 720p period before the new stream); the second run had neither. Whether
  the dry finding returns under load on this machine without real-time priority is not known.
- **Stable ids and the PMT's video entry [built 2026-12-01]** (SPEC §13.4). Programs,
  carriers and audio tracks are named by typed ids (`crate::ids`) across every thread and
  crate boundary (`tb-mux` and `tb-statmux` take a `ProgramKey`, audio tracks by PID); the
  offline files of three plants (6 carriers: MPEG-2 480i with and without the statmux; 1080i
  with a ladder, 5.1 and subtitles, H.264 720p with auto E-AC-3, film 480i, a two-track 480i)
  are byte-identical to the files before. A reload now changes a program's codec (MPEG-2 ↔
  H.264), an H.264 level and its captions: an encoder switch whose PMT changes at the new
  stream's first access unit, the MGT and CVCT right after it. Offline (HIP, `tests/reload.rs`
  `the_video_entry_switches_at_a_frame`): MPEG-2 → H.264, H.264 → MPEG-2, captions on; only
  the program's PMT, video PID, the PSIP and nulls differ; PMT and CVCT versions step by one;
  `tb-ts-verify` nothing at S1–S3; `tb-m2v-verify`, `tb_h264` verify and `ffmpeg -xerror`
  clean on each codec's part; the largest gap between pictures 100.1 ms into H.264 (its
  reordering) and 33.4 ms back; no mux repeat; the dry margin never under 338 ms. Real time on
  bagel (HIP): MPEG-2 → H.264 → MPEG-2 by `--reload`, both carriers' files nothing at any
  severity. Until 2026-12-03 `[tuning.gpu] spare_sessions` (default 1) sized the arenas for
  one more H.264 picture and a reload that did not fit was refused with the numbers; now a
  program takes a picture slot when it becomes H.264, and MPEG-2 sessions take extents as
  they open, in any number (§1.6s, SPEC §13.4). **Storm** (bagel, HIP,
  real time, `--reload` every 0.35 s for 110 s, cycling codec to H.264 and back, captions on
  and off with and without H.264, a ceiling with a name, a weight, a refused audio layout and
  an invalid file: 240 reloads, 180 applied, 30 refused, 30 invalid; 79 switches, 62 of
  them changing the video entry): threads 10 from start to end, 1 encoder worker process
  while the program is H.264 and none otherwise, file descriptors 9 (15 with the worker),
  resident memory 365.0 → 367.3 MB, GPU memory flat (5,095–5,111 MB, other users included),
  metric series 199. Carrier 2 nothing at any severity; carrier 1 nothing at S1 and S2, one
  `VCT-SLD` (S3: the CVCT named MPEG-2 0.36 s before the PMT did, at one switch of 62;
  explained and fixed below), S4 only `SECT-VERSION-NOOP` (the EIT note above). Earlier storms found
  and fixed: the switch's MGT and CVCT taking a version the table thread also gave other
  content (S2), a CVCT sent before its switch (S3), and a second switch overwriting the
  first's pending PMT (an H.264 stream under an MPEG-2 PMT, `EQAM-VIDEO-DRY`).
- **A switch never goes without its tables [fixed 2026-12-01]** (SPEC §13.4). Cause of the
  storm's `VCT-SLD`: the table thread prepared the MGT and CVCT for the lineup's newest video
  entry, and the hub waited up to 2 s for them, then switched alone. A second reload while a
  switch was in flight (its new stream's first access unit not yet coded) made the prepared
  tables those of the other entry, so the switch went without them, and the table thread's
  next CVCT, not held back by the mux, aired before the PMT. Reproduced offline at once
  (`tests/reload.rs` `a_switch_never_goes_without_its_tables`, the second reload 0.2 s after
  the first: `VCT-SLD`). Now the switch builds its MGT and CVCT itself, under the tables'
  lock, from the table thread's last inputs, for exactly its entry; the hub starts a new
  entry's stream only when they can be built (`CarrierTables::can_switch`) and waits, with
  no timeout, while they cannot (unit test `a_video_switch_never_goes_without_its_tables`:
  before the first table build the switch is refused whole). The rerun storm then found
  `SECT-VERSION-STEP` (S2, an MGT 24 → 26, four times): two table sets kept back while a
  switch waited, the later replacing the earlier in the mux, so a stamped version never
  aired. Now each version kept back airs in order (`tb-mux` test
  `kept_back_tables_air_every_version`: 0, 1, 3 before, 0, 1, 2, 3 after). Offline: the
  race test at 0.05, 0.2, 0.35 and 0.6 s, PMT and CVCT versions 0, 1, 2, `tb-ts-verify`
  nothing at S1–S3, carrier 2 byte-identical, largest picture gap 100.1 ms. Storm (bagel,
  HIP, real time, the same 240 reloads: 180 applied, 30 refused, 30 invalid; 89 switches,
  75 of them changing the video entry): both carriers nothing at S1–S3 (S4 only
  `SECT-VERSION-NOOP`); threads 10, file descriptors 9 (15 with the worker), resident memory
  362.8 → 364.5 MB, GPU memory 5,095–5,111 MB, metric series 199 throughout.
- **Audio tracks by reload [built 2026-12-01]** (SPEC §13.4, GUIDE §15). A track added,
  taken off, or coded anew (codec, layout, rate, language, `input_track`), one track at a
  time, each at its frame, in an order whose every state passes the lineup's rules (an AC-3
  complete main track on an ordinary service at every instant) within the old or new audio
  rate. Offline (HIP, `tests/reload.rs`): `audio_tracks_change_at_their_frames` (add a
  second track, remove it, 2.0 stereo 192 → 5.1 384): carrier 2, program a, b's video
  (0x41) and b's other track byte-identical to a run without the reload; only b's PMT, the
  stepped PID, the PSIP (the EIT describes the event's audio, the CVCT the PIDs) and nulls
  differ; PMT one version on, CVCT one on where its service location changes (not for the
  recode, whose stream_type and language stay); `tb-ts-verify` nothing at S1–S3; ffmpeg
  strict decode of each track. `a_wider_track_waits_for_the_statmux`: with the statmux each
  step is granted from the video pool before it goes (logged grants 0 → 235,000 and
  235,000 → 470,000 bit/s); taking the track off and adding it again 0.5 s later is refused
  by the PID guard (5 s). Plan test: AC-3 → E-AC-3 with an AC-3 track added goes add-first.
  `tb-mux` test: a track added, taken off and added again: every packet of the PID between
  the PMT that lists it and the one that drops it, the continuity counter kept, PMT 0–3.
  Without a reload the offline files (statmux, auto E-AC-3 and AC-3 tracks) are
  byte-identical to main's. **Storm** (bagel, HIP, real time, statmux on, program b on a
  looping file input: 160 reloads 0.5 s apart cycling a track added, a recode to 5.1, both
  back, a name, a codec switch, a refused passthrough file and an invalid one; 80 applied,
  40 refused (the passthrough file, and adds within the PID guard), 20 invalid, 20
  unchanged; 115 track steps, 40 video entry switches): threads 12 throughout, file
  descriptors 78 (84 with the x264 worker), resident memory 414 → 428 MB after warm-up and
  flat (a run of the same plant without reloads: 415 MB), GPU memory 5,290–5,302 MB (without
  reloads 5,275–5,288), metric series 235 at each sample; `/dev/shm` unchanged. Both
  carriers nothing at S1–S3 after start-up (one start-up stall of both pacers, 8,575 slots
  at 0.18 s, before any reload, as without reloads when the machine is loaded); ffmpeg
  strict decode of both tracks' whole streams (3.6 MB and 0.3 MB) clean. Two faults found by
  the storm and fixed: a CVCT version that never aired (S2 `SECT-VERSION-STEP`, a kept
  table replaced before a switch carrying the same table), and GPU memory rising about
  200 MB over 160 reloads (every change of the routes re-announced the input's streams to
  its decoder worker; now only when the streams to open change). A first storm also had one
  `CC-ERROR` on a video PID with 63 slots skipped while an x264 worker started (the machine
  has no real-time priority); not seen in the second. **Not built:** a change of a program
  that passes anything through (`passthrough`, `trusted_dialnorm`, or any track of such a
  program): refused, its gates are made with its input; video and audio of one program in
  one reload (two reloads).
- **The operator's force [built 2026-12-01]** (SPEC §9.5, GUIDE §14).
  `POST /api/program/<id>/source?force=standby|slate|auto`; `program_source_forced`,
  `/api/state` `forced`, `/healthz` degraded while forced; kept across a reload, not across
  a restart. Unit test (slate within `hold` and a GOP, live back within `promote_after` and
  a GOP). Real time on bagel (file input): slate 1.27 s after the POST, kept by a reload,
  `standby` with none configured stays on the slate, `auto` back to live 3.4 s later, a bad
  value 400; `tb-ts-verify` nothing at S1–S3.
- **Inputs by reload, and one network input feeding several programs [built 2026-12-01]**
  (SPEC §9.5, §9.6, §13.4; GUIDE §5, §15). `crate::inputs`: runners (socket and decoder
  threads with their own stop flag) keyed by `InputId`, a network input once, a file once
  per program and role; the decoder feeds taps (a mapper session and audio routes per
  program) that a reload attaches and detaches; every program has its ends from the start;
  a program whose input changes goes down its chain and back up (`SourceStats::rewired`).
  Configuration: a network input may feed several programs, refused with passthrough and in
  both roles of one program. Evidence:
  - Offline (HIP, `tests/reload.rs`, inputs as synthetic sources on the virtual clock, two
    runs of the same plant identical): `inputs_change_through_the_fallback_chain` (b's live
    input reassigned, taken away and given back with a standby, a UDP input re-addressed, a
    storm of 24 input reloads with refused and invalid files): program a's elementary
    streams (PES payload, PTS, DTS), its PMT, the PAT and carrier 2 identical to a run
    without the reload (a's TS packets move a slot or two when b's stream changes: they
    share the carrier's slots); carrier 1 nothing at S1–S3 with `EQAM-VIDEO-DRY`; b's video
    passes `tb-m2v-verify` and ffmpeg's strict decode with no gap over 70 ms. The log:
    b live → slate 1.50 s after the reload, slate → live on the new input 3.50 s later.
    `a_shared_input_attaches_and_detaches_programs`: program c (carrier 2) attached to a's
    input as its live input and detached, then as its standby: carrier 1 identical packet
    for packet to the run without the reloads; b moved onto a's input beside it: a's PES
    identical. Unit tests: the provider shows none of the new input's pictures before the
    move down (within `hold` + a GOP) and is back on it within `promote_after` + a GOP; the
    plan classes; the configuration's refusals.
  - **Storm** (bagel, HIP, real time, two file carriers: programs on a file, two UDP TS
    inputs, an RTMP input from local ffmpeg publishers, a fourth program on carrier 2; 300
    reloads 0.6 s apart cycling: inputs reassigned, a file reassigned, a standby given, a UDP
    port passed from a removed input to a re-addressed one, the RTMP listener re-addressed, a
    program's input taken away, a carrier-2 program attached to a UDP input beside its first
    program and detached, refused and invalid files): 240 applied, 30 refused, 30 invalid.
    With `keep_decoded_on_gpu = false`: threads 16, file descriptors 37, sockets 7, worker
    processes 3, shared-memory maps 8–9, metric series 338 at every sample (start, every 50
    reloads, end); resident memory 511 → 479–504 MB; device memory of the server and its
    workers 699,416 → 697,356–699,420 KiB. No port was found taken (`Address already in
    use`: 0; the first storm found 13, a new runner starting before the stopped ones were
    in its list, fixed by sealing the list). Carrier 2 nothing at all (`tb-ts-verify`, 300 s);
    carrier 1 one S1 `CC-ERROR` on a's video PID at 241 s and self-check S2 `PCR-ACCURACY`
    at 172 s, both at stalls of carrier 1's mux on this machine (7 slots skipped; the video
    hub also logged running 367 ms behind once): no real-time scheduling here, as noted in
    earlier storms. ffmpeg strict decode of the whole streams of b and c (whose inputs
    changed 240 times) clean; a's stops at the skipped packets.
  - **Found, not fixed: device memory on HIP with pictures on the card.** With
    `keep_decoded_on_gpu = true` the same storm grew the server's device memory by 912 MB
    (about 3 MB a reload): every mapping of a decoder surface the hub releases
    (`hipFree` of the mapped buffer and `hipDestroyExternalMemory` both succeed, measured:
    103 releases of 552,960 bytes in 8 reloads, the hub's table of mappings at 0–5) keeps
    its memory in the server's DRM client (`drm-shared-vram` grows by what is released).
    Without reloads it is flat (30 reloads that change nothing: 760,472 KiB before and
    after). It is ROCm's import path: any worker restart or re-announcement on HIP does the
    same; CUDA (nixark) uses exported regions, reused by lease, and maps no surface.
- **Passthrough's gate settings by reload [built 2026-12-01]** (SPEC §13.4, GUIDE §15):
  `[tuning.passthrough]`, `video.vbv_delay`, a track's `trusted_dialnorm`, for a program
  whose opted-in streams stay the same (class *gates*). The program's live runner is made
  anew with the new gates on the queues made at start, after its input's session ends
  through the old gates. Real time on bagel (HIP): a program passing its looping file (the
  server's own MPEG-2 480i and AC-3 output, 62 s) beside a slate program; reload
  `settle_ms = 8000`: video passing → transcoding at the reload, live → slate 3 s later,
  slate → live 5 s after, passing again 3 s later; reload `trusted_dialnorm = [20, 31]`: the
  same, and now the sound passes too; a third file opting the track out: refused, nothing
  changed. Self-check nothing at any severity; `tb-ts-verify` on the file nothing before the
  server's stop (S1 `PID-MISSING` and S2 `PTS-REPETITION` in the last second, at the end of
  the run); ffmpeg strict decode of the program clean. Plan unit test.
- **Programs added, taken off and moved by reload [built 2026-12-01]** (SPEC §7.1, §13.4,
  GUIDE §14–§15; class *member*). Pure crates: `tb-mux` `add_program` (the PAT, then the
  PMT, then the changed PSIP, tied to the first key frame; nothing of the program before)
  and `remove_program` (its last bytes, then the PAT without it, its PCR until that PAT has
  gone); `tb-statmux` `add_program` and `remove_program`; `tb-ts-verify` now forgets a
  program that leaves the PAT (its PCR_PID) and a source that leaves the VCT (its EIT and
  ETT instances). One table change in flight per carrier (`on_air` slot, the mux's
  `take_done`), which also lets a program's video and audio change in one reload. Evidence:
  - `tb-statmux` property test, 60 seeds of random adds, removals and pool moves:
    `Σ mux ≤ pool` after every command. `tb-mux` end-to-end tests (H.264 + E-AC-3): a
    program added at 2 s and taken off at 6 s, table sets given while each waits; the last
    program of a carrier taken off: `tb-ts-verify` nothing at S1–S3, PAT 0, 1, 2.
  - Offline, HIP, `tests/reload.rs` `programs_join_and_leave_running_carriers`: added,
    taken off, moved (carrier 2 to carrier 1, its channel and `source_id` the same), the
    PID guard (refused 1 s after), and with the statmux; an untouched carrier
    byte-identical to no reload; the carrier's other programs: PES identical and 0 of 2,869
    video and 0 of 910 audio transport packets differ (no statmux); PAT 0 → 1, CVCT + 1; the
    PAT before the new PMT and the PMT before its first packet; `tb-m2v-verify` and ffmpeg
    `-xerror` of the added stream (from its sequence header) and the ended one (to its end
    code); every carrier nothing at S1–S3 (`EQAM-VIDEO-DRY` among them).
    `quick_membership_changes_complete`: a program taken off 0.1 s after it was added never
    airs; one moved on its carrier waits for its old streams' end. TSDuck 3.x (`tstables`,
    the flake's nixpkgs) on an offline run moving c and adding d: carrier 1 PAT versions 0,
    1, 2 with programs 1–2, 1–3, 1–4; CVCT 0, 1, 2 ending with 20.97 A, 20.98 B, 20.99 C
    (source 99, as on carrier 2 before), 20.100 D; carrier 2 PAT 0 → 1 (no program), CVCT
    0 → 1 (no channel).
  - **Storm** (bagel, HIP, real time, statmux on, two carriers to files, 300 reloads 0.5 s
    apart cycling a program added on either carrier, taken off, moved between carriers and
    back, a refused file and an invalid one): 115 applied, 160 refused (mostly the PID
    guard: a number given again within 5 s), 25 invalid files that did not reach the server
    (the client reads the control address from the broken file); the hub works the queue
    one change at a time (about 1 s each) and ended on the last applied plan. Threads 10,
    file descriptors 9, child processes 0 and `/dev/shm` 18 entries at every sample; resident
    memory 431 → 440 MB, flat over the last 100 reloads; GPU memory 5,389–5,405 MB (other
    users included); metric series between 224 and 326, following the programs on air.
    Found by a first storm and fixed: a program added and taken off before it started held
    its carrier's table slot for good (every later change stuck, resident memory to 476 MB);
    a program's audio ended at the reload while its video went on (`PID-MISSING`). The
    self-check, and `tb-ts-verify` on both 1.6 GB files: nothing at S1–S3 but one stall of
    both pacers at 135.4 s (the machine was running the GPU test suite; no real-time
    scheduling here): datagrams sent too late were dropped (`stale` 112 and 78), so
    `CC-ERROR`, `PCR-DISCONTINUITY`, `PCR-REPETITION` and table intervals on both carriers'
    untouched programs too, and EIT versions 8 → 10 where the dropped datagrams held
    version 9 (each `SECT-VERSION-STEP` comes with a 2-packet CC gap on its PID).
  - The modulator supervisor's desired state follows a reload when only the programs its
    streams carry change (Stream Info, compared, never written): before, any program, codec
    or track change was refused on a plant with a supervisor. `--reload --dry-run` (`POST
    /api/reload?dry_run=1`): the report of a reload without applying it, with the modulator
    writes it implies (none today).
- **Carriers added and taken off by reload [built 2026-12-01]** (SPEC §13.4, GUIDE §15;
  class *carrier*, and *modulator* for `[modulator] clear_slots`). A new carrier's mux,
  thread, socket, place on its interface's pacer (`tb_output::pacer::Joiner`; a pacer that
  sends ahead of time refuses an untimed socket), self-check, tables and statmux controller
  are made before anything is applied; its programs join it as programs added. A carrier
  taken off has its programs taken off, sends its PAT with no program for 0.5 s, then its
  pacer sends its last queued datagrams and closes its socket; its series, table target
  and statmux controller go; its table versions stay in the state file. The supervisor's
  desired state follows (report mode writes nothing; apply mode writes only the slots the
  file names under every guard; `--reload --dry-run` lists the exact writes). Found on the
  way and fixed: a track a reload added took none of its rate from the video pool (the
  flexible budget's pool saturated per track); now its whole rate does. Evidence:
  - `tb-output` tests: a carrier joins a running pacer at its slot and leaves after its last
    block with no null after it, its sink dropped; an ahead pacer refuses an untimed carrier.
    Plan unit test `carriers_join_and_leave` (programs, empty lineup of a carrier taken off,
    the modulator's lines in report and apply mode, `write_rf_plan`, `clear_slots`, the
    refusals). `tb-eqam` `a_reloaded_desired_state_writes_only_the_slots_it_names` (the fake
    box: apply mode writes the added slot once, posts a foreign slot back unchanged, never
    writes a slot taken off; report mode writes nothing).
  - Offline, HIP, `tests/reload.rs` `carriers_join_and_leave` (carrier 3 added at 2 s,
    carrier 2 taken off at 6 s, with and without the statmux): carrier 1 byte-identical to a
    run without the reloads; carrier 3's file from the reload, its PAT with its program,
    `tb-m2v-verify` clean; carrier 2's program ends at its end code, its last PAT has no
    program, its file ends at 6.88 s of 9.40; `tb-ts-verify` nothing at S1–S3 on every
    file; re-adding carrier 2 0.1 s after it was taken off refused (still ending, PID guard),
    and applied once it had ended. The other eight reload tests pass unchanged.
  - Real time on bagel (HIP, no real-time priority, statmux on, three carriers to files,
    `--reload --dry-run` then `--reload`): carrier 3 added at 10 s, carrier 2 taken off at
    30 s; `tb-ts-verify` S1–S4 0 on all three files (carrier 2's 29.4 s long, its last PAT
    with no program); the state file kept the versions of tsids 0x101–0x103. **Storm**: 300
    reloads 0.5 s apart cycling carriers (1, 2), (1, 2, 3), (1, 3), (1, 2, 3): 62 applied,
    179 refused (mostly a carrier re-added while still ending or within the PID guard), 59
    unchanged; 31 carriers added and 31 ended. Back on the start's plan: threads 10, file
    descriptors 9, metric series 235, as at start; resident memory 410 → 414 MB. Of the 31
    carriers that ended, 31 had no skipped datagram; one had 765 underruns (its mux 0.2 s
    behind; pacer `late_max` 207 ms) at a time the hub logged late ticks, not looked into.
    Carrier 1's self-check had one burst of S2/S3 `PCR-ACCURACY` at 182 s (a stall of its
    mux on this machine, as in earlier storms); its file: S1 0, S2 0, one S3 `PAT-INTERVAL`
    at the start, two S4.
- **Not built (2026-12-01), refused with the key and why:** video or audio track changes of
  a passthrough program (opting in and out, and passing programs added and taken off, were
  built since: §1.6k); `--experiment FILE`. A
  carrier's flexible audio budget keeps a place for every track it ever had (a few bytes
  per track a reload adds).
- Found and fixed on the way: a changed table kept its carousel schedule, so an MGT announced
  EIT-4..7 versions up to 30 s before they were sent (`MGT-VERSION`, any guide change); a
  switch from a shorter frame period to a longer one (720p → 480i, also a step down a 720p
  ladder) had its new stream's first access unit refused as out of order, with the mux's new
  parameters (`TSTD-MB-OVERFLOW` in real time).

Inputs: RTMP and Enhanced RTMP (multitrack audio included), SRT, MPEG-TS over UDP or RTP,
HLS and Low-Latency HLS (multivariant with audio renditions; scheduled VOD playlists that play
on their `PROGRAM-DATE-TIME` and give the guide from `DATERANGE`), and looping files.

### 1.6b Passthrough (opt-in, per program and track)

A program's live input goes on air as it came, while its gates find it compliant (SPEC §9.4,
GUIDE §12): MPEG-2 and H.264 video, AC-3 and E-AC-3 audio, in the program's configured codec
and format. Crates: `tb-passthrough` (the gates), in the server `pass` and `encode::pass`.

Measured on bagel (RX 7900 XTX, HIP; 2026-11-30), real time, a 480i program opted in (MPEG-2
or H.264, an AC-3 and an E-AC-3 stereo track), fed over UDP by a Python sender from the sync
clip transcoded by the server itself (so the input is compliant by construction), with faults
injected; carriers sent over UDP and captured, and the server's own self-check:

- **Passes, bit for bit.** MPEG-2: 4,301 access units in four runs equal to the input's
  (each run consecutive input units, one map); AC-3 and E-AC-3 syncframes likewise. H.264:
  3,634 access units NAL-unit-equal to the input's. Into passthrough 10.0 s after the input
  was compliant (the hysteresis).
- **Leaves at the last good group, says why, comes back.** Five TS packets dropped
  (`PT-LOSS`), an AC-3 CRC flipped (`PT-A-CRC`: that track only, the picture passing on), 60
  stuffing packets per picture for 2 s (`PT-RATE-CEILING`, observed 4.890 Mbit/s, required at
  most 4.000), a 3 s stall (`PT-INCOMPLETE`, the program re-anchored, the fallback chain to
  the slate and back through the encoder): each time back to passthrough after 10 s of
  compliance. A stream stopped (`PT-INPUT-ENDED`).
- **Checker and decoder.** Quiet machine (MPEG-2, eight switches; and the drift run, five):
  the self-check found nothing on the passing program; `tb-ts-verify` on the capture found
  nothing but PCR accuracy from the capture (both programs alike) and, in the drift run, one
  S2 on the encoded neighbor at the stop. ffmpeg decodes the program with `-err_detect
  explode`: no error; picture times increase, one frame apart except a gap of 533.9 ms at
  each switch (D + three frame periods, SPEC §12.1). The same timeline across switches: one
  map for every passing run until the stall.
- **Lip sync** (`tools/rfprobe/sync.py`, beep minus flash, per beep): −9.3 ms throughout,
  passing both, encoding both, and the picture passing while the sound was encoded; after the
  stall's re-anchor −0.3 to −4.3 ms. The passed sound is on the 32 ms grid nearest the
  video's map (±16 ms by design).
- **Statmux** (10.37 Mbit/s pool; the passing program beside an MPEG-2 and an H.264 program
  encoding the sync clip; sampled once a second for 140 s): committed never above the pool.
  When the passed stream's claim rose from 1.30 to 3.43 Mbit/s the encoders were lowered
  first (5.21 → 3.97 and 3.66 → 2.90) and the grant came after; the claim fell and they got
  their rate back. First run: 27 access units waited for the grant, 26 past DTS − D (the
  funding took 4 s at 15 % a step); with an inelastic need funded in one step, 0 and 0. The
  mux's own late counters stayed 0 for the passing program.
- **Drift.** A producer 1,500 ppm fast, `max_drift_ms = 100`: a slip after 60 s
  (`PT-SLIP-DEEP`, 104.9 ms deeper), the encoder for 1.4 s, passthrough again on a map 100.1 ms
  earlier; the second time the sound slipped first (`PT-A-SLIP`) and took the picture with it
  (`PT-REANCHOR`). Lip sync −12.3, −8.2, −4.1 ms on the three maps.
- **Unchanged without it.** Offline (8 s, MPEG-2 and H.264 programs with AC-3 and E-AC-3
  `auto` tracks, statmux on and off): carriers byte-identical to `main`'s.

Found and fixed by these runs: an MPEG-2 loss inside an access unit left the gate's time
stamps off for good (`tb-passthrough` splitter); sound anchored before the picture's map
was not anchored again (383 ms off).

**Switches, the decoder at rest, final evidence (2026-11-30, bagel, after `main`'s 7.1 work
was merged).** Inputs: the server's own carriers made from the sync clip with its sound
5.1, stereo, 5.1 (`layout.ts`: 480i H.264 or MPEG-2 at 4 Mbit/s with AC-3 stereo and an
E-AC-3 `auto` track; a 720p program and a 480i program of a real clip beside it), sent
over UDP with faults at 40 s (5 packets lost), 65 s (AC-3 CRC), 80 s (H.264: 4 s of a 9
Mbit/s program spliced in; MPEG-2: 60 stuffing packets a picture), 110 s (a 3 s stall),
140 s (10 s of the 720p program spliced in: a format change) and 175 s (8 s without input:
the session ends and the input returns). 245 s each, statmux on (a 9.9 Mbit/s pool), the
passing program beside an MPEG-2 and an H.264 program encoding the sync clip, the decoder at
rest while passing (the default).

- **H.264.** 11 switches (6 into passthrough, 5 back). Into passthrough: DTS step 534 ms
  (the passed stream's start: H.264 without HRD is taken as 1 s of buffer, the sync clip's
  groups 0.5 s); back: 66.7 ms, one picture missing (before: 534 ms back, 1,101 ms in).
  Longest SRAP interval 533.9 ms (before: 1.27 and 1.50 s). Self-check: nothing at S1-S3
  until the run's stop (PTS-REPETITION and PID-MISSING after the server stopped sending).
  `tb_h264::verify`: no blocking finding on the passing program, 7,305 access units, 495
  IDR. ffmpeg strict decode: 0 errors in video and both tracks. 6,514 access units NAL-unit
  equal to the input's. The E-AC-3 track's channels on air 2, 6, 2, 6, ... (encoded and
  passed), decoded without error. Lip sync (beep minus flash, 169 beeps): −17 to +15 ms
  apart from the format-change splice (38 to 104 ms while the 720p input was on) and one
  beep at a switch. The statmux: committed never above the pool, the claim up to 4.0 Mbit/s,
  the encoders 1.3 to 6.2 Mbit/s; the passing program held at least its floor.
- **MPEG-2.** 9 switches: into passthrough 66.7 ms (before 534 ms), back 534 ms (the GPU
  encoder needs its whole buffer); self-check nothing at S1-S3 to the stop; ffmpeg strict 0
  errors in video and both tracks; 4,793 access units equal to the input's; lip sync −18 to
  +73 ms, median −4 (193 beeps). (The stuffing fault fitted the ceiling with the new pacing
  and passed.)
- **The decoder at rest.** 2,639 pictures decoded for the passing input against 6,884 when
  decoding always (same run otherwise); the fallback chain kept the input on air through
  every passthrough; when the input stopped, the last passed picture, then the slate after
  `hold`. Pictures decoded again when passthrough ended had first ended the mapper's session
  and re-anchored the program (14 re-anchors in a run, fixed: 10, as many as the faults
  cause); with decoding always, the same run showed a 440 ms sound offset for a minute after
  the loss at 40 s, which the run with the decoder at rest does not (not explained).
- **The 1-byte EB underflow** of the earlier runs was the checker's: it began an AVC access
  unit at its delimiter's start code, not at the zero_byte before it (H.264 §B.1.2), and a
  splice with a gap made the access unit before look one byte short. Fixed in `tb-ts-verify`.
- **Passed E-AC-3 `auto`.** End to end (`tests/eac3_auto.rs`): a passed stream 5.1, stereo,
  5.1 switches its PMT at the frame, versions 1 to 3, every frame under the PMT that
  describes it, ffmpeg strict decode of 240 frames, channels 6, 2, 6. In real time the gate
  refuses a passed stream whose rate changes within a run (`PT-A-RATE-CHANGE`, 448 to 192
  kbit/s): the layout change goes through the encoder, then the new layout passes again.
- **A format change** (720p spliced into a 480i program): `PT-FORMAT-SIZE`, ineligible,
  transcoded (the decoder takes the new size), back to passthrough 10 s after 480i returned.

**Library content, sound passing beside refused video (2026-11-30, bagel, RX 7900 XTX).**
A run of eight real clips found the sound held off for good when the video gate refused every
group (`PT-REANCHOR` "the program's map is not known yet"), slips every couple of minutes on a
following map, and 45 lines in 195 s from one stream. Fixed: one owner of the program's map
(`tb_passthrough::ProgramMap`: the pictures' run map, else the mapper's), the sound kept within
IS-191's window of it (`PT-A-SYNC`), reasons aggregated over the hysteresis, a format judged
once at a key frame with every mismatch, server holds said only when they keep a compliant
stream off, and an audio run's depth taken from its fastest frame of its first 4 s. Checked in
real time with looping sync clips (flash and beep every 1.001 s; H.264 with groups of 250
pictures), the video transcoded, 330 s and 360 s, three programs on one carrier captured
over UDP:

- **720p59.94 H.264 input, E-AC-3 2.0 128 kbit/s track.** The video eligible and refused
  every group (`PT-GROUP-DURATION`, one line). The sound passed 13 s after start and stayed
  passing to the end: 9,811 frames, every one the input's bytes. Lip sync on air (beep minus
  flash, 323 beeps): −0.4 ms encoded, 8.6 ms passing, 25.3 ms after 280 s (the transcoded
  pictures one 16.7 ms tick earlier as the map moved). The gate's own measure against the
  map: 8.0 to 23.2 ms; the map (the mapper following) moved about 15 ms in five minutes.
- **1080p23.976 H.264 input into a 1080i program, AC-3 5.1 384 kbit/s.** The video ineligible
  in one line with `PT-FORMAT-SCAN` and `PT-FORMAT-RATE`, nothing more. The sound passed from
  16 s to the end: 9,806 frames the input's (one more cut short by a packet the capture
  lost). In the 360 s run, on air 14.5 ms, then 47.8 to 48.8 ms after 175 s: a 29.97 Hz tick
  (33.4 ms) of frame-rate conversion on top of a 23 ms offset against the map, 3.8 ms past
  IS-191's 45 ms. The window counts the map, not where the transcoded pictures land.
- **Loops.** The two clips are 64.064 s, a whole number of pictures and of audio frames: a loop
  leaves no gap, and the sound passed across five loops untouched. A third clip of 30 s whose
  sound is 28 ms longer than its pictures shows what a loop does otherwise: the input's stamps
  are carried on by the video (`continuity`), so the sound's stamps step back 27.7 ms at each
  loop, the gate refuses that frame (`PT-A-CONTINUITY`), and the track passes again after the
  10 s hysteresis: 20 s passing, 10 s encoded, two lines per loop.
- **The log.** Four `passthrough.mode` lines for the two programs in 330 s (six in the
  360 s run, with an audio slip the depth fix since removed); nothing at startup about the
  input not being on air. Self-check: nothing at S1 to S3 until the stop (PCR accuracy, a
  T-STD overflow and an audio PTS step at 330.1 s, the server stopping). `tb-ts-verify` on the
  capture: PCR accuracy (the capture's timing), and 5 CC errors with a T-STD overflow where
  the capture lost packets at 40 s (the self-check saw nothing there).

**DVD-sourced MPEG-2, 720×480 on a 480i program (2026-11-30, bagel, RX 7900 XTX, real
time; SPEC §9.4.1, §9.4.2).** A 480i MPEG-2 program, video `passthrough = true`, statmux
off, fed over UDP (`tools/drift/ts_udp/sender.py`, `LOOP=jump`); the carrier written to a
file and checked after; the server's self-check on.

- **A DVD-like stream** (120 s, synthetic pictures; the cycle of
  `crates/tb-golden/streams/dvd_like.sh` at longer length: mpeg2enc 3:2 soft
  telecine with 18-picture open GOPs, ffmpeg interlaced video with 15-picture open GOPs,
  720×480 4:3 MP@ML, a sequence header per GOP, a sequence end every 6–8 s; 5 video packets
  dropped at 52 s, 40 bytes of a picture overwritten at 82 s). Into passthrough at the first
  closed GOP after 10 s of compliance (`PT-ENTRY-OPEN` said while it waited); back at the
  loss (`PT-M2V-TIMING`, `PIC-TEMPORAL-REF`, `SLICE-ROW-OVERRUN`, …) and at the corruption
  (`BLK-OVERRUN`); in again after 16.4 s each time; out when the input ended. 6 switches;
  the picture held 133.5 or 100.1 ms going in, 333.7 ms going back. Self-check: nothing at
  S1–S3. `tb-ts-verify` on the 133 s capture: S1–S3 0. `tb-m2v-verify --profile
  scte43-256qam` on the program's elementary stream: S1–S3 0 (15 sequences, 3,754
  pictures). ffmpeg `-err_detect crccheck+buffer+explode -xerror`, video and sound: 0
  errors. 1,950 access units identical to the input's, in three runs of consecutive
  units (942, 366, 642), across two sequence ends and four cadence changes each. Timing
  from the decoded pictures: 3,741 steps, each the picture before's 2 or 3 fields (375
  pictures of 3), 0 short steps, 0 field parity breaks, 6 gaps (the switches).
- **The two real DVD clips** (stream copies, 210 s each; on nixark, analyzed here):
  - `dvd1` (720×480i 4:3, 6 Mbit/s, vbv 112, coded vbv_delay, closed GOPs, no film flags, no
    user data, no display extension): **passes** from 10.1 s after its start to its end:
    6,000 access units identical to the input's (input units 303–6302). Before the delivery
    model fix below it was refused for every group, `PT-RATE-STREAM`: observed 6.3 to
    7.6 Mbit/s (D 305.8 ms), required at most the stream's 6.000 Mbit/s. At its start
    and end the clip's own cut gives `PT-TIMESTAMPS` (observed −33.4 and +33.6 ms, required
    within 18.7 ms).
  - `dvd2` (720×480i 4:3, 9 Mbit/s, vbv 112, vbv_delay 0xFFFF, open GOPs with 2 closed ones
    in 546, at 72 s and 139 s): **passes** from its second closed GOP (139 s) to its end:
    2,142 access units identical to the input's. Before it: `PT-ENTRY-OPEN` (observed the
    group refers to pictures before it, required a closed group to start a run at or to
    switch at). Its end: `PT-TIMESTAMPS` (observed 66.6 ms, required within 18.7 ms; the
    clip's cut).
  - Both: self-check and `tb-ts-verify` S1–S3 0 on the 223 s captures; `tb-m2v-verify
    --profile scte43-256qam` S1–S3 0; ffmpeg crccheck+buffer+explode 0 errors; every
    picture step by its fields (6,654 and 6,661), the switches 367 / 133.5 ms in and 333.7
    ms out. Under `--profile a53` both clips are refused by `BC-FORMAT` (720 wide) and
    `BC-COLOR-EXPLICIT` (no colorimetry, which SCTE 43 §7.1.4 allows at 480i29.97).
- **ffmpeg's `+bitstream`** flags almost every picture of both DVD clips' own input (5,488
  and 5,426 pictures) and some of mpeg2enc's and ffmpeg's: "end mismatch … 0", zero bits
  after a picture's last macroblock, which H.262 §5.2.3 allows (zero stuffing before a start
  code; `tb-m2v-verify`'s `STUFF-NONZERO` checks they are zero). The same count appears on
  air for the passed pictures, so the strict decode above leaves out `+bitstream`.
- **DVD captions.** The DVD-like video with DVD `CC` user data after every GOP header (the
  text "HI"): refused `PT-CAPTIONS-FORM` for every group, transcoded; with `captions = true`
  the output carries A/53 caption data in 1,057 pictures (libav reads the DVD form);
  without it, none.
- **Found and fixed by these runs:** the delivery model's account (`tb_passthrough::delivery`,
  above, SPEC §9.4 Pacing); `tb-ts-verify` reported "at least 0 bytes" EB underflows at the
  last access unit before each switch (f64 rounding with PCR-only packets after it; now half
  a byte of tolerance); before a run an 18-picture film GOP was counted as 1,017 ms
  (`PT-GROUP-DURATION`).
- **Gate tests** (`tb-passthrough` `tests/formats.rs`, `tests/dvd.rs`): every 480i SCTE 43
  width passes bit for bit, 1440×1080i at High-1440 with Rx 72 Mbit/s; other sizes refused
  with the legal list; the fixture `dvd_like.m2v` passes bit for bit through two sequence
  ends and cadence changes, and with mpeg2enc's own video_format 2 is refused
  `BC-VIDEO-FORMAT`.
- **Unchanged without it.** Offline (3 s, reference device, a 480i and a 720p MPEG-2 program, no passthrough): the carrier byte-identical to `main`'s (11,580,048 bytes).

Not verified: a TV at a 704 ↔ 720 switch (SPEC §9.4.1 says what the standards leave open);
16:9 DVD material and pan-scan in real time (gate tests only); DVD streams with field
pictures or with a parity break at a VOB boundary from a real disc; nixark.

Not verified: the rate fault for H.264 (the spliced 9 Mbit/s program is refused first by
`PT-TIMESTAMPS`, its time stamps not following the input's); a switch back when the new
x264 worker is slow to start (its first pictures are shed: seen once before the floor fix,
a 667 ms step); nixark; TVs.

**Dialnorm measured, stamp steps, the window against the pictures on air, a still map
(2026-11-30, bagel, RX 7900 XTX).** Real time, the video transcoded, the sound passed; the
sync clips of the run above (flash and beep every 1.001 s) and two more: a 1080p29.97 H.264
clip with AC-3 stereo of dialnorm 15 (its loudness −15.3 LKFS by ffmpeg's `ebur128`), and the
server's own 480i H.264 program as an input whose video passes.

- **The map stays still (SPEC §5.3).** Before, 25 minutes, two file inputs and one UDP input
  from a sender on this host's clock: every map moved 3.0 ms a minute all run long (the
  mapper's depth term at its 50 ppm clamp, working off the depth of a slow first picture),
  5 `PT-A-SYNC` slips in 75 track-minutes, a track every 10 to 11 minutes. After, the same
  25 minutes: the file tracks' sound 15.8 → 15.6 ms and 11.6 → 11.4 ms from its pictures, the
  UDP input's map 7.5 ms in its first 15 minutes and then still, its sound on air 0.4 to
  0.7 ms from its pictures throughout (the frame clock follows a locked input's phase): no
  slip.
- **On air, measured beep minus flash** (`tools/rfprobe/sync.py`'s method), over the first
  330 s: a 59.94 Hz source on 720p59.94, 15.5 ms on all 322 beeps while passing (the gate
  said 15.8; −0.5 ms while encoded before); a 23.976 Hz source on 1080i29.97, 14.5 to 15.5 ms
  (276 and 40 beeps; the gate: 11.6 ms against the middle of its pictures, shown −1.3 to
  7.1 ms from their places; until today 47.8 to 48.8 ms); a 59.94 Hz source over UDP,
  median 0.2 ms; a 29.97 Hz source on 1080i29.97, 16.8 ms on every beep passing (the gate
  17.1 to 17.2 ms; −0.2 ms encoded). With the video passing (pictures exactly on the map), the
  input's own offsets plus 10.5 ms, then plus 20.1 ms after a re-anchor: the gate's own
  numbers, to 0.1 ms. (An interlaced program is measured on decoded frames, so a picture first
  shown in a frame's second field reads up to a field off.)
- **A looping clip whose sound is 28 ms longer than its pictures** (a 30 s loop): 49
  `PT-A-STEP` lines in 25 minutes, one a loop ("stepped −27.7 ms with no frame missing"), each
  followed by passthrough again 3.0 s later (`compliant for 3008 ms of 3000`), never the 10 s
  of the hysteresis (until today: 10 s encoded every loop). On air every passed stretch was
  within the window: 1.8 to 41.9 ms by stretch, the new anchors falling where the 32 ms grid
  puts them. The beep at each loop's seam, encoded, read 30.8 to 68.4 ms: the encoder's sound
  across a seam whose sound overlaps (not the passed sound).
- **Dialnorm measured.** The 29.97 Hz clip, dialnorm 15, measured −15.0 to −15.5 LKFS: it
  waited (one `waiting` line: "−15.0 LKFS over 7 s ... of the 180 s needed") until 3 minutes of
  sound above the gates (a beep clip has a beep in under half of its 400 ms blocks: about
  6.5 minutes), then passed and stayed passing to the end, `loudness: agrees`. Tests with
  synthetic content at known loudness (`tests/loudness.rs`): the right dialnorm passes 182 to
  186 s after the start; 4 dB wrong is refused with the measure, the dialnorm and the window
  in the reason, and judged again 3 minutes later; 1.9 dB off passes; a scene 20 LU quieter
  for five minutes and a minute of silence do not trip a passing track; a change of dialnorm
  leaves at the frame and passes again 3 minutes later; content 5 dB louder under an
  unchanged dialnorm leaves 93 to 100 s later. The meter costs about 1 ms of a core a second
  of stereo sound; the AC-3 decode the server did anyway (5.1 at 384 kbit/s: 0.13 % of a core).

Not verified: dialnorm against real programs with dialog, music and effects (only beeps and
tones); a frame-clock wrap under passed sound (none in these runs); nixark; TVs.

**The encoder follows the source's raster (2026-11-30, bagel, RX 7900 XTX; SPEC §9.4.3).**
A 480i MPEG-2 program (8 Mbit/s) fed over UDP with a DVD-like stream made by ffmpeg
(720×480i 4:3, MP@ML, closed 15-picture GOPs, 5–6 Mbit/s, AC-3; on the left of rows
100–299 single-pixel vertical lines, luma 16/235 by column). The input stopped at 70 s and
came back 15 s later as a new session.

- **Passthrough on, 140 s.** The raster on air was 704×480 for the first 7.0 s (the slate,
  then the input's first half second through the class raster), then 720×480 to the end:
  4,000 pictures. That includes passthrough in at 14.5 s, out when the input ended, the slate,
  the input back, and passthrough in again at 100 s. There was one raster switch, at 7 s:
  a 400 ms gap. The switches into passthrough had 100 ms gaps; the switch out had 567 ms.
  `tb-m2v-verify --profile scte43-256qam`: no S1–S3 except the last picture, which the stop
  cut. ffmpeg strict decode of the video and sound to 140 s: 0 errors.
- **Passthrough off, 90 s.** 720×480 from 6.9 s to the end, also across the slate and back.
- **Sharpness.** The mean difference between adjacent columns in the line pattern, per second
  of output: 253.9 on every transcoded and passed second with this build. On `main`, where
  the same input is scaled to 704, it was 148.4. The 720 samples are not resampled.
- **Not clean, and why.** During these runs the machine was also running a game (154 to 260 %
  of a core). The hub had late ticks, and the file output lost packets. In the 140 s run
  `tb-ts-verify` found one CC error on the PSIP PID at 110 s, and the self-check found PCR
  accuracy (S2) in two bursts. The 90 s run and a run of `main` at the same time had dozens
  of CC errors. These runs show the raster and the sharpness, not timing; a run on a quiet
  machine is still to be made.
- **Encoder at each raster** (`tb-m2venc` on HIP, 60 interlaced pictures each): 720, 704,
  640, 544, 528 and 352 × 480, 1440 and 1920 × 1080. `tb-m2v-verify scte43-256qam`: S1–S3 0.
  ffmpeg strict: 0 errors. Sample aspect as decoded: 8:9, 10:11, 1:1, 20:17, 40:33, 20:11,
  4:3, 1:1.
- **Unchanged without it.** Offline, 8 s, a 480i MPEG-2, a 480i H.264 and a 720p MPEG-2
  program: the carrier is byte-identical to `main`'s (offline has no live input, so the
  class raster is used).

Not verified: H.264 at 720×480 in real time (unit tests only); 1440×1080 sources in real time;
a 16:9 DVD source; TVs at 720 against 704; nixark.

**A 480-line frame is 4:3 or 16:9 (2026-12-01; SPEC §9.4.3, GUIDE §4).** A 480i program, and
the 480i rung of an HD program, codes its frames at the live input's display aspect
(`video.aspect = "input"`, the default; `"4:3"` and `"16:9"` fix it). A 16:9 SD input now
uses all 480 lines, where it was letterboxed in a 4:3 frame. A change of the input's aspect
is a stream switch through the same machinery as a change of its raster. The 16:9 frame
exists at 720×480 and 704×480 only (SCTE 43 Table 3, SCTE 128-1 Table 9A); a 16:9 input of
another 480-line width is scaled to 704×480. A program with a fixed aspect passes only video
of that aspect (`PT-FORMAT-ASPECT`).

- **Unit tests** (`cargo nextest run -p totalblonder -p tb-passthrough`, on bagel): the
  input's aspect from its size and sample aspect; the format for each 480-line width at each
  aspect, for MPEG-2 and H.264; the key's three values and the ladder's 480i rung; every
  format of the 480i class accepted by `tb_m2v_syntax::profile::check` under `scte43-256qam`
  with its aspect_ratio_information and by `SessionParams::check` with aspect_ratio_idc 3
  (4:3) or 5 (16:9); the fit and AFD of 4:3 and 16:9 pictures in both frames (a 4:3 picture
  in the 16:9 frame: AFD 1001 with bar data); the arenas' session counts; the gate's rule on
  720×480 MPEG-2 at each aspect against each fixed aspect.
- **The server offline, reference kernels** (bagel, no GPU; `cargo nextest run --release -p
  totalblonder --test reload --run-ignored ignored-only -E
  'test(a_480_line_program_is_made_16_9_and_back)'`, 996 s). A 480i MPEG-2 program with
  `aspect = "16:9"` from the start: every sequence header 704×480 with
  aspect_ratio_information 3. A reload to `"16:9"` at 2 s and back to `"4:3"` at 4.5 s: two
  switches (`video.step from=480i to=480i-16x9`, then back), sequence headers 2, 3, 2,
  `tb-m2v-verify --profile scte43-256qam` S1 to S3 0, ffmpeg `-xerror` decode clean,
  `tb-ts-verify` S1 to S3 0 on both carriers. An H.264 program reloaded to `"16:9"`:
  aspect_ratio_idc 3 then 5, no blocking finding of the H.264 verifier.
- **Not verified:** a change of the input's own aspect in a running server (no test drives
  the hub with a live input whose aspect changes; the offline run covers the same switch
  started by a reload); 720×480 at 16:9 in a stream; the refusal of a passthrough plan while
  the encoder is about to follow its input; the GPU kernels (the reference kernels only);
  nixark; the modulator; TVs (whether a set shows a 16:9 480i program full screen, and what
  it does at a switch between 4:3 and 16:9).

### 1.6c A video PID never runs dry (SPEC §6.6, §10.5) **[built 2026-11-30]**

The plant's modulator drops a whole carrier when a video PES begins after the largest DTS
already sent on its PID (measured, SPEC §10.5). The mux now starts every video PES at least
66.7 ms before that by construction: an urgent class from 76.7 ms before it, and a repeat of
the last picture (`tb_m2v_syntax::tail::Tail::repeat_at`, `tb_h264::repeat::RepeatMaker`)
when no access unit may go; the stream goes on at the next key frame. The MPEG-2 switch fill
is the production default; H.264 splices enter 76.7 ms early. `tb-ts-verify` checks the rule
(`EQAM-VIDEO-DRY`, S1); metrics `video_buffer_dry_margin_microseconds`,
`video_repeats_total{cause}` and others (GUIDE §10). Evidence (bagel, RX 7900 XTX):

- **Unit and simulation tests.** `tb-mux` `tests/dry.rs`: steady state needs no repeat (every
  PES 400+ ms early); a 1.5 s stall, 30 late pictures, a full queue, a late switch, a switch
  in time, a clean stop, a stall in the H.264 CABAC/HRD fixture: no PES within 66.7 ms of the
  edge except back to back, and the stream resumes at key frames; 120 random seeds (late runs
  to 3 s, missing runs, sizes to 60 kB, streams that stop) likewise, with no refused repeat.
  `tb-h264`: repeats after every access unit of five fixtures (CABAC with B-pyramid and HRD,
  MBAFF 1080i, 23.976p, CAVLC, open GOP) parse as P reference pictures with the right
  frame_num and order counts; the verifier finds nothing new; 92 spliced streams decode with
  ffmpeg `-xerror -err_detect explode` without a message, every repeat identical to the
  picture shown before it. `tb-m2v-syntax`: coded vbv_delay repeats keep Annex C.3.1, field
  pairs, temporal_reference past 1024.
- **Unchanged without late pictures or switches.** Offline, 30 s, four programs (480i
  MPEG-2 and H.264, 720p MPEG-2 and H.264): the carrier file is byte-identical to `main`'s.
- **Offline switches** (`switch_every_s = 3`, the four programs): the largest `dry` −76.7 ms
  (MPEG-2 480i, H.264 480i), −386.9 ms (MPEG-2 720p, filled by the outgoing session), −93.3 ms
  (H.264 720p splices); `main` had `dry` 0.0 at every H.264 splice (8 × `EQAM-VIDEO-DRY`).
  `tb-ts-verify` S1 0 (only the run end's `PTS-REPETITION`); ffmpeg strict 0 errors on every
  video stream; `tb-m2v-verify --profile scte43-256qam` S1–S3 0 (720p: one
  `PIC-TEMPORAL-REF` at the run's last picture, as on `main`); the H.264 verifier 0 blocking.
- **Offline pauses** (`video_pause_every_s = 4`, 700 ms): every PID ≤ −76.6 ms; 7 to 240
  repeats a program; `tb-ts-verify` S1 0. With `video_pause_fill = "none"` (the old hole):
  `dry` up to +742 ms, 25 `EQAM-VIDEO-DRY`. The film programs' field parity breaks at the
  pauses (MPEG-2 `OUT-FIELD-PARITY` 5, H.264 `FIELD-PARITY` 12) are the same with and without
  the fill: the pause's cut, not the repeats. The 720p H.264 program's 4 ffmpeg errors ("co
  located POCs unavailable") are there without the fill too (the pause's cut).
- **Real time, 150 s, three runs, the last after the rebase onto the new configuration** (three programs: a 480i MPEG-2 program passing a 6 Mbit/s CBR
  720×480i stream that codes vbv_delay, over UDP, held off 10 s of every 30; an H.264 480i
  program whose x264 worker was killed at 70 s; a film-mode MPEG-2 program switched every
  20 s). Self-check: no `EQAM-VIDEO-DRY`; the capture's largest `dry` outside back-to-back
  PES −76.7 ms. The four switches out of the passed stream were filled by the mux (12 to 22
  repeats with coded vbv_delay, the end code moved to the last repeat 4 times); the killed
  worker: 1 to 7 repeats, back at its IDR; `/healthz` said `degraded: [experiment] is set
  for pt, m3`, `experiment_active` 1. `main` on the same input: 16 `EQAM-VIDEO-DRY` (dry up
  to +137.7 ms at the switches out, +33.9 ms at the worker kill).

Not clean, and open (2026-11-30; the first two closed 2026-12-01, below):
- ~~`TSTD-MB-OVERFLOW` (S2) on the passed CBR stream~~, 48 to 104 a run, by 12 to 78 bytes,
  in the 2 s before each switch out of passthrough. Cause: the mux's model of MBn.
- ~~A film-mode program stops after a session switch~~ (both codecs; offline and real time).
  Cause: the new session's pictures had the program start's times.
- The capture of the real-time run lost packets at 80 s (the machine was loaded): CC errors
  and decode errors there that the self-check did not see.
- 296 of 4,516 PES of the passed CBR stream began within 66.7 ms of the edge, all back to
  back (the stream at its cap; none after it).
- Not verified then: the plant (since done, §1.6d), nixark, TVs.

**Film switches, MBn with EBn, H.264 streams with no repeat (2026-12-01, bagel, RX 7900
XTX).** SPEC §6.4, §6.6, §9.4, §12.1.

- **A film-mode program after a switch.** The new session's film assembler counted display
  units from 0, so its pictures had the presentation times of the program's start and the
  mux refused them all (the carrier's `refused` count: 243 in 12 s offline). Now every
  picture is placed on the program's grid whichever session codes it (`FilmTrack`,
  `tb_timeline::film`, "Position"), the MPEG-2 switch fill of a film session goes on from
  where its last picture ended to where the next starts with the parity of each field, and a
  step waits for a frame period at which the pictures end on a frame. Offline, 12 s,
  `switch_every_s = 3`, film MPEG-2 and H.264 480i with 720p MPEG-2 and H.264: refused 243
  → 0; the film MPEG-2 PID 222 pictures with 0 parity breaks, 0 presentation times off the
  field grid, 0 gaps in display time; the H.264 verifier 0 blocking; `tb-m2v-verify` S1–S3 0;
  ffmpeg strict 0 errors. Tests: `tb_timeline::film` (a switch at every frame period of a 3:2
  cadence and of the slate, with and without the fill), the hub's `film_tests` (same format,
  1080i → 720p → 1080i, a raster change, into and out of passthrough, both codecs, every
  phase), and `tests/film.rs` end to end (ignored by default: the reference kernels take 3
  minutes; on HIP 1.3 s; pictures to the end, the field grid within a tick, fields
  alternating through every switch, a caption cued after the switches read back).
- **The mux's film repeats.** A repeat after a picture of three fields was presented a field
  early, over that picture (seen at an H.264 switch offline), and a key frame after repeats
  could begin on the field the repeats ended on. Now a repeat starts where the last picture
  ends, and the last repeat before a queued key frame is three fields where needed. A tb-mux
  test stalls a 3:2 stream at 16 phases: no overlap, whole frame periods between, the fields
  alternating into the key frame (it fails with either part removed).
- **`TSTD-MB-OVERFLOW` at switches out of passthrough.** The capture of a 100 s run of the
  previous agent's setup (this build before the fix: 36 findings) showed it begins in the
  last 2 s of the passed stream, not at the switch: from the gate's decision to leave, the
  passed 6 Mbit/s stream (vbv_buffer_size the Main level's largest, D 306 ms, MBn 10,000
  bytes) entered at exactly `DTS − D` back to back, ahead of the schedule of its vbv_delay
  (in steady state 245 to 287 ms before its DTS). EBn ran full, and MBn, which drains only
  while EBn is not full (H.222.0 §2.4.2.3), overflowed. The checker was right; the mux
  modeled H.264's MBn draining always and MPEG-2's not at all. Now the mux models MBn with
  EBn (`tb_mux::bucket::LeakMb`) for both codecs, with a passed MPEG-2 stream's own buffers.
  A tb-mux test replays the transition and runs `tb-ts-verify`: 0 (6 with the old model).
- **Real time, 150 s**, the previous agent's setup (a 480i MPEG-2 program passing the
  6 Mbit/s CBR DVD-like stream over UDP, held off 10 s of every 30; an H.264 480i program
  whose worker was killed at 70 s; a film MPEG-2 program switched every 20 s). Self-check:
  0 findings. `tb-ts-verify` on the capture: S1 0, S3 0, S2 one `PTS-REPETITION` at the run's
  last packet (the stop). No `EQAM-VIDEO-DRY`; the PES within 66.7 ms of the edge (619 on
  the passed stream, 28 on the film program) all back to back. `tb-m2v-verify
  --profile scte43-256qam` S1–S3 0 on both MPEG-2 PIDs; ffmpeg strict 0 errors on all three
  video PIDs; the film program 3,574 pictures in 150 s (before: 3,674 repeats), 0 parity
  breaks, 0 off the field grid, 10 gaps in display time of 2 to 12 fields (whole frames).
- **Unchanged where nothing switches.** Offline, 20 s, the four programs above with no
  `[experiment]`: the carrier is byte-identical to `main`'s (92,640,008 bytes), with the new
  MBn model on for MPEG-2.
- **H.264 streams with no repeat** are refused by the gate (`PT-H264-REPEAT`, the repeat
  maker's own test `tb_h264::repeat::syntax_allows` and MMCO 5); a stream without VUI timing
  is already ineligible (`PT-FORMAT-RATE`). The encoder's tests and the server's offline
  H.264 test check that x264's streams never have them.

Open:
- **The film program's switch fill does not show in the real-time capture.** Offline (the
  slate) the old MPEG-2 session's film repeats bridge to the new session with no gap. In the
  real-time run the old session's last real pictures are followed by the mux's repeats (3 to
  6 a switch, `waiting`), not the hub's; the new session's first access units then start
  later than `DTS − D` (110 to 260 ms before their DTS), and at 3 of 7 switches a large first
  picture (57 to 172 kB at 6 Mbit/s) was dropped as late with the pictures to the next key
  frame (29 in all; the gaps above). The same happened in a 100 s run before the MBn change
  (15 mux repeats, no drop). Not found why; the PID never ran dry and the field order held.
  A likely cause, found 2026-12-01 at the switch into passthrough (below) and not checked
  here: the hub's fill codes the session's last frame again, full size at its cap, so the
  new session's first pictures queue behind it.
- Not verified: nixark, the plant, TVs; H.264 film content in real time (offline slate
  only); a raster change and a step-down of a film program in real time (unit tests only).

**A passed stream at its cap: the plan, the switch in, the exits (2026-12-01, bagel, RX 7900
XTX).** SPEC §6.4, §6.6, §9.4, §10.5. The plant (w01–w03) showed a passed DVD stream at
`dry` −30 to −4.5 ms in steady state, the box's lead dipping 30 ms at every exit, an encoder
at its cap after an exit at −19.3 ms, and 12 pictures dropped as late twice a clip cycle.
Found: the switch into passthrough queued the passed stream behind the encoder's fill (its
last frame coded again, full size at its cap), so it began up to 155 ms late and never caught
up at its ceiling; the plan lagged the ceiling's by up to a frame period; the grant raised for
the encoder hurried the passed tail (EBn full, MBn 9 to 10.4 kB in the plant capture's exact
T-STD). Built: the plan with the own schedule and the margin (`delivery::Planner`), access
units at their planned rate (`VideoAu::max_bps`), a passed stream's buffers within its
vbv_buffer_size, the mux's repeats in place of the encoder's fill, a passthrough program's
encoder keeping the margin free (`vbv_reserve_bits`), the minute's margin metrics.

- **The DVD stream's vbv_delay** (dvd1, 6,308 pictures, read here): on the frame grid R(n) =
  6.000 Mbit/s to 0.2 %, the VBV under it at most 99.3 % full: its own 6 Mbit/s schedule, not
  the DVD's multiplex rate. Delivery at the ceiling from `DTS − D` begins every picture at
  least 2.1 ms before that schedule.
- **Tests.** `tb-passthrough` `tests/delivery.rs` (a synthetic stream shaped after dvd1; no
  DVD content): 200 s, least margin 42.7 → 76.1 ms, start against the own schedule at most
  +33.3 → 0 ms; heavier pictures: as early as the ceiling (4.9 → 38.3 ms); no unit later than
  before, none before `DTS − D`, none above the ceiling, 16 seeds; replayed through tb-mux,
  `tb-ts-verify` 0 T-STD and `EQAM-VIDEO-DRY`, and a grant raised 3 Mbit/s for the last 2 s
  changes nothing. `tb-mux` `tests/tstd_switch.rs`: with planned rates and the bound the last
  five access units before a switch out leave in the same slots with the grant raised 3 or
  9 Mbit/s (main's: earlier).
- **Real time, 430 s each, the plant's w02 setup** (one 480i MPEG-2 program, 8 Mbit/s, statmux,
  dvd1 from a looping file, `[experiment] pass_block` 30/10: 14 entries and 14 exits),
  carrier to a file, this branch against `main`:

  | | `main` | this branch |
  |---|---|---|
  | Passed PES within 66.7 ms of the edge | 138 of 8,442 | 0 of 8,449 |
  | Passed `dry` max, steady (p99.9) | −27.4 ms (−40.1) | −75.7 ms (−84.9) |
  | Passed, last 2.5 s before an exit | max +22.3 (the first entry's start) | max −73.1 |
  | Start against the own schedule, max (p99) | +74.2 ms (+66.8) | −1.8 ms (−2.1) |
  | Buffer held in the last 2.5 s before an exit, over vbv_buffer_size | +6.0 to +9.7 kB, every exit | −7.9 kB or less, every exit |
  | Encoder PES within 66.7 ms after the startup | 66 (also 2.2 s after an exit) | 0 |
  | Late drops after the startup | 2 | 0 |
  | `tb-ts-verify` S1/S2 | 1 `EQAM-VIDEO-DRY` + 1 EB underflow (the first entry) | 1 CC error where the host stalled 10.6 ms (273 slots skipped, the self-check's PCR accuracy there) |

  Both builds drop pictures as late in the first 12 s, while the encoder codes before the
  first entry (5 to 7 lines, at a mux rate of 6.69 Mbit/s): not looked into.
- **Unchanged without passthrough.** Offline, 20 s, statmux on, a 480i and a 720p program of
  each codec (`TB_OFFLINE_UNIX0` fixed): the carrier is byte-identical to `main`'s
  (93,605,012 bytes).

Verified on the plant since (§1.6d). Not verified: TVs;
H.264 passthrough's entry and its x264 encoder (no reserve); 0xFFFF streams in real time.

**No data is not 0 [fixed 2026-12-01]** (SPEC §11.3, GUIDE §10). The gauges
`video_dry_margin_least_microseconds` and `video_dry_margin_p1_microseconds` read 0 in a
minute with no PES of their kind (an encoder while its program passes), which reads as "zero
margin". A value that may not exist is now a `metrics::Reading` (an `Option`), and a series
with nothing measured is left out of every export. The same class, found by a sweep of every
gauge the server registers, and converted: `video_buffer_dry_margin_microseconds` and
`video_dts_margin_min_microseconds` before the first PES, `pcr_interval_max_microseconds`
before two PCRs (`tb_mux::ProgramStats::max_pcr_gap` is now an `Option`),
`decoder_card_use_percent` where the card does not say, `decoded_picture_spare_ms` before the
first picture, a passed stream's hold slack, drift, lip-sync, dialnorm and loudness gauges
before they are measured (the loudness read 0, that is 0 LKFS, while unmeasured), and every
`device_*` series before the modulator reported it (`device_rf_locked` read 0, unlocked,
before the first poll). Counts, commanded rates and flags stay gauges. Tests:
`carrier::tests::an_empty_window_exports_no_margin`,
`control::tests::a_reading_with_nothing_measured_is_not_exported`,
`metrics::tests::a_reading_starts_empty_and_clears`, and the device series test (nothing
before the first poll but the alarm count).

### 1.6d On the plant: passthrough, the margin, a reload (2026-12-01) **[measured]**

Validated on the real EQAM-420B and an HDHomeRun on 2026-12-01 with the build at commit
`5996060`. Test programs ran on carriers 2–4, beside production's carriers 1 and 9. The wire
(the server's datagrams) and the RF (the HDHomeRun) were captured for the same minutes and
matched by payload. `dry` is the PCR time of a video PES's first packet less the largest DTS
already sent on its PID (SPEC §10.5); negative is early. `c` is the box's own lead, the
slack it allows before it drops a carrier. "Margin at the box's output" is how early each
picture came out of the box against its DTS.

- **Steady passthrough**, 300 s through one loop of the file: a real DVD-sourced MPEG-2
  stream, 720×480, 6 Mbit/s, coded vbv_delay. The worst passed `dry` was −73.0 ms over 9,424
  PES; none was above −66.7 ms. The server's own gauge agreed: 73.0 ms. After the exit, the
  worst encoder PES was −76.6 ms. The only encoder PES above −66.7 ms was −59.8 ms, at the
  startup switch of raster from 704 to 720. No Timestamp Error on that carrier after the
  startup. The margin at the box's output was at least 85.6 ms.
- **Passthrough blocked 10 s of every 30**, for 420 s, twice (15 exits and 15 entries in
  each run; the results of the two runs agree to 0.1 ms, since the source loops). No picture
  was dropped as late. The worst passed `dry` was −73.1 ms. The worst encoder PES after an
  exit was −72.3 ms (before the margin work: −19.3 ms). The box's own lead `c`, from 3 s
  before to 6 s after each exit, stayed between +0.4 and +50.7 ms, with no dip. Before the
  margin work it dipped 25–30 ms at each exit, and 57–75 ms before the MBn/EBn model
  (§1.6c). The worst margin at the box's output per exit was −74 to −121 ms. No drops on
  carriers 1–4 after the startup. No pacer skips or underruns.
- **A live reload on the plant.** A program was added to carrier 2, then removed, each time
  by overwriting the configuration and running `--reload`. `--reload --dry-run` ran first and
  said "planned" and "modulator: no write"; then `--reload` said "applied";
  `config_generation` went 1 → 2 → 3. The program was on RF 0.9 s after the add. 2,709
  pictures decoded clean in 90.35 s. Its PIDs were gone 1.3 s after the removal. No PCR gap
  or continuity error on carriers 1, 2, 3 or 4 at either reload. `device_writes_total` stayed
  0.
- **The gauges**, over about 10 minutes: the passed stream's least margin per minute was
  73.0–106.2 ms (median 85.9), its 1st percentile 88–116 ms. The encoded streams' least margin
  was 317–425 ms.
- **Earlier the same day**, with the build before the margin work: MPEG-2 and H.264 switches
  every 20 s, 12 of 12 clean for each. 600 ms pauses: with the fill on, 16 of 16 clean; with
  it off, drops as predicted. An x264 worker killed: back in 96 ms, 4 repeats, no drop. The
  box's edge for a stream at its cap was between −2.8 ms (clean) and +4.2 ms (drop).

Open, as measured:

- Every server start costs one PCR gap of 407 ms per carrier. In several runs two carriers
  lost a further ~1.36 s about 2.4 s after the start, with nothing unusual on the wire (`dry`
  about −196 ms, the PCR exact). Not explained.
- The box's Timestamp Error counters rose by 1–7 per carrier over four runs. They are
  attributed to stops, starts and startup events, not to steady state.

Not covered: H.264 passthrough's entry; streams without a coded vbv_delay (0xFFFF) in real
time; carriers with several programs where a passed stream sits beside production content;
TVs.

### 1.6e A restart's cost (2026-12-01) **[built; measured on bagel, not yet on the plant]**

From the plant (§1.6d, 10 restarts): the wire was silent 2.4–2.7 s at every restart, of which
1.1–1.5 s the transform kernel's timing, 0.4 s the GPU set up after the epoch, and 0.7 s from
`running` to the first datagram; the modulator then drops the first ~19 ms of the input and
re-buffers 0.6–1.4 s in (SPEC §5.6). Built:

- The transform kernel's choice is kept in the state file per card, driver, kernel image and
  formats (`crate::calibration`). **Never timed on air by the server itself [changed
  2026-12-01]**: the background timing 10 s after `running` disturbed the plant's output
  (1.47 s; a hub tick of 20.4 ms; 196 and 189 mux slots skipped on the production carriers;
  PCR about 120 µs off; a transport buffer overflow in the self-check; nothing on RF). Now a
  start without a choice runs the usual kernels, warns once and exports
  `gpu_transform_blocks_timed 0`; the sizes, and since 2026-12-01 the two forms of the motion
  kernels with them (`motion_sums`), are timed off the air by `totalblonder --calibrate
  [--if-missing]` (refused while a server answers on the control address), by a start that
  finds none kept (`[tuning.gpu] time_at_start`, since 2026-12-02: before its carriers begin;
  on the plant 1.54 s once, first datagram at 2,079 ms against 358 ms at the next start), or on air by
  `POST /api/gpu/calibrate`, whose answer warns that it disturbed the output. Unit tests: a
  start's choice (kept, none, another kernel build: no timing, nothing written), the
  offline command's refusals; `module-eval`: no `ExecStartPre` by default, the command with
  the option. Real time on bagel (HIP): an empty state file, a start: the warning, the
  gauge 0, nothing timed in 14 s; `--calibrate` beside it refused; `--if-missing` stopped:
  timed in 2.1 s, kept; again: 0.07 s, nothing timed; the next start: gauge 1. The POST: its
  answer starts with the warning, timed in 1.95 s, kept.
- The GPU (context, arenas, kernel image) is made before the time base; the epoch is set
  60 ms ahead once the GPU is ready, and the carriers start at it.
- A start preamble (`[tuning.output] start_preamble_ms`, 1500): tables and PCR alone, the PCR
  after the PMT, every stream after it at a key frame, nothing dropped
  (`tb_mux::Mux::hold_streams`); the same for a carrier a reload adds. `tb-ts-verify` gives a
  stream's start `--stream-start-s` (3 s; TR 101 290 items 1.6 and 2.5).
- One log line and two metrics per carrier: `start_first_datagram_milliseconds`,
  `start_first_picture_milliseconds`.

Measured on bagel (RX 7900 XTX, real time, 2 carriers, 3 programs, capture on the host):
process start to first datagram 0.36–0.37 s (before: 0.90 s with `usual`, 3.18 s with
`auto`), first video PES 1.57–1.58 s after it, audio 0.48 s after that; `tb-ts-verify` and the
self-check find nothing at any severity. Offline (8 s, same plant, `TB_OFFLINE_UNIX0` fixed),
against the build before: every PES of every elementary PID is there, each PTS and DTS later by
exactly 899.71 ms (frame 0 at 2.1 s instead of 1.2 s); every audio PES is byte-identical; the
video PES differ only where the slate's once-a-second marker, keyed to process time, moves at
another frame. The ignored GPU tests pass run one at a time (they fail together on one card,
before this work too: `-j 1`; fixed below, §1.6g).

**Measured on the plant after this (11 starts with the choice kept, the build at main):**
the modulator's re-buffer (378 ms stall, +407.8 ms PCR jump, no content lost) came 191 to
208 ms after each carrier's **first audio packet**, in every run and on every carrier,
whatever the preamble (0, 1500, 3000 ms) and on the build before it; 631 to 667 ms after the
first video packet, varying, and a carrier whose video began 230 ms later re-buffered with
the others. With the pictures 480 ms before the sound, the stall always fell on them; a
longer preamble only delayed the first picture (no picture at a takeover: 1.1 to 1.4 s at
0, 1.4 to 2.4 s at 1500, 2.9 to 4.3 s at 3000). The 1.33 to 1.36 s stop of an MPEG-2 480i
carrier beside a live H.264 program still occurs with the fast start (about 7 of 30 chances;
0 of 4 at a 3000 ms preamble, too few to conclude), always a fixed time after the box's
re-buffer (1.73 s on one carrier, 2.17 and 2.74 s on others), our wire identical in runs with
and without it. Not explained; not ours to solve from the wire alone.

**Built from it [2026-12-01; measured on the plant and replaced the same day by the video
first, §1.6j]** (SPEC §5.6): the audio first. Tables and
PCR alone for `start_preamble_ms` (now 200 ms: the PMT before the streams), then the audio,
then the video `[tuning.output] start_audio_lead_ms` (800 ms) later, at a key frame
(`tb_mux::Mux::hold_streams_split`; the audio's frame 0 on the video's frame grid, so sound
and lip sync from the video's frame 0 are as before); the same for a carrier a reload adds.
Experiment keys `start_audio_lead_ms` and `start_video_lead_ms` (the order reversed) test the
hypothesis. Checked: unit test of the time line; offline (HIP) the first audio packet 866 ms
before the first video packet on both carriers, `tb-ts-verify` clean; real time on bagel:
907 ms, first datagram 396 ms and first video PES 1,462 ms after the process start,
`tb-ts-verify` nothing at any severity; the eleven other GPU reload tests pass.

Also from that plant run: **a carrier a reload adds had no start line** (fixed: it logs
`start: …` and exports `start_first_datagram_milliseconds` and
`start_first_picture_milliseconds` from the process's start, as a carrier of the start; bagel:
carrier 2 added at about 4 s, first datagram 4,204 ms, first picture 5,309 ms; its series go
with it). And **a program taken off made its H.264 file's decoder log `non-existing PPS 0
referenced`** for 0.4 s. Cause, read in the code: its runner, left with no program, told the
decoder worker its streams again (no audio stream wanted any more), and the worker opened its
decoders anew in the middle of a group. Fixed: a runner with no program attached tells the
worker nothing (it ends). A detach never touches packets on their way to the worker: they are
whole access units either way. Not reproduced on bagel (there the runner was stopped before
it saw the detach); the fix is by the code path.

Plant runs wanted (each: wire and RF captured from before the stop, as in §1.6d):

0. Run and replaced: see §1.6j (the video first now).

1. Ten restarts with `transform_blocks = "auto"` after `totalblonder --calibrate` has kept the
   choice (look for `as timed on this card before` in the log, `gpu_transform_blocks_timed 1`). Expected: wire silent about 0.5–0.7 s (the
   old stop's tail, systemd, 0.4 s of GPU, the 60 ms lead); `start_first_datagram_milliseconds`
   about 450–500; the box's ~19 ms discard and its re-buffer (378 ms stall, +408 ms PCR jump)
   within the 1.5 s preamble, so no picture lost to them; the first picture on RF at the first
   key frame after the preamble, about 2.1 s after the first datagram (preamble, D, the TV's
   decode); no Timestamp Error at the start.
2. The same with `start_preamble_ms = 0`, to see the box's discard and re-buffer land on
   pictures again (control).
3. If the re-buffer is seen after 1.5 s in any run: `start_preamble_ms = 2500`.
4. A carrier added by reload: its first packet to its first picture about 1.6 s, the box's
   input on that slot settling before the programs' streams.
5. The 1.7 s loss on MPEG-2 carriers 2.4 s after a slow start beside an H.264 program with a
   live input: expected gone (the start is fast now); watch for it.

### 1.6f Pictures dropped as late after a switch (2026-12-01) **[fixed; measured on bagel]**

On the plant (§1.6d's carrier 4, the DVD clip passed with statmux), 14 pictures were dropped
as late about 7 s after each start, before the first entry into passthrough (11 of 11 cached
starts; 8 of them identical: 14 pictures, 67,689 bytes, `dts_in` 70.6 ms against `needs` 75.5
ms at 7.69 Mbit/s; three, the two at a 3000 ms preamble among them, 14 with `needs` 93 ms then
15 from a key frame with `needs` 170 and 158 ms; never on RF): two seconds after
the 704-to-720 raster switch, the first late one a 67 kB P picture with the mux at 7.69 Mbit/s
(the transport rate of 7.47 Mbit/s, where the statmux had the program at its 8 Mbit/s ceiling).
Two causes, both at every MPEG-2 session switch (a raster change, a step, a reload's switch):

- **The switch fill was not repeats.** The old session went on to the new stream by coding
  its last frame again: after a B picture that is a P picture against the anchor before it,
  full size at the cap. The new stream's first group queued behind those pictures and was
  dropped. Now the old session holds from the switch (every picture it codes is a repeat, a
  few hundred bytes); the picture freezes up to a few hundred ms earlier than before.
- **The statmux's grant was undone.** The new stream's mux rate was the one of the switch's
  decision, applied with its first access unit a second or more later, over any raise the
  statmux had made meanwhile (the encoder at the raised rate). Now it is the controller's rate
  when the access unit is queued, and a grant made while it waits in the mux replaces it
  (SPEC §8.5).

Evidence: offline (HIP, `tests/reload.rs` `a_switch_drops_no_picture_as_late`: program b at
1080i near its 2.5 Mbit/s ceiling on a synthetic input, the ceiling raised 10 % by reload):
without the statmux 10 pictures dropped before, 0 after; with the statmux and only the fill
fixed 28 dropped and `PTS-REPETITION`, 0 with both; the carrier clean, `tb-m2v-verify` clean,
no hole over 70 ms, every picture whole 61.8 ms or more before its DTS. `tb-mux` test
`a_rate_set_while_a_new_stream_waits_is_kept` (fails without the change). Real time on bagel
(the DVD clip copied from nixark, the plant's carrier 4 alone, 25 s): with the plant's floor of
1.5 Mbit/s nothing was dropped before or after (the statmux raised the program in several
steps, past the new stream's start); with a floor of 7 Mbit/s (the raise in one tick) 15 were
dropped before (dry down to −15.2 ms, 11 PES within 66.7 ms of the edge) and 0 after (least
margin 79.7 ms, dry −76.7 ms). The other ten GPU reload tests pass unchanged. Not yet run on
the plant.

### 1.6g The GPU tests as a suite (2026-12-01) **[fixed]**

The ignored GPU tests (`tests/reload.rs`, `tests/film.rs` with a card) failed when run
together on one card and passed one at a time. Cause, from their logs: with several test
processes on the card (an RX 7900 XTX, HIP) plans did not finish within the hub's 5 s
(`the device did not finish a plan … within 5 s`), their pictures became repeats and the
plans after them failed (`host region overlaps one named by a plan still in flight`, about
2,000 times), so two runs of one plant differed (carrier 2's video PID, the nulls). Not the
CPU (sixteen busy loops beside them: they passed), not another process using the card (a
real-time server beside them: they passed), not a port or the state file. With no limit the
plans did not finish in six minutes, the card 8 % busy. A lock taken per run was not enough:
a process that had used the card kept it slow for the others until it ended. Now each GPU
test takes the card for its whole length (`common::card`: an exclusive lock on
`/tmp/totalblonder-gpu-tests.lock`, which the test processes share), so the default runner
runs them as a suite with no flag: `cargo nextest run --release -p totalblonder --test reload
--run-ignored ignored-only` (12 passed, 70 s) and `cargo test --release -p totalblonder
--test reload -- --ignored` (12 passed, 71 s). The encoder worker is found as the server
finds it, and built beside the test binary when it is not there (`common::worker`, `cargo
build -p tb-encworker` with the test's profile and target), so `TB_ENCWORKER` need not be
set: checked with the binary deleted.

### 1.6h An end code at a PES start (2026-12-01) **[fixed; not reproduced in a server run]**

`PES-VIDEO-ALIGN` (S3) was seen offline when a reload's switch and a program's slate-to-live
change fell in the same tenth of a second. What misaligned: an MPEG-2 end code the mux had
taken off a stream's last access unit (the next one was not queued when that one went) was
put at the start of the next stream's first PES when that access unit came in time after
all, with no repeat between (SPEC §6.6). `tb-mux`'s test `an_end_code_never_begins_a_pes`
makes it at once (the new stream 150, 250 or 350 ms before the old one's last DTS: a PES
began `00 00 01 B7`). Now the mux makes a repeat for that access unit first, with the end
code on it when the access unit still decodes after it, else the stream goes on at its next
key frame (in the test: 15 pictures dropped, 35 repeats). A repeat that ends the sequence now
also needs the access unit after it to decode after it. The server-side trigger was not
reproduced: 327 offline runs on the card sweeping a switch (a ceiling or a captions change)
across a slate-to-live change in steps of 20 to 100 ms, with and without the statmux, were
clean before the fix. The GPU reload suite passes (12 of 12).

### 1.6i The flexible audio budget, an added program's audio, `switch_overlap_ms` (2026-12-01) **[fixed]**

- The carrier's flexible audio budget forgets a track taken off once it holds nothing, its
  ceiling kept in the hub's base (`CarrierFlex::forget`): it no longer keeps an entry for every
  track a reload ever added. Unit test: 50 rounds of a track added and taken off leave one
  entry and the pool as it was.
- An added program's audio frames are held back (coded, not sent) until the program is
  announced. The GPU reload suite's carriers refused 2 to 38 messages in the three membership
  tests before, none after but one: a frame of a program being taken off, in
  `quick_membership_changes_complete` (the mux had dropped the program; not looked into).
- `switch_overlap_ms = N` enters the new session exactly N before the old stream's last DTS
  (`tb_mux::VideoReconfig::before_last`). Offline: N = 0, 50, 200, 400 gave `dry` 0.0, −50.0,
  −200.0, −400.0 ms; before, N = 0 gave +108.5 ms and N = 50 +75 ms (GUIDE §13).

### 1.6j The video first at a start; a switch's freeze (2026-12-01) **[built; measured offline, not yet on the plant]**

**Measured on the plant** (11 starts on the real modulator, the audio-first build of §1.6e):

- The box re-buffers (378 ms stall, +408 ms PCR jump) about 150 ms (126 to 179 ms) after the
  carrier's **first audio packet** on RF, with high confidence across the 11 starts,
  including two video-first runs in which it ignored video that had arrived up to 292 ms
  earlier.
- A video stream that begins **after** that re-buffer makes a **second** re-buffer 200 to
  300 ms after its first packet: 28 of 32 carrier-starts with the audio first, at audio
  leads of 300, 800 and 1500 ms alike; it loses 11 pictures and about 380 ms of audio.
- With the video first (by as little as 60 ms): no second re-buffer (0 of 8 carrier-starts),
  nothing lost but at most a few pictures on two carriers in one run; the one stall shows as
  about 400 ms of frozen picture.
- No picture at a takeover: 1.40 to 2.13 s with the audio first, 0.96 to 1.28 s with the
  video first. The preamble's length has no benefit.
- **Unexplained:** a 1.33 to 1.36 s stop of MPEG-2 480i carriers beside a live H.264 program
  in 2 of 11 starts, always at a fixed time after that carrier's first video packet (+2.10 s
  on one carrier, +2.77 s on another), whatever the re-buffer did; the box's Timestamp Error
  count rises about 0.7 per start on the test carriers.
- Also confirmed with that build: no `dropped as late` in 11 starts (was 11 of 11); the
  704-to-720 raster switch clean on RF, 10 repeat pictures (334 ms repeated, the picture held
  367 ms); scheduled same-format MPEG-2 switches held the picture 601 to 634 ms (17 to 18
  repeats) with no RF stall; passthrough steady and cycling unchanged (passed `dry` max −73.1
  and −75.7 ms, no late drops, no RF drops, the box's lead at exits 0 to 50 ms). The
  experiment knob `start_video_lead_ms` did not give the video first: its timer ran before
  the key-frame wait, so at 300 ms the audio still went first.

**Built** (SPEC §5.6): on each carrier no audio packet leaves before the video of every one of
its programs has sent its first packet (`tb_mux::StartOrder::VideoFirst`, a gate in the mux),
and the audio follows at once, from its first frame presented no earlier than the program's
first picture (the audio's frame 0 is the video's frame 0). Bound: a second after frame 0 is
presented; then the audio of every program goes (a failed encoder cannot hold the sound). A
program added to a running carrier: the same within the program, bounded 1 s after its first
access unit may enter. `[tuning.output] start_audio_lead_ms` is removed (a file that sets it
is refused as naming an unknown key); the experiment's `start_order` and `start_lead_ms` (from the first
packet actually sent) test either order. Offline (HIP): every program's first video packet
452 ms before its carrier's first audio packet, the first audio PTS equal to the first
picture's; a program added by reload 418 ms, its audio's first PTS 14 ms after its picture's
(the next audio frame); `tb-ts-verify` clean; the GPU reload suite passes (12 of 12).

**A scheduled switch's freeze.** The raster switch measured on the plant was on the DVD
program at 8 Mbit/s, whose buffer delay D (vbv/ceiling, about 229 ms) is half that of the
4 Mbit/s programs of the scheduled switches (about 459 ms): the freeze is mostly D, which
explains the factor of two. What the buffer rules ask: the new session's first byte enters
no earlier than the old stream's last DTS and its first picture is presented D and its own
PTS − DTS (a frame period) after that. The hub put that picture at the tick now plus D and
three frame periods, rounded up: 67 to 100 ms more. Now it is the first on the grid at the
rule's bound. Offline (synthetic moving input, 4 Mbit/s 480i, `switch_every_s = 2`): the
freeze from 567–634 ms (18 to 21 repeats) to 467–534 ms (15 to 18), the carrier clean, no
picture dropped as late. The rest is D, a frame period, the grid and the frames the old
session had been given and not yet coded when it began to hold.

### 1.6k Passthrough opted in and out by reload; `[input] clock` live (2026-12-01) **[built; measured on bagel, not yet on the plant]**

SPEC §9.4, §13.4; GUIDE §12, §15. `passthrough` (video, track, program), `vbv_delay`,
`trusted_dialnorm` and `[tuning.passthrough]` reload (class *gates*): the program's
passthrough is made anew on new queues, its runner started again with the new gates and
hold, the program down its fallback chain and back up; the hub and the audio thread take
the new ends once the old ones are idle; an MPEG-2 program's encoder is switched for its
reserved margin and its PMT's STD_descriptor; a track that opts in holds its ceiling once
granted. A passing program can be added, taken off and moved. `[input] clock` reloads too
(every input started again).

- **Offline** (`tests/reload.rs`, HIP on bagel, the suite of 14 in about 95 s):
  `passthrough_opts_in_and_out` (synthetic inputs, which have no gates: everything around
  the passing). Program b's video and track in then out, its track alone, a passing program
  added and taken off, a storm of 30 reloads (invalid and refused among them): program a's
  PES, its PMT and the PAT unchanged, carrier 2 byte-identical, carrier 1 `tb-ts-verify`
  S1–S3 0, `tb-m2v-verify` and ffmpeg strict on b and on the added program; b's PMT three
  versions (the STD_descriptor in, then out), not stepped when only the track opts.
  `the_input_clock_changes_through_the_fallback_chain`: carrier 2 (no input) byte-identical,
  carrier 1 clean, both programs' video decodes.
- **Real time, the DVD clip** (dvd1 over UDP from `tools/drift/ts_udp/sender.py`,
  `LOOP=jump`; a 480i MPEG-2 program p at 8 Mbit/s with one AC-3 track, a slate program q;
  statmux and self-check on; the carrier to a file). Encoded for 20 s; reload opting p's
  video and track in: p fell to the slate 1.3 s later (picture held 1 s), back on its input
  3.5 s after, its encoder switched for the margin with the new PMT at 0.01 s
  (`video.step direction=reload pmt_video=true`); the video passed 10.0 s after the slate
  ended and entered passthrough 1.0 s later. It left at the clip's loop (the cut, as
  always) and passed again 11 s later. The track waited for its loudness: dvd1 says
  dialnorm 31, the measure was −19.8 LKFS over 181 s gated, so it stayed encoded
  (`PT-A-LOUDNESS`, as it should). At 261 s the reload opting out: the video left through its
  switch (gap 266 ms), the slate 2 s later, the encoder switched back with the PMT, the input
  back 5 s later, encoded to the end. Self-check: S4 only. `tb-ts-verify` on the 301 s file:
  S1–S3 0. `tb-m2v-verify` on p's video: one S2 `VBV-DELAY-RATE` inside the passed clip (its
  own vbv_delay, §1.6b), the rest S4; on q: S1–S3 0. ffmpeg strict (`crccheck+buffer+explode
  -xerror`): q and both tracks 0 errors; p's 8,823 pictures to the file's cut end.
- **The same with `trusted_dialnorm = [31, 31]`** (in at 10 s, out at 70 s): video and track
  passed 10.2 and 10.0 s after the slate ended; 1,470 AC-3 frames on air were byte-identical
  to the input's; both left through their switches at the opt-out. `tb-ts-verify` S1–S3 0,
  ffmpeg strict clean to the cut end.
- **A storm of 300 reloads** every 0.5 s on the same plant (p's video and track in; out;
  invalid; refused (`[tuning.output] mux_lead_ms`); the track alone; out): 200 applied, 50
  refused, 50 invalid. Settled back on the start's plan, against the start: processes 3 / 3
  (the server and its decoder worker's sandbox), threads 21 / 21, file descriptors 16 / 16,
  sockets 4 / 4, memfds 0 / 0, `/dev/shm` 18 / 18, VRAM (fdinfo) 504,312 / 504,312 KiB,
  metric series 184 / 184. Self-check S4 only. The pacer (no real-time scheduling here):
  16 datagrams skipped, 1,699 sent 1 to 5 ms late, not chased.
- **Found on the way, not from this change, not looked into:** ffmpeg with
  `-err_detect bitstream` added stops on p's video at 5.7 s (`end mismatch`, around the
  raster step 704 → 720 at the input's first pictures), also in a 20 s run with no reload;
  `crccheck+buffer+explode` and `tb-m2v-verify` find nothing there.
- **Not verified:** H.264 programs opting in or out in real time (offline plan and unit
  tests only); the plant.

### 1.6l An input that stayed at key frames (2026-12-02) **[fixed; measured offline, not yet on the plant]**

On the plant with 64 programs (64 looping 704x480 H.264 files, 48 decoded on the card, 16 in
software), one software input (`in56`) was moved to key frames two seconds after the start
and stayed there for the twenty minutes of the run: a picture every two seconds, 356 of its
612 pictures late, `decoded_picture_spare_ms` 0, 120 sessions of its time line where every
other input had one, `audio_fill_samples_total` 17.3 M. The 15 other inputs of its kind had
about 420 ms to spare at the end. Three faults, each enough to keep it there:

- **A key frame sent alone did not give its picture** (`tb-avworker`; the cause of what was
  seen). The worker flushed the stream's parser to hand the picture out and fed the same
  parser again. Made at once by `tb-avworker`'s test
  `every_key_frame_sent_alone_gives_its_picture_at_once` (ten key frames of an H.264 stream
  with B pictures, a second apart): before, a picture at the 1st, 3rd, 5th, 7th and 9th key
  frame only, with the times its own, none, the 3rd's, the 4th's and the 7th's; now one
  picture each, 3 to 30 ms after its packet, with its own time. That is the run: the clip
  has a key frame a second and the input showed a picture every two; a picture with an old
  time has nothing to spare, so the input was never ahead (SPEC §10.7). The sessions (two
  for each 20 s of the clip) and the sound that went with them fit a time line fed such
  times; which of its rules ended them was not traced.
- **The start counted against the input** (`placement.rs`). An input's pictures were
  counted from its first second (the ten seconds not counted after a move or at a new
  session did not apply to an input's first session), so the packets `in56` was spared
  while it was behind for a moment, with 64 decoders being opened, made it "late in
  software". Now an input's first ten seconds are not counted.
- **Key frames was a place a software input could not leave** (`placement.rs`). An input
  found late in software by itself was never tried there again, and one the card has no
  memory for has no other place to go up to. Now it goes back to software when its hold is
  over (a minute, doubling to half an hour each time it comes down again soon), and a
  software input late by itself no longer doubles the wait of the other inputs.

Tests: the worker test above; `placement.rs`'s
`the_first_pictures_of_an_input_are_not_counted`,
`an_input_at_key_frames_goes_back_up_when_it_can` and
`an_input_that_is_always_late_in_software_is_tried_at_its_doubling_hold`.

- **Not verified:** the plant run itself (64 programs: `in56`'s place, its fill and its
  sessions), and that an input behind at the start is ahead again at its next key frames.
  The plant runs of the same day (§1.6m) do not show it either way: with f6be818 all 64
  decoders are on the card, no input was in software or at key frames, and
  `audio_fill_samples_total` stayed 0 after the first two minutes.
- **Found on the way, not changed:** the 48 of 64 on the card are `surface::card_plan`'s
  sum, not the card's refusal: (10,818 MiB free − 768 MiB kept) / (144 MiB for a decoder in
  a worker of eight + 64 MiB for the least region) = 48.4. Both numbers are for any kind of
  input (the decoder's from a mix with 1080-line and 10-bit clips); what 64 decoders of 480
  lines really take was not measured.
- **Open:** a decoder is "ahead" by the time its pictures have to spare on a time line
  that its session's first picture placed (`tb-timeline`'s mapper has a TODO on that). A
  session that starts with a picture that came out sooner than the ones after it (a key
  frame sent alone has none of the decoder's delay) keeps that much less to spare for as
  long as it lasts; under 150 ms the input would stay behind though its decoder keeps up.
  Not seen.

### 1.6m 64 programs on the plant: the decoders on the card, the governor's decisions (2026-12-02) **[measured; the governor changed]**

Five runs of the 64-program line-up of §1.6l on nixark's RTX 2000 Ada in place of the
service (`tools/scale/gate.sh`: 16 carriers of a 1080i program, two 720p programs and a
480i program, 64 looping 704×480 H.264 clips, every carrier sent to the modulator), with
the counters and `nvidia-smi` sampled every two seconds beside the gate, and the tuner on
four carriers at a time.

| Run (UTC) | Build | State file | Length |
|---|---|---|---|
| 1, 10:08 | f6be818, as deployed | the fault's: a region of 226 MiB kept | 20 min |
| 2, 10:29 | a first change of the governor (not kept) | none | 20 min |
| 3, 10:49 | a second (not kept) | run 2's | 16 min, stopped |
| 4, 11:05 | a third (not kept) | run 2's | 8 min, stopped |
| 5, 11:13 | the governor as committed | run 2's | 60 min |

A Plex analysis of a film's sound (`Plex Transcoder … -af loudnorm`, one core, not on the
card) started on nixark at 11:09:11 and ran through run 5; runs 1 to 3 had none. Run 5's
ticks were about a tenth longer at the same rungs than run 1's (9.2 ms at 20 steps against
8.4 ms at 19).

**The decoders (f6be818) [shown on the card].** The fault: with 226 MiB kept as every
input's region, 49 of 64 decoders fitted and 15 inputs were decoded in software.

| Start | `decoders` / `on_card` | Region | Card in use, of 16,380 MiB | Of it the server | Kept after |
|---|---|---|---|---|---|
| Run 1: 226 MiB kept | 64 / 64 | 159 MiB (cut from 226) | 15,307 MiB | 11,900 MiB | 23 MiB |
| Run 2: nothing kept | 64 / 64 | 55 MiB | 8,649 MiB | 6,524 MiB | 23 MiB; a decoder 34 MiB |
| Runs 3 to 5: 23 MiB kept | 64 / 64 | 23 MiB | 6,601 MiB; 6,345 MiB a minute on | 4,476 MiB | the same |

- In every run the log has `video admitted to the device` for all 64 inputs and
  `admitted to the host` for none, and `decoder_inputs` read `card=64 software=0
  key_frames=0` in every sample after the first second. The eight workers hold 257 MiB
  each (32 MiB a decoder). The card's video decoder read 69 % (64 % to 78 %).
  `decoded_late_pictures_total`, `decoder_behind_packets_total` and
  `audio_fill_samples_total` did not move after the first two minutes of any run, nor
  `decoder_worker_exits_total` in the three the gate ended (in run 5's first two minutes:
  4 pictures decoded late, 29 packets skipped).
- A region kept too large costs the card and no decoder: run 1 left 1,073 MiB free, and
  its own measurement replaced the 226 MiB with 23.
- **Not shown:** an input in software or at key frames (§1.6l's faults): none was ever
  off the card. Decoders leaving the card for an extent (SPEC §13.4): the driver never
  refused one.

**The governor's bursts: what the decision lines show (run 1, f6be818).** Ten decisions,
43 steps down, in 20 minutes. Every input is 704×480, so every step is free for the viewer
(`free_only`). The mean tick is from its begin to its end, over the ten seconds before;
the pictures are from the two-second samples around the window (the first line's go on
into its steps). A tick's limit, where pictures begin to be given up, is 12.9 ms from the
thread's wake.

| At | `deficit` | Of it `overrun` | Pictures given up | Late ticks | Mean tick | `need` | Steps |
|---|---|---|---|---|---|---|---|
| 12 s | 605,093 | 86,347 | 1,472 | 21 | 9.0 ms | 1,689,676 | 9 |
| 31 s | 12,571 | 0 | 15 | 1 | 9.7 ms | 986,296 | 5 |
| 46 s | 32,061 | 17,246 | 39 | 3 | 9.2 ms | 904,217 | 5 |
| 109 s | 26,711 | 8,612 | 58 | 4 | 8.5 ms | 808,413 | 4 |
| 247 s | 2,721 | 1,547 | 2 | 1 | 7.8 ms | 704,824 | 4 |
| 314 s | 1,367 | 1,367 | 0 | 1 | 7.0 ms | 630,238 | 4 |
| 386 s | 67 | 67 | 0 | 1 | 6.4 ms | 558,579 | 3 |
| 451 s | 1,436 | 0 | 18 | 0 | 5.8 ms | 501,190 | 3 |
| 482 s | 159 | 159 | 0 | 1 | 5.6 ms | 447,173 | 3 |
| 1,114 s | 735 | 735 | 0 | 1 | 5.2 ms | 412,447 | 3 |

- **The cause.** `need` was the deficit and a tenth of all the work done, and any loss in
  a window made a decision. From the fifth line on the deficit is one tick that ran over
  or a few pictures, 0.001 % to 0.04 % of the work, and the need is the headroom, 8 % to
  10 % of the work, whatever the ticks had to spare (their mean was 45 % to 65 % of the
  limit). Three or four programs stepped for each such tick, and the next one bought the
  headroom again. There the estimate of the deficit was not too small, and the windows
  were not polluted by the switches: a window starts when the last switch has ended, and
  these ticks came half a minute to two minutes after it.
- **Those ticks.** Each was held before the encoder is called (`prepare_us` 1.2 to 8.5 ms
  where the mean is 0.5 ms; up to 20.8 ms in run 5), or coded at twice the usual time
  (20 and 22 ms at 42 s and 109 s). They did not stop as programs stepped: one came at
  1,114 s with 40 of 48 programs down and the mean tick at 5.2 ms. **Cause not looked
  for.**
- **The start is another matter.** Its decisions follow a loss that is still steady after
  the one before. The first sheds 14 % to 16 % of the work; what ended the steady loss
  was 15 to 24 steps, 26 % to 40 % of the work. Two reasons, both in the estimate
  (SPEC §12.1): the first window holds the start itself (the inputs come on 4.5 to 7.4 s
  into it and the pictures given up rise through it: 96, 131, 283 and 470 in four
  successive 2.2 s of run 1); and a tick has a fixed part (the mean tick at eight
  line-ups of run 1 fits 2.1 ms + 8.8 ms × the share of the work), so shedding a share of
  the work sheds four fifths of that share of the time. **Not changed.**
- **Steps back up.** Run 1: the first, 300 s after the last step down, was made; the next
  was refused (`no room on the card for the new session now: an extent was asked for`,
  with 2 GiB of the card free), and 29 s later one late tick stepped three programs down.
  Run 2 (8 GiB free): the same step up refused at 10:37:39, 10:42:39 and 10:47:40. A step
  up must leave the spare extent; one was asked for each time, and the hub gives an extent
  nobody took back after 30 s, while the governor came again after 300 s.
- **A step and the slate.** About one step in four was followed, a second later, by its
  program's source going from live to slate for 3.5 s (`source.switch from=live
  to=slate`, back after 3.504 s): 9 of 44 steps in run 1, 6 of 20 in run 3, 6 of 23 in
  run 4, 5 of 24 in run 5. That is what moves `source_switches_total` in the gate.
  **Since 2026-12-03 not any more:** a step dropped the input's pictures that its frame clock
  had still to show, so the new session, which begins 0.7 to 1 s later, had none for its
  first frames, and where the gap was the chain's `hold` (1 s) or more the input counted as
  lost and the slate stayed for the 3.5 s a source needs to come back. The pictures now go
  to the new session's clock and the gap does not count against the input
  (`LiveProvider::reformat`, `Fallback::resume`). On nixark (`runs/r13`, 320 s, 64
  programs): 23 steps, none followed by the slate. In that run the box's "Timestamp Error
  Count", read every 2 s from 25 s in, did not move on any carrier, through the table's
  write and the steps: the five counts of §1.6q's hour were not made again and are **not
  explained** (they were not of every start).

**What was changed (`overload.rs`, `video.rs`; SPEC §12.1), and what was tried first.**

- Tried, runs 2 to 4: a decision sized by how full the ticks measure (each second's
  longest tick against the limit, the median of a window). It ended the bursts at single
  ticks, and made others: that measure moved between 0.83 and 0.93 at the same rungs, as
  much as the headroom, so decisions of one to four steps came whenever it happened to
  read high (run 2: 1, 2 and 1 steps at 0.92, 0.93 and 0.91; run 3: a step up at a low
  reading, four steps down five minutes later at 0.99; run 4: six decisions in 166 s,
  the last five at 0.95 to 0.97).
- Kept: a step that costs nothing needs a **steady** loss, something lost in at least
  half of the window's seconds, where any loss made a decision before; the size of a
  decision is as it was. The measure of the ticks is kept for the steps back up only: a
  step up is made into room that the ticks have shown for all of `recover`, and one the
  hub cannot place yet is decided again a window later. The log has the seconds and the
  load with every decision, and a line for a loss that made none
  (`overload: lost, not steadily; no step`).

**The hour (run 5).**

| At | `deficit` | Of it `overrun` | `seconds` (of 9 or 10) | `need` | Steps |
|---|---|---|---|---|---|
| 12 s | 616,357 | 99,832 | 9 | 1,699,814 | 9 |
| 31 s | 231,338 | 30,059 | 9 | 1,180,309 | 6 |
| 47 s | 12,856 | 2,417 | 7 | 863,556 | 5 |
| 68 s | 11,046 | 2,728 | 5 | 773,815 | 4 |

- Then no decision in 59 minutes: 152 windows lost something and were logged as not
  steady (137 in one of their seconds, 13 in two, 2 in three; 1,066 pictures between
  them, 53 at most), at a load read as 0.85 to 1.00, 0.93 in the middle. No step up: the
  room was never there.
- **Gate** (after 120 s, over 3,460 s): eleven of thirteen counters did not move,
  `source_switches_total` among them. `encoder_shed_total` 1,035 and
  `video_ticks_late_total` 96 (of 208,582 ticks): **fails**. By ten minutes after the
  first: 148, 197, 58, 202 and 211 pictures, 19, 14, 11, 20 and 20 late ticks; the mean
  tick 8.3 ms all hour, the card's memory 5,833 MiB, its decoder at 69 %.
- **Against the governor as it was** (run 1, after 120 s, over 1,060 s): 20 pictures, 6
  late ticks, 21 switches, 8 programs sent to the slate. It lost fewer pictures because
  it had stepped 23 to 40 of the 48 programs and its ticks were shorter; the governor now
  stops at 24 with the load it has (and with Plex running, which run 1 did not have: run
  2, without it, 18 steps: 139 pictures and 12 late ticks in 1,060 s). What a viewer has
  instead of the steps is a picture repeated on one program every three or four seconds
  somewhere in the 64.
- **RF** (HDHomeRun, `tools/rfprobe/holes.py`, a program each): run 1 carriers 1, 8, 9,
  16 for 150 s; run 2 carriers 3, 6, 12, 14 for 170 s; run 5 carriers 2, 7, 10, 15 and
  then 4, 5, 11, 13 for 900 s each: no PCR gap and no continuity error in any. The box's
  "Timestamp Error Count" (`device_timestamp_errors_total`) did not move on any of the 16
  carriers within a run (each start of a server costs about one a carrier), no overflow,
  all 16 inputs present, and no alarm but run 1's drift, which its write answered.
- **The modulator.** Run 1 wrote the stream table once (one post, verified): slots 2 to 8
  and 10 to 16 from empty to `UDP://239.10.0.N:5000` `TBN`; runs 2 to 5 wrote nothing.
  After run 5 production's configuration was run once in apply mode with those slots in
  `clear_slots` (one post, verified, 12:14:56): they are empty again, slots 1 and 9 as
  before. Production back at 12:16:45: `device_table_patch_in_place 1`, no alarm, 50.1,
  50.2 and 51.1 off the tuner for 120 s without a PCR gap or a continuity error.
- **Not run:** the governor's costly path on the plant (HD inputs: every step here was
  free); a step up by room that lasted (none was due; one was made in run 3 by the build
  before, 17 s after it was refused); the hour without Plex beside it; the final build
  deployed (production runs f6be818).

### 1.6n The late ticks at 64 programs: what they were (2026-12-02) **[measured; three causes changed, not zero]**

Three runs of 15 minutes of §1.6m's line-up on nixark in place of the service, without the
modulator (`rf64x.toml`), each with a late or held tick's own account in the log
(`video tick: where its time went`: the thread's CPU time against the clock, its context
switches and faults, the program whose turn was the longest, the encoder's phases, the CPUs).
After 120 s, over 760 s:

| Run (UTC) | Build | Steps down | Late ticks | Pictures given up | Mean tick | Each second's longest tick, median |
|---|---|---|---|---|---|---|
| r6, 16:44 | 85b6ee7 and the account | 22 | 65 | 54 | 9.0 ms | 11.8 ms |
| r7, 17:04 | and a grid origin a program | 18, and 4 at 13 min | 58 | 111 | 10.0 ms | 12.4 ms |
| r8, 17:21 | and the timely threads off the card's CPU | 18 | 15 | 55 | 10.0 ms | 12.7 ms |

- **The slates at a start.** The six late ticks a second apart in the first seconds of every
  run were the 64 slates stepping their marker on the same tick: 8 ms of the thread's own CPU
  before the encoder was called (r6: `prepare_us` 8,076 and 8,845 with as much CPU time, no
  fault, no switch). A slate now steps at its own instant of the second
  (`Slate::stepping_as`). Not looked at on the plant after the change (r7 and r8 started
  with the inputs already there).
- **Every 30-frame program on the even ticks.** Their grids all started at frame 0, so an
  even tick coded 64 pictures and an odd one the 60-frame programs' only (r6: `programs=64`
  and `programs=26`). Now a program's grid has its own origin (`video::grid_origin`), the
  programs of a format taking the ticks in turn: 43 and 44 pictures a tick in r7. The
  governor stopped four steps earlier with it (18 of 48), and so the ticks are as full as
  before: it steps until the loss is not steady, wherever that is.
- **The card's interrupt.** The card has one interrupt and nixark routes it to CPU 3. Of
  r6's and r7's late ticks more than half ran on CPU 3 from wake to end, with 3.5 to 4.5 ms
  of the thread's CPU in the encoder's part against 1.5 to 2.7 ms on another CPU, and none of
  the ticks reported for another reason was there. The timely threads now leave the CPUs
  that take the card's interrupts (`Crew::spawn_timely`, read from `/proc/irq` at the
  start): 15 late ticks in r8 against 58.
- **What is left (r8's 15).** A turn of one program held for 1 to 4 ms where the thread gave
  the CPU up or lost it (`longest_turn_us` 3,985 with two waits; 1,358 and 1,024 with three
  preemptions); the pictures' choice taking 3.5 ms of CPU once; one plan's submit held in
  the driver for 22.7 ms (17:34:09, three late ticks); and ticks 1 to 2 ms over with nothing
  to tell them from the others. With each second's longest tick at 12.7 ms of 12.9 any of
  these ends a tick late. **Not done:** room kept below the limit by the governor (it has
  `headroom_share` for the size of a decision, and none for where it stops); the 7 to 21 ms
  holds of §1.6m's hour did not come in these three runs (5.9 ms the longest), so their
  account is still to be read; the hour; RF.
- The switch tests on an AMD card with the grid origins: reload 15 passed
  (`TB_RELOAD_TEST_GPU=hip`).

### 1.6o The hour at 64 programs after the fixes of the formalization (2026-12-03) **[measured: gate fails on two counters; one hole on RF at a step]**

One hour of §1.6m's line-up on nixark in place of the service, every carrier sent to the
modulator (`rf64w.toml`, `runs/r9`), on f795405: the grid origins, the timely threads off the
card's CPU (§1.6n) and every fix of the statmux, the mux, the buffer model and the card's
memory that the blind contracts found (2026-12-02), with the decoder worker of the same build.

- **Gate** (after 120 s, over 3,460 s): eleven of thirteen counters did not move.
  `encoder_shed_total` 54 and `video_ticks_late_total` 53 (of 208,000 ticks): **fails**.
  §1.6m's hour had 1,035 and 96. No source switch, no late access unit, no sound lost, all
  64 decoders on the card in every sample.
- **The governor:** four decisions in the first 103 s, 23 steps (7, 6, 5 and 5), none after;
  47 windows lost something and made no step. The mean tick 8.9 ms.
- **The decoders' measurement** (§13.4 as corrected): three in the hour (at 2 s, 25 s and
  30 min), 35.7 MiB a decoder, a margin of 132 kB; the state file's values did not change.
- **RF** (HDHomeRun, `holes.py`, program 1 of a carrier, 1,500 s each): 63, 79, 85 and
  201 MHz no PCR gap and no continuity error. 57, 69, 195 and 213 MHz none either but in
  the seconds 01:39:42 to :44, 40 s into the run: gaps of 407 ms and more and one continuity
  error on three of them, at the server's one write of the stream table (01:39:45, verified:
  the test's slots from empty), which is the box's re-buffer.
- **The box's "Timestamp Error Count"** moved once in the hour: carrier 13, between 01:40:19
  and 01:44:48. In that time carrier 13 had two steps a second apart (s50 at 01:40:47 and s49
  at 01:40:48, 720p to 480i); the server's own checks of its output said nothing. Carrier 14
  had two steps a second apart a moment before and no count; §1.6m's hour had 24 steps and
  no count. **Not explained.** A step now keeps the program's mux rate until the old
  stream's last DTS and the tables' admission and the PCR's timing have changed (SPEC §8.5,
  §6): a step on a carrier with the tuner on it and the carrier's datagrams captured is the
  test.
- **A step looked at again** (`runs/r10`, 300 s, 03:00): every datagram of carrier 13
  captured on the host from 50 s to 240 s (696,181 datagrams, none dropped) with the step
  of s49 (720p to 480i, 03:01:37) in it, and the box's counts read every 2 s. `tb-ts-verify`
  on the capture: nothing at S1 or S2, no finding of the buffer models, the longest PCR
  interval 29.65 ms on each of the four PCR PIDs, the PCR's place within 19 ns. No count of
  the box moved on any carrier in the run, with 20 steps and three on carrier 13. So the
  count in the hour was not made again and the server's output at a step is as it should
  be on the wire. **Not seen on RF:** the tuner was given 891 MHz for carrier 13 and
  answered 503 (the frequency of the fourth module's carriers was guessed).
- **At the start** as before the fixes: 260 warnings of the self-check on the PCR's place in
  the first two seconds on 13 carriers (340 in §1.6m's hour), 2,904 datagrams skipped.
- After the run production's configuration was run once in apply mode with the test's slots
  in `clear_slots` (one post, verified, 02:40:31): slots 1 and 9 as before, the others empty;
  production back at 02:42.
- **Not run:** the golden vectors on the card (`gate-golden`) since the buffer model is of
  integers; the hour without the modulator's write inside the tuner's first round; HD
  inputs (every step here cost nothing).

### 1.6p The hour at 64 programs with the encoder's motion pass, f_codes and rounding (2026-12-03) **[measured: gate fails on two counters, more than §1.6o]**

One hour of §1.6m's line-up on nixark in place of the service, every carrier to the modulator
(`runs/r11`), on d7c4765: §1.6o's build and the second motion pass with two neighbors, the
f_codes of each picture and the inter rounding (SPEC §14), which cost 4 to 8 % of a tick on
this card (below).

- **Gate** (after 120 s, over 3,460 s): eleven of thirteen counters did not move.
  `encoder_shed_total` 420 and `video_ticks_late_total` 138: **fails**, and by more than
  §1.6o's 54 and 53. The governor made three decisions in the first 62 s (18 steps: 7, 6 and
  5) and none after, where §1.6o's run made a fourth (23 steps); 93 windows lost something
  and made no step. The mean tick 10.3 ms (8.9 ms in §1.6o). So the ticks are fuller for two
  reasons that this run does not part: the encoder does more, and five programs fewer were
  stepped.
- **RF** (as §1.6o, the tuner started 90 s in, after the table's write): 57, 63, 69, 79, 85,
  195, 201 and 213 MHz, 1,500 s each, no PCR gap and no continuity error on any.
- **The box's "Timestamp Error Count"** did not move on any of the 16 carriers between the
  gate's two readings.
- All 64 decoders on the card in every sample; two measurements of the decoders.
- The slots cleared and production back after it.

**The encoder's changes on the RTX 2000 Ada** (`tools/gate/kernel_ab.py`, beside
production; median tick, 49a37a3 against d7c4765, 6 rounds; the golden cases on the card as
the reference adapter recorded them, 24 files):

| Line-up | Before | After | |
|---|---|---|---|
| one 1080i | 0.661 ms | 0.691 ms | +4.5 % |
| one 720p | 0.349 ms | 0.376 ms | +7.7 % |
| one 480i | 0.260 ms | 0.281 ms | +8.1 % |
| 64 × 1080i | 26.71 ms | 28.18 ms | +5.5 % |
| 64 × 480i | 4.49 ms | 4.68 ms | +4.3 % |
| 16 × 1080i, 32 × 720p, 16 × 480i | 9.12 ms | 9.56 ms | +4.8 % |

`k_mvsmooth` is nearly all of it (1,564 to 2,781 us at 64 × 1080i); the other kernels are
as they were. By `motion_neighbors`, 5 rounds, the tick at 64 × 1080i and at 64 × 480i
against the build before: 0 neighbors 25.36 ms and 4.26 ms (−5 %), 1: 26.87 and 4.52
(+0.4 %), 2: 27.95 and 4.70 (+4.5 %), 4: 29.96 and 5.04 (+12 %). One neighbor costs this
card nothing and has 2.9 % of the bit rate where two have 3.6 % (the motion change alone,
SPEC §14). **Not measured:** one neighbor with the f_codes and the rounding; the hour with
one neighbor.

### 1.6q The deadline policy sheds effort before pictures (2026-12-03) **[built; measured on an RX 7900 XTX, not on the plant's card]**

Until now a tick that was predicted not to end by its deadline gave whole pictures up, each
a frozen frame on its channel (§1.6o: 54 in an hour at 64 programs; §1.6p: 420). Now such a
tick is first coded without the second motion pass (`k_mvsmooth`), every picture of it, and
gives pictures up only for what that does not cover; what the pass costs is learned from
the ticks (SPEC §12.1, "Reduced effort"). The governor sees reduced effort as a smaller
loss: no step that costs picture for it, the steps that cost nothing when half of the
ticks and more are coded so, no step up meanwhile.

**Measured** on bagel's RX 7900 XTX with `tools/gate/effort_ab.py`: paced runs with the
deadline policy, f030c84 (with the driver's `--budget` added) against the change, the two
taking turns, crowd_run on the card, staggered; counted are the timed ticks, after a
warm-up and before the last sixteen. The card holds about 110 sessions of 1080i in one
allocation and codes them in half a period, so the load is made with time, not with
sessions: `--budget 0.5`, a tick is due half a period after its start (the server's ticks
have 0.85). Per line-up the count was found at which f030c84 gives up a trickle
(`--scan`; for the mix, whose counts go in fours, the budget 0.52 at 68 sessions), and
counts further past it. None of the line-ups is anybody's: the claim is what holds on all
of them.

| Line-up | Build | Runs | Pictures given up a run, median (least to greatest) | Share | Ticks at reduced effort | Late ticks | Pass cost learned |
|---|---|---|---|---|---|---|---|
| 74 × 1080i | f030c84 | 6 | 24 (7 to 38) of 32,264 | 0.08 % | | 0 | |
| | the change | 6 | 0 (0 to 0) | 0 | 27 (20 to 48) of 436 | 0 | 0.045 (0.039 to 0.060) |
| | the change, `--shed-effort 0` | 6 | 25 (13 to 40) | 0.08 % | 0 | 0 (0 to 1) | |
| 76 × 1080i | f030c84 | 3 | 728 (604 to 734) of 33,136 | 2.2 % | | 0 | |
| | the change | 3 | 2 (1 to 3) | 0.01 % | 436 (434 to 436) of 436 | 0 | 0.024 (0.024 to 0.042) |
| 312 × 480i | f030c84 | 6 | 17 (4 to 37) of 136,032 | 0.01 % | | 0 | |
| | the change | 6 | 0 (0 to 11) | 0 | 3 (2 to 4) of 436 | 0 | 0.049 (0.041 to 0.064) |
| 320 × 480i | f030c84 | 3 | 1,462 (1,286 to 1,605) of 139,520 | 1.05 % | | 0 | |
| | the change | 3 | 4 (0 to 12) | 0.00 % | 389 (374 to 431) of 436 | 0 | 0.033 (0.018 to 0.037) |
| 17 × 1080i, 34 × 720p, 17 × 480i, budget 0.52 | f030c84 | 6 | 46 (46 to 49) of 31,926 | 0.15 % | | 0 (0 to 1) | |
| | the change | 6 | 0 (0 to 0) | 0 | 59 (55 to 61) of 626 | 0 | 0.064 (0.058 to 0.084) |
| the same, budget 0.5 | f030c84 | 3 | 291 (274 to 336) | 0.91 % | | 0 (0 to 1) | |
| | the change | 3 | 40 (40 to 52) | 0.13 % | 222 (219 to 230) of 626 | 0 (0 to 1) | 0.065 (0.058 to 0.066) |
| 18 × 1080i, 36 × 720p, 18 × 480i | f030c84 | 3 | 802 (792 to 841) of 33,800 | 2.4 % | | 0 | |
| | the change | 3 | 158 (157 to 164) | 0.47 % | 626 of 626 | 1 (0 to 1) | 0.104 (0.102 to 0.105) |

The streams of the first two sessions of each format, at the counts with six runs, decoded
by ffmpeg and compared with their sources over the timed pictures (a picture given up is
in the stream as the picture before it, as on a TV); the mean of the streams of a run:

| Line-up | Build | PSNR-Y, dB, median (least to greatest run) | Worst stream of any run | SSIM-Y | Mbit/s |
|---|---|---|---|---|---|
| 74 × 1080i | f030c84 | 26.48 (26.06 to 26.78) | 25.26 | 0.7735 (0.7682 to 0.7766) | 15.02 |
| | the change | 27.01 (27.01 to 27.01) | 27.00 | 0.7790 (0.7789 to 0.7791) | 15.05 |
| 312 × 480i | f030c84 | 26.18 (26.10 to 26.31) | 26.01 | 0.8164 (0.8154 to 0.8180) | 4.01 |
| | the change | 26.35 (26.28 to 26.35) | 26.27 | 0.8186 (0.8176 to 0.8186) | 4.01 |
| 17 × 1080i, 34 × 720p, 17 × 480i | f030c84 | 26.79 (26.75 to 26.80) | 25.58 | 0.8059 (0.8055 to 0.8061) | 10.38 |
| | the change | 27.12 (27.12 to 27.12) | 26.33 | 0.8097 (0.8097 to 0.8098) | 10.38 |

- **Frozen frames.** Fewer on every line-up and count. Where f030c84 gives up a trickle
  (0.01 to 0.15 % of the pictures) the change gives up none: 0 in all six runs at
  74 × 1080i and on the mix, 0 in four of six at 312 × 480i (2 and 11 in the others, the
  11 inside f030c84's range of 4 to 37: that line-up alone is not clear of it). Further
  past what fits the pass covers the load to its own cost, 2 for 728 and 4 for 1,462,
  and beyond that only the remainder is given up: 40 for 291 and 158 for 802 on the mix,
  with every tick at reduced effort at the last. The same binary with `--shed-effort 0`
  is f030c84 (25 a run against 24).
- **The price** is small beside what a frozen frame costs. Coded without the pass on every
  picture, crowd_run loses 0.09 dB (1080i, 15 Mbit/s), 0.12 dB (720p, 12 Mbit/s) and
  0.05 dB (480i, 4 Mbit/s) of PSNR-Y and 0.002 to 0.004 of SSIM-Y at the same bit rate
  (one session each, `--smooth 0` against 1). In the runs with streams 0.5 to 11 % of the
  ticks were coded so: a few thousandths of a dB, which the runs do not resolve, and the
  bit rate is the rate control's either way. The pictures given up cost f030c84 0.2 to
  0.95 dB of a run's mean at 74 × 1080i, 0.04 to 0.25 at 312 × 480i and 0.3 to 0.4 on the mix,
  and 1.7 dB on its worst stream (a frozen frame of this clip is at about 15 dB, and the
  pictures predicted from it follow).
- **Late ticks**: none more (one tick of 626 in two runs of three at the heaviest mix, as
  f030c84 has in other mix runs). The cost the policy learns on the one-format line-ups,
  0.02 to 0.06 of a macroblock's other work, is under the kernel's share of the device's
  time (7 %, 6 % and 4 % for 1080i, 720p and 480i: `--profile-kernels`), by the fixed
  part of a tick, as the throughput is. On the mix it reads 0.06 to 0.10: ticks of
  different formats are compared there. A cost learned too high would show as late
  ticks; it is the thing to look at on another card.
- **An earlier set of runs** that also counted the last ticks of a run (in which every
  session of a mix codes its last pictures at once, and some are given up whatever the
  load) read the same: 30 a run against 0 at 74 × 1080i, 763 against 6 at 76, 33 against
  9 and 1,297 against 25 at 312 and 320 × 480i, 855 against 168 on the mix of 72. Two
  mixes of 60 and 64 sessions gave up 5 and 11 against 3 and 3: those were the last
  ticks, not a load.
- **This machine's stalls.** About half of all runs had a tick of 80 to 400 ms and were
  run again (`--disturbed 3`: 71 runs discarded beside the 66 counted, 35 of f030c84's,
  31 of the change's, 5 with `--shed-effort 0`). No other process had the card. The
  kernel was migrating 21,000 pages a second (`pgmigrate_success`: compaction), and pinned
  host memory that is moved stops a process's queues on amdgpu, which would be such a
  stall. **Not shown.** After one, `tb-m2venc --paced` is behind for hundreds of ticks (it
  does not skip periods as the server does), which is why a stalled run says nothing
  about the policy.
- **The golden vectors**: `deadline` alone changed (`generate.sh --check`: the other 24
  files the same, on the reference adapter and on the RX 7900 XTX). Its sixteen ticks past
  the warm-up never fit (25 us of the step clock for 198 or 297 macroblocks), so all
  sixteen are at reduced effort and give up the same 23 pictures as before; the 11 P and
  B pictures coded in them have the search's own vectors, and the three streams are 51
  bytes longer in all. The reference adapter's clock counts steps and a tick at reduced
  effort has as many, and no full tick of the same size is near one, so no cost is
  learned there (`pass_cost` 0 in every `shed_budget` record); the arithmetic of a cost
  is in `tests/shed.rs`.
- **Not measured: the RTX 2000 Ada**, on which the pass is the same 5 % of a free-running
  tick (§1.6p) but nothing else is known to carry over: how a paced tick's time spreads
  there, beside production. In the tree, on nixark, with the card as free as it can be
  made (a run is 20 s of 60 to 380 sessions and takes pictures from whatever else codes
  on the card):

  ```sh
  nix build .#tb-m2venc -o /tmp/effort && N=/tmp/effort/bin/tb-m2venc
  export M2V_MEDIA=~/totalblonder-spike/media
  T="python3 -I tools/gate/effort_ab.py --device cuda --budget 0.85 --disturbed 0"
  # 1. the count at which the policy as it was gives up 0.05 to 1 % of the pictures
  $T --lineup hd --scan 54,56,58,60,62,64 pictures=$N,--shed-effort,0
  $T --lineup sd --scan 300,320,340,360,380 pictures=$N,--shed-effort,0
  $T --lineup mix --warmup 300 --scan 64,72,80,88 pictures=$N,--shed-effort,0
  # 2. at each count found, six rounds, the streams compared (ffmpeg on the PATH)
  $T --lineup hd --sessions HD --rounds 6 --quality /tmp/effort-q pictures=$N,--shed-effort,0 effort=$N
  $T --lineup sd --sessions SD --rounds 6 --quality /tmp/effort-q pictures=$N,--shed-effort,0 effort=$N
  $T --lineup mix --warmup 300 --sessions MIX --rounds 6 --quality /tmp/effort-q pictures=$N,--shed-effort,0 effort=$N
  ```

  It **confirms** the change if on all three line-ups `effort` gives up fewer pictures than
  `pictures` (medians, and the ranges apart where `pictures` gives up 0.1 % and more), with
  ticks at reduced effort counted, no more late ticks, and a `pass cost` between 0.02 and
  0.10. It **refutes** it if `effort` has more late ticks than `pictures` (the policy then
  counts on more than dropping the pass gives that card: the learned cost is too high), or
  gives up as many pictures with its ticks at reduced effort (the pass costs a paced tick
  nothing there: `pass cost` near 0, and then nothing is lost either). Then the hour
  (`tools/scale/gate.sh`, which now prints `video_ticks_reduced_total` and
  `encoder_reduced_total`): `encoder_shed_total` against an hour of f030c84, which is not
  measured either (§1.6p's 420 was with two neighbors).
- **Not built:** further steps of effort (SPEC §12.1 lists them with what each could save);
  a setting for the effort step in the server's configuration (`EncoderOptions::shed_effort`
  is on; `tb-m2venc --shed-effort 0` turns it off); the learned cost as a metric.

**On the RTX 2000 Ada (2026-12-03, production stopped, the card to the encoder alone;
`tools/gate/effort_ab.py --device cuda --budget 0.85`, 20 s a run, crowd_run on the card):**
the policy that gives up pictures only (`--shed-effort 0`, 3 runs) against effort first
(5 runs), median (least to greatest) of pictures given up in a run:

| Line-up | Pictures only | Effort first | Ticks at reduced effort, of | Pass cost learned |
|---|---|---|---|---|
| 66 × 1080i | 100 (54–145) | 0 (0–0) | 476 of 486 | 0.11 |
| 68 × 1080i | 1,299 (1,271–1,378) | 0 (0–0) | 486 of 486 | 0.13 |
| 372 × 480i | 139 (39–823) | 0 (0–279) | 255 of 486 | 0.06 |
| 376 × 480i | 943 (739–1,663) | 0 (0–310) | 483 of 486 | 0.10 |
| mix of 92 | 328 (277–372) | 0 (0–0) | 164 of 886 | 0.09 |
| mix of 96 | 1,284 (1,256–1,288) | 1 (0–6) | 788 of 886 | 0.13 |

Late ticks 0 in the median of every row on both (at most 4 and 5 in a run). The pass costs
this card more of a tick than the RX 7900 XTX (0.06 to 0.13 of a macroblock's other work
against 0.02 to 0.10), so it covers more: two sessions of 1080i, four of a mix. Without the
policy's deadline in the way the old policy holds 64 × 1080i (a tick of 24.4 ms of 28.4),
364 × 480i and a mix of 88 with nothing given up. The two policies' runs were not
interleaved (the old one's were made after). **Not measured here:** the streams' quality
(the cost of a picture without the pass is the same on any card: 0.05 to 0.12 dB); the
server at 64 programs with it.

**The hour at 64 programs with it (`runs/r12`, 2026-12-03, §1.6m's line-up, every carrier to
the modulator, one neighbor in the second pass):**

- **Gate** (after 120 s, over 3,460 s): ten of thirteen counters did not move.
  `encoder_shed_total` 96, `video_ticks_late_total` 62, `source_switches_total` 2: **fails**.
  187 ticks at reduced effort in that time (of 207,000; 309 in the first 120 s) and 8,144
  pictures coded in them.
- **The governor** made two decisions, at 12 s and at 5 min 13 s, six steps each, all of
  steps that cost nothing: 12 programs stepped where §1.6o's hour had 23 and §1.6p's 18. So
  36 of the 48 programs in HD stay as configured, for about what §1.6o lost (54 pictures, 53
  late ticks). The second decision is inside the gate's time, and one of its steps was
  followed by the program's source at the slate for 3.5 s (the two switches; §1.6m "A step
  and the slate", not looked into).
- **RF**: 57, 63, 69, 79, 85, 195, 201 and 213 MHz, 1,500 s each from 90 s in: no PCR gap
  and no continuity error.
- **The box's "Timestamp Error Count"** rose by one on carriers 4, 5, 6, 7 and 10 between
  the readings of 15:55:28 and 15:59:56 (the run began at 15:54:11, the table's write was at
  15:54:54). None of the five had a step. The tuner was on carrier 5 from 15:55:41 for 25
  minutes and saw no gap, so that carrier's count is of before then: counts of the write
  read late by the supervisor is the likely account, **not shown**.
- The mean tick 10.3 ms, all 64 decoders on the card, the slots cleared and production back.

### 1.6r One reload where two were needed (2026-12-03) **[built; measured offline on bagel, not on the plant]**

SPEC §13.4 "A reload in several steps", GUIDE §15. A reload that cannot go on air at once is
a sequence the server owns (`reload::Flight`): steps, each a whole configuration, and waits
that end on the state they wait for. The operator reloads once; `--reload` follows it to
its end.

**The waits (the "reload again in a few seconds" refusals are gone).** Offline on bagel (RX
7900 XTX, `TB_RELOAD_TEST_GPU=hip`, `tests/reload.rs`, 2026-12-03):

- A track taken off and added again 0.5 s later (`a_wider_track_waits_for_the_statmux`):
  `applied`, `applied`, `started`, then `applied` 5 s after the reload that took the track
  off. PID 0x45 is silent for 3.79 s on air (from 6.35 s to 10.14 s of the stream: the guard
  counts from the reload, and the old track's last frames leave the mux a delay later, as
  with two reloads before). `tb-ts-verify` nothing at S1 to S3.
- A program added at a number taken off 1 s before
  (`programs_join_and_leave_running_carriers`): `applied`, `started`, `applied`; the
  program's PIDs silent for more than 4 s, the PAT lists it at the end.
- A carrier added again 0.1 s after it was taken off (`carriers_join_and_leave`):
  `applied`, `started` (it waits for the old stream's end, then for its program's PIDs),
  `applied`; the same file again is `unchanged`.
- A program replaced by another service at its number in one file, and a second reload
  mid-flight (`a_reload_in_steps_is_the_server_s`, new): the plan names two steps; the reload
  is `started` with step 1 of 2 applied, then `applied`, one generation per step; PID 0x41
  silent for more than 4 s, then the new program; carrier 2 byte-identical to a run without
  the reload, program a's PES identical. A refused reload 1 s into the flight changes
  nothing: the stream is byte-identical to the run without it. An accepted one takes the
  flight's place and is planned from the plan without the old program: what airs is its
  file's.

**A program's identity on air** (channel number, `source_id`, `service_type`) is the
tables' alone. Offline on bagel (`a_channel_s_identity_changes_in_the_tables_alone`, new):
all three changed in one reload, `applied` in one step. Against a run without the reload
only the PSIP's PIDs and the program's video differ; the video has the same access units at
the same times (the program is on its slate, which shows the number), `tb-m2v-verify`
clean; the PAT, both PMTs, the other program and the audio are the same packet for packet;
carrier 2 byte-identical; the CVCT's version steps by one, and its last section names
21.5, source_id 500 and service type 0x07 for the program and the old values for the
other; `tb-ts-verify` nothing at S1 to S3. Not run: a program with a live input (its
picture is not the slate), and a TV.

**A program that passes its input** changes its video and its tracks in one reload of three
steps. Offline on bagel with synthetic inputs (`a_passing_program_changes_in_one_reload`,
new; synthetic inputs have no gates, so nothing passes: the sequence and what is around it
are tested, not a passing stream): the ceiling lowered and a track added with passthrough
on. The plan names the three steps; `started` with step 1 of 3 applied, step 2 waiting for
the hub and for the tracks to leave their old syncframes; `applied` at generation 4.
Program a's PES, its PMT and the PAT identical to a run without the reload, carrier 2 packet
for packet; carrier 1 nothing at S1 to S3; the program's video clean for `tb-m2v-verify`
and ffmpeg, no hole in its pictures over 70 ms; the new track on air. **Not run: a stream
that passes** (real time, a compliant input) through the three steps.

**A running carrier made anew** in one reload of two steps
(`a_carrier_is_made_anew_in_one_reload`, new; offline on bagel, with and without the
statmux). Carrier 2's `destination` and `tsid` changed at 2.0 s of a 12 s run: the plan
names the two steps; `started`, then `applied`. The old stream ends at 3.58 s (its
program's video to its end code, its last PAT with no program), the new one starts at 7.0 s
(the guard: 5 s from the reload) with the new tsid in its PAT and its program from a
sequence header; the program's video packets end at 3.06 s and begin again at 7.15 s (4.1 s
off the air); both streams nothing at S1 to S3; carrier 1 byte-identical to a run
without the reload. `pcr_interval_ms` 30 to 20 with the statmux: both carriers leave, no
carrier runs, both come back; the longest PCR interval on a video PID is 29.8 ms in the
streams before and 19.9 ms in the streams after; all four streams nothing at S1 to S3.
The offline runner keeps the stream before as `carrier-N-before-K.ts`. Not run: in real
time (the socket closed and bound again, the pacer), a change of the interface, the carrier
rate, the null floor; the modulator.

The whole file, run twice on bagel (HIP). With the waits alone: 16 tests, 15 passed and 1
failed at an assertion of the test itself (it asked for 4 s of silence on the PID; 3.79 s
is what the guard gives, above); corrected, it passes. With everything of this section: 19
tests, 18 passed and 1 failed: the storm of `reloads_change_only_what_they_name` used a
channel number as its refused change, which is now applied; with `[output] delay_ms` in
its place it passes (run again with the carrier test: 2 passed). The crate's 255 unit tests
pass.

**In real time on bagel** (HIP, two carriers to UDP on the loopback, the statmux on, the
control API; one run, 2026-12-03). One file changed four things: carrier 2's `destination`
and `tsid`, program b replaced by another service at its number, program a's channel
number. `--reload --dry-run` printed the two steps and exited 0. `--reload` printed
`reload started (generation 2)` with step 1 applied and what step 2 waited for (the two
guard times, the old carrier's end, the hub), then step 2 as it was applied, then `reload
applied (generation 3)`, and exited 0 after 5.2 s. A listener on the new address had its
first datagram 5.0 s after the reload; `/healthz` said `ok`; the same file again was
`unchanged`. The server's own self-check reported nothing at S1 to S3, and 16 notes at S4
(`SECT-VERSION-NOOP`: the EITs of the program that stayed took a new version with the
same content at each step). That is the membership change's, not new: offline, a program
taken off alone gives 8 of them and a channel number changed alone gives none
(`tb-ts-verify` on both files).

**Not run:** a second reload mid-flight, a failed step and SIGHUP in real time; a stream
that passes its input; a carrier's interface, the carrier rate and the null floor; a
modulator (report or apply mode) beside a carrier made anew; a TV; NVIDIA; the plant.

### 1.6s A reload is not held to what the plant started with (2026-12-03) **[built; measured on an RX 7900 XTX, and on the plant's card on 2026-12-04 (below)]**

A reload could switch a program's format or codec and add programs only "within what the
hub was built for at start" (`reload::Limits`); past that it was refused, and the plant
had to be started again, which takes every carrier off the air for seconds. The limits
are being taken away one by one (SPEC §13.4). Everything below was run on bagel (RX 7900
XTX, HIP), beside other builds and GPU tests on the same machine. **Nothing of it was run
on the plant's card** (nixark, RTX 2000 Ada).

**The hub's tick.** It was the shortest frame period of the formats at start, so a plant
without a 59.94 Hz program could not take a 720p program. It is now 1001/60000 s for
every line-up, and the hub works only at the ticks of its stride (the shortest frame
period coded now) and at those a program is due at (SPEC §13.4, "The hub's tick").

| Check | Result |
|---|---|
| A plant that does not use it is not changed | Offline, the build before and this one, same plant: two 1080i and three 480i programs (two carriers, the statmux on, 8 s), and two 1080i, two 720p and two 480i: all four carriers byte for byte the same |
| A 720p program added to a plant of 480i and 1080i programs (`tests/reload.rs` `a_720p_program_joins_a_plant_that_had_none`) | Applied. The new program: 1280×720 at 59.94 Hz from a sequence header, its pictures 1/59.94 s apart, `tb-m2v-verify` and `ffmpeg -xerror` clean. The other carrier byte for byte that of a run without the reload; on its own carrier the 480i and the 1080i program's elementary streams and time stamps the same; `tb-ts-verify` nothing at S1 to S3 |
| A 480i program switched to 720p (`reloads_change_only_what_they_name`; it asserted the refusal until now) | Applied. Only the program's video PID and the null packets differ from a run without the reload; `tb-m2v-verify` clean over both sequences; no gap of 70 ms between its pictures |
| The server's tests on the card (`TB_RELOAD_TEST_GPU=hip`, `TB_FILM_TEST_GPU=hip`, ignored ones included) | 276 of 278 passed, one of them (`verify_dir`) without running for lack of its directory (`TB_H264_VERIFY_DIR`); the two that failed need the modulator's firmware files (`EQAM_WORK`) |

*What it costs a plant of 29.97 Hz programs* (sixteen 1080i and sixteen 480i programs at
the slate, the carriers over UDP to the host, 60 s from 20 s in, three runs of each build
in turn): the hub ran 1,798 or 1,799 ticks in the 60 s with both builds (it does not wake
at the ticks between); the ticks' work was 157, 161 and 169 ms a second with the build
before and 167, 162 and 157 ms with this one; the hub's thread used 40.8, 40.5 and 40.8 ms
of CPU a second before and 40.7, 39.8 and 41.2 ms now. Ticks that ended late: 0, 7 and 14
before, 14, 2 and 2 now, on a machine that was building and running other GPU tests
between and during the runs: no difference can be read from them.

*And a plant with 59.94 Hz programs* (eight 1080i, sixteen 720p and eight 480i programs,
measured the same way; its ticks were 1/59.94 s before too): 3,596 or 3,597 ticks in the
60 s with both builds; the ticks' work 238, 238 and 251 ms a second before, 243, 272 and
238 ms now; the hub's thread 62.3, 60.3 and 63.2 ms of CPU a second before, 62.0, 65.3 and
61.7 ms now; late ticks 4, 4 and 61 before, 15, 20 and 7 now (the same machine, as busy).

*Not measured:* a plant after a 59.94 Hz program has joined it, whose 29.97 Hz programs
are all due at the even ticks (SPEC §13.4, "Not done"); anything on the RTX 2000 Ada.

**The MPEG-2 programs' extents.** The hub had a number of extents set at start
(`[tuning.gpu] max_extents`: by default twice what the programs at start needed, and
four), because each had pinned host memory set aside for it; a reload whose MPEG-2
programs needed as many or more was refused. There is no such number now. The host
arena is address space until it is used; an extent's host slab is page-locked when the
extent is made and given back with it; on a card there may be as many extents as 64 GiB
hold, and the card's memory is what bounds those mapped (SPEC §13.4, "No number of
extents is set"). `max_extents` is gone from the configuration.

| Check | Result |
|---|---|
| MPEG-2 programs past the extents of the start (`tests/reload.rs` `programs_join_past_the_extents_of_the_start`) | A plant of three 480i programs in extents of 64 MiB (two in use; it had eight) takes two carriers with five 1080i and four 720p programs by reload: nine extents. Applied; every new program on air in its format from a sequence header, `tb-m2v-verify` clean; `tb-ts-verify` nothing at S1 to S3; the two carriers that were there byte for byte those of a run without the reload |
| The host arena locked by range, on the card (`tb-device-gpu` `tests/plumbing.rs` `hip::a_lazy_host_arena_is_locked_by_range`) | Copies to the card and back right from the head, from a locked range and from a range that is not locked. A host arena of 1 GiB adds nothing to the process until a range is used. A range of 32 MiB locked, written and given back twenty times: 381 MiB in the process while locked, 348 to 361 MiB after (the runtime's own share moves by megabytes), no growth over the rounds, zeros read after. A copy across the end of a locked range is refused by HIP (status 1): no buffer of the hub crosses one |
| A slab is a holding of its extent (`memory::tests::a_slab_is_locked_with_its_extent_and_given_back_with_it`, reference device) | Locked once when the extent is made, held while it is mapped, given back once with the word whether the lock was taken; a refused lock is used all the same |
| The bindings against the vendors' headers (`kernels/cuda-api`, `kernels/hip-api`) | `cuMemHostRegister_v2`, `cuMemHostUnregister`, `hipHostRegister`, `hipHostUnregister` compile against `cuda.h` and `hip_runtime_api.h` as declared |
| The encoder's golden vectors (`crates/tb-golden/vectors/generate.sh --check`) | 26 files, no difference |
| The server's tests on the card (`TB_RELOAD_TEST_GPU=hip`, `TB_FILM_TEST_GPU=hip`, ignored ones included); the card's own (`tb-device-gpu` `plumbing`, `hip::`) | 278 of 280 passed (`verify_dir` without running; the two that failed need `EQAM_WORK`); 14 of 14 |
| The ticks with the host arena locked by range, against the arena pinned whole (the commit before against this one; programs at the slate, 60 s from 20 s in, one run each) | Sixteen 1080i and sixteen 480i programs: the ticks' work 83.2 ms a second pinned whole, 82.8 ms locked by range; the hub's thread 28.0 and 30.0 ms of CPU a second. Eight 1080i, sixteen 720p and eight 480i: 137.4 and 141.9 ms; 44.8 and 47.5 ms. (These runs had the card to themselves more than those of the tick above, whose times are twice these with both builds: only the runs of one row compare) |

*Not run (2026-12-03; run on nixark since, "On the plant's card" below):* anything on NVIDIA. `cuMemHostRegister` was never called by this code on a
card: what a lock of a slab (24.8 MiB) takes there, and beside the encoder, is not known.
A lock the runtime refuses leaves the slab in use without it (said once in the log), and
what the copies from such a slab cost on CUDA is not measured either.

**The H.264 programs' pictures.** The arenas held one picture for each H.264 program of
the start and `[tuning.gpu] spare_sessions` more (1), each of the plant's largest format
then; a reload that made more programs H.264, or one with a larger picture, was refused.
Now a program holds a picture slot (room for the largest format) from when it becomes
H.264 until its H.264 encoder has gone; who holds which slot is kept by
`tb_pool::extents::Pool`; a slot's host memory is locked by the memory thread when it is
taken and given back 30 s after nobody holds it; where pictures are converted on the
card, a group of 86 slots has one extent of the encoder's, given back the same way
(`pictures`, SPEC §13.4 "The H.264 programs' pictures"). `spare_sessions` is gone from
the configuration, and `reload::Limits` holds only the extent's size.

| Check | Result |
|---|---|
| H.264 programs past the pictures of the start (`tests/reload.rs` `h264_programs_join_past_the_pictures_of_the_start`) | A plant of three MPEG-2 programs of 480 lines (it had one spare picture of 480 lines): one program made H.264 and a carrier added with H.264 programs of 1080i, 720p and 480i. Applied. The switched program is MPEG-2 to its end code, then H.264; the new programs are H.264 in their formats; all pass the cable verifier (`tb_h264`) with their time stamps and `ffmpeg -xerror`; `tb-ts-verify` nothing at S1 to S3 on the three carriers; the other carrier byte for byte that of a run without the reload, and the unchanged program's elementary streams the same. Taken back and made again with another carrier (three reloads in one run): applied each time, clean, the other carrier again byte for byte |
| A slot is a holding (`pictures::tests`, reference device) | One holder a slot and one slot a holder; given back once, by its holder; the slots apart and inside the store; every slot held is an answer, not a wait. With a memory thread: a slot is not handed out before its lock is answered; a group takes an extent with its first slot and the picture on the card lies in it; each lock taken is given back once, as held, and the extent with the group |
| The memory thread locks on request (`memory::tests::a_range_is_locked_on_request_and_its_answer_taken_once`) | An answer is taken once, by who asked; a refused lock is said in the answer; an extent's answer that comes while a lock's is waited for is taken by the next poll |
| An extent taken for the caller is given back (`tb-m2v-encoder` `tick_model` `a_reserved_extent_is_nobody_s`) | Once, by its range; only a reserved extent; sessions take what came back |
| An H.264 program made by reload shows its input (`an_h264_program_made_by_reload_shows_its_input`; synthetic inputs: pictures in host memory, converted on the card into the slot's picture in its group's extent, downloaded into the slot) | A program fed by an input switched from MPEG-2 to H.264, once with each of two inputs: applied; the H.264 part passes the cable verifier; 37 of 128 pictures and 7 of 11 IDR pictures differ between the inputs (one moving gradient in two tints); the program on the other input and the other carrier unchanged. The same plant and reload run with the build before the slots (c82b9f7) and with this one: both carriers byte for byte the same (43.9 MB each) |
| Real time, by `--reload` (three MPEG-2 programs of 480 lines in extents of 64 MiB, the statmux on, the carriers over UDP; at 10 s one program made H.264 and three carriers added with H.264 programs of 1080i, 720p and 480i, five 1080i and four 720p MPEG-2 programs; at 25 s all taken back; at 40 s made again with other carriers) | Applied each time. An MPEG-2 program waited a second for its extent once ("tried again in a second"), and in a smaller run the switch to H.264 waited a second for its group's extent. The ticks at a reload's arrival were long (165, 418 and 189 ms of the encoder's wait, the hub once 24 frame periods behind); on a smaller reload that the build before accepts too (one program to H.264, three 1080i programs added) both builds had ticks of 30 to 105 ms there. The server's self-check: only `SECT-VERSION-NOOP` at S4 (an EIT section's version stepped with the same content when a carrier is added with several programs), which the build before shows as well |
| The server's tests on the card, ignored ones included | 284 of 286 passed (`verify_dir` without running; the two that failed need `EQAM_WORK`) |
| The proofs (`proofs/x86_64-unknown-linux-gnu/variant-verus/check`) and the golden vectors | The check builds; no verified crate was changed (`tb-pool`, `tb-statmux`, `tb-m2v-rate`, `tb-mux`). 26 files, no difference |

*Not run (2026-12-03; the reload tests ran on nixark since, below):* anything on NVIDIA; a slot's picture on the card converted from a decoder's
region or surface (the tests' live pictures are synthetic: host memory, uploaded and
converted on the card); H.264 programs in numbers that fill a group (86) or the store;
a long real-time run. *Not explained:* the long ticks at a large reload's arrival above
(nine MPEG-2 sessions of 1080i and 720p and seven extents asked for within seconds, on a
machine that other work shared, without real-time scheduling): whether the extents made
beside the encoder, the locks of their slabs or the machine made them was not separated.

**On the plant's card (nixark, RTX 2000 Ada, CUDA; 2026-12-04).** What is above was built
on the AMD card. Run on nixark with the production server stopped for each run:

| Check | Result |
|---|---|
| The card's own tests (`tb-device-gpu` `plumbing`, `cuda::`) | 14 of 14 at the commits of 2026-12-03, 15 of 15 with the test added here. `cuMemHostRegister` is called and succeeds: a range of 32 MiB locked, written and given back twenty times is exactly in the process while locked (137,760 KiB against 104,992 to 104,996 KiB after), reads as zeros after, and nothing grows; a second lock of a locked range is refused with 712 (`CUDA_ERROR_HOST_MEMORY_ALREADY_REGISTERED`) |
| The server's reload tests with `TB_RELOAD_TEST_GPU=cuda` (ignored ones only) | 23 of 23 at 528dc0d (410 s). With this section's commits on 2017b4c: 24 run, 23 passed (417 s); the one is `a_program_added_steps_no_version_of_an_unchanged_table`, which fails by design until its finding is fixed |
| The worker's NVDEC tests (`tb-avworker` `gpu`, `--ignored nvdec`, `TB_GPU_CLIP`) and the film test (`TB_FILM_TEST_GPU=cuda`), same tree | 6 of 6; 1 of 1 |
| A host range used without its lock (`cuda::copies_by_how_their_host_range_is_locked`: 4 MiB to the card and back, median of 40) | In a locked range the submit returns in 0.010 ms and the copy is done in 0.651 ms. In a range that is not locked the submit itself takes 1.087 ms (the runtime copies in the call) and the copy is done in 1.216 ms. So a slab whose lock was refused costs the tick thread about a quarter of a millisecond for each megabyte it moves, and the copy takes twice as long. A copy across the end of one lock into the next is refused (status 1), as on HIP (there: 0.003 ms and 0.322 ms locked, 0.319 ms and 0.331 ms not locked) |
| A plant that starts with H.264 programs | **Did not start** until this commit where pictures are converted on the card: the picture slots' group asked for an extent before any was mapped ("no picture memory"). Found here by the first run that started with H.264 programs on a card with the converter; fixed (the group's extent is made before the first tick), `pictures::tests` |

**A large reload and the running programs' ticks (nixark, 2026-12-04).** The run of
2026-12-03 on bagel had ticks of 165, 418 and 189 ms when sixteen programs joined. On
nixark, production stopped, real-time scheduling, the carriers to files: a plant of 48
programs at the slate (twelve carriers of 1080i, 720p, 480i, 480i; ticks of 4.0 ms), and
a reload that adds four carriers with sixteen programs (two H.264 1080i, one H.264 720p,
five MPEG-2 1080i, five 720p, three 480i). Late ticks clustered at the reload. The
causes, each measured by itself:

| Cause | Measured | Now |
|---|---|---|
| An H.264 encoder's worker was started on the tick thread (the sandbox: namespaces, mounts, the exec) | 8 to 28 ms for each H.264 program that joined, between two ticks: the next tick woke 11 ms late | Started on a thread of the pool's (`tb-encoder-client`, `Spawner`): 0.1 ms on the tick thread. One thread for the pool's life: a sandboxed child is killed when the thread that made it ends |
| The worker of an H.264 encoder that goes was reaped on the tick thread | A tick woke 31 ms late when a reload took an H.264 program off | Killed at once, reaped on a thread of its own |
| An extent's slab was locked with small pages the runtime had to bring in (`cuMemHostRegister` of 25 MiB) | 7.6 to 14 ms in the call, and the hub's plans wait for it: beside sixteen 1080i sessions paced (`tb-m2venc --driver-churn 1:200 --lock-churn 26`, ticks of 10.0 ms, 10.7 ms at most) a tick took up to 20.2 ms, 33 of 572 over 14 ms | The slab is whole huge pages, and its pages are there before the lock (`MADV_HUGEPAGE`, `MADV_POPULATE_WRITE`, on the memory thread, outside the driver): 0.8 ms in the call (2.3 ms at most), a tick 12.8 ms at most, none over 14 ms. **On CUDA only** (`Runtime::HOST_HUGE`): the same run on bagel (RX 7900 XTX, HIP; ticks of 5.9 ms, 8 to 12 ms at most) had 58 and 80 of 572 ticks over 14 ms with the lock of small pages, 34 and 69 with the pages brought in first as small pages, and 571 and 572 with huge pages (median tick 28 to 32 ms). On HIP the pages are brought in first, as small pages. A lock every 200 ms is not what the server does (one for each extent made); on HIP it is not harmless either way |
| An extent's allocation (`cuMemAlloc` of 256 MiB and its clear) beside a tick | 3.7 ms in the call; a tick up to 16.4 ms, 17 of 572 over 14 ms (64 MiB: 1.5 ms, 13.7 ms at most). Without the clear 2.1 ms and the same ticks: it is the allocation | The memory thread makes each call of the driver between two ticks: the hub says when a tick has ended and when the next one wakes (`Memory::quiet`), and a call waits for such a time that holds it (`memory::CardMemory::window`; 400 ms at most, then it is made all the same) |

After these, the same reloads:

| Run (nixark, 40 s, the reload, 60 s) | Late ticks from the reload on | The programs that were there |
|---|---|---|
| 32 programs at the slate, sixteen added | 1 of 3,600 (22 s after the last program had joined, nothing of the reload near it); before the fixes 2 at the reload, one with an extent's lock (16.2 ms) | not counted |
| 48 programs at the slate, sixteen taken off (the extents given back 40 s later) | 0 | not counted |
| 12 programs fed by inputs (six looping files, decoded on the card), sixteen programs without inputs added | 0 of 3,605; again with the tree as committed: 0 | 27,000 pictures coded, none given up, none repeated, none at reduced effort, none decoded late; `tb-ts-verify` nothing at any of S1 to S3 on their three carriers (one S4 on one; in the run of the committed tree nothing at S4 either); the same plant run without the reload: the same counts. (A first run of this had 2 late ticks, one 5.7 s after the reload with nothing of the reload near it, and 4 pictures given up) |
| 12 programs fed by inputs, sixteen programs **with inputs of their own** added | **45** of 3,613: **not fixed** (31 after §1.6v) | 195 pictures given up, 330 repeated, 75 at reduced effort; `tb-ts-verify` 11 to 25 at S1 on their carriers |

**Not fixed here: a reload that adds programs with inputs** (traced in §1.6v: the copy
below is one cause and is gone; the other is the workers' contexts on the card). Each input's decoder worker is a
process the server makes from itself (`tb-sandbox/src/spawn.rs`, `clone3` without
`CLONE_VM`: the system copies the server's page tables and write-protects its memory, and
every thread of the server then takes a page fault at its first write to each page).
What was measured in that run and in one with the sixteen inputs started 400 ms apart
(tried, 35 late ticks instead of 45, not kept): a tick's page faults are 0 in the steady
state (median of 2,097 sampled ticks) and over 100 in 23 of the 47 ticks sampled in the
eight seconds of the starts, 18 of them within 0.1 s after a worker's start; 21 of the 35
late ticks are within 30 ms before to 80 ms after a decoder thread's start, the others
near a worker's first picture; the tick thread stood still for up to 13 ms in a part of
its loop that runs no code of the reload; and the encoder's plans waited up to 46 ms
while the card made sixteen decoders at once. **The cause is inferred from these, not
shown by a trace** (nixark has no `perf` or `bpftrace`). The three H.264 encoder workers
of the runs above are made the same way and cost no tick there (three starts, and a
plant at the slate takes no page faults in a tick). What would end it: the workers made
by a small process started before the server has its memory (it sends back the
descriptors), or `CLONE_VM` with the child's set-up moved behind an `execve`; both change
`tb-sandbox` and who reaps a worker, and neither is begun. A plant of 32 and of 48
programs fed by these six files (1080p, 1080i, 720p60, 10-bit HEVC) did not run without
late ticks on this card at all (the converter and the decoders: not the reload), so the
proof above is at 12.

*HIP on bagel with this tree (2026-12-04):* the server's tests, all ignored ones
included (`TB_RELOAD_TEST_GPU=hip TB_FILM_TEST_GPU=hip`): 309 run, 306 passed. The three:
`table_patch` twice (they want `EQAM_WORK`, the firmware's files) and the reload test that
fails by design (`a_program_added_steps_no_version_of_an_unchanged_table`). In a run of
the same list before the last change `reload_beside`
`a_reload_in_steps_carries_what_is_beside` failed as well (real time; PCR accuracy in the
server's own check with the other tests beside it), and passed alone. `tb-device-gpu`,
`tb-encoder-client`, `tb-encworker`, `tb-m2venc`: all `hip::` and reference tests but one
pass. **A finding, not of this work:** `plumbing`
`hip::timing_events_report_device_time` fails on bagel four times of four, and with this
tree's changes to the crate taken out as well: the device time of a plan reads 260 ms
where the host saw 2.5 ms from submit to finish. Not looked into.

**Production on nixark** was stopped for each run and started after it: 35 times between
01:51 and 03:48 UTC on 2026-12-04, 25 to 488 s each (the test lists 415 s and 488 s, the
runs of a reload about 110 s each), about 75 minutes in all. **Once it did not come back by itself**: at 02:49:27
its start failed five times ("/var/lib/totalblonder/state.json: No space left on device")
because the carriers these runs captured had filled the disk (17 GB of 246 GB had been
free), and systemd gave up. The captures were deleted and the service started at
02:49:49, 22 s later; the runs now delete their captures and do not start under 12 GB
free.

**The stagger after a 59.94 Hz program joins (nixark, 2026-12-04): measured, not
built.** 64 programs of 29.97 Hz (31 at 1080i, 33 at 480i, at the slate, sixteen
carriers, two of them to files) and one 720p program, which either joins by reload at
40 s or is there from the start; 60 s from then; three runs of each (`tb-ts-verify` on
the two captured carriers of every run: nothing at S1 to S3).

| | Joined by reload (the 64 all at the even ticks) | Started together (in turn) |
|---|---|---|
| A tick, mean | 6.5 ms (the even ticks 12.9 ms) | 6.2 ms |
| Late ticks in the 60 s | 1, 6, 5 | 4, 3, 1 |
| Pictures of the 64 given up, of 115,200 | 20, 165, 91 | 49, 31, 0 |
| Pictures repeated | 20, 246, 119 | 49, 31, 0 |
| Pictures at reduced effort | 96, 224, 112 | 217, 95, 0 |

Before the join the 64 programs alone (one tick in two, 10.5 ms of 33.4 ms) lost
nothing in 40 s in any run. The joined plant's late ticks came 24 s and 54 s after the
join. So the uneven load costs something on this card at this size: a few more late
ticks and pictures given up, in runs that differ among themselves as much. It is not
"nothing", and SPEC §13.4 says what a move of a grid that a decoder does not see would
take (a picture of three fields); that is not begun.

**Picture regions (NVIDIA): built since, §1.6u.** What follows was written before, when
nothing of it was built: what was established by reading, each point of which §1.6u
answers:

- The worker's protocol can carry a new region already: every device pool's grant names
  the region's handle and length (`tb-decoder-proto/src/wire.rs`, `PoolMemory::Cuda`),
  and the worker opens the region anew when a grant's handle differs
  (`tb-avworker/src/main.rs`, `place_in_region`). But it holds one open region for all
  its streams, and a pool keeps only its offset (`DeviceMem::Region { base }`): the
  other streams' pools would write through the new region at their old offsets. They
  have to be retired with it.
- The client has no way to give a living decoder another region
  (`tb-decoder-client/src/lib.rs`, `Decoder::new` sets `region` once; ranges, holds and
  `worker_gone` all go to that one), and a frame's place (`frames.rs`,
  `Place::Region { offset, len }`) does not say which region: the hub finds the share by
  the decoder's index (`surface.rs`, `Shares::share_of`), so a picture of the old region
  shown while the new one is in use needs the region in its name.
- The export is a driver allocation on the hub's thread (`tb-device-gpu/src/lib.rs`,
  `share_export`: `mem_alloc`, a clear, `ipc_export`; "made when the adapter is set up,
  not in a tick"). On air it belongs on the memory thread (`ExtentMaker` has no export),
  between ticks as an extent's allocation is now, and a region no picture is held in has
  to be released (`Shares` never releases one).
- The number of regions is the number of decoders at start (`runtime.rs`,
  `decoders_at_start`; `inputs.rs`, `free_regions`): an input a reload adds past it gets
  an index past them and its pictures through host memory.
- The ledger grants one size for all, once (`tb-pool/src/ledger.rs`, `start`), and what
  is let on later gets the decoder's promise and no region. A region on air is a holding
  with a holder (CLAUDE.md, rules 5 and 13): a table of regions kept by the hub would be
  the ledger outside the verified crate. The contract has to be written blind from
  SPEC, and SPEC does not yet say what the plant's rule is when an input asks for a
  larger region than the card has room for (rule 22).

What is written below was the state on 2026-12-03 and still holds.

**Picture regions (NVIDIA): not done.** An input decoded on an NVIDIA card has a region of
device memory that the server exports to its decoder worker when the hub starts, one size
for all, and an input whose pictures outgrow it gets the pictures that find no slot
through host memory until the server is started again (SPEC §13.4, "Decoders"). This
stays as it was. What stops it here: the path exists only where the device exports
(`surface.rs`, `SurfaceDevice::export`: CUDA; HIP answers 801 and the hub maps the
workers' own surfaces, where an input's format may change freely), so none of it runs on
bagel; a region belongs to its decoder for the decoder's whole life in the client
(`tb-decoder-client/src/lib.rs`, `DeviceRegion` and `Decoder::new`), so a new region
means a new decoder, made before the old one is broken, at a key frame, or a change of
the worker's protocol; and the ledger's `start` grants one region size for all under a
Verus contract (`tb-pool/src/ledger.rs`, `Decoders::start`).

### 1.6t Reloads beside the signal path (2026-12-03) **[built; measured on bagel, not on the plant]**

SPEC §13.4 (class *beside*, and *modulator*); GUIDE §15. Settings that carry none of a
carrier's bits needed a restart, which takes every carrier off the air for seconds. They
now change by a reload: telemetry, the control API, the state file, the modulator
supervisor's settings. Each part is made anew while the old one serves and then replaces it
whole (`reload/beside.rs`, `beside.rs`). The tests below start the server's own binary in
real time and reload it with `totalblonder --reload`; the four together took 611 s
on bagel, one after the other (their waits for the card among them). The offline reload
suite (`tests/reload.rs`, 15 tests, HIP on bagel, one after the other in 664 s) passes with
this tree, as do the crate's 257 unit tests.

- **Telemetry** (`[telemetry]`, `[tuning.telemetry]`). The layer of the process's one
  subscriber reads its sink and level through one lock-free load (`arc_swap`); a reload
  builds new exporters, swaps, and leaves the old ones to a thread that flushes and stops
  them.
  - **The cost of the load, per event** (`cargo run --release -p tb-telemetry --example
    event_cost`, bagel, the layer alone with a sink that counts; the least of 12 runs, each
    the best of 5 rounds of a million, the two builds run in turn; the machine was busy
    with other builds):

    | Case | Before (c82b9f7) | After |
    |---|---|---|
    | a log line to the sink | 107.9 ns | 112.5 ns |
    | a log line below the level | 0.2 ns | 0.2 ns |
    | a wide event | 326.3 ns | 338.0 ns |
    | a log line, no sink | 8.1 ns | 11.6 ns |
    | a log line, four threads at once | 135.0 ns each | 143.8 ns each |

    About 4 ns a log line and 12 ns a wide event (medians: 5, 12, 4 and 10 ns more). Four
    threads at once pay what one pays: there is no lock in the path.
  - **On a running server** (`tests/reload_beside.rs` `telemetry_moves_to_new_exporters`,
    the server's binary in real time, HIP on bagel, two carriers into files, two OTLP
    collectors in the test): after the reload the summaries, the reload's own event and
    the metrics arrive at the new collector, and the old one gets nothing more. The old
    collector answered nothing at the moment of the reload: `--reload` had its answer in
    97 ms (the old exporters' flush then waited for it on its own thread). A reload of the
    same file: unchanged. A reload with telemetry off: the new collector gets nothing more.
    Both carriers over the whole run: `tb-ts-verify` S1 to S3 0, no finding of the
    self-check, no access unit dropped, no pacer slot skipped or stale.
  - Not measured: the plant; a collector over TLS; the event's cost inside the server
    (with the stderr formatter beside the layer, whose write is much more than the load).
- **The control API** (`[control]`). A new listener is served first, then the old one is
  retired and answers the request it has. `totalblonder --reload` finds the server by the
  file's path (the reload socket), so it does not depend on the address in the file. The
  NixOS unit's `ExecReload` is `--reload` whatever `[control]` says (it was `kill -HUP`
  with the API off, with the outcome only in the log).
  - **On a running server** (`tests/reload_beside.rs` `the_control_api_moves`, HIP on
    bagel): the reload that moves the API from A to B, asked by `POST /api/reload` on A,
    was answered on A (200, applied); A then refused connections and B answered. `--reload`
    before the move, after it, and with a file naming an address the server did not have
    yet (C while it listened on B): unchanged, unchanged, applied. The API turned off:
    nothing listened, `--reload` still answered, and turned it on again. An address the
    test held: invalid, nothing applied, the old address served on and `/healthz` said
    degraded. The file under another path (no reload socket for it): asked over the API it
    names. 4 reloads applied, 1 invalid; each `--reload` took 50 to 100 ms. Both carriers
    over the whole run: `tb-ts-verify` S1 to S3 0, no finding of the self-check, no access
    unit dropped, no pacer slot skipped or stale.
  - Unit tests (`control.rs`): the same move with the main thread's part inside the
    request; a move made and not committed closes the new listener; the reload socket by
    path.
  - The flake's checks `module-eval` (the unit's `ExecReload` with and without the
    control API) and `reload-classes` (SPEC's table against the binary) pass on bagel.
  - **Who may ask the socket** (2026-12-04; SPEC §13.1). On nixark another user's
    `--reload` was refused by the socket (it answered the server's user and root only),
    took the refusal for "no server" and asked the address in the file, which a reload
    that moves the control API does not hold: "Connection refused", nothing applied. Now
    any local user is answered while the control API is served, only the server's user
    and root while it is off, and a refusal is reported as one, with no other address
    tried. Unit tests on bagel (`control.rs`): every case of the table by the decision
    (`who_may_ask_the_reload_socket`); through the socket with the kernel's credentials,
    this user against a server served as another user's: refused with the API off,
    answered with it served, refused again when it goes off
    (`another_user_is_refused_only_while_the_api_is_off`). Not run: a second real user
    (a test cannot become one), `sudo`, and nixark.
  - Not run: the NixOS unit's `ExecReload` on a host. Whether the unit's sandbox lets
    `ExecReload` reach the abstract socket is not known.
- **The state file** (`[state] file`). Its users ask a slot for the file when they write;
  a move writes the new file with the old one's content, then names it.
  - **On a running server** (`tests/reload_beside.rs` `the_state_file_moves`, HIP on
    bagel): after a rename had stepped the versions in file A, a reload named file B: B
    held A's source ids and versions. A rename after it stepped the versions in B; a
    program added after it had its source id recorded in B; A did not change by a byte.
    A path that cannot be written, and a file where source id 1 was another service's:
    invalid, nothing applied, that file untouched, B still written. No state file any
    more: `state_persisted` 0, B left as it was. 7 reloads applied, 2 invalid. Both
    carriers over the whole run: `tb-ts-verify` S1 to S3 0, no access unit dropped, no
    pacer slot skipped or stale, no finding of the self-check but the one below.
  - Unit test (`tables.rs`): a save to the old file between the two steps is in the new
    file after the commit; what only the new file held is kept; a source id the two files
    give to different services is refused; a file made for a move not committed is removed.
  - **Found beside this, not fixed:** a reload that adds a program to a running carrier
    gives the self-check's `S4 SECT-VERSION-NOOP` on that carrier: the EITs of the program
    that stayed (table_id 0xCB, EIT-0 to EIT-7, 8 notes) step their version from 0 to 1
    with identical content. Seen in real time on bagel (HIP) with a reload that changes
    nothing but the program, with this tree and with c82b9f7. The offline reload tests
    count S1 to S3 only. §1.6r has the same notes at a reload in steps. The failing test,
    ignored: `tests/reload.rs` `a_program_added_steps_no_version_of_an_unchanged_table`
    (offline on HIP: 8 sections).
  - Not run: a move on the plant; a move during `POST /api/gpu/calibrate` (the choice
    follows the file by the code; not tested).
- **The modulator's supervisor** (`[modulator]`, `[tuning.modulator]`: the address, the
  mode, the owner mark, the RF plan, the write settings, on and off). The supervisor's
  thread ends the supervisor it runs (logged out) and starts one made as a start makes it.
  A reload makes no write a restart with the same file would not make.
  - **On a running server** (`tests/reload_beside.rs`
    `the_modulators_supervisor_follows_its_settings`, HIP on bagel; the box is a stand-in
    in the test that serves the saved pages, slot 1 named `TB1`, and keeps every request;
    the file clears slot 1; `status_interval_s = 10`). Report mode at address A: one login,
    as the read-only account, no form posted. A reload to address B: one logout at A, which
    was asked nothing more; one login at B, read-only; no form posted. The dry run of apply
    mode listed `stream table write, where the box differs: slot 1: cleared (clear_slots)`
    and that the RF plan is not written; nothing changed. The reload to apply mode: one
    login at B as the Administrator, and in 45 s one post of the stream table's form, slot
    1 cleared and slot 9 (not named by the file) posted back as the box holds it. A server
    started with the same file against a stand-in of its own posted the same form, field
    for field, in the same time. A reload to owner mark `LAB`, still in apply mode: nothing
    posted in 35 s (slot 1 is `TB1`, not `LAB`'s). The modulator turned off: one logout,
    nothing asked after it, the `device_` series gone, the pause answering 404. Each
    `--reload` took 40 to 100 ms. Both carriers over the run: `tb-ts-verify` S1 to S3 0,
    no finding of the self-check, no access unit dropped, no pacer slot skipped or stale.
  - An earlier run of the same test, made while this crate's whole test suite ran on the
    machine, had the self-check's `PCR-ACCURACY` on carrier 2 for 0.3 s, 30 s into the
    run and not at a reload. The run above was made with nothing else of ours running.
    The real-time tests have no real-time scheduling here (`LimitRTPRIO` is not given to
    a test), so load on the machine shows in them.
  - Unit tests: the thread logs out of one address and in at another with another
    account, waits with none, and posts nothing (`device.rs`); the plan and the lines of
    each change (`reload/plan.rs`).
  - Not run: the real modulator (nothing was sent to it); `write_rf_plan` against a
    stand-in (the lines are tested, the write is `tb-eqam`'s own tests'); a reload while
    the supervisor is paused; the program-table patch across a replaced supervisor.

- **With a reload in several steps** (§1.6r; SPEC §13.4 "In a reload of several steps").
  Every step's file carries telemetry, the control API and the state file as the new file
  has them, so they change at step 1; the supervisor of the last step is made before step
  1 and started at the last step.
  - **On a running server** (`tests/reload_beside.rs`
    `a_reload_in_steps_carries_what_is_beside`, HIP on bagel, 23 s). One file changed
    carrier 2's tsid (two steps), the control address, the state file and the box's
    address. `--reload --dry-run` named both steps. `--reload` printed `started` with step
    1 applied, followed the reload across the move of the control API and ended with
    `applied (generation 3)` after 4.6 s. While step 2 waited: the new control address
    answered and said a reload was in flight (generation 2), the old address was closed,
    the new state file held the old one's source ids and versions, and neither box had
    been asked anything new. After the last step: one logout at the old box, one login at
    the new one; the versions of the carrier with its new tsid in the new state file, the
    old file not written since step 1. The same kind of file with a control address the
    test held: invalid, generation 1, the new state file not made, the new box not asked.
    Then a reload in flight (the tsid again, a box of its own) was replaced by a second
    one (another control address, state file and box): `applied`, with the note that it
    replaced one in flight; the first one's box was never asked anything; the second's
    address, state file and box were in use. No form was posted to any box. Both carriers:
    `tb-ts-verify` S1 to S3 0, no finding of the self-check, no access unit dropped.
  - **Found with it, fixed in its own commit:** in real time a carrier made anew lost its
    table target. The table thread dropped a carrier that had ended by its id, in the same
    build that first served the carrier added under that id. On HIP, a tsid changed by
    reload: no versions for the new tsid in the state file after 20 s (the carrier's PAT
    did list its program: the announcement is the hub's). With the fix the versions are
    saved. Unit test `tables.rs` `a_carrier_made_anew_keeps_its_table_target`.
  - Not run: a step that fails after step 1 with a supervisor made (the report's sentence
    and the next reload's replacement are by the code; no test stops a flight on its way);
    a first file (`pass_off`, a service type first) with a change beside in real time (the
    files are tested, `reload/stage.rs`); apply mode across a reload in steps.

### 1.6u Picture regions on air (2026-12-04) **[built; run on the plant's card (nixark, RTX 2000 Ada), not on the plant's inputs]**

The rule is SPEC §13.4, "Picture regions on air"; how it is built is said there. This is
what ran.

**The ledger.** `tb_pool::regions` (the table) and `Ledger::join` carry the contract a
fresh reader wrote from SPEC and the public surface alone (`blind_regions`; what it was
given: `blind/extract_regions.sh`). Verus: 191 verified, 0 errors for the crate; the flake
check `proofs/x86_64-unknown-linux-gnu/variant-verus/check` passes; no `assume`, `admit`
or `external_body`. *Proven:* every step of the table does what its `post_*` says in both
directions (a grant exactly when the free memory holds the region beside the decoders'
and the regions' promises, what is waited for and the floor, in 128 bits; a second promise
to one input, a region of zero bytes, a name or a sum past what the table counts: refused
with nothing changed; a promise ends once, as held or as refused; a region is given back
once and only from leaving), and that the table stays a ledger (each name once, an input
at most one promised and one held region, both sums exact). No function has a
precondition: the fields are private and the ledger is the type's invariant. `join` keeps
the decoders' ledger's `counted`, `tight` and `left`, which `sample` and `evict` ask of
their callers. *Not proven:* that the hub calls the steps when the rule says (after the
decoders, once a second, `settle` only with a read taken after the make: the memory
thread sends its answer after that read, by construction, not by proof); the two sums of
the account's promises that the hub makes (`video.rs`: `set_hold`, `set_promised`);
liveness (that an ask is ever granted). Faults seeded: 14 in the table's bodies and 4 in
the contract, all refused by Verus (`blind/mutate_regions.sh`); 7 in the caller
(`admit::Air`), of which two survived the first test and none the test as it is now
(`blind/mutate_callers.sh`). The contract's reader listed eleven places SPEC did not
decide; SPEC now decides them.

**The run** (`/tmp/tb-agent-limits/nx-regions.sh`, twice; production stopped, real-time
scheduling; eight file inputs decoded on the card and two more added, ten programs;
`[tuning.decode] decode_pool_mib = 512`; no state file, so the start gives every input
64 MiB). Carrier 1, with four programs nothing is done to, went through a pipe into
`tb-ts-verify` whole in the second run (466 s): **nothing at S1 to S4**.

| | What was done | What happened |
|---|---|---|
| The start | eight inputs, each with 64 MiB | 1.3 s in, the four whose pictures need more are promised their own (137 MiB at 1080i, 101 MiB at 720p60, 273 MiB at 1080 lines 10-bit), made in 0.7 to 1.6 ms each between two ticks, handed over at 2.2 s; the four regions before are given back 3 s later. After 60 s the three 480-line inputs move to 21 to 23 MiB |
| (a) A format grows mid-stream | an HEVC input goes from 704x480 8-bit to 1920x1080 10-bit at 30.6 s | its region of 273 MiB is promised at 31.3 s, made in 1.7 ms, the decoder has it at 32.3 s (1.7 s after the first picture of the new format; 1.1 to 2.9 s over the nine such moves of the run), the 64 MiB go back at 35.3 s. In those 1.7 s 10 pictures came through host memory (the old region held the others in fewer slots); none was decoded in software and none was missing (2,938 handed over in 100 s) |
| An input needs less | the other HEVC input goes from 1080 lines 10-bit to 480 lines at 20.6 s | 60 s later (81.4 s) it asks for 23 MiB, moves, and its 273 MiB go back at 83.4 s; when its file starts over at 1080 lines it is back in 273 MiB within 2.9 s |
| (b) An input added by reload | a program with an input of its own at 100 s | let onto the card by the decoders' ledger at 101.1 s, a region of 137 MiB promised at 101.4 s and with its decoder at 102.1 s: 47 pictures through host memory, then every picture in the region (3,837 of 3,884 in 130 s). Its pictures were decoded in software and written into the region by the worker until the placement governor moved the decoding onto the card's decoder, 324 s after the reload (§10.7: that governor is slow by design, and is not of this work) |
| (d) The card made full | another process takes 11.4 GB (546 MiB left free), then a program with a new 10-bit input is added | the input is on air in software with no region, 1,337 of 1,337 pictures through host memory in 45 s, and is not let on; the input whose file went to 1080 lines 10-bit meanwhile kept its 23 MiB (88 pictures through host memory) and asked each second. 0.6 s after the other process ended the new input was let on and promised 273 MiB; one second later its pictures were in the region |
| (c) An input leaves | the reload takes a program and its input off at 415.6 s | its region (273 MiB) is given back 4.2 s later (free in 7.5 ms, between two ticks); the card's memory in use fell from 4,758 to 4,619 MiB while another input of that carrier, started anew by the reload, took 137 MiB again (first run; in the second the input that left had been moved to software by the placement governor a minute before, and its region had gone then) |
| (e) The other programs | o1 to o4, from 100 s to the end (53,990 pictures) | **not clean**: 2 late ticks of 21,615 and 6 pictures given up, 10 repeated, in the second run (in the first, where the other process cleared its 11.4 GB as it took them: 6 late ticks, 4 of them in that second, and 7 given up). Both late ticks are of one kind: the turn of the program whose input had just gone to 1080 lines 10-bit took 13 ms of the tick thread (123.5 s: the second after its move; 243.6 s: with the card full, its pictures through host memory). A 10-bit picture of 1080 lines that comes through host memory costs the tick thread that; a region move shortens the time such pictures come to one to three seconds, and does not take the cost away. Not fixed here |

*What was found on the way:* `inputs.rs` looked at copies of the places' leases when it
gave a stopped runner's place back, so no place was ever given back and an input started
by a reload had its pictures through host memory for good (in the runs of §1.6s the
programs added with inputs show it: none of their pictures was handed over on the card).
Fixed with this. *Seen and not of this work:* a raster step refused once at every start
("no room on the card for the new session now: an extent was asked for"), in the runs
before this work as well.

**Tests.** nixark (CUDA), the tree as committed: the card's tests 16 of 16
(`cuda::a_share_is_made_and_freed_by_the_maker` new), the worker's NVDEC tests 7 of 7
(`nvdec_a_decoder_is_given_a_region_and_then_another` new: 11 pictures through host
memory without a region, 16 in the first, 16 in the second, every picture once and in
order, the frames kept from the first intact), the reload tests 23 of 24 (the one fails
by design), the film test. bagel (HIP), the tree before the rebase onto 36b6bdd: 411 run,
401 passed; the ten are the seven NVDEC tests (no NVIDIA card), `table_patch` twice (no
`EQAM_WORK`) and the reload test that fails by design. On HIP the device does not export
and nothing of this is switched on: the VA-API worker tests and the server's suite are as
before. Not run: the golden vectors' gate on CUDA (the encoder is not touched), and a
plant of the size of the real one.

**Production on nixark** was stopped for each run under `/tmp/tb-nixark.lock` and started
again by the run's own trap: 04:23:27 to 04:24:19, 04:27:05 to 04:27:26, 04:33:11 to
04:34:11 (three runs), 04:40:05 to 04:40:37, 04:46:19 to 04:46:51, 04:47:16 to 04:48:16,
04:50:18 to 04:58:11, 05:05:13 to 05:13:26, 05:31:11 to 05:39:03 UTC on 2026-12-04, about
28 minutes in all. The disk had 17.0 GB free at the end (13.4 GB at the least); the
carrier was checked through a pipe because a capture would have gone below the 12 GB that
stay free.

### 1.6v A worker's start and the running programs' ticks (2026-12-04) **[one cause fixed and measured on the plant's card; a second measured, not fixed]**

§1.6s left a reload that adds programs with inputs at 45 late ticks, with the cause
inferred. It was traced here to two causes. The first is fixed. The second is not, and
with it the goal (no tick late for a worker made) is **not reached** above a small plant.

**Cause 1: each worker was a copy of the server [fixed].** `tb-sandbox` made a child by
`clone3` without `CLONE_VM`. The system then copies the server's page tables with the
address space locked. A child that does nothing, made inside the running server every
200 ms or 400 ms (a build with that loop, not in the tree):

| Machine, plant | Child made as | Time in the call | Late ticks |
|---|---|---|---|
| bagel (RX 7900 XTX, HIP), 12 programs fed by files, 100 children in 24 s | `fork` makes one | 5.1 to 10.3 ms (median 6.4) | 153 of 1,439 |
| | the same, in six new namespaces | 7.0 to 10.6 ms | 122 of 1,440 |
| | `CLONE_VM`, `CLONE_VFORK` | 0.10 to 0.18 ms | 8 and 12 (the machine's floor: a desktop) |
| | the same, in six new namespaces | 0.8 to 1.0 ms | 13 |
| nixark (RTX 2000 Ada, CUDA), the same 12 programs, 16 children in 30 s | `fork` makes one | 4.9 to 7.7 ms | 0 of 1,800 |
| | the same, in six new namespaces | 8.4 to 10.0 ms | 0 |
| | `CLONE_VM`, `CLONE_VFORK` | 0.12 to 0.27 ms | 0 |
| | the same, in six new namespaces | 3.1 to 3.5 ms | 0 |

On nixark one copy alone fits in a tick's slack. In the reload of §1.6s it does not: the
start gate lets three workers start at once, their calls wait for one another on the
address space, and each took 12 to 49 ms (median 29; the nineteen calls of the reload, timed in the server). The
late ticks sat at the ends of those calls: a call of 26 ms ended at 12.257 s and the tick
at 12.257 s woke 8.4 ms late; calls of 40, 27 and 34 ms ended at 12.698 to 12.709 s and
the ticks there woke 4.8 and 17.1 ms late; a call of 49 ms, a tick 37 ms late. The tick
thread woke up to 38 ms late in that run.

The change: a child is made with `CLONE_VM` and `CLONE_VFORK` on a stack of its own
(`spawn.rs`, `clone_child`), the preflight's child too. SPEC §13.4 and the module say what
that asks of the child. The sandbox is the same: every layer, in the same order, and the
worker is the server's child as before (no helper process). Test
`a_child_s_start_costs_the_parent_s_threads_no_page_fault` (`tests/confine.rs`): a thread
that writes to 16,384 pages round after round takes 16,386 faults after one `fork` (the
control) and none while the preflight and eight sandboxed children are made; with the old
`spawn.rs` it takes 38,992 and the test fails.

After it, in every late tick of every run below, the tick thread took no page fault and
woke on time (or late only behind a tick that was long).

**Cause 2: a decoder worker's CUDA context [measured, not fixed].** With the copy gone the
late ticks that remain are all of one kind: the hub waits for the card (13 to 35 ms in
the plans of a tick whose plans take 2 to 4 ms). Each is 20 to 70 ms before a worker
says it is ready. A build whose worker names its steps on stderr puts it inside libav's
`av_hwdevice_ctx_create` (150 ms in all), near its end; the decoder's and the region's
opening take 1 ms each and are not near a late tick. An H.264 encoder's worker (no card)
makes none. So the card serves the server's kernels late while another process makes a
context on it. Whether a tick is late for it is a matter of its slack, and of how many
contexts are made at once.

All on nixark, production stopped, real-time scheduling, the three carriers of the twelve
fed programs to files and the others to `/dev/null`, 40 s then a window of 60 s:

| Run (the tree with the change) | Late ticks | The programs that were there | `tb-ts-verify` S1, S2, S3 on their carriers |
|---|---|---|---|
| 12 programs fed by six files, nothing done (control) | 0 of 3,598 | 27,000 pictures, none given up, repeated, at reduced effort or decoded late | 0, 0, 0 |
| the same, a decoder worker killed every 5 s (ten restarts) | 0 of 3,598 | the same counts | 0, 0, 0 |
| the same, three workers killed at once every 6 s (27 restarts) | 0 of 3,598 | the same counts | 0, 0, 0 |
| the 28 programs of §1.6s from the start (control of the end state) | 0 of 3,598 | 66,600 pictures, none lost | 0, 8, 0 (the eight are in the files' last packets, in every run of more than twelve programs) |
| **the reload of §1.6s: 12 fed, sixteen with inputs added** | **31** of 3,603 (39 of 3,610 before the change, in the same harness) | 67 given up, 110 repeated, 98 at reduced effort, none decoded late (before: 197, 316, 272) | 0, 8, 0 (before: S1 8 on one carrier, continuity errors) |
| 28 fed from the start, a worker killed every 5 s (eight decoder and two encoder restarts) | 6 of 3,598 | 19 given up, 19 repeated, 47 reduced | 0, 8, 0 |
| 12 fed, sixteen 480i programs **at the slate** added | 0, twice | none lost | 0, 0, 0 |
| 12 fed, sixteen 480i programs **with inputs** added | 4, 15 (and 5 with the gate at one worker); 33 before the change | none, and 33 given up and 51 repeated in the run of 15 (before: 117 given up, 196 repeated) | 0, 8, 0 (before: S1 2, 11 and 4) |
| 64 programs (12 fed, 36 at the slate, sixteen 480i fed) from the start (control) | 2 of 3,598 | 136,800 pictures, none lost | 0, 8, 0 |
| **48 of them, the sixteen with inputs added by reload** | **33** of 3,606 (52 of 3,607 before the change) | 579 given up, 769 repeated, 623 reduced, none decoded late (before: 683, 1,181, 168) | 0, 8, 0 (before: S1 12, 4 and 8) |
| the 64, a worker killed every 5 s (ten restarts) | 5 of 3,598 | 3 given up, 3 repeated, 38 reduced | 0, 8, 0 |

In the reload at 64 programs, 33 of the 37 lines of a late tick are in the 3.3 s in
which the sixteen workers start, and 21 of them wait 10 ms or more for the card; the
others are the ticks behind those.

A plant of 64 with 28 programs fed by the six files of §1.6s (1080p, 1080i, 720p60, HEVC)
does not run clean on this card without a reload (12 late ticks and 268 pictures given
up in 60 s), so the proof at 64 uses 480i inputs for the sixteen.

**What would end cause 2** (the workers made ahead are built since: §1.6x), none of it
built at the time of these runs: no context made while the plant is on air.
Workers made ahead and kept ready move the context's making to another time and do not
end it (the plant is always on air); several inputs in one worker (`[video]
inputs_per_worker`) make one context for all of them, and a crash then takes all of them
to the slate; the card's time slices are a setting of the host. The start gate
(`tb-decoder-client`, `StartGate::MAX`, three) is not it: with one worker at a time the
same reload had 20 late ticks where it had 31, and 5 where it had 4.

**Tests with the change.** bagel: `tb-sandbox` 12 unit and 13 of 13 in `confine` (12 of
12 before), the layers' test among them; `tb-avworker` (faults 11 of 11), `tb-encworker`
(faults 6 of 6), the two clients; the server's tests with all ignored ones on HIP: 273
unit, reload 23 of 24 (the one fails by design), `reload_beside` 5 of 5 alone (4 of 5
beside the others: PCR accuracy, as before), `table_patch` and `h264 verify_dir` want
their files. nixark, from the Nix test apps: `tb-sandbox` `confine` 12 of 12 with the
tree before and 13 of 13 after, with every layer; the workers' fault tests 11 of 11 and
6 of 6; the worker's NVDEC tests 6 of 6; the reload tests 23 of 24 (the one fails by
design).

**On the tree with §1.6u's regions (c51f21a1), the same harness, with and without the
change, one after the other.** All the runs above are of the tree before §1.6u.

| Run | Without the change | With it |
|---|---|---|
| 12 fed, three workers killed at once every 6 s (27 restarts) | 9 late; 53 given up, 77 repeated | 1 and 4 late (two runs); 8 and 12 given up |
| 12 fed, sixteen with inputs added (§1.6s) | 53 late; 225 given up, 427 repeated; S1 21, 18, 12 | 20 and 43 late; 52 and 78 given up; S1 0 in one run and 28 in the other (continuity errors, 38 access units late) |
| 12 fed, sixteen 480i programs with inputs added | 33 late; 69 given up | 18 and 16 late; 54 and 40 given up; S1 0 |
| 48 to 64 programs | 58 late; 794 given up, 1,582 repeated; S1 14, 19, 18 | 31 late; 398 given up, 735 repeated; S1 19, 21, 18 |

The control of twelve fed programs: 0 late, nothing lost, S1 to S3 0. So the change still
takes about half of the late ticks, and a worker's restart costs more on this tree than
on the one before it (27 restarts made no tick late there, twice; 1 and 4 here), and the
added programs' pictures are decoded late (70 to 117 in a run; none before). Neither was
looked into: both are in what §1.6u changed. Tests on this tree: bagel `tb-sandbox` 12
and 13 of 13, the workers and clients all pass, the server's 274 unit tests, reload 23 of
24; `reload_beside` `the_modulators_supervisor_follows_its_settings` fails there four
times of four, alone too, and with this tree's `spawn.rs` replaced by the one before the
change as well (datagrams missing in real time; it passed alone on the tree before
§1.6u). nixark: `confine` 13 of 13, the fault tests 11 of 11 and 6 of 6, the NVDEC tests
7 of 7, the reload tests 22 of 24 (`inputs_change_through_the_fallback_chain`: two runs
of synthetic inputs differed; it passed run by itself, with and without the change).

**Not run.** An hour of the gate. A reload on the modulator's carriers (all carriers
were files). VA-API workers under load on bagel beyond the tests (bagel carries twelve
fed programs with 8 to 13 late ticks in 24 s by itself, and the reload of §1.6s not at
all: 288 and 307 late ticks before the change, 264 and 173 after). Which call inside
`av_hwdevice_ctx_create` it is.

### 1.6w What the regions' work made worse, and the tick thread (2026-12-04) **[four causes fixed and measured on the plant's card; one difference left, small and said]**

Measured against the tree before the regions' commits (36b6bdd's crates with the sandbox
change of §1.6v: "base") on nixark (RTX 2000 Ada), the trees in turn in one session,
production stopped, with the harness of §1.6v (twelve programs fed by six files; 60 s
counted). Only one of the eight regions' commits changes what the server does (9fd8f7bc,
the mechanics); the causes are in it, by file.

| What was worse | Cause | Fix | Base | Before the fix | After |
|---|---|---|---|---|---|
| The pictures of programs a reload adds with inputs were decoded late (sixteen added to twelve) | Two. A place a reload added answered "software" at once and was let onto the card a second later (`surface.rs`, `Regions::get`), so the first pictures were decoded in software and the placement governor took minutes to move the decoding up. And a program joins the hub seconds after its input has started (8 s for the last of sixteen): the 256 pictures queued for it meanwhile each held a slot of the decoder's device pool, the decoder waited for slots and fell behind (`live.rs`, the send to a tap) | The decoder thread waits for the hub's word, which comes at the next tick, and starts where it says (e511adea). No picture is queued for a program the hub has not asked yet (`SourceStats::polled`, 9ac3536b) | 0 in 7 runs | 136, 111 (and 0, 0, 10, 130 with the first fix alone) | **0 in 5 runs** |
| Worker restarts made ticks late (three decoder workers killed at once every 6 s, 27 kills a run) | Two, both a driver call for a region that met the driver taking the killed workers' contexts down. A region of the start, given up when its input moved to one of its own size 60 s after the start, was freed by the hub's device on the tick thread (`surface.rs`, `Shares::give_up` to `GpuDevice::share_release`): 34 to 53 ms there, three ticks late in a row. With that free handed to the memory thread, the free itself still took 40 and 81 ms and the hub's plans waited for it (`convert_submit` 26 and 78 ms) | Every region is handed back and freed by the memory thread (dcd26c0c); the memory thread makes and frees no region for 1.5 s after a worker has started or ended (65d0649e) | 3 late ticks and 15 pictures given up in 5 runs (8 and 27 in the 7 runs before) | 2, 2 late, 21 and 24 given up; with the first fix 11 late and 61 given up in 4 runs | **7 late ticks and 23 given up in 5 runs** (0, 1, 0, 5, 1) |

*What is left of the second.* Four of those seven late ticks are one event: a free that
began 0.13 s after three workers were killed, before their decoder threads had seen it
(83.9 ms in the call). The other three are of the kind the base has (the hub waits for
the card while a worker makes its context, §1.6v). So: at the base's level except when a
worker dies within a tenth of a second before a region's free begins. A region is freed
when an input leaves, moves or has needed less for 60 s: in this harness that is the
eight start regions of 64 MiB, 60 s after the start, in the middle of the kills.

**`reload_beside` `the_modulators_supervisor_follows_its_settings` on bagel (HIP): not a
regression; it fails when bagel is busy.** The plant of that test has no input, and on
HIP no line of the regions' work runs for it. Alone, in turn on one evening: the final
tree 1 of 4 passed while builds had just ended (load 2.8 over 15 minutes), the base 4 of
4, the final tree again 4 of 4 (both at a load under 1); with eight threads spinning
beside it on purpose, the final tree 0 of 2 and the base 1 of 2. The failures are the
carriers' PCR accuracy and continuity at a reload, in the server's own check and in
`tb-ts-verify`: a real-time server starved of the processor. In the server's whole suite
on a quiet bagel it passes (below).

**`reload` `inputs_change_through_the_fallback_chain` on nixark ("two runs of synthetic
inputs differ", once in a suite): not reproduced.** Its inputs are synthetic and its
backend has no card, and none of the regions' code runs for them. Base and final tree in
turn: the whole ignored list once each (23 of 24 each; the one is the test that fails by
design), then the test alone eight times each: 9 of 9 on both. One failure in the other
agent's suite stands against 18 passes here: a rare difference between two runs that is
in the base as well, or was of that session; not found.

**The tick thread and pictures through host memory (§1.6u, (e)).** The 13 ms were the
frees. A picture in host memory is a buffer of megabytes that the allocator gives back
to the system with a call each, and the last reference to it went in a tick, in the turn
of the program that showed it (13 to 24 ms when a run of them went at once). The buffers
are now kept and taken again by the decoder threads, which also free what is too many
(ca27755b, `surface.rs` `HOST_BUFS`); the copy of a host picture into the staging area
stays in the tick, bounded by that area. The run of §1.6u again with the final fixes but
the last (467 s, the same ten programs, format changes, a reload-added input, the card
made full, an input leaving): **the four programs nothing is done to, from 100 s to the
end: 0 late ticks of 21,582, 54,000 pictures, none given up, repeated or at reduced
effort**; their carrier through the pipe into `tb-ts-verify`: nothing at S1 to S3 (S4 6).
The input added by reload was decoded on the card from its first picture (0 in
software; 78 pictures through host memory until its region was there, 2 s).

**The two sums of the account's promises** are no longer the hub's arithmetic:
`Regions::held_back` and `Regions::account_promised` in `tb-pool`, with postconditions
over the blind contract's `account_promised` (Verus: 193 verified, 0 errors; the flake
check passes), reached through `admit::Air`. Pinned by
`admit::tests::no_decoder_is_let_on_with_what_is_promised_to_a_region`; four faults
seeded (two in `admit`, two in the table): all refused. What stays outside is the two
calls in `video.rs`.

**The reload that adds sixteen programs with inputs**, for the record of §1.6v's
measure: late ticks 44, 22, 37 on the base and 13, 21, 41, then 16, 11 with the fixes
(pictures of the twelve given up: 146, 93, 101 against 20, 47, 99, then 35, 9). In one
of these sessions both trees had continuity errors on the captured carriers (S1 5 to
18): another agent's run was on the machine's processors then; not in the others.

**Tests on the final tree.** nixark (CUDA): the card's tests 16 of 16, the worker's NVDEC
tests 7 of 7, the reload tests 23 of 24 (the one fails by design). bagel (HIP), after the
rebase: the server's suite with the ignored tests 316 run, 313 passed (the three:
`table_patch` twice for want of `EQAM_WORK`, and the reload test that fails by design; the
modulator's test passes in it); the card's and the decoder crates' tests one at a time,
142 run, 117 passed: the 25 are the sixteen `cuda::` and seven `nvdec_` tests (no NVIDIA
card), `hip::timing_events_report_device_time` (§1.6s: fails on bagel without this work
too) and `hip::a_lazy_host_arena_is_locked_by_range`, which failed once in the list and
passed three times of three alone (its resident-memory figures move with what ran before
it). In a run of every crate's tests at once `hls_input`
`a_jump_in_the_time_stamps_ends_the_session` failed once and passed alone. The Verus
flake check passes. Not run: the golden vectors' gate on CUDA.

**Production on nixark** was off, each time inside one script under the card's lock with
a trap that starts it again: 08:22:27 to 08:42:44, 08:54:28 to 09:11:03, 09:24:01 to
09:47:22, 09:47:24 to 10:16:47, 10:16:47 to 10:24:46, 10:26:50 to 10:45:43 and 10:50:04
to 10:58:24 UTC on 2026-12-04, about 2 h 15 min in all. Disk: 16.7 GB free at the end,
14.9 GB at the least.

### 1.6x Decoder workers made ahead (2026-12-04) **[built; the refill measured at 0 late ticks on the plant's card; a reload that adds programs and the restarts are not at 0 in every run, and what is left there is not a worker's start]**

The second cause of §1.6v, built as SPEC §13.4 "Decoder workers made ahead" says: the
decoder pool keeps `[tuning.decode] ready_workers` workers with their device open, an
input that needs a worker takes one, and one thread refills the pool while the rule
below holds. Everything here was run on nixark (RTX 2000 Ada, CUDA) with production
stopped, carriers to files, or on bagel (RX 7900 XTX, VA-API) where it says so.

**Which call it is** (`tb-m2venc ctxtime`: a context's start step by step beside a
running server, and a ping of the card from a third context). Beside 28 programs fed by
inputs, twelve starts: `cuInit` 15 ms, `cuCtxCreate` 260 to 295 ms, `cuMemAlloc` 1 ms,
`cuvidGetDecoderCaps` 12 ms, `cuvidCreateDecoder` 26 ms (52 at the most),
`cuvidDestroyDecoder` 11 ms, `cuCtxDestroy` 95 ms. Ticks over 9 ms: only during
`cuCtxCreate`, in each of the twelve starts one tick whose plans waited 12 to 26 ms,
ending 23 to 32 ms before the call returned. The pings: on an idle card none was late in
28 starts, of either kind. Beside the loaded server the pings that set memory (the copy
engine) were not late; the pings that run a kernel that does nothing (the compute
engine) took 2 to 6.5 ms each for about 25 ms, from 218 to 245 ms after `cuCtxCreate`
began to 27 to 35 ms before it returned. So the card's compute engine is shared with the
new context in slices for those 25 ms; a tick makes several round trips to the card and
loses a slice at each.

**What a start adds to a tick**, eight context starts beside each plant, the longest
tick (from its wake) in each start, in ms; L is a late tick:

| Plant | Period | Usual tick (longest) | Decoders | Longest tick in each of eight starts |
|---|---|---|---|---|
| 12 fed, with 720p60 | 16.68 | 3.4 (4.0) | 12 | 3.9, 8.5, 4.1, 10.1, 3.8, 11.9, 14.1, 14.0 |
| 12 fed and sixteen 480i fed | 16.68 | 3.7 (11.7) | 28 | 21.1 L, 22.3 L, 17.1 L, 24.5 L, 23.8 L, 25.3 L, 22.6 L, 19.8 L |
| 28 fed | 16.68 | 5.4 (9.1) | 28 | 25.1 L, 23.3 L, 15.2 L, 27.5 L, 23.7 L, 25.9 L, 16.0 L, 24.1 L |
| 28 fed and 36 at the slate | 16.68 | 6.7 (9.2) | 28 | 25.7 L, 28.0 L, 18.4 L, 20.1 L, 25.1 L, 22.8 L, 25.8 L, 25.2 L |
| 12 fed, no 59.94 Hz program | 33.37 | 3.6 (4.5) | 12 | 3.8, 3.9, 4.0, 3.9, 3.9, 10.7, 4.8, 4.0 |
| 28 fed, no 59.94 Hz program | 33.37 | 7.0 (9.7) | 28 | 20.6, 12.2, 17.0, 11.9, 29.7 L, 10.0, 18.9, 30.0 L |
| 28 fed and 36 at the slate, none at 59.94 Hz | 33.37 | 9.6 (11.8) | 28 | 23.2, 10.7, 33.8 L, 29.6 L, 23.9, 25.2, 23.1, 21.5 |

What is added follows the number of decoders on the card (about 0.9 ms each), not the
tick's own length or its programs, up to the 25 ms. The rule built from it (SPEC §13.4,
3): a worker opens its device only while every tick of the last four seconds would have
met its deadline with `min(25 ms, 2 ms + 1 ms for each input)` more and 5 % of the
period to spare. On this card that is: with a 59.94 Hz program, up to about nine inputs;
without one, up to about twenty. Beyond that the pool is not refilled on air, and says so.

Other times measured for the design: a new context's first use takes the driver about
90 ms (done when the worker is made ready, not when it is handed out); a hand-out with
its check takes 3.4 to 3.6 ms on CUDA and 0.3 to 0.8 ms with VA-API; sixteen workers
handed out in the same moment as the hub's extent calls made those take 110 and 250 ms
where they take 2 (hence the hold until the hub has taken the programs in, and 100 ms
between two hand-outs).

**The runs** (the harness of §1.6v: twelve programs fed by six files, 40 s, then 60 s
counted; the tree is this section's on 5f9a7d06; controls in the same session).
"Given up" and "repeated" are the pictures of the programs that were there before.

| Run | Pool | Late ticks in the 60 s | Given up, repeated | The workers |
|---|---|---|---|---|
| Control: the 12 fed | 16 | 0 | 0, 0 | |
| Sixteen 480i programs with inputs added to the 12 by reload (§1.6v had 4, 15 and 5, and 18 and 16 on the regions' tree) | 16 | **0** | **0, 0** | 16 took a ready worker, none was started |
| The reload of §1.6s: sixteen programs with inputs added (20 and 43 in §1.6v on the regions' tree; 16 and 11 in §1.6w) | 16 | **1** | **0, 0** | 16 took a ready worker, none was started |
| Three workers killed at once every 6 s, five runs (27 kills a run, 24 of them in the 60 s) | 32 | **0, 1, 0, 0, 0** | 0 in four runs; 8, 13 in the one | every restart took a ready worker (24 a run), none was started; the refill waited |
| The same with `ready_workers = 0`, two runs in the same session | 0 | 0, 0 | 0, 0 and 1, 1 | every restart started a worker |
| Control: 64 programs (12 fed, 36 at the slate, sixteen 480i fed) | 16 | 0 | 0, 0 | |
| 48 of them, the sixteen with inputs added by reload (33 late and 579 given up in §1.6v; 31 and 398 on the regions' tree) | 16 | **4** | 52, 70 | 16 took a ready worker, none was started |
| Control: 12 fed, none at 59.94 Hz | 4 | 0 | 0, 0 | |
| **The refill:** that plant, three workers killed at once every 6 s (20 restarts in the 60 s) | 4 | **0** | **0, 0** | 20 took a ready worker, **20 were made on air**, none was started; the pool was full at the end |
| The pool too small: the 12 fed with 720p60, three killed at once every 6 s (22 restarts) | 4 | 0 | 0, 0 | 4 took a ready worker, 18 were started; the refill waited and said so |

- *The reload of §1.6s, the one late tick:* at the moment of the reload, while the memory
  thread locked the new extent's host slab (24 ms; the tick's preparation took 9.5 ms).
  The sixteen inputs took their workers 7.8 to 9.3 s later, 100 ms apart, with no late tick.
- *48 to 64, the four late ticks:* four ticks in a row 43 s after the reload and 35 s
  after the last worker was taken (the tick woke 6.7 and 16 ms late, its encode step took
  16 ms); all the pictures given up are of that second (the overload line counts 63). No
  line of the log says what it was: no worker, no extent, no region. No tick was late
  while the programs were added and the sixteen workers taken. The control of 64 had 0
  late ticks in this session, 6 in the session before and 2 in §1.6v.
- *The kills.* With twelve decoders on the card a context's start adds up to 11 ms to a
  tick of 4 ms, which the deadline of 14.2 ms mostly holds: so the runs without the pool
  were clean too in this session, and these runs do not show the pool's effect; the
  calibration above and the refill run do. §1.6w's numbers for this harness on the tree
  before: 7 late ticks and 23 pictures given up in five runs (base: 3 and 15). The one
  late tick here came 4.5 s after a kill, with no worker starting and no context being
  made: the hub's scene step waited 16 ms for the card; not attributed. A killed
  program's first pictures go through host memory after its restart ("the device region
  has no room for one slot", 24 times a run: its old region is not free yet).
- *The first kill run of the session* was of the tree before this section's last change,
  and its script also killed ready workers (11 of 27 kills): 0 late ticks, 6 given up, 7
  repeated. It showed that the keeper did not look for the exits of the waiting workers
  while its refill waited for the rule (the gauge said 15 ready with some of them dead;
  none was handed out: the check discarded the one that was tried). Fixed, with its test;
  the five runs above are of the fixed tree with a script that kills workers in use only.
- *The pool too small* had 6 late ticks and 31 pictures given up in the session before
  (26 workers started): what a start costs at twelve decoders is near the deadline.
- *The carriers* were captured from the server's start, and their start is not clean on
  this tree, with the pool and without it: continuity errors and PCR findings in the
  first five seconds, and 16 to 40 late ticks there (21, 21, 23, 40 and 0 with the pool
  of 32; 25 and 16 without a pool; 3 in the control with 16). Beyond the start and the
  killed programs' own switches the captures of the reload runs have one finding: a
  continuity error on a table PID (0x1D7B) of one carrier in the reload of sixteen 480i
  programs; not looked into. A start with a pool takes longer before it is on air: 4 s
  for 28 workers, 7 s for 44.
- *The session before* (the tree before the rebase onto 5f9a7d06, the pool filled on air
  in a start's first seconds instead of before it): the refill run 0 late ticks, 0 given
  up, 19 made on air in 22 restarts, S1 to S3 0 on the carriers; the reload of §1.6s 12
  late ticks, all behind one extent lock of 228 ms; 48 to 64: 6 late ticks behind a lock
  of 135 ms, 1 picture given up; the kills 1 late tick, 8 given up.

**What a ready worker holds, and staleness.** On the NVIDIA card: 88 MiB as `nvidia-smi`
lists it, 93 MiB of the card's free memory (two workers: 186 MiB), no decoder session;
host memory 99.5 MiB resident (89.5 MiB its own share) and 5 MiB for its namespace's
init; five threads; six descriptors in the server (92 for sixteen on bagel). With VA-API
on bagel: nothing of the card as HIP reports it. Power of the NVIDIA card: 3.6 to 4.0 W
with nothing on it, 12.6 and 12.7 W in the ten seconds after two and three contexts were
made, 3.5 W half a minute later with them idle.

- *An hour idle.* nixark: a ready worker that had waited 3,700 s was checked and taken
  in 3.4 ms and decoded 60 of 60 pictures on the card, equal to the software decode
  (`nvdec_a_worker_made_ahead_decodes_on_the_card_after_it_idled`, `TB_READY_IDLE_S=3700`);
  after 120 s: 7.8 ms. bagel: after 3,700 s taken in 0.8 ms, 60 of 60 on the card and
  equal (`vaapi_a_worker_made_ahead_decodes_on_the_card_after_it_idled`).
- *Died while idle.* Seen by its pidfd within a second, also while the refill waits, and
  never handed out (`a_ready_worker_that_died_is_never_handed_out`,
  `a_death_is_seen_while_the_refill_waits`). On the plant: see the first kill run above.
- *Lost device.* No way was found to make the driver lose one context without a reset of
  the card, which the rules of the machine forbid. Tested with a fault injected in the
  worker (`Fault::CardLost`, `a_ready_worker_whose_device_is_lost_is_discarded`); a
  worker that does not answer: `a_ready_worker_that_does_not_answer_is_discarded` (250 ms).
- *Settings changed.* The pool is made from the settings at start; the keys that shape a
  worker need a restart, which makes the pool anew. `ready_workers` itself changes in
  place (`the_ready_workers_change_in_place`, `a_reload_s_input_takes_a_worker_made_ahead`).
- *A maximum age:* none; nothing measured asks for one.

**Tests.** Added: `tb-avworker` `ready` (twelve: taken at once and refilled; the same
pictures as a worker started for its input; a dead one; a death seen while the refill
waits; a lost device; one that does not answer; the gate holds the starts and hand-outs
keep their gap; the gate holds the refill and the pool follows its number; more decoders
than workers wait for the next; a pool filled ahead; a crash loop takes ready workers no
faster than restarts; the strict sandbox's thirteen layers on a worker made ahead), `gpu`
`nvdec_` and `vaapi_a_worker_made_ahead_decodes_on_the_card_after_it_idled`, the server's
`ready` (two), `reload::plan` `the_ready_workers_change_in_place`, `reload_beside`
`a_reload_s_input_takes_a_worker_made_ahead`. On the final tree, nixark (the Nix test
apps, CUDA): `confine` 13 of 13, the workers' fault tests 11 of 11 and 6 of 6, `ready`
12 of 12, the NVDEC tests 7 of 7 and the made-ahead decode and the cold decode five
times each, all equal, the reload tests 23 of 24 (the one fails by design), the server's
pool test 1 of 1. bagel (HIP, VA-API): `tb-sandbox` 12 and 13 of 13, `tb-decoder-proto`
53, `tb-avworker` 5 unit, faults 11 of 11, `ready` 12 of 12, decode and convert 10, the
VA-API tests 6 of 6, `tb-encworker` 23 with faults 6 of 6, `tb-m2venc` 6 unit, the
server's 281 unit tests, reload 23 of 24 (by design), `reload_beside` 6 of 6 (the modulator's test failed on this work until its last change: a series of the pool had a label with "device_" in it, which that test takes for the modulator's; renamed `lost_device`, the one change nixark did not run). Once,
in a rehearsal beside a server that was starting 28 inputs, the NVDEC made-ahead test
found one picture of sixty different from the software decode ("picture 14: luma
differs"); not seen again in 18 runs of it.

**Not done, and what is left.**

- *A reload that adds programs is not at 0 late ticks.* What is left is not a worker: the
  hub's tick waits while the memory thread locks a new extent's host slab
  (`crates/totalblonder/src/memory.rs`, the lock at "extent made", lines 456 to 481;
  `crates/tb-device-gpu/src/lib.rs` `HostRange::populate`, line 324: `MADV_HUGEPAGE` and
  `MADV_POPULATE_WRITE`, then the driver's registration). It took 24 and 30 ms in the
  final run and 68, 135, 228 and 288 ms in earlier ones, with 2.6 GB of the host's 32
  free and 216,958 compaction stalls counted by the kernel. It is there without the pool
  too (20 late ticks without, one lock of 68 ms among them, against 16 with, all behind
  one lock of 288 ms, in one A/B). Not fixed here: it is the regions' and extents' code.
- *The refill is not free on a large plant with a 59.94 Hz program,* so there the pool
  is what the start made, less what was taken, until a restart or until the plant is
  smaller. The server says so; the size of the pool is the operator's answer.
- *The pool does not see the end of a worker in use sooner than its decoder does,* so
  the window of §1.6w (a region's free that begins within a tenth of a second of a
  kill) is not closed by it.
- *VA-API:* what opening a device costs the ticks on bagel was not measured (bagel does
  not carry twelve fed programs cleanly by itself, §1.6v); the pool, the check and the
  hour's idle are tested there.
- *The H.264 encoder workers* have no pool (§1.6v: their starts made no tick late).
- *Not run:* the gate of an hour (`tools/scale/gate.sh`); any run on the modulator's
  carriers; the Verus flake check (no verified crate is changed: the ready contexts are
  counted in the hub's `ours`, no holder kind was added).

**Production on nixark** was off, each time inside one script under the card's lock with
a trap that starts it again, on 2026-12-04 UTC: 08:16:11 to 08:16:21, 08:17:10 to
08:19:10, 08:21:25 to 08:22:26, 08:42:46 to 08:44:27, 08:45:17 to 08:47:17, 08:48:41 to
08:49:51, 08:50:11 to 08:52:11, 09:11:05 to 09:23:59, 10:24:51 to 10:26:48, 10:45:44 to
10:50:02, 10:58:25 to 11:22:15, 11:28:59 to 11:30:19, 11:30:21 to 11:31:40, 12:00:48 to
12:27:05 and 12:36:22 to 12:59:11, about 1 h 45 min in all; active and ticking after
each. The hour's idle test ran beside production (two idle contexts, 186 MiB of the
card). Disk: 18 GB free at the end, 15 GB at the least.

### 1.6y The guide as one model, and as XMLTV (2026-12-04) **[built; run in a real-time server on bagel; not yet read by Plex]**

The guide is one model (`guide.rs`, SPEC §7.5): the schedule file and the HLS inputs give
programs checked and bounded once, with their details (episode title, season and episode,
categories, date, first showing or repeat, image); each table rebuild makes the plant's guide
from them, and the EITs, the PMTs' ratings and the XMLTV document (`GET /guide.xml` on the
control API and on `[control] guide_bind`, a listener that serves nothing else) are views of
that one value. Placeholders are titled with the channel's short name in every case (before,
with a schedule file or an HLS feed they had the program id in capitals). The EIT is as
before except: the episode heads the ETT text (`S2 E5 · Pilot: …`); an event whose title has
no text is refused. Verified: unit tests of the model, the schedule file's and the HLS date
ranges' details, the document (byte for byte, and valid against `xmltv.dtd` from the XMLTV
project by `xmllint --dtdvalid`), the pages-only listener, the reload plan; a rebuild returns
the guide its tables were built from; `reload_beside::the_guide_is_served_as_xmltv` (the real
binary in real time: both listeners serve the schedule's program, an edit of the file reaches
them, a reload moves the guide's listener and turns it off). The categories are the EIT's
genre descriptor (A/65 §6.9.13 with Table 6.20, `tb_psip::genre`; `tb-ts-verify` DESC-GENRE),
in the same run's EITs. Not yet: Plex reading it from the plant; a TV showing the genres.

### 1.6z One HTTP server, one origin (2026-12-06) **[built; run in a real-time server on bagel, not yet on the plant]**

Every listener (the control API, the guide's own, the viewing listener) is hyper's HTTP/1.1 on
a tokio runtime of its own (`http.rs`; SPEC §13.1), and viewing (`/api/channels`, `/stream/…`,
`/player/`) is routes of the control API (SPEC §13.6): one origin with the web UI. Proven as a
refactor by `http_answers` (121 requests captured from the hand-rolled servers, every
difference listed); the invariant that no timely thread waits on the server is ARCHITECTURE
§1 rule 7, pinned by `http::tests::a_stalled_server_holds_up_no_mux`.

Run on bagel (RX 7900 XTX, HIP), the Nix package, one carrier of two programs from one file
input (480i MPEG-2 and 720p H.264), control API on 127.0.0.1:18190, `[tuner] max_viewers = 12`:

- **Threads.** Two `http` workers, on CPU 1 alone (the one that takes amdgpu's interrupt);
  the mux, pacer, video hub and audio threads on 0 and 2-15.
- **Files and streams on the control port.** `/ui/`, `/player/` (with its CSP), the player's
  scripts, CSS and WebAssembly; a 25 s capture of each program passes `tb-ts-verify --partial
  --fail-on S3`.
- **API latency with viewers** (4 clients, 1000 requests of `/api/state`, `/healthz`,
  `/api/live`, `/api/channels`, `/api/metrics`, half on kept-alive connections): with no
  viewer p50 0.96 / 0.89 ms, p99 3.59 / 2.86 ms, max 5.67 / 4.26 ms (two runs); with 8 viewers
  reading p50 0.85 / 0.89, p99 3.33 / 3.03, max 5.91 / 4.17; with a ninth that read nothing for
  12 s p50 0.90, p99 3.56, max 4.64. Its ring dropped 19,350 packets; the readers' streams
  went on; `tuner_viewers` was 0 after.
- **The UI's viewer in headless Chromium.** Watch on the MPEG-2 program (20 s: 704×480i,
  continuity and transport errors none), then on the H.264 one (853×480i H.264, none), then
  back (none); `tuner_viewers` 1 throughout, 0 after Close, the frame gone. (Headless draws in
  software and has no audio device: its dropped frames and "no sound" say nothing.)
- **Reloads.** `[tuner] enabled = false`: applied, `/api/channels` `[]`, a stream and
  `/player/` 404, the UI with its programs and no Watch button (this found the bug fixed in
  fffed621: such a reload was "unchanged"). `bind = "127.0.0.1:18192"`: applied, that listener
  serves the channels, the player and a stream that passes `--partial`, and 404 to `/healthz`,
  `/api/state`, `/ui/`. `[control] bind` moved to 18191, asked on 18190: answered there, 18190
  closed, 18191 serves the UI and a stream that passes `--partial`. `--reload --dry-run` found
  the server through the reload socket.
- `reload_beside` on the card: `the_control_api_moves` and `the_guide_is_served_as_xmltv` pass;
  `a_reload_in_steps_carries_what_is_beside` fails at its first assertion (the stand-in box
  never sees a Guest login), as it does at f7951b1d, before this work: not this change's.
  Bisected (HIP on bagel): it passes at 1f4c4844 and fails from 92a0a9ea, which made apply
  the default mode. The test's files named no mode, so every supervisor ran in apply mode
  and logged in as the Administrator (`runtime::read_credentials` gives the Guest only in
  report mode). With the logins printed instead of asserted, the rest held on main: the old
  box was logged out once, the new box was not contacted before the last step, and the
  replaced flight's box was never contacted. The server was right and the test had the old
  default. Its files now name report mode, which its "no form is posted" needs (in apply mode
  that would hold only because no supervisor lives for two polls), and it passes.
  Both hand-run files, one test at a time on HIP (2026-12-06, with other sessions' servers
  encoding on the same card): every test of `tests/reload.rs` passes except the known fault
  `a_program_added_steps_no_version_of_an_unchanged_table`. Each test of `reload_beside` passed
  in at least one run. The failed runs all failed in the carriers' part, after the test's own
  checks had passed: the server's PCR-ACCURACY self-check (both carriers drifting at the same
  moment), or a gap with CC-ERROR and interval findings. This is the busy machine of the
  module's header. 92a0a9ea broke no other test. `the_state_file_moves` failed twice in a row
  with the same CC-ERROR (packet 2156, PID 0x1FFB, t = 0.084 s), then passed in three of four
  runs (the fourth failed on PCR-ACCURACY): watch for it.

### 1.6za Streams by program, names the server answers to, VLC (2026-12-06) **[built; run in a real-time server on bagel, not yet on the plant]**

A stream is `GET /stream/{program id}` (SPEC §13.6): a move to another carrier keeps the URL,
and a stream running across the move ends. `/api/channels` has the lineup's names (`id`,
`number`, `virtual_channel` written `50.1`, `short_name`). Every listener answers only for
the names it has (SPEC §13.1): the address it was reached at, loopback's names on loopback,
`[control] hosts`; anything else is 421, which closes DNS rebinding (§13.5.7).

Run on bagel (RX 7900 XTX, HIP), the Nix package, one carrier of a 1080i MPEG-2 program
(`mpeg2`, 14 Mbit/s) and a 720p H.264 program (`avc`, `superfast`), each with a stereo AC-3
track, from one file input (720p30 test pattern), control API on 127.0.0.1:18490:

- **VLC 3.0.24** (`cvlc --ignore-config -vv --vout dummy --aout dummy --stats`, 21 s each,
  both at once; stats asked over the rc interface at about 10 s and 21 s). Each found one
  program in the PAT (`new PAT ts_id=257 … number=1 pid=48`), its PMT's video (`type=0x2`
  mpgv, `type=0x1b` h264) and AC-3 (`type=0x81` a52), and selected both. Between the two
  readings the MPEG-2 program displayed 330 frames (about 30 a second) and played 344 audio
  buffers (31.25 AC-3 frames a second), the H.264 one 666 frames (60 a second) and 347
  buffers; `demux corrupted 0`, `discontinuities 0`, `frames lost 0`, `buffers lost 0` in
  both; no line about the PCR, no discontinuity, no demux error in either log. Warnings: at
  the join, `h264 packetizer warning: waiting for SPS/PPS` (28 times: the stream begins at
  the next PAT, the picture at the next IDR, at most 0.5 s), and once in each, `too low
  audio sample frequency (0)` / `failed to create audio output`, as VLC makes the AC-3
  decoder before its packetizer has read a header (the audio then went to the dummy output
  as S/PDIF pass-through, 48 kHz stereo). A viewer notices none of them; the partial
  transport stream's byte positions (SPEC §13.6) drew no PCR complaint.
- **ffprobe -show_programs -show_streams**: `program_num=1 pmt_pid=48 pcr_pid=49`,
  mpeg2video Main@High 1920×1080 30000/1001, 16:9, BT.709, and ac3 48 kHz stereo 192 kbit/s
  `language=eng`; `program_num=2 pmt_pid=64 pcr_pid=65`, h264 High 4.0 1280×720 60000/1001,
  and the same AC-3. Each first said what a join before a sequence header or an IDR says
  (`Invalid frame dimensions 0x0`, `non-existing PPS 0 referenced`). ffmpeg decoding 15 s of
  each to null: nothing after that. A frame of each (PNG) shows the pattern whole.
- **Names.** `Host: 127.0.0.1:18490`, `localhost:8090`, `127.0.0.1:8090`: `/api/state` and a
  stream's HEAD 200; `evil.example:18490`: 421 `misdirected` for both, and for a `POST
  /api/reload` with a matching `Origin` and `Sec-Fetch-Site: same-origin`. No `Host` on
  HTTP/1.1 400, on HTTP/1.0 200. Through a real `ssh -N -L 18590:127.0.0.1:18490 localhost`:
  `http://127.0.0.1:18590/` and `http://localhost:18590/` serve `/healthz`, `/api/state`,
  `/ui/`, `/player/` and a stream; `Host: evil.example:18590` through the tunnel 421.
- **A move.** With a curl reading `/stream/avc`, a reload that added carrier 2 and moved
  `avc` to it as its program 1: the reload answered at 03:25:15.80, the server logged "a
  viewer left: the program moved, or left the plan that runs" at 15.89, and curl ended with
  200, exit 0, whole packets. `/stream/avc` then began with a PAT of transport_stream_id 258
  listing program 1 (carrier 2), H.264 and AC-3.

### 1.6za The overload governor counts this plant's work, not the machine's (2026-12-06) **[fixed; measured on bagel, not on the plant]**

Two agents saw the governor step programs down on bagel with the ticks at a tenth to a
third of their limit. Reproduced on bagel (RX 7900 XTX, HIP; 16 CPUs shared with other
agents' builds, tests and servers, the card often at 100 % `gpu_busy_percent` from them): a
carrier of a 1080i and a 720p program from one file input (fed 1920×1080) and a carrier of
two 480i programs, one of them a UDP relay of the first carrier's output, decoded in
software. Each run 60 s of the condition after 60 s (the governor turned on by reload 15 s
before it, so that the start's own decisions are apart, where marked).

| Run | Build | Steps (format switches by the governor) |
|---|---|---|
| the start (5 runs) | main | 720p → 480i within 30 s in 4, the 1080i program too in 2 (`seconds=4 load=250`, `seconds=7 load=1000`) |
| 16 busy loops (governor late) | main | 720p at 20 s, 1080i at 31 s (`seconds=5 load=889`, `seconds=9`) |
| relay's decoder worker stopped 0.25 s of every 0.4 s | main | 720p and 1080i (`seconds=2 load=321`, `seconds=7 load=1000`); once none (governor late) |
| `--bench --mix 1080i` beside it (governor late) | main | 720p at 3 s (`seconds=3`), 1080i at 18 s (`seconds=7 load=1000`) |
| start, nothing added (2 runs) | with the fixes (all; all but the last) | none |
| 16 busy loops, from the start and governor late | with the fixes (all; all but the last) | none |
| decoder worker stopped, from the start | with the fixes (all) | none |
| `--bench --mix 1080i` beside it | with the fixes (all but the last) | none (`lost, not steadily` in at most 4 s of 10, no tick over) |

What was counted (SPEC §12.1 "Work that did not fit"), each now pinned by a test and fixed
in its own commit:

- **Pictures given up for a late start**. Single ticks held 100 to 400 ms
  (`plans_wait_us`), and the eight to twenty ticks after each began past their deadline and
  gave everything up; with four programs that is 2 % of a window's pictures.
- **Time the hub's thread waited for a CPU**: ticks of 41.9 ms with 34.7 ms
  waited, 47.6 ms with 43.5 ms (`waited_us`, the thread's run_delay; it was read as waits for
  the device).
- **A burst**: a step that costs picture was made for 2 % of a window in however
  few of its seconds; with the two fixes above, the device slow for two to four seconds
  under other processes stepped the 1080i program (`seconds=4 load=99`).
- **Pictures the policy gave up for CPU waits**: its throughput is in wall time,
  so under CPU contention it gives up pictures the device had time for (`deficit=12575
  overrun=0 seconds=6`); and **for a wait before the coding**: preparations of
  14.6 ms with 19.6 ms waited at a start (`seconds=5`).

Another process on the card (SPEC §12.1): a hold of the device is one tick that runs over
and is counted; a tenant that slows the ticks in most seconds is a steady loss and steps, as
it should (the card does less of this plant's work: a step is what the governor has to make
it fit). The bench beside the server at 24 to 32 × 1080i did not slow the ticks past their
budget in this plant of four programs. Not separated: a tenant's long kernels from a share
of the card taken (a tick's device time is not measured in the server; `GpuDevice::set_timing`
exists, off).

Not measured: genuine overload on the card in a live server (the governor's tests:
`work_that_does_not_fit_steps_down_still`, the plant tests). The H.264 program that the
player showed at 853×480i in §1.6z was not looked at (its encoder is on the CPU, where CPU
contention is that program's own load; a burst no longer steps it).

### 1.6zb A carrier under load: lost packets, the self-check's view, SRAPs (2026-12-06) **[two causes fixed and measured on bagel; one open]**

A carrier file written on bagel under load (four H.264 programs at x264 `veryfast` with CPU
decoding, beside other agents' builds; no real-time scheduling there: `LimitRTPRIO` 0, the
server says so at its start) failed `tb-ts-verify`: 14 packets missing on program 1's video
PID at 4.65 s (CC-ERROR), 62 ms between PCRs on two other programs at the same moment, and
random access points 1.5 s and 2.0 s apart around 15 to 16 s.

- **Lost packets: the mux's blocks thrown away as stale [fixed].** The file's PCRs are on one
  line against the packet index (within 20 ns): nothing was lost on the way to the file. The
  hole starts at a datagram boundary and holds nulls; the counters said 32 null datagrams =
  28 the mux skipped + 4 stale blocks, and those 4 blocks were the lost video packets and
  the PCR-only packets. The mux read the pacer's position once per fill; a mux thread
  stopped in between made blocks for slots the pacer had sent as nulls, and the pacer threw
  them away. Now each datagram is claimed by the mux or given up by the pacer, once, by
  compare-and-swap (SPEC §4.3, `tb_output::pacer::Position`).
- **The self-check's view [fixed].** It sat before the pacer and never saw the slots the mux
  skipped: it reported PCRs off their byte position (`PCR-ACCURACY`, S2) that the wire did not
  have, and did not see the lost packets that the wire had. That is the "PCR drift on two
  carriers at once" of reload_beside's `the_state_file_moves`. Now the tap shows a null for
  each skipped slot (SPEC §11.2).
- **SRAPs further than 1 s apart [decided: an exception].** The IDR pictures stay on their
  0.5 s grid; the gap is a run of the mux's repeats (P pictures) while an encoder behind its
  slack delivers nothing in time, and its IDR pictures in that run are dropped as not
  following the repeats. Decided 2026-12-06: the 1 s bound is given up while repeats run
  (SPEC §6.6, with the reasons and the way to keep it if wanted); `tb-mux`'s
  `h264_srap_interval_holds_but_through_a_run_of_repeats` holds the exception.

Measured on bagel (RX 7900 XTX host, the configuration of the capture: `[tuning.gpu] kind =
"ref"`, one MPEG-2 file input decoded on the CPU, programs 480i, 720p, 1080i, 1080p at
x264 `veryfast`, file output), each run under 12 busy loops, two x264 1080p encodes
(`ffmpeg … -preset veryfast`) and a `cargo build`, with the machine's load from other work
at 40 to 60:

| Build | Mux lead | Seconds | CC-ERROR | `stale` | Max PCR interval | S1 / S2 |
|---|---|---|---|---|---|---|
| before (1bda78ee) | 20 ms | 121 | 27 | 221 | 146.7 ms | 48 / 0 |
| before | 20 ms | 181 | 5 | 40 | 59.5 ms | 5 / 1 |
| after | 20 ms | 301 | 0 | 0 | 203.4 ms | 24 / 0 |
| after | 20 ms | 181 | 0 | 0 | 74.1 ms | 4 / 1 |
| after | 250 ms | 181 | 0 | 0 | 29.8 ms | 0 / 4 |

After the fix no packet is lost (no CC error, no stale block). What is left at the default
lead are whole-carrier gaps: every program's PCR and the tables at once (PCR-REPETITION,
PAT-INTERVAL, EQAM-VIDEO-DRY on all four programs at the same packet), the mux thread off the
CPU for longer than its 20 ms lead (`mux_underrun_slots_total`). The pacer then sends nulls,
as SPEC §4.3 says; the remedy is the real-time scheduling the plant has (SPEC §4.3,
`RT_MUX`), which bagel does not give. With `mux_lead_ms = 250` the same load leaves no
underrun, no PCR interval over 29.8 ms and no S1; its S2 is PTS-REPETITION at 3.0 s, the
first pictures under load later than `--stream-start-s 3`. SRAP-INTERVAL findings (S3) are in
every run (the open item above). The self-check's findings now match the file's: in the
301 s run PCR-REPETITION, the table intervals and SRAP-INTERVAL, and no PCR-ACCURACY (before:
10 PCR-ACCURACY lines on a file whose PCRs were exact, and none of its 27 CC errors).

reload_beside's `the_state_file_moves` on HIP, 5 runs (load 41 to 12): 4 passed; the first,
at load 41, wrote both carrier files clean (tb-ts-verify S1-S3: 0) and failed on the server's
own findings: a 50.9 ms PCR interval (S4) on carrier 2 at 0.088 s, the start, which the
self-check now sees. The two failures before at the same moment (t = 0.084 s) were a
CC-ERROR on the PSIP PID: the stale race at the carrier's start, where the mux's first blocks
are due at once.

### 1.6zc A carrier's start: whichever thread comes up first (2026-12-07) **[both causes fixed; the start measured on bagel, the memory lock on bagel and beside the plant on nixark]**

The plant's first start of the build with §1.6zb's fixes (nixark, 2026-12-07 17:27:21) logged
on carrier 1, all within 0.25 s of its first slot: PAT-INTERVAL (none for 109.4 ms, t =
0.199 s), PCR-REPETITION on PIDs 0x31 and 0x41 (t = 0.239 s), 121.6 ms and 114.9 ms between
PCRs with PCR-DISCONTINUITY on both (t = 0.248 s), and the major alarm "Carrier 1: the
self-check finds faults". The theory was that the mux thread came up after the pacer's first
due slots. The journal and the running server's counters said otherwise; two things happened:

- **The pacers came up late [fixed].** The carriers' first slot was due at 17:27:21.805
  (`first_datagram_ms` 580.5); the pacer threads were made at 21.830, after the extent 0
  lock of 53 ms (`extent made … lock_us=53073`), which holds the main thread while it makes
  threads. Each pacer skipped what was more than `max_late` late: `skipped_datagrams_total` 71
  on both carriers (19.3 ms), the mux's first blocks with the carrier's first PAT, PMT and
  PCRs. The self-check had seen them; the modulator never got them. On a file the same order
  sends the backlog at once and nulls for what the mux has not claimed (reload_beside's
  50.9 ms between PCRs at 0.088 s, §1.6zb); a mux that comes up after the pacer is preceded
  on the wire by nulls the self-check never sees. Now a carrier starts at its mux's first
  block (SPEC §4.3): the mux claims nothing until the pacer has opened the carrier, at its
  first turn, at the start given or the lead after that turn if later, and the pacer moves
  the start on, without sending anything, while the first datagram comes due unclaimed.
- **Carrier 1's mux thread made nothing for 118 ms [fixed, below].** `mux_underrun_slots_total` 3045
  on carrier 1 and 336 on carrier 9 (13 ms), no more `skipped` than the start's 71: the mux
  threads, not the pacers, stopped, 0.14 s to 0.25 s into the carriers, while extent 2 was
  locked for 189 ms (`lock_us=188855`, ended 22.048) and the video hub's tick woke 142 ms
  late. These are the self-check's findings; they are a mux late after the start, which the
  pacer covers with nulls as SPEC §4.3 says, and the fix of the start does not change them.
  Two earlier starts had extent locks as long (196 ms on 01:48, 222 ms on 04:23) and no
  finding, so the mux thread is held only when it needs the process's memory map while a
  lock runs (a page fault or an arena's growth waiting behind the lock).

**The memory lock [fixed 2026-12-07].** What held the map, found with bpftrace on the kernel's
`mmap_lock` tracepoints (waits over 2 ms and holds over 5 ms, with the kernel stack), on a
second server beside the plant on nixark (the plant's line-up, carriers to files, not
real-time): the memory thread, in `do_madvise`, the `MADV_POPULATE_WRITE` that
`HostRange::populate` runs before `cuMemHostRegister`. It held the map for reading for the
whole populate: 11 to 95 ms, four times a start, and 276 ms once, where each huge page of the
slab had to be compacted first (nixark had 0.9 GB free and no free block of a huge page's
size; `defrag` is `madvise`). The runtime's lock itself (`os_lock_user_pages`) was not over
5 ms. A thread that changes the map meanwhile waits for all of it, and the faults of every
other thread queue behind that writer (the lock is fair to a waiting writer), real-time or
not. Caught: the video hub in `mprotect` (its heap growing) 34 to 68 ms in 7 of 10 starts;
once the watch thread in `mprotect` 42.7 ms and behind it the summaries thread's page fault
(`lock_mm_and_find_vma`) 42.8 ms, the same 43 ms madvise. On the plant at 17:27:22 the hub
woke 142 ms late and carrier 1's mux made nothing for 118 ms within extent 2's 189 ms.
The mux itself was not caught waiting in these 17 starts, nor in 30 on bagel: it needs the
map in that window only now and then (the plant's two earlier starts had no finding).

Options weighed. Making the extents of the start before the carriers start would cost the
start the locks (100 to 400 ms more to the first picture) and leave every extent made on air
(a switch's room, a reload, a step up) to hold the map the same way. Locking in pieces only
shortens each hold. Keeping every thread that keeps the stream's time off the map (no
`mmap`, `mprotect`, no first touch of a page, no fault from a system call into a fresh
buffer) is a rule over glibc's arenas and the kernel's faults that no test could hold, and a
writer anywhere would still queue their faults. `MAP_POPULATE`, `MAP_LOCKED` and `mlock`
populate under the same lock, and the host arena is 10 GB of address space. Chosen: the
pages come in without the map. `HostRange::populate` writes each page (a compare-and-swap of
0 for 0, which changes no byte), so each comes in by a fault of its own under the lock of
the slab's own mapping (the kernel's per-VMA lock); the madvise is gone. The runtime's
register then finds the pages. Pinned by
`tb_device_gpu::tests::populating_a_range_does_not_hold_up_the_memory_map`: another thread's
`mmap` and `munmap` made no progress during a populate of 128 MiB (129 to 208 ms on bagel)
before, and go on throughout it after.

Measured, 10 traced starts each beside the plant on nixark (the plant's line-up), before and
after:

| | Before | After |
|---|---|---|
| Memory thread holds of the map over 10 ms | 40 (11 to 95 ms; 276 ms in an earlier start) | 0 (none over 5 ms) |
| Waits of other threads over 2 ms | video hub 34 to 68 ms in 7 starts; watch and summaries 43 ms once | none (the memory thread 3.6 and 6.4 ms behind the hub's own register at start) |
| Self-check findings; mux underruns | 0; 0 | 0; 0 |
| First picture (median, ms from the process's start) | 1,411 | 1,393 |
| `lock_us` of an extent | 12 to 97 ms | 3 to 162 ms (the compaction is the memory thread's own time now) |

The plant's counters at 127.0.0.1:8090 (`skipped_datagrams_total` 71 and 71,
`mux_underrun_slots_total` 3,045 on carrier 1) did not move during either series; carrier
9's `mux_underrun_slots_total` went from 336 to 490 between them (19:10:52, "GPU at its
limit", 1 picture given up), when nothing of the test ran on nixark.

On bagel (HIP, small pages: a slab's populate takes 9 to 24 ms there) the stall needs a
build whose slabs ask for huge pages as on CUDA (a reproduction patch, `TB_REPRO_HUGE`, not
committed): then a slab's lock took 11 to 406 ms. Starts of the plant's line-up, carriers to
`udp://127.0.0.1`:

| | Before: starts with findings | After |
|---|---|---|
| Plain, 10 starts | 0 | 0 |
| Huge slabs, 30 starts | 1 (23 findings: PAT none for 119.7 ms, PCR-REPETITION, PCR-DISCONTINUITY of 241 ms, MGT-INTERVAL; underruns 10,311 and 2,352) | 0 |
| Huge slabs traced, 10 starts: memory thread madvise holds over 10 ms | 18 (10 to 100 ms) | 0 |

After the fix the holds on bagel are the HIP driver's own calls (`hipHostRegister` in
`amdgpu_ttm_tt_get_user_pages` up to 56 ms with the huge-page patch; the hub's
`svm_range_set_attr` 13 ms and an allocation 47 ms), with waits of the hub up to 12 ms and of
a pacer 4 ms: not seen on CUDA, and not the populate. First picture on bagel: median 902 ms
before and 894 after (plain), 893 and 893 (huge slabs).

Not done: the timing threads are not kept off the map (their own allocations still take it,
briefly); a writer that holds it long elsewhere (a driver's call) still holds them. The
HIP register's hold with huge pages was not pursued (HIP slabs are small pages).

Reproduced on bagel with the release build (two carriers into files, a 480i program each,
the RX 7900 XTX, 4 s a start, 10 starts a row) and the server's own self-check. "Held" is
every thread's creation delayed 40 ms (`strace -f --seccomp-bpf -e inject=clone3:delay_enter=40000`),
as the extent lock held the main thread on nixark; "load" is 48 busy loops on the 16 CPUs
(no real-time scheduling on bagel):

| | Before: starts with findings in the first second | Before: findings | After: starts | After: findings |
|---|---|---|---|---|
| Plain | 0 of 10 | 0 | 0 of 10 | 0 |
| Load | 1 of 10 (S3 1, S4 2) | 25 in all | 2 of 10 (S3 2, S4 6) | 15 in all |
| Held | 10 of 10 (S1 56, S3 49, S4 76) | 181 | 0 of 10 | 0 |

Held, before: the pacer came to the carriers after their first slot, sent the mux's first
blocks and then nulls (436 to 1,200 underruns a carrier), and the self-check found the
production's lines (PAT none for 109.4 ms at t = 0.199 s, PCR-REPETITION, PCR-DISCONTINUITY,
MGT-INTERVAL). After: no underrun, the first datagram 846 to 906 ms after the process start
(470 to 575 before): the start waits for the pacer and gives the mux its lead. Under load,
before and after alike, the findings are a mux starved after its start (75 ms between PCRs at
0.29 s, underruns on both carriers), not the start: nothing at S1.

### 1.7 The modulator

| Item | State |
|---|---|
| `tb-eqam` | Typed client of the web forms: refusal screen enforced by types (one bare admin read allowed), parsers for every page, whole-form writes with read-back, four-module RF saves, supervisor with drift, write limits, reboot and Manual-mode bookkeeping. The program-table patch (`table_patch`): one visit to the unit over telnet and FTP as a step machine with every guard of the manual tool, a closed set of operations, the schedule (start, a boot, every 6 h, back-off), all without I/O |
| Program-table patch in the server | The supervisor's thread keeps the one-instruction patch of `mux_sync` in the unit's RAM (SPEC §10.4), in any mode, on by default (`[modulator.program_table]`); `device_table_patch_*` metrics, the alarms `TablePatchTrouble` and `ProgramTableUncleared`; `--check --device` looks at it. Run against the emulated unit (the firmware's `mux_sync` in the Nios II emulator behind telnet and FTP servers): written once, left alone when in place, written again after a boot. Run against the real unit on 2026-12-02 (corruption-48 §10, the last sections): found in place and left alone, written again after a boot, written again after `mux_sync` was killed and started by hand without a boot, nothing written and `TablePatchTrouble` raised while there was no `mux_sync`. Not produced on the real unit: a visit that ends `Refused` (another firmware or binary, a foreign word at the instruction), and the six-hour timer itself (the visits were the start's and the retries') |
| On the plant | Supervisor in report mode, polling as the box's read-only Guest; carriers 1 (GIGE1) and 9 (GIGE2) on air; the box's syslog sent to the log store; slot-to-FPGA mapping confirmed for both input FPGAs |
| Monitoring | Stream Info compared with each carrier's lineup; Diagnostics oversubscription and TS sync errors; absent inputs; every device metric exported (per-carrier bitrate, timestamp and TS sync errors, RF lock, temperature, active alarms); the event log forwarded as structured events |
| RF probe (`tb-probe`) | HDHomeRun replies parsed and judged; the HDHomeRun is on the plant and used by hand for RF captures (§1.6d); the adapter is not built |

## 2. Not built

| Area | What is needed |
|---|---|
| RF probe adapter | `hdhomerun_config` driver and captures in the server (the HDHomeRun is on the plant) |
| Emergency alerts | Not designed beyond the digest |
| H.264 on the card | NVENC or VA-API behind `encode::ProgramEncoder` (the trait is codec- and place-neutral) |

## 3. Open questions

| Item | Answered by |
|---|---|
| E-AC-3 on the EQAM-420B: what its FPGA does with E-AC-3 frames (it parses AC-3 sync in audio PES), and what Stream Info prints for stream_type 0x87 (the server expects "Unknown", inferred from `streaminfo.cgi`'s labels) | One E-AC-3 track on the plant, the self-check and the supervisor's Stream Info comparison, then a TV |
| 7.1 on the EQAM-420B: what its FPGA does with a PES of two E-AC-3 syncframes, the second a dependent substream | One 7.1 track on a parameterized service on the plant, the self-check, Stream Info, then a TV |
| Which receivers tune a service_type 0x07 channel; whether they accept its component list (length_of_details 0 for MPEG-2, H.264 and AC-3; max_channels 8 for a 5.1 E-AC-3 decoder) and use the AC-3 alternate list (A/71 Annex B) | First TV test; keep an ordinary 0x02 channel of the same program meanwhile (GUIDE §6) |
| Why the second input FPGA reports no bitrate (`notes/device.md` §11.3) | The RF probe: does slot 9's program reach its RF channel? |
| What the modulator tolerates (datagram sizes, jitter) | Measurement |
| Captions, film mode, channel changes, 5.1 ↔ 2.0 switches (with an E-AC-3 track's PMT change) and rate changes on real TVs | First TV test |
| Which TVs on a plant decode H.264 over QAM | Per plant |
