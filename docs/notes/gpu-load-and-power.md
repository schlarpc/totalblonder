# The encoder's load on the card, and its power (2026-11-27)

Measurements on nixark (RTX 2000 Ada, driver 595.71.05) with the server running three programs
beside every run (1 × 720p59.94, 2 × 480i: 2 % of the card), and the kernel changes they led
to. Tools: `tools/gate/README.md`. Earlier work on the same kernels was done in the CUDA spike
before the port; its conclusions that still hold are quoted where they matter.

## 1. What the questions were

Fewer pictures given up when Plex transcodes on the same card, and fewer watts.

- **Pictures are given up only near capacity.** Next to the running server (three programs),
  12 s each of a real-time and an unthrottled 1080p transcode, a real-time and an unthrottled
  2160p transcode, and unthrottled 2160p tone mapping: no picture given up. Only a synthetic
  process that keeps the compute engine busy with back-to-back 4 ms kernels cost 1.6 %.
  Contexts take turns on the compute engine, so what the encoder loses is a share of time;
  that matters once its own tick needs most of the frame period. The lever is the work per
  macroblock (§2, §3).
- **At a small line-up the watts are a floor, not work.** The server's three programs draw
  16 to 17 W at 2 % utilization; the card idles at 6.5 W without a context. The work per
  macroblock hardly shows in that. The lever is the card's clock (§4).

## 2. Where the kernels wait

`ncu_profile.sh` (4 × 1080i, 70 launches) and `ncu_lines.py`, which joins Nsight Compute's
per-instruction warp samples with the image's line table. Before the changes:

| Kernel | Share of kernel time | The line with the most samples | Its share of the kernel's samples | Sectors asked for / needed |
|---|---|---|---|---|
| `k_xf` | 32 % | the store of a coefficient | 10 % | 2.9 |
| `k_me` | 27 % | spread over the reference loads | – | – |
| `k_quant` | 14 % | the load of a coefficient | 69 % | 6.5 |
| `k_mvsmooth` | 6 % | the reference loads of the half-sample fetch | 59 % | – |
| `k_ent_pack` | 5.5 % | the load of a level | 48 % | 4.2 |
| `k_recon` | 4 % | the load of a level | 41 % | 3.2 |

`coef` and `lev` held one plane per coded position. A thread per block walks its block's mask
and reads position after position; the threads of a warp are at different positions, so each
read asked for a sector of its own.

## 3. What changed, and what it gave

Free-running macroblocks per second, `gate-bench --mode free`, builds interleaved round by
round, each against the build before it. All of them leave the coded streams byte-identical.

| Change | 1080i | 1080p | 720p | 480i | mixed |
|---|---|---|---|---|---|
| `coef`, `lev` dense per block, blocks in groups of 32, values eight by eight (`tb_kernel_abi::lev_at`); `k_xf` enumerates luma blocks two by two (32 contiguous pixels per row and warp) | +8.3 % | +9.6 % | +11.2 % | +14.9 % | +8.2 % |
| `k_xf` in blocks of two warps instead of eight (`XB` 32 → 8: the barrier between its passes) | +2.5 % | +3.3 % | +3.3 % | +2.2 % | +0.9 % |
| All of it against the start, five rounds | +11.8 % | +13.0 % | +14.1 % | +19.3 % | +9.8 % |

Of the first row, measured in steps: the layout with the values one by one +3.0 to +9.2 %,
the luma pairs +1.5 to +3.3 % on the single formats (nothing on the mixed line-up), the
values four by four another +2.0 to +3.3 %, eight by eight +0.4 to +0.9 %.

Paced, 56 × 1080i with the deadline policy, competitors for 10 s each, two runs per build
(before the `XB` change):

| | Tick alone | Unthrottled 2160p transcode: pictures given up | Unthrottled 2160p tone mapping | Unthrottled 1080p, real-time 2160p |
|---|---|---|---|---|
| Before | 22.4–23.0 ms (0.67–0.69 of the period) | 38.0 %, 39.3 % | 4.2 %, 6.4 % | 0 |
| After | 19.7–20.1 ms (0.60) | 25.6 %, 28.2 % | 0.0 %, 0.9 % | 0 |

Power at a fixed paced line-up fell by about 1 W (16 × 1080i 28.4 → 27.4 W, 40 × 1080i
51.2 → 50.2 W, the same two builds) while the busy share fell by a tenth: the watts follow the clock more than the
work (§4).

Tried and left out:

| Experiment | Result |
|---|---|
| A block's 64 values in one run (no interleaving) | +2 to +9 %: less than the interleaved layout, whose readers coalesce |
| Values one by one, four by four, sixteen by sixteen inside a group | eight is the knee: one by one 2.5 to 4 % behind it, four 0.4 to 0.9 %, sixteen 0.1 to 1.1 % |
| `k_quant` reads its coefficients four at a time (the reads under way together) | +0.2 to +0.8 %, inside the scatter |
| `k_xf`'s coefficient loops unrolled | 0 |
| `k_xf` in blocks of one warp, of four | −3 to −5 % against two (the limit of blocks per SM); four: 1 % behind two |

