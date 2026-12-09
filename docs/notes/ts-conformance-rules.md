# MPEG-2 transport stream for a US cable carrier: the rule catalog

Every check the transport-stream checker `tb-ts-verify` (crates/tb-ts-verify) makes,
extracted from the text of the standards, not from any mux. The catalog is data in the
checker (`src/rules.rs`); everything below the marker line is printed by
`tb-ts-verify --rules-md`, and the flake check `ts-verify/rules-catalog` fails if this file
and the binary disagree. To change a rule, edit `src/rules.rs` and regenerate:

    nix develop -c cargo run -q -p tb-ts-verify -- --rules-md > /tmp/rules.md
    # then replace everything below the marker line with /tmp/rules.md

**Sources** (text extractions in work/standards/ of the main checkout). Page numbers are the
printed ones; for ITU-T H.222.0 the printed page is the PDF page minus 14, for every other
document the two agree.

- ITU-T H.222.0 (06/2012) = ISO/IEC 13818-1:2013: §2.4.2 (T-STD), §2.4.3 (packets, adaptation
  field, PES), §2.4.4 (sections, PAT, CAT, PMT), §2.6 (descriptors), §2.7 (timing), §2.14.3
  (AVC T-STD), Annex A (CRC).
- ETSI TR 101 290 V1.4.1 (2020-06): §5.2 (the indicators), §5.3.2 (PCR measurements).
- ANSI/SCTE 54 2024: §7 (cable transport), and SCTE 54 2009 Table 5.7 for the PID ranges the
  2024 edition dropped.
- ATSC A/65:2013 (PSIP), A/53 Part 3:2013 and its Amendment 1, A/53 Part 5:2014, A/53 Part
  6:2013 (E-AC-3), A/52:2012 (Annex A for AC-3 in the transport stream, §5 for the
  syncframe, Annex E for the E-AC-3 syncframe, Annex G for E-AC-3 in the transport stream).
- ATSC A/71:2012 (parameterized services: the component_list_descriptor of service_type
  0x07), with A/53 Part 6 §7.2.9 for the E-AC-3 stream_info_details; ATSC A/72 Part 2:2014
  §6.3 (AVC details, withdrawn) and Amendment No. 1 to A/72 Part 3:2014 (the withdrawal).
- ANSI/SCTE 128-1 2020 (AVC video constraints) and ANSI/SCTE 128-2 2018 (AVC transport:
  random access points, their flags, PES rules).
- ITU-T H.262 (02/2000) Tables 8-13 and 8-14 for the video buffer constants; ITU-T H.264
  (V16, 06/2026) for the NAL unit, SPS and slice header syntax and the level limits of Table
  A-1.
- ETSI EN 300 468 V1.17.1 (2022-10): §7 (partial transport streams), for `--partial`.
- SPEC.md for this project's own targets (PCR every 30 ms, the nominal rate).

**Columns.**

- *ID*: stable identifier; findings, the JSON report and `--allow` use it.
- *Sev*: S1 a receiver may fail to tune, lose sync or misdecode (the TR 101 290
  first-priority indicators, transport and CRC errors, PCR timing); S2 illegal per H.222.0
  but commonly tolerated; S3 legal MPEG-2 systems but outside A/53 Part 3, A/65, A/52 Annex A
  or SCTE 54, the rules of a US cable carrier; S4 a recommendation, a target of this project
  or a legal construct worth knowing about. The command line fails on S2 and worse by
  default; this project's mux is held to S3 (`--fail-on S3`).
- *Checked*: **yes** means a test in `tests/rules.rs` builds a stream that violates the rule
  and the checker reports it.

**Scopes.** packet (sync, header, adaptation field, continuity), section (framing, CRC,
versions), PSI (PAT, CAT, PMT and their repetition), descriptor (PMT descriptors), PES,
PCR and rate, PSIP (MGT, VCT, STT, EIT, ETT, RRT and their packets and repetition),
cross-check (between tables and PIDs), buffer model (H.222.0 T-STD, PSIP smoothing buffer),
elementary stream (the framing the buffer model depends on).

**What the text says, which is easy to get wrong** (checked while extracting):

