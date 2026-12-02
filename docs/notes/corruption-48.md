# "Corrupts the config above 48 channels" — static root-cause hunt (fw 1.1.13)

Scope: static analysis of the 1.1.13 userland (byte-identical on the live unit), plus the saved
device captures in `work/device/`. Nothing was sent to the device.

Names. The letters A to D are this note's own. Outside it, D is called by what it is: the
program table that overruns its memory, and the fix of section 10 the program-table patch
(`docs/SPEC.md` §10.4, `[modulator.program_table]`, `tb_eqam::table_patch`,
`tools/tablepatch/`, which was `tools/defectd/` when sections 9 and 10 were written).

Legend: **[P]** proven from the objdump disassembly. **[D]** read from the Ghidra decompilation and
spot-checked. **[L]** matches saved live-device data. **[I]** inference. **[E]** (section 10
only) shown by emulating the real binary with fake hardware. Addresses are in the
`tools/bflt.py` images (base 0x10000000). EEPROM offsets are offsets in the 8 KB image.

## 0. Verdict

No code path in 1.1.13 fails at a stream *count* of 48, and nothing is dimensioned 48, 12 QAMs or
3 modules. The model string is a constant 64 [P streamconfig.cgi 0x10006eec `movi r17,64`]. The
report is therefore not explained by one "48" constant. Three real defects were found that an
installer would describe that way. Which of them the friend saw is **inference**.

| # | Mechanism | Status | Why it reads as "over 48" |
|---|---|---|---|
| A | `qamconfig.cgi` uses one mode-dependent offset for both RF-channel tables. In SPTS mode a QAM Config save for RF module 2, 3 or 4 writes 4 bytes outside the MPTS table. For **module 4 (streams 49–64) they land in Unit Name and Unit Location**. In MPTS mode it overwrites SPTS RF channels of other modules, and `mux_sync` later retunes modulators from those bytes. | **Confirmed [P]**, fingerprint matches the live export exactly [L] | Module 4 is the only one whose stray bytes hit fields shown on every page. |
| B | `update_config` (boot, Automatic mode) parses `/tmp/config_file.dat` as CSV, zero-fills every stream that has no line, and writes the result over the EEPROM stream table. The live unit holds a **48-line** file and is in Automatic mode. | **Confirmed [P]** for the code; effect on this unit in SPTS mode is [I] (unit is in MPTS mode now) | Streams 49–64 are wiped at every boot; streams 1–48 are replaced by mis-parsed values. |
| D | (The program table's overrun. Antidote: section 10, the program-table patch.) `mux_sync` rebuilds its per-stream program/ES table every 30 s but clears only `count*4` bytes of it, and appends ES entries with no limit. The write position of every streaming program moves forward 8 bytes per elementary stream per pass, through the following records and then past the end of the 0x24200-byte heap block. This CPU has no MMU, so that is other processes' or kernel memory. | **Defect confirmed [P]**; that it ends in config corruption is [I] | The table is laid out for 64 streams. Streams 1–48 have 16 unused records (37 KB) behind them; streams 49–64 have little or none. In MPTS mode more programs mean more moving write positions. |
| C | Vendor-acknowledged FPGA I2C fault, "EEPROM corruption of IP address", fixed in 1.1.13. | Not analyzable here (FPGA). Residue in the EEPROM suggests it, see 4.3 | Unknown. Could be the original source of the folklore. |

Operational context added later by the owner: the friend ran her unit in **MPTS mode** and probably
made the 48-line file herself on 2026-09-07 while setting this unit up. That makes D the best fit
for her report (it is the only defect found that acts in MPTS mode during streaming and scales
with the number of programs), demotes B to "what her file does to this unit", and leaves A as a
separate, real bug.

Confidence: A, B and D exist as described — high. That A or B is *the* reported bug — medium/low;
A is my first pick for a unit that was configured through the web UI, B for this particular unit
as it stands today.

## 1. Mechanism A — QAM Config save writes through the wrong table index

### Code
`qamconfig.cgi` main (0x100000ec), handler for `qam_saved=1` + `outputChannelA`. `r21` = slot
(0..3), `r19` = stream count (64 in SPTS, 16 in MPTS, from 0x10005a20), `fp` = sp+4, EEPROM image
at sp+688 = fp+684.

```
100002a8  mov  r2,r19            ; count
100002c0  srai r2,r2,2           ; count/4  -> 16 (SPTS) or 4 (MPTS)
100002cc  mul  r2,r21,r2         ; slot * (count/4)
100002d8  slli r2,r2,5           ; * 0x20
100002e8  add  r2,r2,fp
100002f8  stb  r17,829(r2)       ; 829-684  = 0x091  SPTS rec RF CH, 16 stores 0x091..0x271 step 0x20
10000344  stb  r17,2877(r2)      ; 2877-684 = 0x891  MPTS rec RF CH (channel A)
100002ec  stb  r7,2909(r2)       ; 0x8B1 (B)
100002f4  stb  r6,2941(r2)       ; 0x8D1 (C)
1000030c  stb  r3,2973(r2)       ; 0x8F1 (D)
```
Decompiled: `iVar3 = slot * (count >> 2) * 0x20;` then 16 stores at `0x91 + iVar3 + k*0x20` and 4
stores at `0x891 + iVar3 + q*0x20`. The same offset is used for both tables, but the tables need
`slot*0x200` (SPTS) and `slot*0x80` (MPTS). There is no bound check. `slotNumber` itself is
`atoi()-1` with no range check [D] (UI sends 1–4).

### Bytes damaged
| Mode at save | RF module | SPTS RF CH bytes written | MPTS-table bytes written |
|---|---|---|---|
| SPTS | 1 | recs 0–15 (right) | 0x891,0x8B1,0x8D1,0x8F1 (right) |
| SPTS | 2 | recs 16–31 (right) | **0xA91, 0xAB1, 0xAD1, 0xAF1** = EAS 1 name[2], EAS 1 rec+0x29, EAS 2 name[6], EAS 2 rec+0x2D |
| SPTS | 3 | recs 32–47 (right) | **0xC91, 0xCB1, 0xCD1, 0xCF1** = no descriptor; use unknown |
| SPTS | 4 | recs 48–63 (right) | **0xE91, 0xEB1 = Unit Name[1], [33]; 0xED1, 0xEF1 = Unit Location[1], [33]** |
| MPTS | m (1..4) | **recs 4(m-1) .. 4(m-1)+15** (wrong for m>1) | recs 4(m-1)..+3 (right) |

The value written is the channel number of carrier A, B, C, D. Example: SPTS mode, module 4,
channel 140: "Ball Holdings" becomes `B\x8Cll Holdings`; a location "Rack 3" becomes `R\x8Eck 3`.
Channel 10 puts a line feed into the name, which also splits the `Unit Name=` line of the
Key=Value export.

### Knock-on: mux_sync retunes modulators from the damaged table [D]
`mux_sync` main loop (0x1000047c), every 5th pass, for each module with status 0:
`ch = eeprom[slot*(count>>2)*0x20 + (mode ? 0x891 : 0x91)]`; if `ch != 0` and it differs from the
modulator's channel it logs `ERROR: Difference detected in modulator settings.  Changing RF output
channel. (%d)` and reprograms the modulator. This is unconditional (not tied to Automatic mode).
So after QAM saves in one mode, a later mode switch makes `mux_sync` push stale or foreign channel
numbers into the modulators. On the live unit SPTS rec 16 holds 141 while module 2 is on channel
10: **switching this unit to SPTS mode would retune RF module 2 to channel 141, on top of module
4** [I from D+L].

### Live fingerprint [L]
`work/device/config_file.dat`: SPTS RF CH = `2×4,3×4,4×4,140×4,141×4,142×4,143×4,13×4,6×4,95×4,
96×4,97×4, 0×16`; MPTS RF CH = `2,3,4,5,0×8,140,141,142,143`. The harness reproduces both arrays
exactly with this history: SPTS-mode saves of modules 1, 2 (ch 10), 3 (ch 6), then MPTS-mode saves
of modules 1 and 4 (`eqam_corrupt_sim.py qam --replay-live`). The "module 4 at SPTS recs 12–27" and
"MPTS recs 4–11 = 0" features have no other explanation in the code. Prediction for a raw EEPROM
dump: 0xA91/AB1/AD1/AF1 = 10,11,12,13 and 0xC91/CB1/CD1/CF1 = 6,95,96,97. Unit Name is intact
because module 4 was never saved in SPTS mode (SPTS recs 48–63 are 0).

### Aftermath and recovery
No guard, no reboot, no network loss. The damage is 4 bytes per save. Re-entering Unit Name,
Location (network.cgi) and the EAS names repairs the visible fields. The stale RF CH bytes are
repaired by saving QAM Config for all four modules in the current mode.

## 2. Mechanism B — boot-time CSV reconcile in Automatic mode

### Code [P]
`update_config` main 0x100000ec. Frame 13840 bytes: file records sp+0 (64×0x28), EEPROM records
sp+2560, EEPROM image sp+5220, line buffer sp+13412.
* Runs only if `eeprom[0x40] == 0` (Automatic) and `/tmp/config_file.dat` opens
  (`10000154 bne r2,zero` / `10000170 beq`).
* Zero-fills `count` file records (0x10000180 loop), then reads lines: `fgets(buf,255)`,
  `strtok` with delimiters `",-."` (0x10013424), fields in order: UDP/RTP, IP0..IP3, port,
  name (`strncpy` 10), RF CH, and in SPTS mode program number. No NULL checks on `strtok`
  results (`atoi(NULL)`/`strncpy(dst,NULL,10)` read address 0 on this no-MMU CPU).
* Loop exit is `1000029c blt r19,r22` with r22 = lines read, so it reads `count+1` lines; record
  64 lands on the first EEPROM-side record, which is rebuilt afterwards (harmless).
* Compares IP, port, UDP/RTP, name, RF CH (and program number in SPTS) for `count` streams. Any
  difference logs "Difference detected in Config File…" and then **all `count` records are
  overwritten from the file records** (0x80+0x20·n in SPTS, 0x880+0x20·n in MPTS), byte 0x10DE is
  cleared, and the whole 8 KB is written.

The file format it expects is the one `admin.cgi` "Commit Changes to Config File" writes [D,
admin.cgi 0x100000ec]: `"%d,"` `"%d.%d.%d.%d,"` `"%d,"` then `"%s,"` or `"0,"` for an empty name,
then `"%d-%d\n"` (SPTS: RF channel-program number) or `"%d\n"` (MPTS). It always writes 64 (or
16) lines. The Key=Value file (`/home/httpd/config_file.dat`, config.cgi upload) is a different
format handled by a different parser; `update_config` contains that parser only as dead code.

### Triggers and damage
1. **File with fewer lines than streams.** Streams without a line are compared against zeros and
   then zeroed (IP, port, UDP/RTP, name, RF CH, program number). The live `/mnt/config_file.dat` is
   48 lines of `0,0,<ch>-<k>` (created 2026-09-07, not a format 1.1.13 writes). In SPTS mode this
   file gives: streams 1–48 → IP `0.<ch>.<k>.0`, port 0, RF CH 0, program 0, name = bytes at
   address 0; streams 49–64 → all zero (`eqam_corrupt_sim.py csv --mode spts <file>`). So on this
   unit, in SPTS mode, anything configured above 48 disappears at each boot, and the rest is
   damaged too.
2. **Stream names containing `,` `-` or `.`** (e.g. `ESPN-HD`). The name is split by `strtok`; the
   fields shift: name is cut, RF CH = `atoi` of the name tail (0), program number = RF channel.
3. **Empty names** come back as the name `0`.
4. A Key=Value file left in `/tmp/config_file.dat` and committed would parse as all-zero records
   [I]; `commitConfig` rewrites `/tmp` first, so this needs manual copying.

When it runs: only at boot. `/etc/rc` has `#crontab /etc/cronfile` commented out in 1.1.13 (the
420A 1.0.15 image has it active, every 5 minutes), no other binary names `update_config`, and the
live PID counter was near 213 after 6 days [L]. The manual's "every 30 minutes" does not apply to
this build.