Still true from the spike's log: more warps per SM do not make `k_me` faster (five
experiments), per-thread early exits do not pay, and a power cap (`nvidia-smi -pl`) changes
nothing at a fixed line-up.

What is left, by the same profile: `k_xf` 34 % and `k_me` 30 % of kernel time. In `k_xf` the
reference and source loads are 17 % of its samples, the barrier 7 % before the `XB` change,
the coefficient stores 5 % (still five times the sectors: eight threads of a block store by
rank), the histogram's 64-bit shifts 9 % of its instructions. `k_me` waits for reference
loads in every stage; nothing in it stands out.

## 4. The clock

`nvidia-smi --lock-gpu-clocks=210,MAX` (root; `--reset-gpu-clocks` undoes it) caps the clock
of the compute engine. The card otherwise runs every burst of work at 2130 to 2430 MHz.

| Load | Default | Cap 1500 MHz | Cap 1000 MHz |
|---|---|---|---|
| The server's three programs | 16.9 W | 13.6 W | 13.0 W (600 MHz: 12.9 W, 300 MHz: 12.7 W) |
| 16 × 1080i paced | 27.5 W, tick 5.9 ms | 22.0 W, tick 7.5 ms | 21.6 W, tick 10.6 ms |
| 40 × 1080i paced | 48.6 W, tick 14.0 ms | 34.8 W, tick 20.8 ms | 35.8 W, tick 28.6 ms (one picture given up) |
| Unthrottled 1080p transcode alone (h264 → `scale_cuda` → `h264_nvenc`) | 898 fps | 610 fps | – |
| Unthrottled 2160p transcode alone | 404 fps | 295 fps | – |

A cap of 1500 MHz saves a fifth to a quarter of the card's draw at the same work; below it
nothing more. It costs about a third of peak throughput, for the encoder and for a transcode
alike, so a fixed cap trades capacity (and pictures given up while Plex bursts) for watts. A
cap that follows the load would keep both: lowered while `video_tick_max_microseconds` is a
small share of `video_tick_period_microseconds`, lifted when it is not. Not built.

## 5. Side effects of measuring next to the server

Nsight Compute holds the card while it profiles: each `ncu_profile.sh` run cost the running
server about 20 pictures (repeats; its programs were color bars). The paced runs at 56 ×
1080i with unthrottled competitors cost it about a thousand. Free runs and the gates cost it
none. It stepped no program down, and its counters were level again afterwards.

## 6. The AMD card of a desktop (bagel, RX 7900 XTX, ROCm 7.2, 2026-11-28)

The same pass on the card that serves the developer's desktop (Wayland, radeonsi on the same
card; amdgpu with hardware scheduling and wave save/restore, the defaults). There is no
Nsight Compute here: the tools are the stage times, the per-tick log and interleaved builds.

### 6.1 Does the encoder starve the desktop?

`gfxprobe.py` draws a desktop-like frame on the card's graphics queue and waits for it. Its
frame times next to the encoder:

| Encoder | Trivial frame (0.4 ms alone): p99, max | Frame of 3.3 ms alone: median, p99, max of a second |
|---|---|---|
| none | 0.7 ms, 0.7 ms | 3.3, 3.6 ms |
| paced, 16 × 1080i (tick 8 ms of 33) | 0.8 ms | 3.6, 4.3, 4.5 ms |
| paced, 48 × 1080i (tick 20 ms of 33) | 0.8 ms | 3.3, 4.4, 5.1 ms |
| free-running, 16 × 1080i | 1.2 ms, 1.4 ms | 3.2, 4.3, 4.5 ms |
| free-running, 48 × 1080i (10 ms of kernels back to back per tick), probe at 240 Hz | 3.1 ms (p99) | – |
| every free run of the comparisons below (50 runs, probe at 120 Hz) | worst p99 1.5 ms, worst max 2.3 ms, none over 8 ms | – |

The card runs the graphics queue beside the compute queue: a frame waits one to three
milliseconds more, whatever the encoder's load, and a frame that has work of its own is
stretched by a third at most. No launch of the encoder is long enough to matter (the longest
are a few milliseconds), so there is no place where giving the card up would give the desktop
anything, and none was built. What would change this: a kernel that runs for tens of
milliseconds, or a driver without wave save/restore. The probe runs beside every bench run on
this machine so that either shows.

On NVIDIA the question is the other way round (who takes time from the encoder): contexts
take turns in slices of about 2 ms whatever the encoder queues, so a gap left by the encoder
gives a transcode nothing it does not already get (§1; spike notes on time-slicing).

### 6.2 What stalls the encoder here

