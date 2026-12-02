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
card (§6.4). The other block sizes do not matter here.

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