### Open discrepancy
The live event log shows the reconcile fired at the last boot. In MPTS mode my model says MPTS
records 0–15 became `0.<ch>.<k>.0` with RF CH 0. The export shows IP 0.0.0.0 and RF CH
2,3,4,5,…,140–143. That is consistent only if, after that boot, someone saved QAM Config for
modules 1 and 4 and cleared the addresses (Status Edit save; a flush would have been logged). I
could not confirm this. Ask the owner, or read 0x880–0xA7F from an EEPROM dump after the next boot.

## 2a. Mechanism D — unbounded table growth in mux_sync (acts in MPTS mode too)

### Code [P]
`mux_sync` main (0x1000047c) mallocs the table once: `FUN_1000ca38(0x24200)` = 64 records × 0x908
bytes. Each main-loop pass (the loop ends in `sleep(30)`) calls 0x10001450(eeprom, table):

```
10001490  call 0x10001424        ; count (64 SPTS / 16 MPTS)
10001494  slli r6,r2,2           ; size = count*4   <- should be count*0x908
100014a8  call 0x1000c320        ; memset(table, 0, count*4)
...                              ; per stream, per program slot (16), per ES slot (16):
10001614  beq  r4,zero,...       ; skip if the FPGA reports PID 0
1000161c  slli r2,r2,3           ; r2 = es_count*8          (es_count loaded from record)
10001628  stw  r4,204(r2)        ; pid
1000163c  stw  r3,208(r2)        ; stream type
10001648  stw  r2,0(r5)          ; es_count++               (never reset, never compared to 16)
```
Record layout: +0 program count, +4 16×12-byte program entries, +0xC4 active-program count,
+200 16 × 0x84-byte program slots (ES count + 16 × 8-byte ES entries). Only stream 0's first
64 (MPTS) or 256 (SPTS) bytes are ever cleared. Every other counter keeps its value from the
previous pass, so each pass appends the same ES list again, 8 bytes further on.

### Consequences [I]
* A program with 2 elementary streams overruns its own 16-entry slot after 8 passes (4 minutes),
  then walks through the following program slots and stream records at 16 bytes per pass.
* When the walk crosses the ES counter of another *active* program it overwrites that counter
  with a PID or stream-type value, and that program's write position jumps ahead by up to
  0x1FFF×8 = 64 KB. High PIDs therefore shorten everything below.
* Distance from the last active stream to the end of the block: stream 64 about 2 KB, stream 49
  about 37 KB, stream 48 about 39 KB, MPTS 16 about 111 KB (plus whatever slack the kernel
  allocator added, unknown). At 16–24 bytes per 30 s that is on the order of an hour for stream
  64 and one to several days for the other cases, less with jumps.
* Past the end the writes hit unrelated memory. Possible results: hangs and watchdog reboots,
  damaged in-RAM files (the root filesystem and `/tmp/config_file.dat` live in RAM), or a damaged
  8 KB image in a CGI that is about to write the EEPROM. None of this was observed; the live unit
  has no inputs, so its table does not grow (uptime 6 d 18 h is consistent).
* There is no 48- or 96-entry flat program table in mux_sync. The per-stream limits are 16
  programs × 16 ES, taken from FPGA registers.

### Workarounds
None by configuration, except fewer programs/ES and lower stream indices to buy time. A scheduled
reboot (or `kill` + restart of `/bin/mux_sync` from telnet) resets the table. Binary patch:
change one instruction so the whole table is cleared each pass —
`mux_sync` image 0x1494 `slli r6,r2,2` (100C90BA) → `muli r6,r2,2312` (11824224). bFLT file
offset = 0x40 + 0x1494 (the file is an uncompressed bFLT, flags=1; the old word is there).
Section 10 checks this patch against the disassembly, runs it in an emulator and gives the
tool that applies it to the running process; it has not been applied to the unit.

## 2b. Who reads or writes `0,0,<ch>-<k>` and results.dat