Free-running, every run has one tick of about 100 ms some 0.4 s in, and the 50 ticks after it
fall from 20 ms back to 5. It is not the card's clock (it follows the stall; forcing the
performance level high changes nothing) and not the desktop: the driver's eviction counter of
the process (`/sys/class/kfd/kfd/proc/PID/stats_*/evicted_ms`) grows by 90 ms at that tick.
The compute driver evicted the process's queues and restored them after its fixed 100 ms.
During such a run the kernel compacted memory (`compact_stall` 11, `pgmigrate_success` 66,000
in two seconds; the machine had 3 GB free of 62): migrating pages the driver mirrors is one
of the things that evict. No call of the process coincides with it. For a paced server this
is three late ticks whenever the host compacts; not investigated further (does it happen on
a host with free memory; would locked or huge pages for the host arena prevent it).

Because of it, means over a short run mean little on this card: the bench prints the ratio of
median ticks, and runs of 15 s of video. Identical builds differ by up to 1.4 % that way.

### 6.3 Thread blocks

| Change | 1080i | 1080p | 720p | 480i | mixed |
|---|---|---|---|---|---|
| Layout and luma pairs of §3 (`XB` still 32), two series | −0.5 to +4.4 % | – | +2.6 to +3.8 % | +1.5 to +2.5 % | +2 % |
| `k_xf` in blocks of 8 (two waves of 32), the NVIDIA choice | −22 % | −25 % | −20 % | −19 % | −17 % |
| `k_xf` in blocks of 64 | +2.8 % | – | +6.1 % | +3.7 % | +4.6 % |
| As committed (`XB_HIP` 64) against the start, five rounds | +5.8 % | +4.9 % | +6.5 % | +6.1 % | +8.9 % |
| `k_me` in blocks of 256 or 512 threads instead of 64 | +4.5 % | – | 0 | +0.5 % | −1 to −2.4 % |
| The other kernels in blocks of 1024 instead of 256 | −0.8 % | – | −1.3 % | +0.4 % | −0.4 % |

(Rows two and three against the start, with the layout.) What the RTX 2000 Ada gains from
small blocks in `k_xf` this card loses several times over, so the block size is chosen per
card (§6.4). The other block sizes do not matter here. (2026-12-02: what this card lost with
small blocks was 24 KB of shared memory that every block of `k_xf` carried beside its own;
without it the four sizes are within 3 % of each other: §9.5.)

### 6.4 The size is timed at start

Two cards, two answers, and neither is a property of its vendor: the NVIDIA figure is the RTX
2000 Ada's (sm_89), the AMD one the RX 7900 XTX's (gfx1100), and the AMD image is built for
eight targets. So the transform kernel exists in four sizes (`k_xf` with 8 blocks, `k_xf16`,
`k_xf32`, `k_xf64`: the same body, shared memory for its own size each) and the host chooses.
One kernel with shared memory for the largest size was tried first: launched with 8 blocks it
costs the RTX 2000 Ada 5 to 7 % (fewer blocks fit an SM).

`tb_engine::calibrate` times the sizes at start: the real encoder on the line-up's sessions
(up to four 1080-line pictures per tick), a moving synthetic picture, 24 ticks per size, the
sizes in turn for two to four rounds of which the first only warms the card; the median tick
decides, and a size replaces the device's usual one only when it is 3 % faster. The server
does it before its time base is set (`video.transform_blocks = "auto"`, the default; `"usual"`
or a number skip it); `tb-m2venc --xf-blocks auto` prints it:

| Card, line-up | 8 | 16 | 32 | 64 | Chosen |
|---|---|---|---|---|---|
| RTX 2000 Ada, 16 × 1080i (two runs) | 3.01, 2.97 ms | 3.02, 2.98 | 3.10, 2.99 | 3.22, 3.17 | 8 |
| RTX 2000 Ada, 96 × 480i | 3.09 | 3.14 | 3.12 | 3.29 | 8 |
| RTX 2000 Ada, 1 × 720p | 0.231 | 0.227 | 0.227 | 0.231 | 8 (usual; no size 3 % faster) |
| RX 7900 XTX, 16 × 1080i (two runs) | 4.55, 4.56 ms | 3.65, 3.72 | 3.18, 3.20 | 3.12, 3.07 | 64 |
| RX 7900 XTX, 96 × 480i | 4.52 | 3.74 | 3.28 | 3.20 | 64 |
| RX 7900 XTX, 2 × 480i | 0.902 | 0.919 | 0.898 | 0.896 | 64 (usual) |

(Timed with up to eight 1080-line pictures and three counted rounds, which took 0.5 to 4.6 s;
the limits are now half of that.) Of the block sizes tried, this kernel's is the only one that
mattered on either card (§3, §6.3). The forms of the motion kernels are timed after it (§7).

### 6.5 Paced ticks are slower than free-running ones

16 × 1080i: 4.9 ms per tick free-running, 7.8 ms paced. Between ticks the card drops its clock
(to 35 MHz within tens of milliseconds) and every tick starts on the way up. With
`power_dpm_force_performance_level` set to `high` the paced tick is 5.6 ms and the card draws
90 W instead of 69 to 78 W at that line-up; the power profile `COMPUTE` changes nothing. A
setting of the machine, left at `auto`.