- SCTE 54 §7.5 and A/53-3 §5.4.1 measure the PAT and PMT intervals between "the byte
  containing the last bit" of successive sections, and say "less than or equal to": a PAT
  every 100.02 ms (ffmpeg's `-pat_period 0.1`) violates the 100 ms limit. The 140 ms
  allowance is only for streams whose system data would otherwise exceed 80 kbit/s.
- A/65 requires the MGT to start a packet (pointer_field 0); no other PSIP table has to.
- PAT and PMT packets may carry an adaptation field only for discontinuity_indicator
  (A/53-3 §5.4.1, SCTE 54 §7.5); PSIP packets may not carry one at all (A/65 §6.x).
- The STT's version_number is always 0 (A/65 Table 6.1), so its content changes every
  second without a version change; every other table must change version with content.
- A/65 §6.6 requires distinct ETT_table_id_extension values on a PID, and its footnote 13
  warns that deployed receivers fail on non-zero values. The rule follows the text (S3); the
  conflict is the project's open question 1 in standards-digest.
- A/53-3 §5.5.1 requires PES_packet_length 0 and data_alignment_indicator 1 on MPEG-2 video;
  H.222.0 allows length 0 only for video. A/53-3 §5.4.1 requires the
  data_stream_alignment_descriptor (alignment_type 0x02) on every 0x02 stream.
- The AC-3 main buffer is 2592 bytes (A/53 Part 5 §5.7), not H.222.0's generic 3584 for
  "other audio"; Rx for AC-3 is H.222.0's 2 Mbit/s.
- H.222.0 §2.4.2.3 gives MPEG-2 video at High-1440 and High level an MBn of only
  BSmux + BSoh (40 kB at High-1440) and a leak of min(1.05 x ES rate, Rmax); at Main level
  the unused VBV space is added. A mux that sends an I-picture at the carrier rate overflows
  MBn at High level and TBn (Rx 18 Mbit/s) at Main level.
- TR 101 290's PCR_discontinuity_indicator_error covers any PCR delta outside 0 to 100 ms,
  so PCRs 110 ms apart are reported both as a repetition error and as a discontinuity.
- TR 101 290 has no ATSC profile: its NIT, SDT, EIT, RST and TDT indicators (3.1, 3.2,
  3.5 to 3.8) do not apply to a cable stream; TS-DVB-PID notes packets on their PIDs.
- The SCTE 54 2024 PID range (0x0030 to 0x1FEF) applies to PMT and elementary PIDs only;
  PSIP EIT and ETT PIDs may be anywhere the MGT says.
- On a PCR_PID, H.222.0 §2.4.3.5 allows random_access_indicator only in a packet with a PCR.
  The video PID is the PCR PID here, so a random access point's first packet carries a PCR.
- SCTE 128-2 §6.4.2.1 puts elementary_stream_priority_indicator on "the TS packet containing
  the first slice start code" of a random access picture. The checker accepts the packet
  with the slice's NAL header byte or the one with the first byte of its start code prefix.
  H.222.0 allows the flag on AVC packets only where they hold bytes of an I or SI slice.
- An AVC access unit begins at its delimiter and, for the checks, also at every PES start,
  so a missing delimiter is seen. The rules on random access points apply to the access unit
  at the start of a PES packet after random_access_indicator; an access unit with an SPS and
  a PPS before an I or IDR picture is a random access point by content (TS-AVC-RAI).
- The AVC buffer model follows H.222.0 (06/2012) §2.14.3.1 without NAL HRD parameters:
  EBn 1200 x MaxCPB, MBn BSmux + BSoh with Rbx 1200 x MaxBR, Rx 1.2 x cpbBrNalFactor x
  MaxBR. For High profile the 1200 is below cpbBrNalFactor (1500): a High stream above
  1200 x MaxBR (24 Mbit/s at level 4.0) fills MBn.
- E-AC-3 without informational metadata (infomdate 0) is taken as bsmod 0, a complete main
  service, for DESC-EAC3-STREAM. An E-AC-3 stream may carry AC-3 syncframes (bsid up to 10);
  they are framed by their frmsizecod and fail ES-EAC3-ATSC (bsid 16).
- An E-AC-3 access unit is a frame of independent substream 0 with the frames of the other
  substreams up to the next one (A/52 §E2.3.1.2, §G3.3): for 7.1, the dependent substream
  belongs to it, in the buffer model and in PES-EAC3-AU. PTS spacing (ES-AUDIO-PTS-STEP) is
  per access unit. The substream rules and number_of_channels are judged per access unit,
  by the service_type the VCT gives the program (0x02 when no VCT has given it): one
  independent substream on 0x02 and 0x03, up to 7.1 with a dependent substream on 0x07
  (A/53-6 §7.1.5, §7.2.8). An access unit is judged when the next one begins, by the PMT
  valid at its own start; the last one, when the input ends, if its frames are complete.
- On service_type 0x07 the audio rules of A/53-6 §7.2 replace those of §7.1: music and
  effects (audio_service_type 001), dialog, commentary and voice-over are allowed there, and
  refused on 0x02 and 0x03. The PMT may arrive before the VCT, so audio_service_type is
  judged once both are known (as 0x02 at the end when no channel describes the program).
- A/71 §4 asks stream_info_details "for each essential elementary stream component", and
  its footnote 1 says MPEG-2 video and AC-3 need not be signaled. VCT-CLIST-PMT therefore
  requires the PMT's AVC (0x1B) and E-AC-3 (0x87) streams in the primary list, and accepts
  0x02 and 0x81 missing; listed types may be absent from the PMT (A/71 §6). No standard
  held defines stream_info_details for 0x02, 0x1B or 0x81, so only their length is judged.
- A/53-6:2013 §7.2.9 sets length_of_details 1 for E-AC-3 but defines future_fields() for
  later editions. VCT-CLIST-EAC3 reports any other length; a stream written to a later
  edition would need it allowed. max_channels is read as counting the LFE, so 7.1 is 8
  (inferred: the text says "the maximum number of audio channels").
- A byte's arrival time is defined by the PCRs and the bytes of the complete transport
  stream between them (H.222.0 §2.4.2.2, equations 2-4 and 2-5). One program filtered out of
  a carrier keeps the carrier's PCRs but loses the bytes between them, so its byte positions
  give a schedule the mux never built: H.222.0 says the conversion "may necessitate the
  correction of PCR values" (Introduction, Figure Intro. 3). Such a stream is a partial
  transport stream (EN 300 468 §7.0: a subset of the original's streams, possibly with
  temporal discontinuities; §7.1.0: its PSI restricted to the PAT and PMTs that describe the
  streams within it; §7.2.1: its delivery described by a peak rate and smoothing buffer of
  its own). EN 300 468 is DVB's; ATSC and SCTE define no partial stream, so the checker
  takes from it only the definition and the PSI rule. `--partial` turns off the rules that
  measure the arrival schedule (listed at the end) and adds PARTIAL-PAT-PROGRAM,
  PARTIAL-PID-UNREFERENCED and PARTIAL-MGT-PID; the content rules, PSIP among them, are
  unchanged.
- A PMT applies to the data that arrives once it is valid, when its last byte has left Bsys
  (H.222.0 §2.4.4, p.46; SPEC §7.8). With the buffer model and a known rate, the checker
  judges each elementary stream's data by the PMT valid when its packet arrives, from its own
  Bsys model; otherwise from the end of the PMT section.

<!-- generated: tb-ts-verify --rules-md -->
## Counts

| Scope | S1 | S2 | S3 | S4 | Total | Checked |
|---|---|---|---|---|---|---|
| packet | 6 | 9 | 3 | 2 | 20 | 20 |
| section | 5 | 7 | 1 | 1 | 14 | 14 |
| PSI | 6 | 3 | 11 | 3 | 23 | 23 |
| descriptor | 1 | 4 | 14 | 1 | 20 | 20 |
| PES | 3 | 6 | 8 | 0 | 17 | 17 |
| PCR and rate | 2 | 1 | 2 | 4 | 9 | 9 |
| PSIP | 0 | 0 | 40 | 6 | 46 | 46 |
| cross-check | 3 | 1 | 13 | 2 | 19 | 19 |
| buffer model | 1 | 9 | 2 | 0 | 12 | 12 |
| elementary stream | 0 | 3 | 4 | 3 | 10 | 10 |
| **all** | 27 | 43 | 98 | 22 | 190 | 190 |

## Scope: packet

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `TS-SYNC-LOSS` | S1 | TR 101 290 §5.2.1 item 1.1; H.222.0 Annex G.1 | 22 | Synchronization is lost after two consecutive corrupted sync bytes and regained after five consecutive correct ones (188-byte packets); bytes outside sync are not analyzed. | yes |
| `TS-SYNC-BYTE` | S1 | TR 101 290 §5.2.1 item 1.2; H.222.0 §2.4.3.3 | 22; 21 | Every packet starts with sync_byte 0x47, 188 bytes after the previous one. | yes |
| `TS-TEI` | S1 | TR 101 290 §5.2.2 item 2.1; H.222.0 §2.4.3.3 | 23; 21 | transport_error_indicator is 0 (1 marks an uncorrectable error; nothing else is derived from such a packet). | yes |
| `TS-AF-LENGTH` | S1 | H.222.0 §2.4.3.4, §2.4.3.5 | 23-24 | adaptation_field_length is 183 when adaptation_field_control is 10 and 0 to 182 when it is 11, and the fields its flags announce fit inside it. | yes |
| `CC-ERROR` | S1 | TR 101 290 §5.2.1 item 1.4; H.222.0 §2.4.3.3 | 22-23; 22 | continuity_counter increments by one (mod 16) per packet with payload on each PID other than 0x1FFF; it does not increment in adaptation-only packets; a jump is legal only with discontinuity_indicator set. | yes |
| `CC-DUPLICATE` | S1 | TR 101 290 §5.2.1 item 1.4; H.222.0 §2.4.3.3 | 22-23; 22 | A packet may be sent twice (two consecutive packets with the same continuity_counter), never three or more times. | yes |
| `TS-AFC-RESERVED` | S2 | H.222.0 §2.4.3.3, Table 2-5 | 22 | adaptation_field_control 00 is reserved; decoders discard the packet. | yes |
| `TS-OPCR` | S2 | H.222.0 §2.4.3.5 | 26 | An OPCR is coded only in a packet that also carries a PCR. | yes |
| `TS-NULL` | S2 | H.222.0 §2.4.3.3 | 21-22 | Null packets (PID 0x1FFF) have payload_unit_start_indicator 0, transport_scrambling_control 00 and adaptation_field_control 01. | yes |
| `TS-PID-RESERVED` | S2 | H.222.0 §2.4.3.3, Table 2-3 | 22 | PIDs 0x0004 to 0x000F are reserved. | yes |
| `TS-PCR-PID` | S2 | H.222.0 §2.4.3.3, Table 2-3 note | 22 | Only packets of PIDs 0x0000, 0x0001 and 0x0010 to 0x1FFE may carry a PCR. | yes |
| `CC-DUP-CONTENT` | S2 | H.222.0 §2.4.3.3 | 22 | A duplicate packet repeats every byte of the original, except that a PCR, if present, carries a valid value. | yes |
| `TS-RAI` | S2 | H.222.0 §2.4.3.5 | 24-26 | random_access_indicator 1: the next PES packet to start on the PID begins with an elementary stream access point (MPEG-2: a sequence header, after a sequence_end_code if any; AVC: an access unit whose SPS and PPS come before its first slice; audio: a syncframe) and carries a PTS. | yes |
| `TS-RAI-PCR` | S2 | H.222.0 §2.4.3.5 | 26 | On a PCR_PID, random_access_indicator is 1 only in a packet that carries a PCR. | yes |
| `TS-ESPI` | S2 | H.222.0 §2.4.3.5 | 26 | elementary_stream_priority_indicator 1 only on a packet whose payload holds bytes of an intra-coded slice: of an I picture (MPEG-2) or of a slice with slice_type 2, 4, 7 or 9 (AVC). | yes |
| `PID-RANGE` | S3 | SCTE 54 2024 §7.9.4; SCTE 54 2009 Table 5.7 | 23; 23 | PMT PIDs and elementary PIDs are within 0x0030 to 0x1FEF; PID 0x1FFE (DOCSIS) is not used. | yes |
| `TS-AVC-RAI` | S3 | SCTE 128-2 §6.4.2.1; H.222.0 §2.4.3.5 | 11; 25 | The packet with the PES header of an AVC random access point (an access unit with SPS and PPS before an I or IDR picture) has an adaptation field with random_access_indicator 1. | yes |
| `TS-AVC-ESPI` | S3 | SCTE 128-2 §6.4.2.1 | 11-12 | In an AVC random access point (random_access_indicator 1), elementary_stream_priority_indicator is 1 on the packet with the first slice of the picture, and that packet is the one with random_access_indicator or the next packet of the PID. | yes |
| `TS-DISCONTINUITY` | S4 | H.222.0 §2.4.3.5; SPEC §5.2 | 24-25 | discontinuity_indicator is set: a time-base or continuity discontinuity is announced (legal; this project's output never sets it). | yes |
| `TS-DVB-PID` | S4 | TR 101 290 §5.2.3 items 3.1-3.8; SCTE 54 2009 Table 5.7 | 25-26; 23 | PIDs 0x0010 to 0x0014 (DVB NIT, SDT, EIT, RST, TDT) carry packets. ATSC has no NIT or SDT, so TR 101 290 indicators 3.1, 3.2 and 3.5 to 3.8 do not apply; their PIDs should be unused. | yes |

## Scope: section

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `SECT-CRC` | S1 | TR 101 290 §5.2.2 item 2.2; H.222.0 Annex A; A/65 §4.1 | 23-24; 152; 20 | CRC_32 (polynomial 0x04C11DB7, initial value all ones, no reflection) of every long-form section (PAT, CAT, PMT and all PSIP tables) leaves the decoder register at zero. Nothing else is derived from a section that fails. | yes |
| `SECT-POINTER` | S1 | H.222.0 §2.4.4.1, §2.4.4.2 | 46 | pointer_field points inside the payload, and exactly at the end of the section that is in progress on the PID. | yes |
| `SECT-PUSI` | S1 | H.222.0 §2.4.3.3 | 21 | A packet that carries the first byte of a section has payload_unit_start_indicator 1; a packet with it set carries a section start. | yes |
| `SECT-INCOMPLETE` | S1 | H.222.0 §2.4.4 | 46 | A section is not cut short by the start of the next one (a section lost to a continuity error is counted under CC-ERROR only). | yes |
| `SECT-LENGTH` | S1 | H.222.0 §2.4.4.5, §2.4.4.7, §2.4.4.9, §2.4.4.11; A/65 §6.1-6.6 | 48-53; 24-45 | section_length does not exceed the table's maximum: 1021 (first two bits 00) for PAT, CAT, PMT, STT, VCT and RRT; 4093 for MGT, EIT, ETT and other private sections; and the section is long enough for its fixed fields. | yes |
| `SECT-STUFFING` | S2 | H.222.0 §2.4.4.2 | 46 | Once a stuffing byte 0xFF follows a section in a packet, every remaining byte of that packet is 0xFF. | yes |
| `SECT-SYNTAX` | S2 | H.222.0 §2.4.4.5, §2.4.4.9; A/65 §4.1 | 48, 50-51; 18-19 | section_syntax_indicator is 1 for PAT, CAT, PMT and PSIP tables; the bit after it is '0' for PAT, CAT and PMT and private_indicator '1' for PSIP; section_number does not exceed last_section_number; loops and descriptors fit the section. | yes |
| `SECT-SINGLE` | S2 | H.222.0 §2.4.4.9; A/65 §6.1, §6.2, §6.4, §6.6 | 50; 24, 27, 37, 45 | PMT, STT, MGT, RRT and ETT are single sections: section_number and last_section_number are 0. | yes |
| `SECT-LAST-SECTION` | S2 | H.222.0 §2.4.4.5; A/65 §6.3.1 | 48; 31 | All sections of one version of a table carry the same last_section_number. | yes |
| `SECT-VERSION-STEP` | S2 | H.222.0 §2.4.4.5, §2.4.4.9, §2.4.3.5; A/65 §6.2, §6.3.1, §6.5, §6.6 | 48, 51, 25; 27, 31, 42, 45 | version_number changes by +1 modulo 32 (a single jump is allowed after discontinuity_indicator on the table's PID). | yes |
| `SECT-VERSION-STALE` | S2 | H.222.0 §2.4.4.5, §2.4.4.9; A/65 §6.2, §6.3.1, §6.5, §6.6 | 48, 51; 27, 31, 42, 45 | The content of a table changes only together with a new version_number (the STT, whose version is always 0, excepted). | yes |
| `SECT-TABLE-PID` | S2 | H.222.0 §2.4.4.4, Table 2-31; A/65 §5, §6.1-§6.6 | 47; 20-45 | Each table is on its PID: PMT only on PMT PIDs, STT, MGT, VCT and RRT only on 0x1FFB, EIT only on EIT PIDs and ETT only on ETT PIDs of the MGT, and no PAT, CAT or PMT on 0x1FFB. | yes |
| `SECT-CURRENT-NEXT` | S3 | A/65 §6.1, §6.2, §6.5, §6.6, §6.4 | 24, 27, 43, 45, 38 | current_next_indicator is 1 in STT, MGT, EIT, ETT and RRT sections ("next" tables exist only for PAT, CAT, PMT and VCT). | yes |
| `SECT-VERSION-NOOP` | S4 | H.222.0 §2.4.4.5; A/65 §6.2, §6.5, §6.6, Annex D.9 | 48; 26-27, 42-43, 45, 123-124 | version_number changed although the content of the table is identical: receivers re-acquire the table for nothing. An EIT-k or an ETT is one table on its PID, its instances (one per source_id or ETM) sharing its version and its MGT entry: a new version of it is a no-op only when no instance changed. | yes |

## Scope: PSI

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `PAT-INTERVAL-TR` | S1 | TR 101 290 §5.2.1 item 1.3a | 22 | A section with table_id 0x00 occurs on PID 0x0000 at least every 0.5 s. | yes |
| `PAT-TABLE-ID` | S1 | TR 101 290 §5.2.1 item 1.3a; H.222.0 §2.4.4.4 | 22; 47 | PID 0x0000 carries only sections with table_id 0x00. | yes |
| `PAT-SCRAMBLED` | S1 | TR 101 290 §5.2.1 item 1.3a | 22 | transport_scrambling_control is 00 on PID 0x0000. | yes |
| `PMT-INTERVAL-TR` | S1 | TR 101 290 §5.2.1 item 1.5a | 22 | A section with table_id 0x02 occurs on each program_map_PID of the PAT at least every 0.5 s. | yes |
| `PMT-SCRAMBLED` | S1 | TR 101 290 §5.2.1 item 1.5a | 22 | transport_scrambling_control is 00 on every packet of a PMT PID. | yes |
| `PCR-MISSING` | S1 | H.222.0 §2.4.4.9, §2.7.2 | 51; 109 | The PCR_PID of each program (other than 0x1FFF) carries PCRs. | yes |
| `PAT-PROGRAM-DUP` | S2 | H.222.0 §2.4.4.5 | 48 | A program_number occurs at most once in one version of the PAT, with one program_map_PID. | yes |
| `PMT-PROGRAM` | S2 | H.222.0 §2.4.4.9; A/53-3 §5.4.1; SCTE 54 §7.5 | 51; 12; 14 | A PMT PID carries the TS_program_map_section of the program_number the PAT assigns to it, and no other program's. | yes |
| `PMT-AVC-TIMING` | S2 | H.222.0 §2.6.66; SCTE 128-1 §7.2.1.2 Table 7 | 97; 12 | An AVC stream whose sequence parameter sets carry no VUI timing information (timing_info_present_flag 0) has an AVC_timing_and_HRD_descriptor (tag 0x2A) in the PMT. | yes |
| `PAT-INTERVAL` | S3 | SCTE 54 §7.5; A/53-3 §5.4.1 | 14; 12 | The last bytes of successive program_association_sections are at most 100 ms apart (140 ms only when needed to stay under the 80 kbit/s system data rate). | yes |
| `PAT-PMT-PID-SHARED` | S3 | A/53-3 §5.4.1; SCTE 54 §7.5 | 12; 14 | A PMT PID carries one program definition: two programs of the PAT do not share a program_map_PID. | yes |
| `PAT-TSID` | S3 | TR 101 290 §5.3.4.1; A/65 Annex G.5.2 | 36; 138-139 | transport_stream_id equals the configured value (option --tsid) and does not change: receivers match it against the VCT's channel_TSID and remember it with the frequency. | yes |
| `PSI-AF` | S3 | A/53-3 §5.4.1; SCTE 54 §7.5 | 12; 14-15 | Packets of PID 0x0000 and of PMT PIDs carry an adaptation field only to set discontinuity_indicator (a version discontinuity). | yes |
| `PMT-INTERVAL` | S3 | SCTE 54 §7.5; A/53-3 §5.4.1 | 14; 12 | The last bytes of successive TS_program_map_sections of a program are at most 400 ms apart. | yes |
| `PMT-PRIVATE-REG` | S3 | SCTE 54 §7.2.4; A/53-3 §5.2.1.3, §5.6.2 | 13; 11, 14 | An elementary stream with a user-private stream_type (0xC4 to 0xFF) carries a registration descriptor in its ES_info loop. | yes |
| `PMT-VIDEO-COUNT` | S3 | SCTE 54 §7.4; A/53-3 §5.1.3.1 | 14; 10 | A program carries at most one video elementary stream. | yes |
| `PMT-AUDIO-CM` | S3 | SCTE 54 §7.3; A/53-3 §5.1.3.1 | 14; 10-11 | A program with AC-3 or E-AC-3 audio has at least one complete main service (bsmod 0 in an AC-3 audio descriptor, or audio_service_type 0 in an E-AC-3 one). | yes |
| `PMT-DSA` | S3 | A/53-3 §5.4.1; A/53-3 Amendment 1 §5.4.1 | 12; 4-5 | Every MPEG-2 video (0x02) and AVC video (0x1B) elementary stream has a data_stream_alignment_descriptor of length 1 with alignment_type 0x02. | yes |
| `PMT-AUDIO-DESC` | S3 | A/53-3 §5.8.1.1, §5.8.1.3; SCTE 54 §7.9.3.1, §7.9.3.3 | 15-16; 19-20 | Every AC-3 (0x81) elementary stream has an AC-3_audio_stream_descriptor (0x81) and every E-AC-3 (0x87) one an E-AC-3 descriptor (0xCC) in its ES_info loop. | yes |
| `PMT-AUDIO-AC3-CM` | S3 | A/53-3 §5.1.3.1, §5.1.3.2; A/53-6 §7.1 note, §7.2; SCTE 54 §7.3 | 10-11; 11; 13-14 | On a channel of service_type 0x02 or 0x03 (or when no VCT gives the program a type by the end), a program whose complete main audio is E-AC-3 only has no AC-3 complete main service, which A/53 Part 3 requires; SCTE 54 holds E-AC-3 to A/53 Part 6, which adds it beside that AC-3 one. Not checked on 0x07 and 0x09, where E-AC-3 alone is allowed (A/53-6 §7.2). The service type comes from the VCT. | yes |
| `PAT-NIT` | S4 | A/53-3 §5.4.1; A/65 §5 footnote 7 | 12; 20 | program_number 0 (network_PID) should be avoided: ATSC defines no NIT. | yes |
| `PMT-STREAM-TYPE` | S4 | SCTE 54 §7.9.2, Table 3 | 19 | stream_type is one of those SCTE 54 lists (0x01, 0x02, 0x05, 0x06, 0x0F, 0x11, 0x1B, 0x24, 0x2D, 0x2E, 0x80, 0x81, 0x87, 0x88) or user private; others are worth a look. | yes |
| `PMT-AVC-DESC` | S4 | H.222.0 §2.14.2; SCTE 128-2 §6.3.2.1 | 136; 9 | An AVC (0x1B) elementary stream has no AVC_video_descriptor (tag 0x28): required only for still or 24-hour pictures, but H.222.0 says the profile and highest level should be signaled with it. | yes |

## Scope: descriptor

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `DESC-LOOP` | S1 | H.222.0 §2.4.4.9, §2.6 | 50-51, 68 | Descriptors exactly fill their loop (program_info_length, ES_info_length, and the descriptor loops of PSIP tables). | yes |
| `DESC-AC3` | S2 | A/52 Annex A §A4.3, Tables A4.1-A4.6 | 116-120 | AC-3_audio_stream_descriptor: its fields fit the length; sample_rate_code is not 011; surround_mode is not 11; num_channels is not 1110 or 1111; priority is not 00; langcod and langcod2 are 0xFF; language_flag_2 is 1 only with num_channels 0000. | yes |
| `DESC-ISO639` | S2 | H.222.0 §2.6.18, §2.6.19 | 78 | ISO_639_language_descriptor: the length is a multiple of 4 (language code and audio_type). | yes |
| `DESC-EAC3` | S2 | A/52 Annex G §G3.5, Tables G.1-G.6 | 262-268 | E-AC-3_audio_descriptor: at least two bytes; reserved bits 1; the fields its flags announce fit the length; zero_bits are zero without bsid; priority is not 00; audio_service_type, full_service_flag and number_of_channels meet the restrictions of Tables G.2 and G.3 (110 and 111 are reserved); language_flag_2 only with 1+1. | yes |
| `DESC-AVC` | S2 | H.222.0 §2.6.64, Table 2-89 | 96-97 | AVC_video_descriptor has four bytes after its length. | yes |
| `DESC-DUP` | S3 | A/53-3 §5.8 | 15 | No descriptor tag occurs twice in one PMT descriptor loop (registration descriptors are counted by DESC-REG-DUP). | yes |
| `DESC-REG-DUP` | S3 | SCTE 54 §7.2.1; A/53-3 §5.2.1 | 12; 11 | At most one registration descriptor in a descriptor loop. | yes |
| `DESC-AC3-ATSC` | S3 | A/53-3 §5.8.1.1; SCTE 54 §7.9.3.1 | 15; 20 | AC-3 descriptor on ATSC/cable: bit_rate_code signals at most 448 kbit/s (0 to 15 or 32 to 47) and num_channels is 1 to 13. | yes |
| `DESC-AC3-STREAM` | S3 | A/53-3 §5.8.1.1 item 4; SCTE 54 §7.9.3.1 item 5; A/52 §A4.3 | 15; 20; 117-118 | The AC-3 descriptor matches the elementary stream: bsmod, bsid, sample rate, acmod (num_channels below 8) and the exact bit rate (bit_rate_code below 32). | yes |
| `DESC-AC3-LANGUAGE` | S3 | A/53-3 §5.8.1.1, §5.8.1.4; SCTE 54 §7.9.3.6 | 15-17; 21 | When two or more AC-3 or E-AC-3 streams of a program carry the same type of service (bsmod, or audio_service_type), each audio descriptor carries its language. | yes |
| `DESC-AC3-PRIMARY` | S3 | SCTE 54 §7.9.3.6; A/53-3 §5.8.1.4 | 21; 17 | At most one AC-3 or E-AC-3 stream of a program is labeled primary (priority 01). | yes |
| `DESC-AC3-MAINID` | S3 | SCTE 54 §7.6; A/53-3 §5.4.2 | 15; 13 | Main audio services of a program (AC-3 with bsmod below 2, E-AC-3 with audio_service_type below 2 and a mainid) carry distinct mainid values, across both codecs. | yes |
| `DESC-ISO639-ATSC` | S3 | A/53-3 §5.8.1.2; SCTE 54 §7.9.3.2 | 16; 20 | For AC-3 and E-AC-3 audio: the ISO 639 language equals the audio descriptor's language, audio_type is 0x00, and when it is used and two or more streams share a type of service every one of them carries it. | yes |
| `DESC-COMPONENT-NAME` | S3 | SCTE 54 §7.9.3.9; A/65 §6.9.7 | 21; 74 | Audio components of a program with the same language and the same service type (bsmod or audio_service_type) each carry a component_name_descriptor (0xA3). | yes |
| `DESC-EAC3-ATSC` | S3 | A/53-3 §5.8.1.3; A/53-6 §5.1, §5.3, §7.1, §7.1.5, §7.2, §7.2.8; A/52 §G3.5; SCTE 54 §7.9.3.3 | 16; 8-9, 11-13; 264-267; 20 | E-AC-3 descriptor on ATSC/cable: bsid, when sent, is 16; number_of_channels is not 1+1. On service_type 0x02 and 0x03 (or when no VCT gives it by the end) audio_service_type is CM, VI or HI, number_of_channels is not more than 5.1 and no substream1-3 is announced; on 0x07 audio_service_type is one of A/53-6 §7.2.1-7.2.7 (not E, 110) and the substream flags count the independent substreams besides 0. The service type comes from the VCT; channel counts and substream flags are judged with the stream's access units. | yes |
| `DESC-EAC3-STREAM` | S3 | A/53-3 §5.8.1.3; A/52 §G3.5; H.222.0 §2.4.4 | 16; 264-266; 46 | The E-AC-3 descriptor matches independent substream 0: audio_service_type equals its bsmod, bsid (when sent) its bsid, and number_of_channels the main service of each access unit (mono, stereo, up to 3/2 + LFE, or 101 when its dependent substream takes it beyond 5.1). Each syncframe is judged by the PMT valid when its first packet arrives: a new version is valid once its last byte has left Bsys (with the buffer model and a known rate). | yes |
| `DESC-AVC-STREAM` | S3 | H.222.0 §2.6.65; SCTE 128-2 §6.3.2.1 | 97; 9-10 | The AVC_video_descriptor holds for the stream: every SPS has a level_idc at most the descriptor's, a profile within the descriptor's (equal, or Main or constrained Baseline under High, constrained Baseline under Main) and the constraint flags the descriptor sets; AVC_still_present and AVC_24_hour_picture_flag are 0 (the stream has no still pictures here). | yes |
| `DESC-GENRE` | S3 | A/65 §6.9.13, Table 6.38; §6.7.2, Table 6.20 | 78-79; 58-59 | genre_descriptor: reserved '111'; attribute_count 1 to 31 and descriptor_length 1 + attribute_count; each attribute 0x01 to 0xFE; with no DCC Selection Code Table on the stream, each attribute is a code Table 6.20 assigns (0x20 to 0xAD). | yes |
| `DESC-CAPTION` | S3 | A/65 §6.9.2, Table 6.26 | 68-70 | caption_service_descriptor: length 1 + 6 x number_of_services; number_of_services 1 to 16; caption_service_number 1 to 63 when digital_cc is 1; at most one digital_cc 0 entry (CTA-708-E §4.5: "at most one CEA-608 datastream signaled"). | yes |
| `DESC-GA94` | S4 | A/53-3 §5.2.1.1; SCTE 54 §7.2.2 | 11; 12 | The program loop has no registration descriptor "GA94" (optional; it marks the program as ATSC). | yes |

## Scope: PES

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `PES-START` | S1 | H.222.0 §2.4.3.3, §2.4.3.6 | 21, 33 | On a PES PID, the payload of a packet with payload_unit_start_indicator 1 begins with packet_start_code_prefix 0x000001. | yes |
| `PES-HEADER` | S1 | H.222.0 §2.4.3.6 Table 2-21, §2.4.3.7 | 33-37 | PES header: the '10' bits; PES_header_data_length covers the optional fields its flags announce; PTS_DTS_flags is not 01. | yes |
| `PES-LENGTH` | S1 | H.222.0 §2.4.3.7 | 35 | A non-zero PES_packet_length equals the bytes of the PES packet after the field, up to where the next PES packet starts on the PID. | yes |
| `PES-TS-MARKER` | S2 | H.222.0 §2.4.3.6 Table 2-21 | 34 | PTS and DTS fields carry their 4-bit prefix ('0010' PTS only, '0011' PTS with DTS, '0001' DTS) and the three marker bits. | yes |
| `PES-LENGTH-ZERO` | S2 | H.222.0 §2.4.3.7 | 35 | PES_packet_length 0 (unbounded) is allowed only for video elementary streams in transport streams. | yes |
| `PES-DTS-REDUNDANT` | S2 | H.222.0 §2.7.5 | 110 | A DTS appears only when the decoding time differs from the presentation time: a DTS equal to the PTS is not coded. | yes |
| `PES-DTS-ORDER` | S2 | H.222.0 §2.4.2.4 | 18 | The decoding time is not after the presentation time (DTS <= PTS, modulo 2^33). | yes |
| `PES-PTS-NO-AU` | S2 | H.222.0 §2.7.5 | 110 | A PTS is coded only in a PES packet in which a picture start code (MPEG-2 video), an access unit (AVC) or an audio frame (AC-3, E-AC-3) begins (for audio, once the stream's framing is found). | yes |
| `PTS-REPETITION` | S2 | TR 101 290 §5.2.2 item 2.5; H.222.0 §2.7.4 | 23-24; 109 | PES packets with a PTS arrive at most 700 ms apart on every video and audio PID; the first within --stream-start-s (3 s) of the PMT that names the PID (the period is a repetition, which begins with the first PTS). A video stream that has ended (MPEG-2 sequence_end_code, H.264 end of sequence or end of stream) is owed none until its next PTS: H.222.0 §2.7.4 bounds consecutive PTS. | yes |
| `PES-LENGTH-VIDEO` | S3 | A/53-3 §5.5.1 | 13 | MPEG-2 video (stream_type 0x02) PES packets have PES_packet_length 0x0000. | yes |
| `PES-STREAM-ID` | S3 | A/52 Annex A §A4.2; A/53-3 §5.5.2; SCTE 54 §7.7.1; H.222.0 Table 2-22 | 115; 14; 16; 36 | AC-3 and E-AC-3 PES packets use stream_id 0xBD (private_stream_1); MPEG-2 and AVC video use 0xE0 to 0xEF. | yes |
| `PES-FLAGS` | S3 | A/53-3 §5.5; SCTE 54 §7.7 | 13; 15-16 | PES_scrambling_control is 00 and ESCR_flag, ES_rate_flag, PES_CRC_flag, PES_private_data_flag, pack_header_field_flag, program_packet_sequence_counter_flag and P-STD_buffer_flag are 0. | yes |
| `PES-VIDEO-PTS` | S3 | A/53-3 §5.5.1 | 13 | Every MPEG-2 video PES header carries a PTS. | yes |
| `PES-VIDEO-ALIGN` | S3 | A/53-3 §5.5.1 | 13 | MPEG-2 video PES packets have data_alignment_indicator 1 and their payload begins with an access unit (sequence header, group of pictures header or picture start code). | yes |
| `PES-AVC-PTS` | S3 | SCTE 128-2 §6.5; A/53-3 Amendment 1 §5.5.3 | 14; 5 | Every AVC video PES header carries a PTS. | yes |
| `PES-AVC-AU` | S3 | SCTE 128-2 §6.5; H.222.0 §2.14.1 | 14; 135 | An AVC PES packet holds one access unit start, at the start of its payload (so in the packet with the PES header): the payload begins with a start code prefix and no second access unit delimiter follows in the PES. | yes |
| `PES-EAC3-AU` | S3 | A/52 Annex G §G3.3 | 259-260 | An E-AC-3 PES payload begins with a syncframe of independent substream 0 that starts an access unit, and ends where an access unit ends: no access unit spans two PES packets (checked once the framing is found). | yes |

## Scope: PCR and rate

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `PCR-REPETITION` | S1 | TR 101 290 §5.2.2 item 2.3a; H.222.0 §2.7.2 | 23; 109 | The bytes holding the last bit of successive PCR bases on a PCR_PID arrive at most 100 ms apart (measured on the stream's byte positions at its rate). | yes |
| `PCR-DISCONTINUITY` | S1 | TR 101 290 §5.2.2 item 2.3b; H.222.0 §2.4.3.5 | 23; 24 | The difference of successive PCR values is within 0 to 100 ms unless discontinuity_indicator is set. | yes |
| `PCR-ACCURACY` | S2 | TR 101 290 §5.2.2 item 2.4, §5.3.2.6; H.222.0 §2.4.2.2 | 23, 33; 14 | Each PCR is within +-500 ns of the value its byte position gives on a straight line fitted to the PID's PCRs over about two seconds (the TS rate taken as constant). | yes |
| `PCR-ACCURACY-NOMINAL` | S3 | H.222.0 §2.4.2.2; TR 101 290 §5.3.2.6; SPEC §5.1 | 14; 33 | With --rate: each PCR is within +-500 ns of the value its byte position gives at the nominal rate (offset fitted over the same window). | yes |
| `TS-RATE` | S3 | H.222.0 §2.4.2.1; SCTE 54 §11 | 12; 25 | With --rate: the rate measured from the PCRs is within +-30 ppm of the nominal rate (the system clock is 27 MHz +-810 Hz, so a correct clock and a correct rate agree to that). | yes |
| `PCR-INTERVAL-40` | S4 | TR 101 290 Table 5.0b note 2; standards-digest §1.2 | 24 | PCRs more than 40 ms apart: the former DVB limit, and the upper end of this project's recommended 20 to 40 ms. | yes |
| `PCR-INTERVAL-TARGET` | S4 | SPEC §6.3 | - | PCRs further apart than the configured target (option --pcr-target-ms, default 30 ms, this project's mux setting). | yes |
| `TS-VBR` | S4 | H.222.0 §2.4.2.2; TR 101 290 §5.2.2 item 2.4 | 14; 24 | The rate between successive PCRs varies by more than 0.5 %: the stream is not constant bit rate, so PCR accuracy and the time base of the other checks are approximate. | yes |
| `TIME-BASE` | S4 | H.222.0 §2.4.2.2 | 13 | No time base: the stream has no PCR and no --rate was given, so no interval, rate or buffer check was made. | yes |

## Scope: PSIP

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `PSIP-AF` | S3 | A/65 §6.1, §6.2, §6.3.1, §6.3.2, §6.4, §6.5, §6.6 | 23, 25, 29, 34, 37, 41, 44 | Packets of 0x1FFB and of EIT and ETT PIDs have adaptation_field_control 01: no adaptation field. | yes |
| `PSIP-SCRAMBLED` | S3 | A/65 §6.1, §6.2, §6.3.1, §6.3.2, §6.4, §6.5, §6.6 | 23, 25, 29, 34, 37, 41, 44 | Packets of 0x1FFB and of EIT and ETT PIDs have transport_scrambling_control 00. | yes |
| `MGT-PACKET-START` | S3 | A/65 §6.2 | 25 | The packet carrying the MGT's table_id has payload_unit_start_indicator 1 and pointer_field 0x00. | yes |
| `PSIP-PROTOCOL-VERSION` | S3 | A/65 §6.1-§6.6 | 24, 27, 31, 39, 43, 45 | protocol_version is 0 in every PSIP section. | yes |
| `PSIP-REQUIRED` | S3 | SCTE 54 §7.8.1, §7.8.1.1; A/65 §5 | 16-17; 21-23 | System information is present: an MGT, an STT and a CVCT or TVCT on 0x1FFB (checked when the stream is longer than the table's maximum cycle). | yes |
| `MGT-INTERVAL` | S3 | SCTE 54 §7.8.1.2 Table 1; A/65 Table 7.1 | 17; 83 | The MGT repeats at most every 150 ms. | yes |
| `VCT-INTERVAL` | S3 | SCTE 54 §7.8.1.2 Table 1; A/65 Table 7.1 | 17; 83 | Each section of the CVCT (or TVCT) repeats at most every 400 ms. | yes |
| `STT-INTERVAL` | S3 | SCTE 54 §7.8.1.2 Table 1 | 17 | The STT repeats at most every 10 s (cable). | yes |
| `RRT-INTERVAL` | S3 | SCTE 54 §7.8.1.2 Table 1; A/65 Table 7.1 | 17; 83 | An RRT, when present, repeats at most every 60 s. | yes |
| `RRT-SYNTAX` | S3 | A/65 §6.4, Table 6.10 | 38-40 | An RRT: rating_region not 0 and the reserved byte of table_id_extension 0xFF, at least one dimension of 1 to 15 values, value 0 of each dimension with null strings, every string well formed, and nothing after the descriptors. | yes |
| `ADVISORY-SYNTAX` | S3 | A/65 §6.9.3, Table 6.27 | 69-70 | A content_advisory_descriptor: 1 to 8 rating regions, each once, rating dimensions in increasing order, rating_description_length at most 80 and its text well formed, and its length exactly what its fields take. | yes |
| `ADVISORY-NO-RRT` | S3 | A/65 §6.4 | 38 | A content advisory that rates in a region other than 1 (US) and 2 (Canada), whose systems CTA-766 defines, needs that region's RRT in the transport stream. | yes |
| `ADVISORY-UNDEFINED` | S3 | A/65 §6.9.3 | 70 | A content advisory's dimensions and values in a region with an RRT are ones that RRT defines. | yes |
| `PSIP-RATE` | S3 | SCTE 54 §7.8.1.2 Table 2; A/65 Table 7.2 | 18; 83 | 0x1FFB and every EIT and ETT PID carry at most 250,000 bit/s over any 1 s (measured in 100 ms slices). | yes |
| `STT-HEADER` | S3 | A/65 §6.1, Table 6.1 | 24 | The STT has table_id_extension 0x0000 and version_number 0. | yes |
| `STT-TIME` | S3 | A/65 §6.1 | 24-25 | system_time advances with the stream: between two STTs it moves by the elapsed stream time within +-2 s (each value is accurate to +-1 s). | yes |
| `STT-DS` | S3 | A/65 Annex A, Tables A1, A2 | 84-85 | daylight_saving: DS_hour is 0 to 18, and 0 when DS_day_of_month is 0. | yes |
| `MGT-HEADER` | S3 | A/65 §6.2 | 27 | The MGT has table_id_extension 0x0000 and tables_defined 2 to 370 (cable). | yes |
| `MGT-TABLE-TYPE` | S3 | A/65 §6.2 Table 6.3, §6.5, §6.6 | 27, 41, 44 | table_type values are not reserved and occur once; each EIT and ETT PID is unique among the table_type_PIDs and is not 0x1FFB; VCT and RRT are on 0x1FFB. | yes |
| `MGT-VERSION` | S3 | A/65 §6.2 | 27-28 | table_type_version_number equals the version_number of the table on table_type_PID. | yes |
| `MGT-NUMBER-BYTES` | S3 | A/65 §6.2 | 28 | number_bytes equals the total size of all sections of all instances of the table type (compared once the table's sections have all been seen twice, and at the end of the stream). | yes |
| `MGT-UNLISTED` | S3 | A/65 §6.2 | 25 | Every VCT, EIT, ETT and RRT present is listed in the MGT. | yes |
| `VCT-TSID` | S3 | A/65 §6.3.1 | 31 | The VCT's transport_stream_id equals the PAT's. | yes |
| `VCT-NUMBER` | S3 | A/65 §6.3.1, §6.3.2; SCTE 54 §7.8.1.1 | 32, 35; 17 | Channel numbers: TVCT major 1 to 99 and minor 0 to 999 (1 to 99 for service types 0x02 and 0x03); CVCT two-part numbers both below 1000, or a one-part number (major's six high bits 111111). | yes |
| `VCT-NUMBER-DUP` | S3 | A/65 §6.3.1, §6.3.2 | 32, 35 | No major/minor channel number pair occurs twice in the VCT. | yes |
| `VCT-SHORT-NAME` | S3 | A/65 §6.3.1 | 31-32 | short_name is one to seven valid UTF-16 code values padded with 0x0000. | yes |
| `VCT-CARRIER-FREQ` | S3 | A/65 §6.3.1 | 32 | carrier_frequency is 0. | yes |
| `VCT-FIELDS` | S3 | A/65 §6.3.1, §6.3.2, Tables 6.5, 6.6 | 32-34, 37 | modulation_mode is not reserved (0x00, 0x06 to 0x7F); ETM_location is not 11; service_type is not 0x00; source_id 0 only in a CVCT; inactive channels (program_number 0) are hidden. | yes |
| `VCT-SOURCE-ID-DUP` | S3 | A/65 §6.3.1, §6.3.2 | 34, 37 | source_id values 0x0001 to 0x0FFF are unique within the transport stream (channels of different programs do not share one). | yes |
| `VCT-CLIST-SYNTAX` | S3 | A/71 §6, Table 6.1 | 8-9 | component_list_descriptor (tag 0xBB) of a VCT channel: descriptor_length at most 253; component_count 1 to 36; each length_of_details at most 246; the components fill the descriptor exactly. | yes |
| `VCT-CLIST-TYPE-DUP` | S3 | A/71 §6.1 | 9 | A stream_type occurs at most once in one component_list_descriptor. | yes |
| `VCT-CLIST-INSTANCES` | S3 | A/71 §6, §6.1 | 7-9 | A channel's descriptor loop holds at most two component_list_descriptors: with two, one has alternate 0 and the other alternate 1; with one, its alternate flag is 0. | yes |
| `VCT-CLIST-MISSING` | S3 | A/71 §4; A/53-6 §7.2.9 | 6; 14 | An active channel of service_type 0x07 carries one or two component_list_descriptors (an E-AC-3 stream on it needs one in any case). | yes |
| `VCT-CLIST-FORMAT-ID` | S3 | A/71 §6 | 8 | In a component_list_descriptor, the stream types an ATSC standard defines (0x02, 0x1B, 0x81, 0x87) have format_identifier 0x47413934 ("GA94"). | yes |
| `VCT-CLIST-EAC3` | S3 | A/53-6 §7.2, §7.2.9, Table 7.1 | 11, 14 | On a channel of service_type 0x07, the stream_info_details of E-AC-3 (stream_type 0x87) follow Table 7.1: length_of_details 1, the reserved bit 1, max_channels 1 to 8 (at most 7.1). | yes |
| `EIT-WINDOW` | S3 | A/65 §5, §6.5 | 21-22, 40 | Every event in EIT-k overlaps the k-th 3-hour UTC window after the one containing the STT's time (checked away from window boundaries). | yes |
| `EIT-ORDER` | S3 | A/65 §6.5 | 41, 43 | Events of an EIT instance are in start-time order and do not overlap: each start_time is at least the previous event's start_time plus length_in_seconds. | yes |
| `ETT-ETM-ID` | S3 | A/65 §6.6, Table 6.14 | 45 | ETM_id: a channel ETM has bits 15 to 0 zero and is on the channel ETT PID; an event ETM has bits 1 to 0 '10' and is on an event ETT PID. | yes |
| `ETT-TID-EXT` | S3 | A/65 §6.6 and footnote 13 | 45 | ETT instances on one PID have distinct ETT_table_id_extension values (A/65 warns that some deployed receivers fail on non-zero values). | yes |
| `MSS-SYNTAX` | S3 | A/65 §6.10, Tables 6.39-6.41 | 79-82 | multiple_string_structure fits its field; compression_type is 0x00 to 0x02 (or 0xB0 and above); Huffman only with mode 0x00; mode is not reserved; UTF-16 segments have an even length and valid surrogates. | yes |
| `STT-INTERVAL-1S` | S4 | A/65 Table 7.1; standards-digest §2.3 | 83 | The STT repeats more often than every 1 s (the terrestrial maximum, and what receivers are commonly designed around). | yes |
| `EIT0-INTERVAL` | S4 | SCTE 54 §7.8.1.2; A/65 §7.1 | 17; 83 | Each section of EIT-0 repeats at most every 500 ms (recommended). | yes |
| `STT-GPS-UTC` | S4 | A/65 §6.1; standards-digest §3.1 [K] | 25 | GPS_UTC_offset is 18 s, the value since 2017-01-01 (no leap second has been announced since). | yes |
| `VCT-CLIST-AVC-DETAILS` | S4 | A/71 §6; A/72-2:2014 §6.3, Table 6.1; A/72-3 Amend. 1 §1.3 | 9; 6-7; 3 | On a channel of service_type 0x07, AVC video (stream_type 0x1B) listed with length_of_details 0. No standard in force defines stream_info_details() for 0x1B: A/72 Part 2:2014 did (Table 6.1, 16 bits of fields, while its text says length_of_details is 1), and ATSC withdrew it in 2023, its AVC signaling now in A/53-3:2023, which defines none. Informational. | yes |
| `VCT-CLIST-OTHER` | S4 | A/71 §4, §5, Annex B.1 | 6-7, 12 | A component_list_descriptor on a channel of a service_type other than 0x07 and 0x09: legal, but only parameterized services define it, and receivers that do not know it ignore it. | yes |
| `MSS-HUFFMAN` | S4 | A/65 §6.10, Annex C | 80 | A string segment is Huffman compressed (compression_type 0x01 or 0x02): legal, but this checker does not decode it (the tables of Annex C are not implemented), so its text is not checked. | yes |

## Scope: cross-check

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `PID-MISSING` | S1 | TR 101 290 §5.2.1 item 1.6 | 22-23 | A PID referenced by a PMT (elementary and PCR PIDs) or by the MGT carries packets: elementary and PCR PIDs at least every --pid-timeout (1 s), the first within --stream-start-s (3 s) of the PMT that names it, MGT PIDs of a table type with bytes (number_bytes not 0; an EIT of no virtual channel has none, A/65 §6.5) at least every --psip-pid-timeout (60 s). | yes |
| `CAT-ERROR` | S1 | TR 101 290 §5.2.2 item 2.6 | 24 | Scrambled packets (transport_scrambling_control not 00) appear only with a CAT present; PID 0x0001 carries only table_id 0x01. | yes |
| `PARTIAL-PAT-PROGRAM` | S1 | EN 300 468 §7.0, §7.1.0; H.222.0 §2.4.4.3; TR 101 290 §5.2.1 item 1.5a | 129; 47; 22 | With --partial: every program the PAT lists is present in the stream: by its end, a TS_program_map_section of the program has arrived on its program_map_PID, and its PCR_PID or one of its elementary PIDs has carried a packet. (A partial TS's PSI is restricted to the PAT and PMTs that describe the streams within it; in place of PMT-INTERVAL-TR, whose period is an arrival time.) | yes |
| `PID-CONFLICT` | S2 | H.222.0 §2.4.3.3, §2.4.4.5, §2.4.4.9 | 21, 48, 51 | A PID has one role: it is not both a PMT PID and an elementary PID, nor an elementary PID of two stream types, nor a PSI or PSIP PID used for PES. | yes |
| `PID-UNREFERENCED` | S3 | TR 101 290 §5.2.3 item 3.4a | 25 | Every PID other than 0x0000 to 0x001F, 0x1FFB and 0x1FFF is referenced by the PAT, a PMT, the CAT or the MGT within 0.5 s of appearing. | yes |
| `MGT-PID-TABLE` | S3 | A/65 §6.2, §6.5, §6.6 | 25, 41, 44 | Each table_type_PID of the MGT carries the table its table_type names (EIT PIDs table_id 0xCB, ETT PIDs 0xCC). | yes |
| `VCT-PROGRAM` | S3 | A/65 §6.3.1 | 33-34 | An active virtual channel of this transport stream (channel_TSID equal to the PAT's, program_number neither 0 nor 0xFFFF) names a program of the PAT. | yes |
| `VCT-COVERAGE` | S3 | SCTE 54 §7.8.1.1; A/65 §5.2 | 17; 23 | Every program of the PAT is described by a virtual channel of the VCT. | yes |
| `VCT-SLD` | S3 | A/65 §6.9.5 | 72-73 | A service_location_descriptor equals the PMT on air: the same PCR_PID, and every elementary stream with the same stream_type, PID and language (zeros when the PMT gives none). | yes |
| `VCT-SLD-MISSING` | S3 | A/65 §6.9.5; Annex G.5.3 | 71-72; 139 | Every active channel of a TVCT carries a service_location_descriptor (not required in a CVCT). | yes |
| `VCT-CLIST-PMT` | S3 | A/71 §4 and footnote 1, §6 | 6, 7 | On a channel of service_type 0x07, every AVC (0x1B) and E-AC-3 (0x87) stream of the program's PMT is listed in the primary component_list_descriptor (alternate 0). MPEG-2 video (0x02) and AC-3 (0x81) need not be listed, and listed types may be absent from the PMT. | yes |
| `VCT-CLIST-EAC3-STREAM` | S3 | A/53-6 §7.2.9, Table 7.1; A/52 §G3.5, Table G.3 | 14; 264-266 | On a channel of service_type 0x07, the E-AC-3 stream_info_details hold for the program's E-AC-3 streams: fscod equals each access unit's, and max_channels is at least the channels of every access unit (LFE counted) and what number_of_channels of each E-AC-3 descriptor implies (101: more than 6). | yes |
| `EIT-INSTANCE` | S3 | A/65 §6.5 | 40 | Every virtual channel (other than data-only service_type 0x04) has an instance (its source_id) in each EIT-k the MGT lists, with num_events_in_section 0 when it has no event. | yes |
| `EIT-SPAN-ID` | S3 | A/65 §6.5 | 40 | An event that extends over two EITs has the same event_id in both. | yes |
| `ETM-MISSING` | S3 | A/65 §6.3.1 Table 6.6, §6.5 Table 6.12 | 33, 43 | A channel or event with ETM_location 01 has its ETM in this transport stream (checked once the ETT PIDs have cycled, and at the end). | yes |
| `PARTIAL-MGT-PID` | S3 | A/65 §1.1.1, §1.1.2, §6.2; EN 300 468 §7.1.0 | 10-11, 25; 129 | With --partial: every table_type_PID of the MGT other than 0x1FFB carries packets. The MGT defines the PSIP tables included in this transport stream (A/65 §1.1.2), so a partial stream that keeps the original's MGT and leaves out the tables it lists breaks it. Judged at the end, for the MGT in force, when it was in force for at least --psip-pid-timeout (60 s) of the program clock: a PID that carried no packet in the whole stream. (In place of PID-MISSING for the MGT's PIDs, whose period is an arrival time.) | yes |
| `PARTIAL-PID-UNREFERENCED` | S3 | EN 300 468 §7.0, §7.1.0, §5.1.3 Table 1; H.222.0 §2.4.4.3, §2.4.4.8, Table 2-3; A/65 §6.2; TR 101 290 §5.2.3 item 3.4a | 129, 23; 47, 50, 22; 25; 25 | With --partial: every packet is on a PID the tables received so far reference (a PMT PID of the PAT, a PCR_PID or elementary PID of a PMT of the PAT, a PID of the CAT or of the MGT), or on 0x0000 to 0x0003, 0x001E, 0x001F (DIT, SIT), 0x1FFB or 0x1FFF. Packets before the PAT and every PMT it names have arrived are judged once they have. (In place of PID-UNREFERENCED, whose 0.5 s is an arrival time.) | yes |
| `VCT-CHANNEL-TSID` | S4 | A/65 §6.3.1; SCTE 54 §7.8.1.1; standards-digest §2.8 | 33; 17 | A virtual channel names another transport stream (channel_TSID differs from the PAT's): legal, but this project lists only its own programs. | yes |
| `EIT-SOURCE` | S4 | A/65 §6.5 | 40 | An EIT instance names a source_id that no virtual channel of the VCT has. | yes |

## Scope: buffer model

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `EQAM-VIDEO-DRY` | S1 | SPEC §10.5 (a requirement of this plant's EQAM-420B, measured; not a standard) | - | The first packet of every video PES arrives at least 50 ms before the largest decoding time of the PES before it on the PID, or, when it follows the PES before back to back, not after it: the modulator drops the whole carrier for about half a second when a video PID runs dry by its reckoning. | yes |
| `TSTD-TB-OVERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6; TR 101 290 §5.2.3 item 3.3 | 14-15, 19; 25 | The transport buffer TBn (512 bytes, emptied at Rxn: 1.2 x Rmax for MPEG-2 video, 1.2 x BitRate for AVC (H.222.0 §2.14.3.1), 2 Mbit/s for audio) never overflows. | yes |
| `TSTD-TBSYS-OVERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6; TR 101 290 §5.2.3 item 3.3 | 14-15, 19; 25 | TBsys (512 bytes, emptied at 1 Mbit/s; fed by PIDs 0 to 3 and the program's PMT PID) never overflows. | yes |
| `TSTD-TB-EMPTY` | S2 | H.222.0 §2.4.2.6; TR 101 290 §5.2.3 item 3.9 | 19; 26 | TBn and TBsys are empty at least once every second. | yes |
| `TSTD-BSYS-OVERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6 | 16, 18, 19 | Bsys (1536 bytes, emptied at Rsys = max(80 kbit/s, rate / 500)) never overflows. | yes |
| `TSTD-MB-OVERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6, §2.14.3.1; H.262 Tables 8-13, 8-14; H.264 Table A-1 | 15-17, 19, 137-138 | The video multiplexing buffer MBn never overflows: MPEG-2 BSmux + BSoh, plus VBVmax - vbv_buffer_size at Main level and below (leak method, Rbx = Rmax, or min(1.05 Res, Rmax) at High-1440 and High level); AVC BSmux + BSoh with Rbx = 1200 MaxBR of the level. | yes |
| `TSTD-MB-EMPTY` | S2 | H.222.0 §2.4.2.6 | 19 | MBn empties at least once every second (leak method). | yes |
| `TSTD-EB-UNDERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6 | 18-19 | Every byte of a video access unit has reached EBn (size vbv_buffer_size, or 1200 MaxCPB for AVC) by its decoding time (DTS, else PTS), unless low_delay is set. | yes |
| `TSTD-B-UNDERFLOW` | S2 | H.222.0 §2.4.2.3, §2.4.2.6 | 18-19 | Every byte of an audio frame has reached Bn by its presentation time. | yes |
| `TSTD-DELAY` | S2 | H.222.0 §2.4.2.6; TR 101 290 §5.2.3 item 3.10 | 19; 26 | No byte of an access unit spends more than 1 s in the buffers: the decoding time is at most 1 s after the arrival of the access unit's first byte (10 s for AVC). | yes |
| `TSTD-B-OVERFLOW` | S3 | A/52 Annex A §A4.4, Annex G §G3.6.1; A/53-5 §5.7; A/53-3 §5.1.2; SCTE 54 §7.1.2 | 120, 269; 7; 10; 12 | The audio main buffer Bn (holding PES headers and frames) never overflows: 2592 bytes for AC-3, 12,896 bytes for E-AC-3. | yes |
| `PSIP-SB-OVERFLOW` | S3 | SCTE 54 §7.8.1.2; A/65 §7.1; H.222.0 §2.6.30 | 18; 83; 81 | The smoothing buffer of 0x1FFB and of every EIT and ETT PID (1024 bytes, whole packets in at the TS rate, out at 250,000 bit/s) never overflows. | yes |

## Scope: elementary stream

| ID | Sev | Clause | Page | Rule | Checked |
|---|---|---|---|---|---|
| `ES-AC3-SYNC` | S2 | A/52 §5.3, §5.4.1, Table 5.18; H.222.0 §2.4.3.7 | 30, 37, 51-52; 37 | AC-3 syncframes follow each other: each starts with syncword 0x0B77 where the previous one's frmsizecod ends it, fscod is not 11 and frmsizecod is at most 37; the first frame after a PES start with data_alignment_indicator begins the payload. | yes |
| `ES-AVC-AUD` | S2 | H.222.0 §2.14.1; H.264 §7.4.1.2.3 | 135 | Every AVC access unit begins with an access unit delimiter (nal_unit_type 9): checked on the first NAL unit of each PES packet and of each access unit. | yes |
| `ES-EAC3-SYNC` | S2 | A/52 Annex E §E2.2.2, Table E1.2, §E2.3.1; H.222.0 §2.4.3.7 | 139-143, 160-161; 37 | E-AC-3 syncframes follow each other: each starts with syncword 0x0B77 where the previous one's frmsiz (or, for an AC-3 frame with bsid up to 10, frmsizecod) ends it; strmtyp is not 11, bsid at most 16, and fscod2 is not 11 when fscod is 11. | yes |
| `ES-AVC-SRAP` | S3 | SCTE 128-2 §6.4.1; SCTE 128-1 §7.2.1.1 | 10-11; 11 | An AVC random access point (random_access_indicator 1) holds exactly one SPS, with VUI, and a PPS before its first slice, the SPS before any SEI, and an I or IDR picture. | yes |
| `ES-AVC-SRAP-INTERVAL` | S3 | SCTE 128-2 §6.4.2.3 | 12 | The decoding times of successive AVC random access points are at most 1 s apart, plus less than two pictures (for non-integer frame rates and scene changes). | yes |
| `ES-AVC-SPS` | S3 | SCTE 128-1 §7.2, §7.2.1.1 Table 6, §7.2.1.2 Table 7 | 10-12 | Each AVC sequence parameter set: profile_idc 100 (constraint_set1 0) or 77 (constraint_set1 1), constraint_set0, 2 and 3 0, level_idc 30, 40 or 42, chroma_format_idc 1, gaps_in_frame_num_value_allowed_flag 0, VUI present with timing information and fixed_frame_rate_flag 1. | yes |
| `ES-EAC3-ATSC` | S3 | A/53-6 §5.1, §5.3, §7.1.5, §7.2.8 | 8-9, 11, 13 | E-AC-3 on ATSC/cable: every syncframe fscod 00 (48 kHz), bsid 16, numblkscod 11 (six blocks), acmod not 0, strmtyp 0 or 1; all substreams of an access unit together 32 to 3,024 kbit/s. On service_type 0x02 and 0x03 (or when no VCT has given it) one independent substream (strmtyp 00, substreamid 000); on 0x07 at most four independent substreams and one dependent substream, of substream 0, which only a main service beyond 5.1 has, with substream 0 in 3/2 + LFE, at most 7.1. | yes |
| `ES-VIDEO-SEQ` | S4 | H.262 §6.2.2.1, §6.2.2.3; H.222.0 §2.4.2.3 | 25-27; 14-15 | The MPEG-2 video profile and level (sequence_extension) are ones the buffer model has constants for (Simple, Main, 4:2:2 profiles at their levels); otherwise its MBn and EBn are not modeled. | yes |
| `ES-AVC-LEVEL` | S4 | H.222.0 §2.14.3.1; H.264 Table A-1 | 137-138; 298 | The AVC level (level_idc of the SPS) is one the buffer model has constants for (Table A-1); otherwise its MBn and EBn are not modeled. | yes |
| `ES-AUDIO-PTS-STEP` | S4 | H.222.0 §2.7.4; A/52 §5.4.1, Annex E §E2.3.1 | 109; 37 | The PTS of successive AC-3 or E-AC-3 PES packets (with a frame at their start) differ by the duration of the frames sent between them, to within one 90 kHz tick: a gap or overlap is legal but audible. | yes |

## Partial transport streams (`--partial`)

A partial transport stream is a subset of the packets of another (EN 300 468 §7.0), such as one program filtered from a carrier. Its byte positions are not the schedule it was delivered on: the arrival time of each byte is defined by the PCRs and the bytes of the complete stream between them (H.222.0 §2.4.2.2 eq. 2-4, 2-5, p.13), and the bytes taken out change it. H.222.0 says so of turning a multi-program stream into a single-program one, which "may necessitate the correction of PCR values to account for changes in the PCR locations" (Introduction, Figure Intro. 3, p.viii), and EN 300 468 describes a partial TS's delivery by a peak rate and smoothing buffer of its own (§7.2.1, p.131). With `--partial` the 37 rules below, which measure that schedule, are not evaluated; the 3 rules marked "With --partial" above are added; every other rule is evaluated as on a complete stream. The time of findings, the stream's duration and the checks that need elapsed time and not arrival (STT-TIME, EIT-WINDOW, the MGT's settling) use the program clock: the value of the latest PCR of the first PCR_PID, which a byte's position does not enter. PCR-MISSING is judged at the end: a program's PCR_PID that carried no PCR in the whole stream.

| ID | What it measures on the arrival schedule |
|---|---|
| `PAT-INTERVAL-TR` | a period between arrivals of PAT sections (TR 101 290 item 1.3a) |
| `PAT-INTERVAL` | a period between arrivals of PAT sections (SCTE 54 §7.5) |
| `PMT-INTERVAL-TR` | a period between arrivals of PMT sections (TR 101 290 item 1.5a); PARTIAL-PAT-PROGRAM checks that each program's PMT is present |
| `PMT-INTERVAL` | a period between arrivals of PMT sections (SCTE 54 §7.5) |
| `PTS-REPETITION` | a period between arrivals of PES packets with a PTS (TR 101 290 item 2.5) |
| `PCR-REPETITION` | a period between arrivals of PCRs (TR 101 290 item 2.3a) |
| `PCR-ACCURACY` | each PCR against the value its byte position gives (TR 101 290 §5.3.2.6): byte positions are what taking packets out changes |
| `PCR-ACCURACY-NOMINAL` | each PCR against the value its byte position gives at the nominal rate |
| `PCR-INTERVAL-40` | a period between arrivals of PCRs |
| `PCR-INTERVAL-TARGET` | a period between arrivals of PCRs |
| `TS-RATE` | the rate is bytes between PCRs over their difference (eq. 2-5): a partial TS has fewer bytes than the stream it was cut from |
| `TS-VBR` | the rate between PCRs, as TS-RATE: a partial TS varies by construction |
| `TIME-BASE` | a partial TS has no time base of byte positions, by design |
| `PSIP-REQUIRED` | the first cycle of each table is an arrival time, and a partial TS need not carry the broadcast's system information (EN 300 468 §7.1.0) |
| `MGT-INTERVAL` | a period between arrivals of MGT sections (SCTE 54 §7.8.1.2) |
| `VCT-INTERVAL` | a period between arrivals of VCT sections (SCTE 54 §7.8.1.2) |
| `STT-INTERVAL` | a period between arrivals of STT sections (SCTE 54 §7.8.1.2) |
| `STT-INTERVAL-1S` | a period between arrivals of STT sections (A/65 Table 7.1) |
| `RRT-INTERVAL` | a period between arrivals of RRT sections (SCTE 54 §7.8.1.2) |
| `EIT0-INTERVAL` | a period between arrivals of EIT-0 sections (A/65 §7.1) |
| `PSIP-RATE` | bits that arrive in any 1 s (SCTE 54 §7.8.1.2 Table 2) |
| `PID-MISSING` | a period between arrivals of a PID's packets (TR 101 290 item 1.6) |
| `PID-UNREFERENCED` | 0.5 s from a PID's arrival (TR 101 290 item 3.4a); PARTIAL-PID-UNREFERENCED judges it by the tables received before the packet |
| `TSTD-TB-OVERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-TBSYS-OVERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-TB-EMPTY` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-BSYS-OVERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-MB-OVERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-MB-EMPTY` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-EB-UNDERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-B-OVERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-B-UNDERFLOW` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `TSTD-DELAY` | the T-STD's input is the arrival schedule (H.222.0 §2.4.2.3) |
| `EQAM-VIDEO-DRY` | the arrival of a PES's first packet against a decoding time |
| `PSIP-SB-OVERFLOW` | the smoothing buffer fills at the arrival schedule (H.222.0 §2.6.30) |
| `ES-VIDEO-SEQ` | a note that the T-STD has no constants for the stream's profile and level: no T-STD runs on a partial TS |
| `ES-AVC-LEVEL` | a note that the T-STD has no constants for the stream's level: no T-STD runs on a partial TS |