No binary in the 1.1.13 root filesystem contains `results.dat` or `nas`. The only writer of
`config_file.dat` in CSV form is admin.cgi "Commit", and it always prints the IP and name fields
(`0,0.0.0.0,0,0,2-1` for an empty slot), 64 or 16 lines. So `0,0,<ch>-<k>` is a hand-made or
tool-made file. The only reader is `update_config`, which mis-parses it as described in section 2
(`<ch>` and `<k>` become IP octets 2 and 3). If the lines were meant as a major-minor lineup, the
firmware has no input for that in MPTS mode at all.

## 3. Other hypotheses

| Lead | Verdict | Evidence |
|---|---|---|
| L1 arrays sized 3 modules / 12 QAM / 48 | **Refuted** in admin, config, mode, qamconfig, statusedit, streamconfig CGIs, update_config, mux_sync, web_command_monitor | Stack arrays are 64×0x3C, 64×0x1B, 64×0x14, 64×3 ints, 4×0x9C; loops use `count` (64/16) or 4 modules [D]. Not checked: eas, network, time, status, license CGIs, eeprom_rw menus, join_group, eas_soft_trigger. |
| L2 image bounded at 0x14C0 | **Refuted** for analyzed programs | No 0x14C0 constant in any decompilation; all writers send 8192 bytes. Controller side unknown. |
| L3 MPTS-mode VCT base 0xF40 walks over the guard | **Refuted for normal use** | streamconfig.cgi 0x1000073c: MPTS records are major 0xF3C, minor 0xF3E, name 0xF40 + 0x12·n, loop bound `count` = 16 in MPTS → ends 0x105C. Only reachable if byte 0x7B is neither 0 nor 1: then count = 64 with the MPTS base, and a save zeroes 14 bytes per row up to 0x13C0, including 0x1128 → guard. `mode.cgi` stores `atoi(tsMode)` unchecked [D], so a crafted POST or a corrupted 0x7B does it. |
| Corruption guard (0x1128–0x112B) as the trigger | **No normal writer reaches it** | 0x1128 is the management (eth1) IP. Guard: copy 0x1F00-byte default template (172.16.70.1/24, Admin/pass, Guest/pass, SPTS mode), overwrite IP/mask/gateway from live `ifconfig eth1` and `route`, write, `epcs -c`. The last 0x100 bytes of that image are uninitialized stack, and if `ifconfig eth1` shows no address the IP words are uninitialized too [D, I]. Documented recovery: IP RESET button → 172.16.70.1. |
| L4 Key=Value parser limits | **No 48 limit**; other bugs confirmed [D] | config.cgi 0x10004fcc (same code as update_config 0x10001c6c). `SPTS_ID`/`MPTS_ID` values are used as indices with no bound. String values are copied with `memcpy(dst, val, strlen(val))`, not clamped to the field, and keep the line ending (delimiter is only `=`): a 10-character stream name writes LF into RF CH (0x91+0x20·n); with CRLF also into the program number. A 16-character SNMP read community writes into the admin user name. |
| L7 short-name size 0x12 vs 14 | **Confirmed, benign for a complete file** [D] | Type 7 does `memset(field,0,0x12)`: it zeroes the next stream's major/minor, which the next block rewrites. Net effect of a full 64-block file: 0x15E0–0x15E3 zeroed (unused as far as seen). A file with fewer blocks leaves the following stream's major/minor at 0. |
| Exporter key typos (`Local 1 Subnet 0`, `MPTS Source 1 IP0` twice) | **Round trip is safe if line order is kept** [D] | The parser first tries the descriptor after the last match, so the duplicate names resolve by position. Reordered lines fall back to first match and hit the wrong field. |
| POST truncation of 64 rows | **Refuted on the CGI side** | cgic mallocs CONTENT_LENGTH and fails the request on a short read (0x1000aa30). Boa not examined. Related real hazard: statusedit.cgi zeroes any stream whose `streamGroupAddress%d` is absent, and streamconfig.cgi zeroes any short name whose field is absent, so a partial POST wipes the missing rows [D]. |
| Lost-update races | **Refuted** | Every reader/writer holds `eeprom_sem_id` across read-modify-write; mux_sync writes the EEPROM only in the guard path [D]. |
| L6 per-GigE limits | Not a config writer | mux_sync programs 32 streams per input FPGA (`i < count/2`). No 24/48 split [D]. FPGA behavior for FPGA2B streams 17–32 is outside static reach. |
| Meaning "VCT major/minor > 48" or "EIA channel > 48" | **Refuted** | No value range check or table indexed by these numbers in the writers. |

## 4. Things on the live unit that are already wrong

1. `/mnt/config_file.dat`: 48 lines in a format 1.1.13 neither writes nor parses correctly, with
   Automatic mode on (mechanism B at every boot). [I] It looks like a hand-made or tool-made file
   that already assumes 3 programs per carrier, i.e. it may be a product of the "48" belief, not
   its cause.
2. SPTS RF CH table is stale/foreign (mechanism A); a switch to SPTS mode will retune module 2.
3. Bytes 0xF38 onward hold a big-endian u16 sequence 1,2,3,4,… followed by RF channel numbers
   (67, 68, 70, 59, 60, 61, 96, 97) [L, from the streamconfig.cgi page and the export: Path
   Select=0, Band Select=1, cable flags 0 and 2 are the first two words]. **No routine in the
   analyzed 1.1.13 programs writes such a pattern.** Candidates: (a) residue of an older firmware's
   EEPROM layout (420B 0.1.10–0.1.12) that was never defaulted; (b) residue of the vendor's I2C
   fault (modulator traffic or mis-addressed writes landing in the EEPROM). 96/97 are module 3's
   *current* channels, which argues the writes are recent. Unresolved here; section 8 has the dump, which shows a structured
   table and changes this picture.

## 5. Workarounds, safest first