## 7. The motion kernels' sums: two NVIDIA cards disagree (2026-12-01)

The motion kernels (`k_mbstat`, `k_me`, `k_mvsmooth`) add up absolute differences of packed
pixels, four bytes at a time (`sad4w`). NVIDIA's instruction for it takes a running sum
(`vabsdiff4 ... add`). A contributed change fed it the previous sum, within a row of sixteen
pixels and from call to call, instead of adding the four results with ordinary additions.
The coded streams do not change.

**RTX 3090 (sm_86), the contributor's measurement.** Aggregate throughput of seven staggered
1080i29.97 sessions, 15 Mbit/s each, GOP 15, two B pictures, input on the card, two short
clips: 4,209 to 4,606 pictures/s (+9.4 %) and 4,492 to 4,853 (+8.0 %), medians from separate
benchmark rounds with live channels on the card. Of that, carrying the sum between calls was
1.4 to 1.5 %; at one session that step gave under 1 %.

**RTX 2000 Ada (sm_89, nixark), next to the live server.** The same change is slower:

| Measurement | With the running sum, against without |
|---|---|
| `gate-bench --mode free`, 1080i, five interleaved rounds | 0.972 of the throughput (0.969 to 0.977 by round) |
| the same, 720p, 480i, mixed | 0.984, 0.982, 0.983 |
| 7 × 1080i staggered at 15 Mbit/s, input on the card, two clips, four rounds | median tick 1.1 to 2.6 % longer |
| 1 × 1080i, the same | median tick 7.5 to 9.5 % longer (search and transform 0.28 against 0.32 ms) |

On the RX 7900 XTX (HIP) there is no such instruction and both are the same code.

**So both forms are in the image and the host chooses** (`tb_device::kernel::Sad`: `k_mbstat`,
`k_me`, `k_mvsmooth` are the plain form, `k_mbstat_acc`, `k_me_acc`, `k_mvsmooth_acc` the
accumulated one; one template each in `kernels.h`). In one image on the RTX 2000 Ada each form
runs as its own build did (7 × 1080i: median tick 2.67 to 2.73 ms plain against 2.67 to 2.76
before the change, 2.78 to 2.81 accumulated against 2.76 to 2.79 for the change alone), and
1080i, 1080p, 720p and 480i streams are byte-identical between the forms. The plain form is
the usual one of CUDA (it is the faster one on the card this project runs on); `[tuning.gpu]
motion_sums = "auto"` takes what `tb_engine::calibrate` timed, after the transform kernel's
sizes and by the same rule (3 % faster than the usual form, or the usual form stays).
`tb-m2venc --sad auto|plain|accumulated` does the same for a run.

The timing next to the live server (a card that also serves Plex) once chose the accumulated
form on the RTX 2000 Ada: the plain form's ticks read 2.73 ms against 2.26 ms for the same
kernels a second earlier. The measure of a choice is now the median tick of its fastest
counted round, not of all its ticks together: another user of the card makes a round slower,
never faster. After that, 24 timings of 24 (4 × and 1 × 1080i) kept the plain form (2.22 to
2.45 ms against 2.28 to 2.55 at 4 × 1080i; 0.63 to 0.69 against 0.66 to 0.71 at one). The
sizes of the transform kernel, four choices in the same time, get one counted round at that
line-up, and next to the live server 2 of 12 timings still chose 64 blocks over 8 on one slow
round of 8; `totalblonder --calibrate` runs with the server stopped, where that was not
measured. A timing of both takes 1.9 s at 1 × 1080i and 4.4 to 5.0 s at 4 × 1080i on that
card.

Not measured: the accumulated form on any other NVIDIA card than the RTX 3090 (which the
image did not load on until §8).

## 8. One image for every card: PTX on NVIDIA, a bundle on AMD (2026-12-01)

The CUDA image was a cubin for sm_89: machine code for the RTX 40 series and the Ada cards,
which the driver refuses on any other architecture (the RTX 3090 of §7 ran its own build).
It is now PTX for sm_75 and later (`nvcc -ptx`), which the driver compiles for the card when
the image is loaded. Measured on the RTX 2000 Ada next to the live server, the same sources
both ways:

| | sm_89 cubin | PTX (sm_75) |
|---|---|---|
| A two-picture run, first load after a new build or driver | 0.33 to 0.47 s | 2.58 s |
| The same, the driver's cache warm | the same | 0.33, 0.34 s |
| Median tick, 1 × 1080i (three rounds) | 0.454 to 0.455 ms | 0.457 to 0.461 ms |
| Median tick, 7 × 1080i | 2.665 to 2.686 ms | 2.664 to 2.701 ms |
| `gate-bench --mode free`, PTX against cubin by median tick | | 1080i 0.997, 1080p 0.993, 720p 0.998, 480i 1.008, mixed 0.995 |
| Golden cases on the card | equal | equal |

(The card was busy during the `gate-bench` run: 45 of 91 runs were disturbed and repeated or
marked; 2 of 5 rounds of 1080i were clean.) So the cost is the compilation, 2.2 s, once per
build of the kernels and driver, if the driver can keep its result: its cache is
`~/.nv/ComputeCache` unless `CUDA_CACHE_PATH` names another place, and the service has no
home directory, so the NixOS module sets `CUDA_CACHE_PATH` to `cuda-cache` in the state
directory. `-fmad=false` reaches the PTX as explicitly rounded multiplications, so the float
kernels stay bit-exact. Nsight Compute's per-line join (`ncu_lines.py`) takes its listing
from a cubin built beside the image (`.#kernels-device-cubin`), which is no longer the code
that runs.

Not measured: a load on any card but the RTX 2000 Ada (the RTX 20, 30 and 50 series are what
the change is for).

AMD keeps one code object per chip in one bundle (`hipArchs`). The alternatives:

- One code object per family (`--offload-arch=gfx11-generic`) on the RX 7900 XTX, five
  interleaved rounds of `gate-bench --mode free --seconds 15` against the gfx1100 code: by
  median tick 0.842 (1080i), 0.858 (1080p), 0.866 (720p), 0.868 (480i), 0.850 (mixed); a
  second build of the gfx1100 code in the same rounds read 0.997 to 1.008. 13 to 16 %
  slower: not taken.
- SPIR-V (`--offload-arch=amdgcnspirv`, compiled for the card at load like PTX) could not be
  built or loaded with the ROCm 7.2.4 of the pinned nixpkgs: its compiler has no
  `amd-llvm-spirv`, and its `libamd_comgr` is built without SPIR-V support. Not measured.

## 9. Another encoder's kernel ideas, and what the generated code showed (2026-12-02)

nepeat's `mpeg2_cuda` (an FFmpeg encoder for NVIDIA cards, measured by its author on an RTX
3090) records its kernel-level changes with what each gave. Three of them were tried here,
each alone, and the compilers' output was read while doing so, which found more than the
ideas did. Everything below is measured on the RX 7900 XTX of bagel (HIP); **nothing was
measured on an NVIDIA card** (§9.6 says how to). No change alters a coded bit: the golden
cases are equal on the reference adapter and on the card
(`crates/tb-golden/vectors/generate.sh [--device hip] --check`), and the streams of both
line-ups below are byte-identical between all builds.