1. **Set Configuration Mode to Manual** (Admin.html) or delete the config file ("Delete Config
   File"; both copies are already backed up in `work/device/`). This disables mechanism B. If
   Automatic mode is wanted: Manual → finish all edits → "Commit Changes to Config File" →
   Automatic, and repeat the commit after every change. Never use `,` `-` `.` in stream names and
   give every stream a name.
2. **Order of operations for mechanism A:** pick the TS mode first. Save QAM Config for all four
   RF modules in that mode. Then re-enter Unit Name and Unit Location (and EAS stream names). After
   any later QAM Config save on modules 2–4 in SPTS mode, re-enter them again. After any mode
   change, re-save all four QAM pages before relying on the RF plan.
3. Do not restore Key=Value files that were edited on Windows (CRLF) or that hold 10-character
   stream names, 16-character SNMP names, or fewer than 64 SPTS blocks.
4. Drive the configuration only through the three per-page forms, always posting every row
   (statusedit and streamconfig wipe rows that are missing from the POST).
5. **Binary patch for A** (untested on hardware). `qamconfig.cgi` is an uncompressed bFLT; file
   offset = 0x40 + image offset. 11 words, little-endian:

   | Image off | Old | New | Meaning |
   |---|---|---|---|
   | 0x2A8 | 9805883A | A804927A | `slli r2,r21,9` (slot×0x200) |
   | 0x2AC | 9800010E | 1705883A | `add r2,r2,fp` |
   | 0x2B0 | 988000C4 | A81291FA | `slli r9,r21,7` (slot×0x80) |
   | 0x2C0 | 1005D0BA | 4F13883A | `add r9,r9,fp` |
   | 0x2CC, 0x2D8, 0x2E8 | A885383A, 1004917A, 1705883A | 0001883A | `nop` |
   | 0x2EC | 11C2D745 | 49C2D745 | `stb r7,2909(r9)` |
   | 0x2F4 | 1182DF45 | 4982DF45 | `stb r6,2941(r9)` |
   | 0x30C | 10C2E745 | 48C2E745 | `stb r3,2973(r9)` |
   | 0x344 | 1442CF45 | 4C42CF45 | `stb r17,2877(r9)` |

   Both tables are then written at their own stride in either mode. r9 is unused in the block and
   dead across the following call [P]. `tools/eqam_corrupt_sim.py patch SRC DST` applies it and
   checks the old words. The root filesystem is an initramfs, so the low-risk way to use it is to
   copy the patched file over `/home/httpd/cgi-bin/qamconfig.cgi` after each boot (RAM only, gone at
   reboot). Making it permanent means rebuilding the EPCS_1 image; not recommended yet.

## 6. Harness

`tools/eqam_corrupt_sim.py` (pure Python, synthetic 8 KB image):
* `qam --mode spts --slot 4 --channel 140` shows the Unit Name/Location overwrite; `--fixed` shows
  the patched behavior; `--replay-live` reproduces the live RF CH arrays.
* `csv --mode spts [FILE]` runs the boot reconcile (no FILE = round trip through the firmware's
  own writer; `--name ESPN-HD` shows the delimiter bug).
* `kv --name 0123456789 [--crlf]` shows the Key=Value string overflow and the short-name memset.

## 7. Still unverified, and the cheapest experiments

| Question | Experiment | Risk |
|---|---|---|
| Is A what happened on this unit? | Raw EEPROM dump: expect 0xA91.. = 10,11,12,13 and 0xC91.. = 6,95,96,97 | read-only |
| Is the model of B right (section 2 discrepancy)? | Same dump: look at 0x880–0xA7F; ask the owner what was saved since the last boot | read-only |
| Source of the 1,2,3,4 pattern at 0xF38+ | Same dump: where it starts and ends, its period, whether it crosses 0x10E0–0x115F | read-only |
| Does A corrupt the name live? | SPTS mode, set a Unit Name, save QAM Config on module 4, reload | writes 20 EEPROM bytes; reversible |
| FPGA I2C fault (C) still present? | Compare 420A 1.0.15 vs 1.0.16 FPGA1 bitstreams and userland (the vendor says only the I2C controller changed). `extract_firmware.py` fails on the 1016 header variant, so this was not done | none |
| Does D breach the heap block in practice? | With inputs running: note `free` and uptime over two days, watch for watchdog reboots; or run the bFLT under an emulator with fake FPGA registers | operational only |
| FPGA2B streams 17–32 behavior | Needs traffic on the unit | operational |

**EEPROM dump method.** A dump does discriminate (first three rows). BusyBox here has no `dd`,
`hexdump` or `od`; sash `hexdump -s` and `cp`/`cat` read to end of file, so on `/dev/mem` they
would run past the 8 KB mirror into other FPGA registers (and the kernel's range check may refuse
0x13010000 anyway). `eeprom_rw` is a byte-at-a-time menu next to "Default entire EEPROM". The
safe method is a tiny static bFLT that waits for `0x12000810 & 1` and does
`write(1, (void*)0x13010000, 0x2000)`, exactly the read every BT program performs (they take
`eeprom_sem_id` first; skipping it is safe if nobody uses the web UI during the read). Put it in
`/tmp` (RAM), run it with output to a file in `/tmp`, fetch by FTP. `nios2-elf-as`/`ld` are built
in `work/tools-build`; the bFLT header can be written by hand (no relocations needed for
position-independent code). It needs the owner's approval because it uploads and runs a binary.

## 8. Raw EEPROM dump (taken from the live unit) and what it settles

Method: `tools/eedump/` (source `eedump.S`, build and offline check `build.py`). A 260-byte bFLT
with no relocations that repeats the stock read (`ldwio` poll of bit 0 at 0x12000810, then 2048
word loads from 0x13010000 into a stack buffer), writes `/tmp/ee.bin` and exits. It stores to no
FPGA address. Before use: disassembly checked against the stock instruction words, and a small
interpreter in `build.py` ran it against fake hardware. On the device: uploaded to `/tmp` by FTP,
`chmod 755`, run twice from telnet, both outputs fetched, both files removed, `/tmp` listing back
to the original four entries, uptime unbroken, no new event-log lines. Both dumps are identical:
`work/device/eeprom.bin`, sha256 `2f27ba03…5f55` (not committed; it holds credentials).

| Item | Dump | Meaning |
|---|---|---|
| Guard 0x1128–0x1133 | 10.42.0.184 / 255.255.252.0 / 10.42.0.1 | Healthy. The guard is not involved in anything seen on this unit. |
| Mode 0x7B, config mode 0x40 | 1 (MPTS), 0 (Automatic) | As exported. |
| 0xA91, 0xAB1, 0xAD1, 0xAF1 | 10, 11, 12, 13 | **Defect A confirmed on this unit**: module 2 saved in SPTS mode. |
| 0xC91, 0xCB1, 0xCD1, 0xCF1 | 6, 95, 96, 97 | Same, module 3. Exactly the predicted bytes. |
| 0xE91.. | 'a', 0, 0, 0 (Unit Name intact) | Module 4 was never saved in SPTS mode. |
| SPTS / MPTS RF CH | identical to the export | |
| MPTS records 0x880–0xA7F | all zero except RF CH | The values defect B should have written at the last boot (`0.<ch>.<k>.0`, RF CH 0) are **not there**. Still two readings: QAM saves on modules 1 and 4 plus a Status Edit save happened after that boot, or my model of the reconcile write is wrong in some detail. The dump cannot tell them apart; the owner can. |
| SPTS VCT 0x1160–0x15DF | all zero | Never initialized by 1.1.13 defaults (those hold 3-1 … 18-4). |
| 0xF10–0xF8F | 64 big-endian u16: 1,2,3,4 repeated 16 times | |
| 0xF9A–0xF9D | EA60 EA61 (60000, 60001) | |
| 0xFA0–0x108F | 48 five-byte entries `00 00 <ch> <k> 00`, ch = 2,3,4,5,67,68,69,70,58,59,60,61,140,141,142,143, k = 1..3 | **Byte-for-byte the content of the 48-line `0,0,<ch>-<k>` file.** |
| 0x1090–0x10DF | zero | Room for 16 more five-byte entries before the SNMP names. |
| 0x1F00–0x1F2B | five MAC addresses 00:14:39:00:35:C3..C7 and the serial number | Factory data. The guard's default path rebuilds only 0x1F00 bytes and writes uninitialized stack above that [D], so a guard event would also destroy these. |

### The table at 0xF10–0x108F
* It is structured data, not random damage, and it is the same lineup as the 2026-09-07 file. So
  the file and the table come from the same setup session or tool.
* **No analyzed 1.1.13 program reads or writes this layout.** 1.1.13 uses the same bytes for other
  things: 0xF30/0xF34 = GIGE 2 subnet mask and gateway, 0xF38–0xF3B = path/band/cable flags,
  0xF3C + 0x12·n = MPTS-mode VCT records. That is why the live UI shows GIGE 2 mask `0.1.0.2`,
  gateway `0.3.0.4` (admin.cgi page), VCT type "neither", Out Of Band enabled, and garbage rows in
  streamconfig.cgi. **This is real, visible corruption of network and PSIP settings on this unit,
  and 1.1.13's own code did not cause it.** (The kernel refused the bad mask at boot, so eth3 runs
  with 255.255.255.0.)
* Layout arithmetic, if some other software owns this table: 48 entries end at 0x1090; entry 65
  would start at 0x10E0 (SNMP community), entry 71 at 0x1100 (web user names and passwords),
  entry 79 at 0x1128 (management IP, the guard bytes). A table of this shape that is allowed to
  grow past its slack is a direct way to get "config corruption above N channels" and the
  vendor's "EEPROM corruption of IP address". With five-byte entries the first damage is above 64,
  not 48; the 48 may simply be 16 carriers × 3 programs as set up. [I]
* Origin candidates: a different firmware build that was on the unit during setup, or a tool that
  wrote the EEPROM directly (`eeprom_rw` can write single bytes). The person who did the setup on
  2026-09-07 should know; that question now matters more than any further disassembly.

### Hypotheses after the dump
* Killed: "the guard fired / IP bytes were lost on this unit"; "the 0xF38 pattern is random I2C
  damage"; "the pattern is a side effect of defect A"; "defect A is only theoretical here".