How it was measured: `tools/gate/kernel_ab.py`, builds in turn over ten rounds. Per round
and build a free run for the tick (its median) and a run with `tb-m2venc --profile-kernels`,
which times every launch by itself on the device (a pair of events around it and a wait for
its stream; the tick of such a run is not the encoder's). Two line-ups on crowd_run: one
1080i session (3000 pictures), and 16 × 1080i + 32 × 720p59.94 + 16 × 480i staggered with the
input on the card, as on the plant. A kernel's figure is its microseconds in the median tick
of a run; the tables give the median of the ten runs and their least and greatest. Other
users of the card took turns with every run (a lock), and compiled beside some rounds of the
first set, which shows in its ranges.

### 9.1 The verdicts

| Change | Her figure (RTX 3090) | Here (RX 7900 XTX) | What became of it |
|---|---|---|---|
| The search window of a macroblock staged in shared memory, the full-sample step and the half-sample steps served from it (her patches 0014, 0019, 0020) | −17 µs a picture | `k_me` +0.5 % for one 1080i session (first form +52 %), twice as long for 64 sessions | Not in the image. A branch has it as `k_me_win` behind `tb-m2venc --me-window` for a measurement on NVIDIA (§9.3) |
| Shared memory of the transform padded against bank conflicts (0013) | 77.7 → 72.1 µs of her kernel | `k_xf64` −0.5 % (one session), −0.3 to −1.1 % (64) | The code: rows 9 and blocks 72 words apart |
| Address arithmetic that loses a pointer's address space (0018: `(uintptr_t)p & ~3`) | −1 to −2 µs a picture | `k_me` within the spread: +0.1 % and +2.6 % on the unrolled search, 0.0 % and −1.0 % on the tree's | Ours has no such arithmetic, but had the same loss by another road: fixed (§9.4) |
| (found) A macroblock record copied and then indexed | – | `k_xf64` −6 to −10 %, `k_mvsmooth` −6 to −14 % | The code: the record read as words |
| (found) On HIP the unrolled row loops of the search live in scratch memory | – | `k_me` −60 to −64 %, the tick −30 to −34 % | The code, for HIP only; the CUDA image is unchanged |

### 9.2 The figures

One 1080i session. Tick in milliseconds, kernels in microseconds per tick; median of ten runs
(least to greatest). Each set against the baseline (`main` at f795405) of its own rounds.

| Build | Median tick | `k_me` | `k_mvsmooth` | `k_xf64` | All kernels |
|---|---|---|---|---|---|
| baseline | 0.793 (0.740–0.916) | 401.8 (366.9–406.3) | 33.0 (29.1–33.7) | 42.4 (39.6–43.0) | 643.9 (591.2–649.0) |
| reference pointers (§9.4) | 0.796 (0.789–0.815) | 402.3 (398.0–407.4) | 33.1 | 42.5 | 646.3 (640.5–650.5) |
| padded `k_xf` | 0.797 (0.786–0.955) | 402.9 | 33.1 | 42.2 (41.7–42.6) | 644.7 (643.3–649.3) |
| window, first form (§9.3) | 1.008 (0.996–1.844) | 612.1 (608.5–615.1) | 33.2 | 42.6 | 855.2 (851.9–863.1) |
| no promotion to shared memory (§9.5) | 0.901 (0.836–2.757) | 402.8 | 126.4 (125.9–126.9) | 50.7 (50.1–52.2) | 749.2 (745.0–751.4) |
| baseline (second set) | 0.790 (0.738–0.793) | 401.0 (366.5–402.9) | 33.2 (29.2–33.6) | 42.5 (39.1–42.9) | 644.8 (586.7–647.1) |
| records as words (§9.5) | 0.786 (0.730–0.793) | 402.2 | 31.1 (26.6–31.6) | 39.9 (39.2–40.4) | 639.8 (564.8–641.4) |
| pointers, padding and records | 0.792 (0.788–0.798) | 402.4 | 31.0 | 40.6 (39.3–43.2) | 642.6 (595.1–646.8) |
| all of it with the row loops (§9.5): the tree | 0.520 (0.495–0.524) | 146.1 (139.7–146.6) | 29.2 (25.8–29.5) | 41.8 (39.2–42.9) | 385.8 (371.9–389.9) |

(The baseline has two speeds on this card, about a tenth apart, in every kernel at once: 367
and 402 µs for `k_me`. The medians are of the slower, usual one.)

16 × 1080i + 32 × 720p + 16 × 480i:

| Build | Median tick | `k_me` | `k_mvsmooth` | `k_xf64` | `k_recon` | All kernels |
|---|---|---|---|---|---|---|
| baseline | 5.460 (5.375–6.133) | 2407.5 (2380.2–2633.8) | 257.0 | 694.3 (690.4–716.7) | 379.1 | 4682.6 (4654.1–4985.1) |
| reference pointers | 5.559 (5.395–5.626) | 2469.2 (2399.1–2632.4) | 254.4 | 692.8 | 379.5 | 4742.6 (4665.6–4960.6) |
| padded `k_xf` | 5.527 (5.348–6.524) | 2375.5 (2352.1–2525.6) | 257.6 | 686.9 (685.4–697.2) | 378.8 | 4647.6 (4624.8–4827.6) |
| window, first form | 8.665 (8.615–8.895) | 5865.7 (5718.0–5935.2) | 217.9 | 692.6 | 380.4 | 8109.5 (7956.8–8177.6) |
| no promotion to shared memory | 5.807 (5.682–6.893) | 2373.6 | 540.6 (537.9–551.0) | 742.2 (738.5–758.7) | 379.0 | 4988.1 (4968.4–5152.9) |
| baseline (second set) | 5.303 (5.281–5.372) | 2296.9 (2281.6–2350.6) | 254.4 (251.7–256.2) | 689.0 (688.0–689.9) | 376.5 | 4559.3 (4544.0–4610.7) |
| records as words | 5.207 (5.195–5.364) | 2300.4 | 218.7 (215.4–220.2) | 619.6 (617.6–623.1) | 377.0 | 4460.1 (4448.4–4498.2) |
| pointers, padding and records | 5.228 (5.211–5.314) | 2319.6 (2307.2–2372.9) | 218.3 | 617.7 (615.5–620.3) | 376.3 | 4476.8 (4459.5–4527.1) |
| all of it with the row loops: the tree | 3.675 (3.666–3.711) | 919.9 (918.1–923.1) | 160.6 (159.8–160.8) | 619.0 (616.6–619.9) | 280.6 (279.8–280.9) | 2927.2 (2920.9–2933.7) |

(`k_mvsmooth` and `k_recon` are the same code in the last two rows and still a quarter
shorter in the last: with the search's 1.9 KB of private memory per thread gone, the kernels
launched after it run faster. Not looked into.)

### 9.3 The search window in shared memory

Hers is one warp per macroblock: 32 lanes share one window of 22 rows of 7 words, loaded
with a few coalesced loads. Ours is one thread per macroblock, so the adaptation is a window
per thread: 22 rows of six words (528 bytes), 34 KB for a block of 64 threads, written once
around the vector of the half-resolution level; the full-sample step, the half-sample ring
and the half-sample steps of both fields read their rows from it where they lie inside and
from the plane where they do not (a temporal or second field seed that won). Word k of
thread t is at `k * 64 + t`, so the threads of a warp, which are at the same k, are on 32
different banks.

Two forms were timed. The first, on the baseline's unrolled search: `k_me` 612 against 402 µs
for one session and 5866 against 2408 for 64 (the tables). The second on the tree's search
(§9.5), with the block's shared memory at the window's 34 KB (the first form's block held
58 KB: §9.5), `k_me_win` against `k_me` in one binary, ten rounds:

| Line-up | Median tick, usual | Median tick, window | `k_me` | `k_me_win` |
|---|---|---|---|---|
| One 1080i | 0.520 (0.516–0.529) | 0.522 (0.519–0.550) | 146.5 (146.0–146.8) | 147.3 (146.5–147.7) |
| 16 × 1080i + 32 × 720p + 16 × 480i | 3.724 (3.659–3.925) | 4.688 (4.557–27.052) | 920.7 (918.2–924.3) | 1877.1 (1873.3–1881.1) |

A card with one session's macroblocks is not full; with 64 it is, and a block that holds
34 KB of shared memory leaves room for few blocks beside it. The arithmetic is the same on
NVIDIA: three such blocks fit the 100 KB of shared memory of an Ada SM, where the registers
of `k_me` allow seven.

So it is a trade of shared memory against occupancy whose sign changes with the load, a
second motion kernel to time at every start, and a loss at the load that matters on the one
card measured. It is not in the image. The branch `idea-kern-me-window` (one commit on top of
this work) has the two kernels (`k_me_win`, `k_me_win_acc`) and `tb-m2venc --me-window`.

### 9.4 Pointers that lose their address space

Her kernels masked an address through `uintptr_t` to align it, and nvcc then emitted generic
loads (`ld`: the address space decided at run time) for every load through it. Ours align
the offset, not the pointer (`x & ~3`, then `row + a`): `uintptr_t` appears nowhere in the
kernels. The PTX still had 80 generic loads, 40 each in `k_me` and `k_me_acc`, all in the
half-sample fetches of the bidirectional sums: `me_body` kept the two reference planes in an
array indexed by the reference (`refy[r]`, filled in the loop over the references), the array
lived in local memory, and a pointer read back from local memory has no address space. hipcc
does the same: 24 flat loads (`flat_load`, AMD's generic form) in `k_me`. With the two
pointers computed from the kernel's arguments, the PTX has no generic load and the gfx1100
code no flat one.

On the RX 7900 XTX it makes no difference that the spread does not cover: `k_me` 402.3
against 401.8 µs and 2469 against 2408 µs on the unrolled search (the tables), and on the
tree's search, ten rounds with the change and without it, 146.4 (146.0–146.8) against 146.4
(146.0–146.6) µs for one session and 931.7 (920.3–968.2) against 941.0 (920.8–989.2) µs for
64, the median tick 0.519 against 0.520 ms and 3.753 against 3.784 ms. On NVIDIA it is not
measured, and it is not free of doubt there: nvcc's code for sm_89 (the cubin of `.#kernels-device-cubin`, read with `nvdisasm`;
the driver's own compilation of the PTX may differ) uses 139 registers for `k_me` where it
used 128, which is 14 warps of the kernel in an SM instead of 16. The earlier finding that
more warps do not make `k_me` faster (§3) says that should not matter.

How to look: `grep -cE '^\s+(ld|st)\.(v[24]\.)?[usfb](8|16|32|64)\s'` on the PTX counts the
generic loads and stores (0 now); `llvm-objdump -d --mcpu=gfx1100` on the code object that
`clang-offload-bundler --unbundle` takes out of the bundle shows `flat_load`, `scratch_load`
and `ds_load`.

### 9.5 What the generated code showed

**A copied record that is then indexed lives in memory.** `k_xf` and `k_mvsmooth` copied a
macroblock's `MbInfo` into a variable and indexed its vectors by a value of the thread (the
field of a line, the direction). Such a copy cannot be kept in registers. nvcc puts it in
local memory. hipcc moves it into shared memory, for every thread a block may have: 24 bytes
× 1024 = 24 KB a copy, which the block then holds whatever it uses. `k_xf` held 26.6 KB with
blocks of 8 (2 KB of it its own) and 41 KB with blocks of 64; `k_mvsmooth`, which declares no
shared memory, 48 KB. Now both read the record's words where they lie (`mbinfo_flags`,
`mbinfo_mv`): no copy, less to load, and each kernel holds the shared memory it declares.
`k_xf64` −6 % and −10 %, `k_mvsmooth` −6 % and −14 % (one session, 64). In nvcc's sm_89 code
`k_xf` loses its 2 loads from and 3 stores to local memory and 3 of 55 global loads, and
`k_mvsmooth` goes from 712 instructions and 80 registers to 488 and 64.

It also explains §6.3. The transform kernel's block size mattered on this card (blocks of 8
were a fifth slower than blocks of 64) because every block carried the 24 KB whatever its
size. Without them the timing of §6.4 reads 0.972, 0.968, 0.972, 0.978 ms for 8, 16, 32 and
64 blocks at one 1080i session and 1.77 to 2.01, 1.77, 1.76 to 1.78, 1.82 at four (the
baseline in the same minutes: 1.65, 1.57, 1.51, 1.50 and 3.38, 2.87, 2.65, 2.64). The sizes
are within the 3 % a choice must gain, so 64 stays the usual size of HIP and a timing may
keep it or take 16 or 32.

The other way to stop the promotion, `-mllvm -disable-promote-alloca-to-lds` with the
sources as they were, moves the copies to scratch memory instead, which is far slower:
`k_mvsmooth` 33 → 126 µs, `k_xf64` 42 → 51 µs (the rows "no promotion"). Not taken.

The search had one such copy left, the previous picture's record of the macroblock for the
temporal predictor (`MbInfo pm`, indexed by its direction). ROCm's clang kept it out of shared
memory; nixpkgs' clang 22, which compiles the image since 2026-12-04 (ROCm's is built for
Skylake and cannot run on a CPU without AVX2), gave `k_me` and `k_me_acc` 24 KB of it each.
On hd64 (`kernel_ab.py`, five rounds): `k_me` 2399 → 3975 µs a tick, the median tick 8.95 →
10.47 ms. Read as words (`mbinfo_flags`, `mbinfo_mv`) it is gone: `k_me` 2392 µs, the tick
8.96 ms, the golden cases the same on the reference adapter and on the card. A kernel's
shared memory is in the code object's notes (`llvm-readelf --notes`,
`.group_segment_fixed_size`): any kernel there that declares none has such a copy.