* Confirmed: defect A, with the exact predicted bytes.
* Open: defect B's behavior at the last boot; who wrote the 0xF10 table; defect D's practical
  reach (needs live inputs).

## 9. Defect D on the live unit: the table has overrun (2026-12-02)

Read from the unit at 97.5 h of uptime (boot about 2026-11-27 23:42 UTC), with the production
line-up (stream 1: two programs of two elementary streams; stream 9: one), by telnet and a
dump of RAM. **[P]** for what the dump shows, **[I]** for what it means.

Method: `tools/memdump/` (`memdump.S`, `build.py`): a 208-byte bFLT that opens `/tmp/mem.bin`
and has the kernel `write` a range of RAM into it (the box has no MMU); no load or store of
its own. Uploaded to `/tmp` by FTP, `chmod 755`, run twice about 40 s apart for
0x3c0000–0x400000, both outputs fetched, both files removed, `/tmp` back to its four entries,
uptime unbroken.

- `mux_sync` is PID 44 as at boot (never restarted). `/proc/44/maps`: 003c0000–003e5000 rw
  (the table: the word at 0x3c0000 is 0x24204, records from 0x3c0004, end 0x3e4204),
  005f5000–005f6000, 00624000–00627000, 00ec0000–00f00000. `free`: 113,036 of 127,844 kB.
- **[P]** Stream 1's two programs write past the block. Their ES counters (record 0, slots 0
  and 1, at 0x3c00cc and 0x3c0150) read 0x5350 and 0x5371, and 0x5352 and 0x5373 in the second
  dump; the entries they then wrote are at 0x3e9b50 and 0x3e9cdc (0x3c00d0 + 8 × count,
  0x3c0154 + 8 × count): 19.3 and 19.7 KB past the end of the mapping. 16 bytes per program
  per pass, as the code says.
- **[P]** 0x3e4204–0x3e9b50 holds nothing but the pairs (0x31, 2) and (0x34, 0x81), 1,205 of
  each past 0x3e5000. In the second dump the 16 bytes at 0x3e9cdc, which had been other data
  (d62e6ce6 171b01b7 …), were (0x41, 2), (0x44, 0x81).
- **[P]** Stream 9's counter (record 8, 0x3c490c) reads 0x817 and its entries are inside the
  block at 0x3c89c8: a walk crossed its counter and set it back (section 2a predicted jumps;
  this one went down).
- **[P]** From the fronts to 0x400000 (the end of the dump) the memory is dense data of
  entropy 7.7 to 7.9 bits per byte, with no strings and no file-system or bFLT marker.
- **[I]** That is probably the compressed initramfs of the kernel image, freed after boot:
  free pages, which would be why nothing has broken (no reboot, the pages a Guest reads are
  healthy, RF clean on both carriers). If so, the risk is a page the kernel hands out while
  `mux_sync` still writes into it. Where that region ends is not known. The fronts move
  about 46 KB a day.

Open: what owns the memory past 0x3e9cdc; the same check after a restart of `mux_sync` (not
tried on this unit) or a reboot. Section 10 answers the first for the range that was dumped.

## 10. The antidote for defect D: one instruction, patched in RAM (offline work)

Nothing in this section was done on the unit. It is disassembly, emulation of the real
binaries with fake hardware, and the saved captures. **[E]** marks what the emulator showed;
10.3 says what the emulator is and is not. The tools are in `tools/tablepatch/`.

### 10.1 What the dump of section 9 means

- **[P]** The memory behind the table is the kernel image's own compressed initramfs. The 16
  bytes the first dump had at 0x3e9cdc (words d62e6ce6 171b01b7) are the bytes of
  `vmlinux.bin` at offset 0x3e9cdc; the image is loaded at address 0 and its initramfs gzip
  runs from 0x21c4ac to 0x49df73. **[I]** The kernel frees its init sections after boot
  (the image has the "Freeing unused kernel memory" message), the initramfs among them, so
  the table was allocated out of that range, and what lay behind the table had not been
  written since boot.
- **[I]** The table sits in a 256 KB block, 0x3c0000–0x400000, and the 0x3e5000–0x400000
  part belongs to the same allocation: unused slack that no other code will be given. For:
  the kernel uses the SLAB allocator with power-of-two `size-N` caches (names in the image
  **[P]**; the unit's `/proc/slabinfo` lists seven `size-262144` objects **[L]**); Linux
  2.6.26 `mm/nommu.c` takes an anonymous mapping from `kmalloc(len)` and does not trim it;
  0x3c0000 is 256 KB-aligned; and `mux_sync`'s own program mapping shows as exactly 0x40000
  although it needs 0x2c4b4, as `binfmt_flat` stretches it to the block. This is why 97 hours
  of overrun broke nothing.
- **[I]** The slack ends at 0x400000. Program 2 of stream 1 reaches it in pass 16,347 and
  program 1 in pass 16,371 (arithmetic on the code; the emulator confirms the positions up
  to pass 13,544). At the live rate (10,664 passes in 97.5 h) that is 149.5 h of uptime,
  52 hours after the first dump: about 2026-12-04 05:00 UTC if the unit has not rebooted.
  After that the writes land in memory this process does not own: more of the freed
  initramfs range up to 0x49e000, which the kernel may or may not have handed to something.
- **[E]** Stream 9's counter (0x817, section 9) is what the code gives if stream 9 began to
  play 971 passes (8.9 h) before the dump: the walk of stream 1 sets that counter to 0x41 in
  pass 1,132 and to 0x81 in pass 1,156, and 0x81 + 2 × 971 = 0x817. The real history of
  stream 9 is not known; this one reproduces all three counters.

### 10.2 The patch

`/bin/mux_sync` 1.1.13 (114,000 bytes, SHA-256 30e63ff3…e4b54c61), image 0x10001494, file
offset 0x14d4:

```
old  100C90BA  slli r6,r2,2        memset(table, 0, count*4)
new  11824224  muli r6,r2,2312     memset(table, 0, count*0x908)
```

File bytes `BA 90 0C 10` become `24 42 82 11`. Both encodings are what `nios2-elf-as`
produces **[P]**. Why this is the right fix, from the disassembly **[P]**:

- `r2` is the return of 0x10001424: 16 in MPTS mode, 64 in SPTS. 2312 = 0x908 fits the
  signed 16-bit immediate. The CPU has the multiplier: the same function uses
  `muli r21,r19,12` at 0x10001518.
- `r6` is used once, as the length of `memset` (0x1000c320: `r4` table, `r5` 0, `r6` bytes),
  set up at 0x1000149c–0x100014a8. The new length is 0x9080 in MPTS and 0x24200 in SPTS,
  the size of the `malloc`. `memset` writes exactly `r6` bytes.
- The walk that follows visits records 0 to count−1 and nothing else (`blt r18,r17` at
  0x10001688), so the cleared range holds every counter the walk reads: the program count
  (+0), the active count (+0xC4) and the 16 ES counters (+200 + k × 0x84) of each record. In
  MPTS mode the live unit streams on records 0 and 8; both are below 16.
- With the counters zero at the start of a pass, a pass can write at most 16 programs per
  record and 16 ES entries per program (`movi r7,15`, `bge r7,r21` at 0x1000164c and
  `bge r7,r19` at 0x10001670). The last byte it can write is byte 0x907 of a record. So a
  bound on `es_count` adds nothing once the table is cleared, and it would need new code
  where there is no room; it was not done.
- Nothing needs the old contents. The table pointer is stored once (0x10000544) and loaded
  twice: for the rebuild (0x100005d8) and as the fourth argument of 0x10008508
  (0x100007d4). That function passes it to 0x10007a74 (`mov r7,r20` at 0x10008564), and
  0x10007a74 never reads `r7`. The only loads from the table in the whole program are the
  rebuild's own counter loads (0x10001514, 0x10001618, 0x1000162c, 0x10001640, 0x10001654,
  0x1000165c). `mux_sync` is one thread and installs no handler that touches the table. **The
  table is written and never used**: nothing `mux_sync` sends to the FPGAs or the modulator
  boards comes from it, in either mode.
- An overrun table recovers in one pass: the stale counters are in records 0 to count−1,
  the first thing a patched pass does is clear them, and the walk then writes at the first
  positions again. The stray entries already written past the table stay where they are;
  in MPTS mode so does the litter in records 17–64, which no MPTS walk reads and which an
  SPTS pass would clear.

Considered and not chosen: turning the call at 0x100005ec into a `nop`, so the table is
never built. It is as small, but it also removes the function's reads of the FPGA program
registers, and whether those reads have an effect in the FPGA is not known. The chosen
patch keeps every hardware access as it was (10.3).

### 10.3 The emulator and what it showed

`tools/tablepatch/nios2emu.py` is a Nios II interpreter with a loader for RAM-loaded bFLT v4
that follows `fs/binfmt_flat.c` (text after the header, data four bytes further, the four
Nios II relocation kinds, arguments on the stack) and stubs for the system calls `mux_sync`
makes. `muxsim.py` adds the fake hardware: the saved EEPROM image with streams 1 and 9
given an address, an always-ready mailbox, a register file for the two input FPGAs that
presents the line-up (stream 1: PMT 0x30 with ES 0x31/type 2 and 0x34/type 0x81, PMT 0x40
with 0x41 and 0x44; stream 9: one program like the first; the PIDs of stream 9 are a guess)
and marks those streams as playing, and modulator boards that answer the two status queries
with "locked, on the EEPROM's channel". QEMU was not used: current releases have no nios2
target, and a user-mode bFLT needs this loader and kernel layer in any case.

Stubbed, so not covered: everything the hardware does (the fake only records writes and
answers reads), interrupts and timing, the kernel (semaphores never block, `msgsnd` only
records, `nanosleep` returns at once and advances a clock), other processes, real caches
(the model is harsher, below). Control registers and exceptions are not modeled; `mux_sync`
uses neither.

Checks on the emulator itself, before trusting it **[E]**:

- Its decode table names all 18,560 text words of `mux_sync` as `objdump` does.
- The process comes up with the live unit's map: 003c0000–003e5000, 005f5000–005f6000,
  00624000–00627000, 00ec0000–00f00000, the size word 0x24204 at 0x3c0000 and the records
  from 0x3c0004 (the addresses are given to the fake `mmap`; the sizes, the order and the
  count are the program's).
- With an assigned stream that does not play, the program logs `ERROR: Stream 8 from
  UDP://239.1.1.9:5000 is assigned but not streaming.` and `ERROR: Expected 2 streams, but
  found 1 stream.`: its formatted output, data relocations and EEPROM parsing work.
- One pass sleeps 32.81 s (30 s, 5 s more every fifth pass, and the waits on the modulator
  boards). The live unit made 10,664 passes in 97.5 h: 32.91 s.
- **The unpatched binary reproduces section 9.** After pass 10,664: counters 0x5350 and
  0x5371, next entries at 0x3e9b50 and 0x3e9cdc, stream 9's counter 0x817 with its entries
  at 0x3c89c8, 1,205 pairs each of (0x31, 2) and (0x34, 0x81) between 0x3e5000 and
  0x3e9b50, and the 16 bytes at 0x3e9cdc still the kernel image's. After pass 10,665:
  0x5352 and 0x5373, and (0x41, 2), (0x44, 0x81) at 0x3e9cdc. Every pass adds two entries,
  16 bytes, per program. The one jump: program 2's counter goes from 0x10 to 0x33 in pass 9,
  when program 1's ninth pair lands on it; hence the 0x21 between the two live counters.
  The first entry outside the mapping is written in pass 9,435 (86 h), at 0x3e5000.

Results, `python3 -I tools/tablepatch/prove.py` (about 15 minutes; every line below is an assert in it) **[E]**:

| Case | Passes | Result |
|---|---|---|
| Patched file from the start, same line-up history | 13,544 (5.1 days) | No store outside the process's own mappings. ES entries at the same six addresses every pass. After every pass the table equals, byte for byte over all 64 records, the table a new process has after its first pass. The sequence of hardware reads and writes, with values, equals the unpatched run's in every pass |
| Recovery: the unpatched process in the state of section 9, patched in RAM by `pokeword` after pass 10,665 | 2,879 after the patch | In the first pass the three counters are 2 again and the entries are back at 0x3c00d0, 0x3c0154 and 0x3c4910. No store outside the mappings afterwards. Records 1–16 equal a new process's table; records 17–64 keep the litter. Hardware accesses equal the unpatched run's |
| The write arriving mid-pass: `mux_sync` stopped at the instruction, just after it, in the walk, in `memset` | 2 each | Stopped at the instruction: that pass already clears. Otherwise the next pass does. A second `pokeword` reports the patch in place and writes nothing |
| SPTS mode, streams 1, 2, 32, 33, 63, 64 playing | 600 | Unpatched: the first entry outside the mapping is written in pass 499 (4.5 h); stream 63's walk sets stream 64's counter back in pass 145 on its way. Patched: as the first row, with the SPTS code path that is handed the table (0x10008508) running |
| Control: `pokeword` with its three cache flushes removed | 1 | The word in memory is new, the next pass still runs the old instruction: the test can fail |

The equality of hardware accesses is what the disassembly predicts (the table is never
read); the emulation could have shown otherwise and did not.

### 10.4 Ways to apply it

| | (a) patch the running process in RAM | (b) patch `/bin/mux_sync` in the RAM file system, kill and restart | (c) patch the firmware image in flash |
|---|---|---|---|
| What changes | One word of RAM at text + 0x1494 of pid 44 | The file, then a new process | The initramfs inside the gzip kernel inside `EPCS_1` |
| Lost at | A reboot, or a restart of `mux_sync` | A reboot | Never |
| Disturbs | Nothing else: no process is stopped, no file changed | `mux_sync` is gone until someone starts it; `init` does not respawn it (`/etc/rc` starts it once with `/bin/mux_sync &`; `inittab` has only the getty) **[P]** | The whole unit: a firmware update and a reboot |
| Known hazards | The CPU has an 8 KB instruction cache and an 8 KB data cache (kernel flush loops at 0x48a8 **[P]**), so the writer must flush both lines; `pokeword` does, with the kernel's own sequence. If the flush instructions trapped, the tool would die after the store and the new word would take effect when the cache line is next reloaded **[I]** | `mux_sync` holds the EEPROM and modulator semaphores for 0.8 s of every 32.8 s pass and takes them without `SEM_UNDO` (**[D]** 0x100017ac, **[E]**): a `kill` in that window leaves a semaphore taken for good, and every CGI and daemon that waits for it spins. A new `mux_sync` sends mailbox command 0x18 (TS mode) once at start, which a running one never repeats **[E]**; what the FPGA does on it is not known. Whether sash can leave a daemon running after the telnet session ends is untested (both tried on 2026-12-02: the last section) | A wrong image does not boot. `epcs` checks only the file name and reads back what it wrote (firmware §5); there is no known second image to fall back to, and recovery would need a JTAG programmer on the configuration flash **[I]** |
| Worst case of a failed step | The word is old or new; both are valid programs | No `mux_sync` (nothing watches the modulator boards or re-reads the EEPROM into the FPGAs), or a stuck semaphore, until a reboot | A dead unit |
| Tested offline | Yes: 10.3 and 10.5 | The patched file runs for 5 days in emulation (10.3). The kill and restart are not emulated | Not built. The image would need the initramfs and the kernel recompressed to fit their slots; nothing here was tried |

**Recommended: (a).** It is the only one that touches nothing but the defect, and its
failure states are both valid. (b) stays as the fallback if (a) cannot be made to work on
the hardware. (c) is not worth its risk while the server can re-apply (a) after a boot.

Re-applying after a reboot. (a) and (b) are gone when the box boots. The supervisor already
sees a boot (`Alarm::Rebooted`, uptime dropped) and resets its defect D clock. To hold the
antidote in place it has to run `apply` once the box is up (the driver is idempotent and
refuses anything but 1.1.13) and call `note_table_reset` on exit 0. That needs: the
Administrator password for telnet and FTP in the server's secrets (today the supervisor
only makes web requests), ports 21 and 23 reachable from the server, and either
`python3` with `tools/tablepatch/apply.py` and `pokeword.bflt` on the host or the same
procedure in `tb-eqam`. None of that is built. With the patch confirmed after each boot the
`DefectDLimit` alarm has nothing left to time; until then it stays as it is.