**On HIP the rows of the search stages must stay loops.** The four row loops of the search
(18 rows of six words at full resolution, twice; 10 rows at half resolution and in the field
seed) were unrolled with `#pragma unroll`. hipcc then issues the loads of a stage's rows ahead
of their use and parks the words in scratch memory until the sums take them: for gfx1100
`k_me` had 572 spilled registers, 1.9 KB of private memory per thread and about 800 loads
from scratch memory in 12,200 instructions. With the loops kept (`#pragma clang loop
unroll(disable)` under `__HIP__`) it has none and 80 bytes, and takes 146 µs instead of 402
for a 1080i picture and 920 instead of 2320 µs for the 64 sessions. Keeping only the two
18-row loops gives the same time (146.3 µs in single runs) and leaves 66 spills; all four are
kept. The PTX is the same but for line numbers, and nvcc had no such trouble: its sm_89 code
keeps the unrolled rows in 139 registers, with 29 loads from local memory in 9400
instructions.

Left on this card: `k_recon` keeps its 64 coefficients in scratch memory (272 bytes of
private memory; 281 µs of the 2927 at 64 sessions), and it and `k_mvsmooth` run a quarter
faster after a `k_me` without private memory than after one with it, for a reason not
looked for.

Seen in nvcc's sm_89 code and not followed: `k_me_acc` uses 255 registers, the most a thread
may have, against 139 for `k_me` (4 blocks of 64 threads in an SM against 7), which may be
why the accumulated sums lose on the RTX 2000 Ada (§7).

### 9.6 Hers that ours lacks, and the NVIDIA measurement

Speed techniques of her kernels, with her figures:

| Technique | Her figure | Here |
|---|---|---|
| The search split into kernels (coarse, refine, field, bidirectional), a warp per macroblock, with `__launch_bounds__` (96 or 128 threads) | none for the split | Ours is one kernel, one thread per macroblock, no launch bounds. Not small; not tried. Launch bounds alone are small and change what nvcc may spend in registers: for a measurement on NVIDIA |
| Tables that every lane reads at the same index in constant memory (`__constant__`) | none | Ours reads `Tables` through a pointer into device memory. Not tried |
| The source's quarter-size plane written by the kernel that loads the picture (0022) | −2.4 to −3.1 µs a picture | Ours pads and builds the pyramid in kernels of their own (`k_pad_rows` 29 µs and `k_pyr` 12 µs of a 1080i tick here, most of it the launch). Not tried |
| The coarse search loads each reference word once for four candidates (0012) | 30 → 23 µs a call | Ours does (level 2 of `me_search`) |
| The sums carried in the difference instruction (0017) | −2.4 µs a picture | Ours has both forms and times them (§7) |
| A reference's quarter-size plane made once (0021) | −7 µs a picture | Ours keeps the pyramid per reference |
| Her three streams (pack and concatenation beside the next search, uploads on their own) | −24 and −6 µs a picture | Out of scope: ours batches sessions |

What wants a measurement on the RTX 2000 Ada, in the order of doubt: the reference pointers
(11 more registers in nvcc's code against 40 generic loads), the padded shared memory of
`k_xf` (eight single-word stores without conflicts where there were two four-word stores
with eight threads to a bank), the records as words (less memory traffic by every count;
no doubt of the sign), and, from the branch, `k_me_win`. With the server stopped or beside
it as in §7, two builds of `tb-m2venc` (this tree and f795405):

    python3 -I tools/gate/kernel_ab.py --device cuda base=OLD/bin/tb-m2venc new=NEW/bin/tb-m2venc

and for the window, from a build of the branch:

    python3 -I tools/gate/kernel_ab.py --device cuda usual=WIN/bin/tb-m2venc window=WIN/bin/tb-m2venc,--me-window

Each kernel alone is `tb-m2venc --device cuda ... --profile-kernels`.