Built since (the same procedure in `tb-eqam`, module `table_patch`; `docs/SPEC.md` §10.4):
the server visits the unit at start, after a boot and every 6 hours, with the guards of
`apply.py` and one more (a check uploads only an image that cannot write), and writes where
the patch is missing. `note_table_reset` is `note_table_cleared`, called when a visit finds
the patch in place and the counters low; the alarm is `ProgramTableUncleared`. `pokeword.bflt`
is built by Nix (`nix/eqam.nix`: binutils 2.42 for nios2-elf, the last release with the
target, then `build.py`, whose checks run in the build; `nix build .#pokeword`): the one
file the server embeds and `apply.py` uploads, both through `TB_POKEWORD`. It was committed
as a file until 2026-12-02; the Nix build gives the same 844 bytes (SHA-256 05ce7eed…6a90,
which the crate's test holds).

### 10.5 The harness: `tools/tablepatch/`

- `pokeword.S`, `pokeword.bflt` (844 bytes, 120 instructions, no relocations): the program
  that runs on the unit. It checks up to 20 (address, word) pairs, then the site word, and
  only then stores the new word with one aligned `stw`, flushes the data and instruction
  cache lines, reads back, and prints one line (`PKWD <state> <site word> <aux> <probe
  words>`). It writes only if the uploaded file's mode word is 1 and it was started with
  one argument. `build.py` rebuilds it, requires the result to equal the committed file,
  checks the disassembly (one `stw`, followed by the three flushes; every other store goes
  to the line buffer) and runs every state in the emulator; all instructions but the last
  `br` are reached.
- `apply.py`: the driver. `check` only reads (kernel and `/etc/version` strings, exactly one
  `/bin/mux_sync`, its map with one 0x25000 region and one program region, SHA-256 of
  `/bin/mux_sync` over FTP). `dry-run` also uploads `pokeword` in check-only mode, reads it
  back, runs it and removes it: this reads the site and the counters and cannot write.
  `apply` then writes, re-reads, waits 75 s and requires every probed counter to be at most
  16; `revert` writes the old word back. The context checked on the unit before a write is
  the bFLT header at the start of the mapping, ten words around the site (three are calls,
  whose encoding depends on the load address), the instruction that loads the table size,
  and the allocator's size word in front of the table. A second `apply` finds the new word
  and does nothing. The file is removed and `/tmp` compared with its listing from before.
  The password comes from `EQAM_TELNET_PW` and is not printed.
- `fakeunit.py` (added with the server's own driver): the fake unit of `test_apply.py` as a
  module, and as a program that serves telnet and FTP on localhost for a driver in another
  process (`crates/totalblonder/tests/table_patch.rs`).
- `test_apply.py`: the driver against a fake unit whose RAM is the emulated `mux_sync` and
  on which the uploaded `pokeword` really runs: check, dry-run, apply, idempotence, revert,
  the overrun state, each guard refusing (wrong kernel, no or two processes, odd map, wrong
  binary, a damaged upload, a different word at the site or beside it, a wrong load
  address, a table that is not the table), the write not taking effect, and the same over
  real sockets against a fake telnet and FTP server on localhost.

What a failure leaves is in the head of `apply.py`. The way back is `apply.py revert`, a
restart of `mux_sync`, or a reboot.

### 10.6 What only the unit can tell (nothing here was tried on it)

| Question | Read-only command |
|---|---|
| Do the driver's guards hold on the unit as it is now (map format, one process, file hash)? | `EQAM_TELNET_PW=… python3 -I tools/tablepatch/apply.py check` |
| Is the text where the loader analysis puts it, is the site word the old one, where are the fronts now? Runs `pokeword` in check-only mode: our code on the unit, no write | `… apply.py dry-run` |
| Is 0x400000–0x4a0000 still the untouched kernel image (free), or has something been given pages there? | `python3 -I tools/memdump/build.py memdump 0x400000 0xa0000`, run as in section 9, compare with `vmlinux.bin` at the same offsets |
| Is the table's block one 256 KB object? | `cat /proc/slabinfo` (the `size-262144` line) and `cat /proc/buddyinfo` |
| Has the unit rebooted since the dump (then the table is new and small)? | `cat /proc/uptime` |

Not answerable offline: whether `flushda` and `flushi` execute in a user process on this
CPU (a Nios II without MMU has no user mode, so they should **[I]**; `apply` tells by its
effect check), and what the FPGA does with a repeated mailbox command 0x18 (matters only
for (b)).

### Applied to the live unit (2026-12-02)

At 100.0 h of uptime (`/proc/uptime` 360,0xx s), with production's two carriers on air.
`apply.py check`: every guard held (firmware 1.1.13, one `mux_sync` at pid 44, the map of §9,
the binary's SHA-256). `apply.py dry-run`: the site held the old instruction; stream 1's two
programs had counters 21,886 and 21,919 (the second's next entry 27,720 bytes past the table's
end); the other counters, left by the sixteen-carrier test of that day and by the walks, were
inside the table. `apply.py apply`: `wrote 0x11824224 over 0x100c90ba at 0xec14d4`; read back
as the new word; one pass later every probed counter was 2 or 0; the tool removed, `/tmp` its
four entries. **[P]** for all of that (the tool's own output).

After it: uptime unbroken, 112,644 of 127,844 kB free, both inputs present, the four RF
modules locked, no overflow; 15 s captures off the tuner of 50.1, 50.2 and 51.1 with no
continuity error and no transport-error flag. The supervisor's `DefectDLimit` alarm stays
up: the server does not know of the patch (`note_table_reset` has no caller), and the patch
is gone at the unit's next boot until it is applied again. (The server that applies and
confirms it by itself came after this: `docs/SPEC.md` §10.4. It has not yet run against
the unit.) Not looked at: the memory the
walk wrote over before the patch (§9), which nothing restores.

### The server's own write, on the live unit (2026-12-02)

With totalblonder f6be818 deployed on nixark (report mode, `[modulator.program_table]` at its
defaults), the unit was rebooted from telnet (`reboot`) at 07:50:09 UTC, 104 h up, the patch
of the section above in its RAM. **[P]** from the server's log and metrics and the tuner:

- RF: nothing off 57 MHz at 23 s and 51 s after the command, a program again at 77 s (the
  unit's uptime then 67 s).
- 07:51:21 `device alarm: Rebooted { expected: 374917 s, observed: 51 s }`.
- 07:52:40, the unit about 2 min 10 s up: `device write: program-table patch: 0x11824224 over
  0x100c90ba at 0xec14d4 in the running mux_sync (the table's largest counter was 4, its
  writes 0 bytes past the table's end)`; the visit took 10.4 s.
- 07:54:03: `program-table patch in place, the table cleared` (7.8 s);
  `device_table_patch_in_place 1`, `device_table_patch_writes_total 1`, no alarm active.
- After it: no drift (the stream table survived the boot: slots 1 and 9), both inputs
  present, the four RF modules locked, no overflow, timestamp errors 0 on both carriers; 15 s
  off the tuner of 50.1, 50.2 and 51.1 with no continuity error and no transport-error flag.

So the boot is caught by the uptime, the write is the server's, and the unit was unpatched
for about two and a half minutes of a table that needs days to overrun. Not exercised on the
live unit by this run: a restart of `mux_sync` without a boot (the six-hour visit's case), and
a guard that refuses. The next section does both.

### `mux_sync` killed and started again without a boot, on the live unit (2026-12-02)

The same server (f6be818, report mode, `[modulator.program_table]` at its defaults), the unit
up since the boot of the section above, the patch in the RAM of `mux_sync` pid 44. One kill
gave both cases: while there was no `mux_sync` the guard on `ps` held the server off, and
once one was started the server patched it. **[P]** is the unit's own output, the server's
log and metrics, and the tuner; **[I]** is marked. Times are UTC by nixark's clock (the
unit's own clock was 37 s behind).

Before, offline: the pass of `mux_sync` traced in the emulator (system calls with their
times). The EEPROM semaphore (key 0x1e87) is taken and given back at once at the start of a
pass; the modulator semaphore (0x115c) is held for 0.68 s, twice in every fifth pass, which
also sleeps 5 s with neither held; then `sleep(30)` with neither held. A start sends mailbox
command 0x18, sleeps 5 s and makes its first pass. `pokeword` against an emulated `mux_sync`
loaded at other addresses than the boot's: checked, written, cleared in the next pass.

What was done to the unit, from one telnet session each:

- 09:46:40, before: 15 s off the tuner of 50.1 and 51.1, no continuity error, no
  transport-error flag. `/proc/44/maps`: 0026c000–0026f000, 00479000–0047a000,
  00ec0000–00f00000 (the program), 01000000–01025000 (the table).
- The kill, timed by `voluntary_ctxt_switches` in `/proc/44/status`, which moves only while
  a pass works (13 switches in under a second; 26 in 7 s in a fifth pass) and stands still
  in the 30 s sleep: read about four times a second until it had stood for 8 s after a
  burst (longer than the 5 s sleep inside a fifth pass), then `kill 44`, at 09:49:21,
  uptime 7,132 s. `ps` 0.7 s later: no `mux_sync`.
  Both semaphores' `otime` in `/proc/sysvipc/sem` went on advancing, the modulator's too
  (the other processes take and give them): none was left taken.
- 115 s without `mux_sync`. RF modules locked, both inputs present, the web pages answering,
  nothing in the unit's log; on the tuner no error on either carrier but the server's own
  restart (09:49:41: one continuity error and the 408 ms re-buffer).
- 09:51:16: `/bin/mux_sync &`, the line of `/etc/rc`. Sash printed `[594]`. Its map:
  0021f000–00220000, 00ec0000–00ee5000 (the table, where the old program was),
  01000000–01040000 (the program, where the old table was), 010d4000–010d7000. It had the
  shell's session and terminal (session 592, ttyp0) and the shell's ignored signals
  (`SigIgn` 0x1001, SIGHUP and SIGPIPE, in both; the boot's `mux_sync` ignored none and had
  no session). A `tail -f` started the same way had been tried first and had outlived its
  session. The session was closed with `exit` at 09:51:27; 20 s later pid 594 was running, its
  parent pid 1, no terminal. **So sash can leave a daemon running after its telnet session**
  (10.4 had this as untested). Telnet sessions since get ttyp1 **[P]**; ttyp0 is held by
  what 594 has open **[I]**, until the unit boots.
- **The start takes both carriers off the air for about 36 s.** One capture of 50.1 and
  51.1 off the tuner ran through all of it (840 s from 09:48:44). Within a second of the
  start, on both: four packets with the transport-error flag on 50.1, then nothing; when the
  programs are back the PCR has gone from 7,228.8 s to 35.6 s (50.1) and from 7,227.7 s to
  34.5 s (51.1), with a continuity error on every PID and the 408 ms re-buffer that a
  restart of the server also causes. The capture holds 803.2 s of stream by its PCR for
  840.2 s of wall clock: 36 s are missing, and the PCR counted them from zero. So RF was
  gone from 09:51:17 to about 09:51:53 **[I]** from those two numbers (how much of it is the
  tuner finding the carrier again is not known; it needs about a second otherwise). The
  unit's timestamp-error counts, 3 and 2 since the boot, read 0 and 0 afterwards. **[I]**
  This is the start's mailbox command 0x18 (10.4, 10.6: "what the FPGA does on it is not
  known"): the transport path is set up again as at a boot, where RF came back at 67 s of
  uptime. The kill itself, and the 115 s without `mux_sync`, showed nothing on RF.

What the server did:

- Until it was restarted it reported `device_table_patch_in_place 1` (last check 08:52:49,
  the next due 14:52:49): nothing tells it of a kill, as designed. The visit was brought
  forward with `systemctl restart totalblonder` at 09:49:38, 17 s after the kill; every
  later visit is the retry schedule's, in the one server process. The six-hour timer itself
  was not waited for.
- 09:49:47 `program-table patch visit: Failed(Process { found: 0 }), table None, file left
  in /tmp: false (4235 ms)`; `device_table_patch_in_place 0`,
  `device_table_patch_trouble{reason="process"} 1`, `runs_total{result="failed"} 1`, no
  alarm yet (one failure is retried a minute later without one).
- 09:50:51 the same again (4214 ms), and `device alarm: TablePatchTrouble(Failed(Process {
  found: 0 }))`; `device_alarms_active 1`. Nothing was written in either visit; a visit
  that stops at `ps` has uploaded nothing **[I]** (4.2 s against 7.8 s for a full look; `/tmp`
  held its four entries afterwards **[P]**).
- 09:53:02, the next retry (2 min later), `mux_sync` 594 up for 106 s: `device write:
  program-table patch: 0x11824224 over 0x100c90ba at 0x10014d4 in the running mux_sync (the
  table's largest counter was 4, its writes 0 bytes past the table's end)`; the visit took
  10.4 s. `device_table_patch_writes_total 1`, `in_place 0`, the alarm still up. The
  site is the new load address + 0x14d4: the guards and the tool's parameters follow the
  map.
- 09:54:25: `program-table patch in place, the table cleared (7846 ms)` and `device alarm
  cleared: TablePatchTrouble`; `device_table_patch_in_place 1`, `runs_total` in_place 1,
  written 1, refused 0, failed 2; `device_alarms_active 0`. No `Rebooted` alarm at any
  point: `device_uptime_seconds` ran on (7,472 at 09:55).
- After it: no drift, both inputs present, the four RF modules locked, no overflow, `/tmp`
  its four entries, 113,172 of 127,844 kB free. The long capture from the programs' return
  to its end at 10:02:44: no continuity error, no transport-error flag on either carrier.
  At 10:05:25, 15 s of 50.1 and 51.1 again: the same; timestamp errors 0 on both carriers.

So both cases hold on the unit. A `mux_sync` that is not the boot's (other pid, other
addresses, the firmware's instruction, the unit's uptime unbroken) is found by the next
visit and patched, and the write takes effect; with no `mux_sync` the server writes
nothing, says so, alarms from the second visit, and recovers by itself, 3 min 9 s after the
process was back. The new process ran unpatched for 106 s.

What this does not show:

- A visit that ends `Refused` (firmware strings, address map, binary, a word beside or at the
  instruction, the login): alarm at once, the next look an interval later. Each needs a
  firmware file, the Administrator password or the memory of `mux_sync` changed on the
  unit, and none was. The guard exercised is the one on `ps`, which the code counts as a
  failure to be retried (no `mux_sync` yet is the normal state shortly after a boot), not
  as a refusal. The refusals stay proven against the model and the emulated unit only.
- The six-hour timer firing (above): a pure decision, covered by the crate's tests
  (`a_mux_sync_started_again_without_a_boot_is_patched_by_the_next_visit` is this run as a
  test).
- A kill inside the semaphore window, and two `mux_sync` at once.

Seen on the way, changed in the server since (not deployed for this run): the visit that
writes also logged `program-table patch in place, the table cleared`, as at 07:52:40 above
and at 09:53:02 here, because a new process's table is still small. The schedule never
took that for a confirmation; the log line now says the patch was written by this visit and
its effect is the next visit's to see (`Report::confirms_cleared`, used by both).

For work by hand: `mux_sync` can be killed and started from telnet without a boot if the
kill is timed as above, at the price of about 36 s of every carrier and a PCR that starts
again; a reboot costs about 77 s of RF. Nothing on the unit starts `mux_sync` again
by itself.

