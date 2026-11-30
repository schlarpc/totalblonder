# H.264 (AVC) video elementary stream on cable: the conformance rule catalog

Every constraint on an AVC elementary stream for cable that the verifier in `tb-h264`
(crates/tb-h264, `tb_h264::verify`) knows, with the clause it comes from. The catalog is
data in the crate (`src/rules.rs`). Everything below the marker line is printed by
`tb_h264::rules::markdown()`, and the unit test `rules_doc_matches_catalog` fails if this
file and the catalog disagree. To change a rule, edit `src/rules.rs` and regenerate:

    nix develop -c cargo test -q -p tb-h264 --lib print_rules -- --ignored --nocapture
    # then replace everything below the marker line with the table it prints

**Sources** (text extractions in work/standards/ of the main checkout; the PDFs are in
docs/external/standards/):

- ITU-T H.264 (V16) (06/2026): clauses 7.3, 7.4, 8.2.1, Annex A (A.2.2, A.2.4, A.3,
  Tables A-1, A-2, A-4), Annex C (C.1, C.3), Annex D (D.1, D.2.2, D.2.3, D.2.8), Annex E
  (E.1, E.2.1, E.2.2, Table E-6).
- ANSI/SCTE 128-1 2020 (AVC video constraints for cable, coding): §7.2 with Tables 6 to 11,
  §8 (captions, AFD, bar data, Tables 12 to 19).
- ANSI/SCTE 128-2 2018 (transport): §6.4.1 (SRAP access unit), §6.4.2.2, §6.4.2.3.
- ATSC A/72 Part 1:2015: §7 (refers to SCTE 128-1 for Main and High profile streams),
  §7.1.3 (access point).
- ITU-T H.222.0 (06/2012): §2.14.1 (AVC in transport streams), §2.14.3.1 (T-STD buffer
  sizes when the stream has no HRD parameters).
- SCTE 54 2024 §7.4: only that AVC streams follow SCTE 128-1.
- CTA-708-E §4.3 (cc_data()), through SCTE 128-1 §8.2.2.

**Columns.**

- *ID*: stable identifier; the verifier's findings and its `allow` list use it.
- *Severity*: **error**, a requirement of H.264 itself (a decoder may fail); **cable**, a
  requirement of the cable standards above that H.264 alone does not make; **operational**,
  legal, but the server's passthrough cannot carry it as is (it releases a group of
  pictures at a time and stamps it on its own frame grid); **advisory**, a "should" or a
  legal construct worth knowing. A group is *passable* when it has advisory findings only.
- *Checked*: **yes**; **partly** (the text says what is not checked); **implied** (a
  violation always shows as another rule); **no** (with the reason).

**Limits.** The verifier reads NAL headers, parameter sets, slice headers, SEI, the order
of NAL units and access units, the timing the caller gives, and the sizes of access units
(for the CPB). It does **not** entropy-decode slice data. It cannot see motion vectors,
the bits of a macroblock, the references a macroblock uses, or where a slice ends. The
rules that need these are listed with *Checked* = no or partly. A stream that passes is
conformant in everything else in this list; it is not proven decodable.

**How the verifier is fed.** The caller gives every access unit a decoding time and a
presentation time in 27 MHz ticks, on its own exact grid (see `tb_h264::order::PictureClock`,
which derives them from the pictures, not from container timestamps). The CPB model
removes each access unit at the caller's decoding time. The caller ends a group (an SRAP
and every access unit up to the next) with `end_group`, and gets the verdict for it before
it feeds the next.

**Readings of the text** (checked while extracting; `[I]` marks an interpretation):

- SCTE 128-1 Table 7 lists colour_primaries, transfer_characteristics, matrix_coefficients
  and chroma_sample_loc_type_* as "see below" or "used", and its Note says that a used
  element needs its present flag. So colour_description_present_flag must be 1
  (`VUI-COLOR`) [I]. The values themselves are free; BT.709 and SMPTE ST 170 are only
  preferred.
- chroma_sample_loc_type_top_field and _bottom_field are "used" in the column "Allowed
  Value", under the sentence "The AVC Receiver is expected to process the following VUI
  syntax elements". "Used" is not a value. The table gives no allowed value for them, and
  the Note (informative) takes as its example colour_description_present_flag, whose
  elements are marked "see below", not "used". The text does not clearly require
  chroma_loc_info_present_flag = 1. When the flag is 0, H.264 §E.2.1 infers both types as
  0, the MPEG-2 siting. So an absent chroma location is advisory (`VUI-CHROMA-LOC`). A
  present value outside 0 to 5 breaks H.264 §E.2.1 and is `SPS-SYNTAX`. SCTE 128-1 sets no
  other limit on the value.
- Table 11 is read as exact pairs (time_scale, num_units_in_tick), not as ratios
  (`VUI-TIMING`) [I]. Table 7 says "See Table 11".
- When max_dec_frame_buffering is present, it shall *equal* MaxFrameBuffers
  (SCTE 128-1 §7.2.1.5). libx264 writes the number of reference frames there, so its
  streams fail `FMT-DEC-FRAME-BUFFERING` unless `ref` equals MaxFrameBuffers (6 for 480
  lines at level 3.0, 9 for 720 lines and 480p60, 4 for 1080 lines).
- fixed_frame_rate_flag 0 means Low Delay mode in SCTE 128-1 §7.2.1.6. The server's
  passthrough stamps pictures on a fixed grid, so it treats such a stream as not carried
  (`VUI-FIXED-FRAME-RATE`, operational). libx264 used through ffmpeg writes
  fixed_frame_rate_flag 0.
- Table 10 prints no units. They are read as the NAL HRD units of the High profile:
  15 Mbit/s and 15 Mbit at level 3.0, 30 Mbit/s and 37.5 Mbit at 4.0 and 4.2
  (docs/notes/standards-digest.md §5.2).
- Without NAL HRD parameters the CPB is tested with a configured schedule, by default the
  Table 10 values of the level with VBR delivery (H.222.0 §2.14.3.1 sizes the buffer from
  the level in that case). Without a buffering period SEI, the initial removal delay is
  taken as the time to fill the CPB at the bit rate, the most lenient choice for VBR.
- SCTE 128-2 §6.4.2.3 allows "less than two pictures" of slack on the one-second SRAP
  interval for non-integer rates and for scene changes. The verifier allows less than two
  frame periods for every rate (`SRAP-INTERVAL`).
- The SRAP of SCTE 128-2 is an I or IDR *picture*; with field pictures the first field is
  the SRAP picture, and its second field may be a P field.
- Table D-1 ties pic_struct to the field order counts: pic_struct 3 (top field first)
  needs TopFieldOrderCnt ≤ BottomFieldOrderCnt. libx264 driven by ffmpeg without the field
  order on the frames writes pic_struct 3 with delta_pic_order_cnt_bottom −1, which
  violates it (fixture `hd1080i_mbaff_poc_mismatch.264`).
- An SEI NAL unit after the slices of a picture starts a new access unit (§7.4.1.2.3), so
  the misplaced SEI shows as an access unit without a picture (`AU-NO-PICTURE`).
- A field pair is complementary (H.264 §3.29, §3.30) when the second field follows the first
  in decoding order, has the opposite parity and the same frame_num, is not an IDR picture
  and has no memory_management_control_operation 5, and both fields are reference or both
  are not. SCTE 128-1 §7.2.1.3 forbids any other field.

<!-- generated: tb_h264::rules::markdown() -->
## Counts

| Scope | error | cable | operational | advisory | Total | Checked |
|---|---|---|---|---|---|---|
| NAL unit | 10 | 0 | 0 | 1 | 11 | 11 |
| access unit | 14 | 2 | 0 | 0 | 16 | 16 |
| parameter sets | 6 | 7 | 1 | 2 | 16 | 16 |
| profile/level | 14 | 4 | 0 | 0 | 18 | 16 |
| format | 0 | 6 | 1 | 1 | 8 | 8 |
| SEI and timing | 6 | 0 | 0 | 1 | 7 | 7 |
| captions, AFD, bars | 0 | 7 | 0 | 4 | 11 | 11 |
| random access | 0 | 6 | 0 | 3 | 9 | 9 |
| picture order | 1 | 0 | 2 | 0 | 3 | 3 |
| HRD | 4 | 1 | 1 | 1 | 7 | 7 |
| **all** | 55 | 33 | 5 | 13 | 106 | 104 |

## Scope: NAL unit

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 1 | `NAL-FORBIDDEN-BIT` | error | H.264 §7.4.1 | forbidden_zero_bit shall be 0. | yes |
| 2 | `NAL-EMULATION` | error | H.264 §7.4.1 | Inside a NAL unit the byte sequences 0x000000, 0x000001 and 0x000002 shall not occur, and 0x000003 shall be followed only by 0x00 to 0x03. | yes |
| 3 | `NAL-RESERVED` | error | H.264 §7.4.1, Table 7-1 | nal_unit_type 17, 18, 22 and 23 are reserved and shall not be used. | yes |
| 4 | `NAL-PARTITIONS` | error | H.264 §A.2.2, §A.2.4 | Main and High profile streams shall not contain nal_unit_type 2 to 4 (slice data partitions). | yes |
| 5 | `NAL-UNEXPECTED` | advisory | H.264 §7.4.1, Table 7-1; §A.2 | nal_unit_type 0, 13 to 16, 19 to 21 and 24 to 31 are unspecified or belong to other annexes; Main and High decoders ignore them, so they travel unseen. | yes |
| 6 | `SPS-SYNTAX` | error | H.264 §7.3.2.1, §7.4.2.1 | A sequence parameter set parses: every value in its range, rbsp_trailing_bits() correct. | yes |
| 7 | `PPS-SYNTAX` | error | H.264 §7.3.2.2, §7.4.2.2 | A picture parameter set parses: every value in its range, rbsp_trailing_bits() correct. | yes |
| 8 | `SLICE-HEADER-SYNTAX` | error | H.264 §7.3.3, §7.4.3 | A slice header parses: every value in its range (first_mb_in_slice inside the picture, num_ref_idx within 15 or 31, slice QP within range, and so on). | yes |
| 9 | `SEI-SYNTAX` | error | H.264 §7.3.2.3, Annex D.1 | SEI messages parse: each payload lies inside the NAL unit and has the syntax of its payloadType; rbsp_trailing_bits() correct. | yes |
| 10 | `AUD-SYNTAX` | error | H.264 §7.3.2.4 | An access unit delimiter is primary_pic_type followed by rbsp_trailing_bits(). | yes |
| 11 | `PS-MISSING` | error | H.264 §7.4.1.2.1; H.222.0 §2.14.1 | Every SPS and PPS that a slice or SEI message refers to is in the stream before it. | yes |

## Scope: access unit

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 12 | `AU-AUD` | cable | H.222.0 §2.14.1; SCTE 128-2 §6.4.1 Figure 1 | Each AVC access unit shall contain an access unit delimiter NAL unit. | yes |
| 13 | `AU-AUD-FIRST` | error | H.264 §7.4.1.2.3 | An access unit delimiter, when present, shall be the first NAL unit of the access unit; there shall be at most one. | yes |
| 14 | `AU-AUD-TYPE` | error | H.264 §7.4.2.4, Table 7-5 | The slice types of the primary coded picture shall be in the set that primary_pic_type of the access unit delimiter allows. | yes |
| 15 | `AU-SEI-ORDER` | error | H.264 §7.4.1.2.3 | SEI NAL units shall precede the primary coded picture. | implied: an SEI NAL unit after the slices begins the next access unit (§7.4.1.2.3): with delimiters it shows as AU-AUD-FIRST, at the end of the stream as AU-NO-PICTURE |
| 16 | `AU-BP-FIRST` | error | H.264 §7.4.1.2.3 | A buffering period SEI message shall be the first SEI message payload of the first SEI NAL unit of the access unit. | yes |
| 17 | `AU-EOS-ORDER` | error | H.264 §7.4.1.2.3 | An end of sequence NAL unit shall follow the primary coded picture; an end of stream NAL unit shall be the last NAL unit. | yes |
| 18 | `AU-BEFORE-SLICE` | error | H.264 §7.4.1.2.3 | NAL units of type 0, 12 (filler data) and 20 to 31 shall not precede the first slice of the primary coded picture. | yes |
| 19 | `AU-NO-PICTURE` | error | H.264 §7.4.1.2.3 | Every access unit contains one primary coded picture. | yes |
| 20 | `SLICE-ORDER` | error | H.264 §A.2.2, §A.2.4, §7.4.1.2.5 | Arbitrary slice order is not allowed: the first slice of a picture starts at macroblock 0 and every further slice starts after the previous one. | partly: only the start of each slice is known; a slice that ends early (a hole in the picture) needs the macroblock layer |
| 21 | `SLICE-IDR-TYPE` | error | H.264 §7.4.3 (slice_type) | The slices of an IDR picture are I or SI slices. | yes |
| 22 | `SLICE-IDR-FRAME-NUM` | error | H.264 §7.4.3 (frame_num) | frame_num of an IDR picture shall be 0. | yes |
| 23 | `FRAME-NUM-GAP` | error | H.264 §7.4.3 (frame_num) | With gaps_in_frame_num_value_allowed_flag 0, frame_num is PrevRefFrameNum or (PrevRefFrameNum + 1) % MaxFrameNum. | yes |
| 24 | `FIELD-UNPAIRED` | cable | SCTE 128-1 §7.2.1.3; H.264 §3.29, §3.30 | The stream shall not contain non-paired fields: every coded field is followed by the field of opposite parity with the same frame_num, both reference or both non-reference. | yes |
| 25 | `POC-IDR-ZERO` | error | H.264 §8.2.1 | For an IDR frame Min(TopFieldOrderCnt, BottomFieldOrderCnt) shall be 0, for an IDR field its order count shall be 0. | yes |
| 26 | `POC-RANGE` | error | H.264 §8.2.1 | TopFieldOrderCnt, BottomFieldOrderCnt and the derived values shall lie in −2^31 to 2^31 − 1, and DiffPicOrderCnt() in −2^15 to 2^15 − 1. | partly: DiffPicOrderCnt is checked between the pictures of a group, not between every reference pair |
| 27 | `POC-DUPLICATE` | error | H.264 §8.2.1 (listO) | Within a coded video sequence no two frames or fields share a TopFieldOrderCnt, nor a BottomFieldOrderCnt, and a bottom count equals a top count only within one frame. | partly: compared with the last 64 pictures of the coded video sequence |

## Scope: parameter sets

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 28 | `SPS-CHANGE` | error | H.264 §7.4.1.2.1 | An SPS with the id of the active SPS shall have the same content, except at the start of a new coded video sequence (an IDR access unit). | yes |
| 29 | `PPS-CHANGE` | cable | SCTE 128-1 §7.2.1.3 | Between two SRAPs the content of a picture parameter set with a given pic_parameter_set_id shall not change. | yes |
| 30 | `SPS-CROP` | error | H.264 §7.4.2.1.1 | The frame cropping rectangle shall lie inside the coded frame. | yes |
| 31 | `SPS-REF-FRAMES` | error | H.264 §7.4.2.1.1 | max_num_ref_frames shall be at most MaxDpbFrames. | yes |
| 32 | `VUI-BUFFERING` | error | H.264 §E.2.1 | max_dec_frame_buffering shall be at least max_num_ref_frames; max_num_reorder_frames shall be at most max_dec_frame_buffering. | yes |
| 33 | `VUI-TIMING-ZERO` | error | H.264 §E.2.1 | num_units_in_tick and time_scale shall be greater than 0. | yes |
| 34 | `VUI-LOW-DELAY-TIMING` | cable | H.222.0 §2.14.1 | A sequence with low_delay_hrd_flag 1 shall have timing_info_present_flag 1. | yes |
| 35 | `VUI-HRD-LENGTHS` | error | H.264 §E.2.2 | When NAL and VCL HRD parameters are both present, their initial_cpb_removal_delay_length_minus1, cpb_removal_delay_length_minus1, dpb_output_delay_length_minus1 and time_offset_length shall be equal. | yes |
| 36 | `SPS-VUI` | cable | SCTE 128-1 Table 6 | vui_parameters_present_flag shall be 1. | yes |
| 37 | `SPS-GAPS` | cable | SCTE 128-1 Table 6 | gaps_in_frame_num_value_allowed_flag shall be 0. | yes |
| 38 | `VUI-ASPECT` | cable | SCTE 128-1 Table 7 | aspect_ratio_idc is constrained by Tables 9A to 9C, so aspect_ratio_info_present_flag shall be 1. | yes |
| 39 | `VUI-COLOR` | cable | SCTE 128-1 Table 7 and its Note | colour_primaries, transfer_characteristics and matrix_coefficients are used, so colour_description_present_flag shall be 1 (the Note: a used element needs its present flag). | yes |
| 40 | `VUI-COLOR-PREFERRED` | advisory | SCTE 128-1 §7.2.1.2 | The preferred color description is BT.709 (1, 1, 1) for 1080 and 720 lines and SMPTE ST 170 (6, 6, 6) for 480 lines. | yes |
| 41 | `VUI-CHROMA-LOC` | advisory | SCTE 128-1 Table 7 and its Note; H.264 §E.2.1 | chroma_sample_loc_type_top_field and _bottom_field are listed as used, with no value constraint. Absent, they are inferred to be 0 (H.264 §E.2.1), the MPEG-2 siting; a present value outside 0 to 5 is SPS-SYNTAX. | yes |
| 42 | `VUI-TIMING` | cable | SCTE 128-1 Table 7, Table 11 | timing_info_present_flag shall be 1, with time_scale and num_units_in_tick as Table 11 gives them for the frame rate. | yes |
| 43 | `VUI-FIXED-FRAME-RATE` | operational | SCTE 128-1 Table 7, §7.2.1.6 | fixed_frame_rate_flag shall be 1; 0 signals low delay mode (or still pictures), which a passthrough on a fixed frame grid cannot carry. | yes |

## Scope: profile/level

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 44 | `PROFILE` | cable | SCTE 128-1 §7.2, Table 6; A/72 Part 1 §7 | profile_idc shall be 100 (High) or 77 (Main). | yes |
| 45 | `PROFILE-CONSTRAINT-FLAGS` | cable | SCTE 128-1 Table 6 | constraint_set0_flag, constraint_set2_flag and constraint_set3_flag shall be 0; constraint_set1_flag shall be 0 for profile_idc 100 and 1 for 77. | yes |
| 46 | `PROFILE-RESERVED-BITS` | error | H.264 §7.4.2.1.1 | reserved_zero_2bits shall be 0. | yes |
| 47 | `PROFILE-SPS-TOOLS` | error | H.264 §A.2.4 | High profile: chroma_format_idc 0 or 1, bit_depth_luma_minus8 and bit_depth_chroma_minus8 0, qpprime_y_zero_transform_bypass_flag 0. | yes |
| 48 | `PROFILE-PPS-TOOLS` | error | H.264 §A.2.2, §A.2.4 | num_slice_groups_minus1 shall be 0 and redundant_pic_cnt_present_flag 0; in the Main profile transform_8x8_mode_flag, pic_scaling_matrix_present_flag and second_chroma_qp_index_offset shall not be present. | yes |
| 49 | `PROFILE-SLICE-TYPES` | error | H.264 §A.2.2, §A.2.4 | Only I, P and B slices may be present. | yes |
| 50 | `CHROMA-420` | cable | SCTE 128-1 Table 6 | chroma_format_idc shall be 1 (4:2:0). | yes |
| 51 | `LEVEL` | cable | SCTE 128-1 §7.2 | level_idc shall be 30, 40 or 42. | yes |
| 52 | `LEVEL-FRAME-SIZE` | error | H.264 §A.3.1 e–g, §A.3.2 c–e | PicWidthInMbs × FrameHeightInMbs shall be at most MaxFS, and each at most Sqrt(8 × MaxFS). | yes |
| 53 | `LEVEL-DPB` | error | H.264 §A.3.1 h, §A.3.2 f | max_dec_frame_buffering shall be at most MaxDpbFrames = Min(MaxDpbMbs / (PicWidthInMbs × FrameHeightInMbs), 16). | yes |
| 54 | `LEVEL-MBPS` | error | H.264 §A.3.1 a, §A.3.2 a | The removal times of consecutive access units shall be at least Max(PicSizeInMbs ÷ MaxMBPS, fR) apart. | yes |
| 55 | `LEVEL-AU-SIZE` | error | H.264 §A.3.1 c–d, §A.3.3 i–j | An access unit shall have at most 384 × MaxMBPS × (tr(n) − tr(n − 1)) ÷ MinCR bytes (for the first, 384 × Max(PicSizeInMbs, fR × MaxMBPS) ÷ MinCR). | yes |
| 56 | `LEVEL-SLICES` | error | H.264 §A.3.3 a–b | A picture shall have at most MaxMBPS × (tr(n) − tr(n − 1)) ÷ SliceRate slices (for the first, Max(PicSizeInMbs, fR × MaxMBPS) ÷ SliceRate). | yes |
| 57 | `LEVEL-DIRECT-8X8` | error | H.264 §A.3.3 c, Table A-4 | direct_8x8_inference_flag shall be 1 at level 3 and above. | yes |
| 58 | `LEVEL-FRAME-MBS-ONLY` | error | H.264 §A.3.3 d, Table A-4 | frame_mbs_only_flag shall be 1 at levels 1 to 2 and 4.2 and above. | yes |
| 59 | `LEVEL-HRD` | error | H.264 §A.3.1 i–j, §A.3.3 g–h | For at least one SchedSelIdx, BitRate ≤ factor × MaxBR and CpbSize ≤ factor × MaxCPB (factor 1000/1200 for Main VCL/NAL, 1250/1500 for High). | yes |
| 60 | `LEVEL-MV` | error | H.264 §A.3.1 k–m, §A.3.2 g–i, §A.3.3 e | Motion vector ranges, motion vectors per two macroblocks and bi-prediction sizes stay within the level limits. | no: needs the macroblock layer, which is not entropy-decoded |
| 61 | `LEVEL-MB-BITS` | error | H.264 §A.3.1 n, §A.3.2 j | No macroblock has more than 3200 (Main) or 128 + RawMbBits (High) bits. | no: needs the macroblock layer, which is not entropy-decoded |

## Scope: format

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 62 | `FMT-TABLE-9` | cable | SCTE 128-1 §7.2.1.5, Tables 9A–9C | The combination of level_idc, picture size, aspect_ratio_idc, frame rate and scan shall be a row of Tables 9A to 9C. | yes |
| 63 | `FMT-1080-CROP` | cable | SCTE 128-1 §7.2.1.5 | 1080-line formats are coded as 1088 lines with frame_crop_top_offset 0 and frame_crop_bottom_offset 2 × (1 + frame_mbs_only_flag). | yes |
| 64 | `FMT-REF-FRAMES` | cable | SCTE 128-1 Table 6, §7.2.1.5 | max_num_ref_frames shall be at most MaxFrameBuffers of the format. | yes |
| 65 | `FMT-DEC-FRAME-BUFFERING` | cable | SCTE 128-1 Table 7, §7.2.1.5 | max_dec_frame_buffering, when present, shall equal MaxFrameBuffers of the format. | yes |
| 66 | `FMT-DPB` | cable | SCTE 128-1 §7.2.1.5 | The stream shall not need more than MaxFrameBuffers frame buffers to output its pictures on time. | implied: bounded by FMT-REF-FRAMES and REORDER-DEPTH, with max_num_reorder_frames inferred as MaxFrameBuffers |
| 67 | `FMT-SIZE-CHANGE` | cable | SCTE 128-1 §7.2.1.1 | Changes of pic_width_in_mbs_minus1 and pic_height_in_map_units_minus1 shall be at least one second apart. | yes |
| 68 | `FMT-CHANGE` | advisory | SCTE 128-1 §7.2.1.7 | Level, vertical size, profile, aspect ratio, frame rate and scan should not change within a program. | yes |
| 69 | `FMT-GRID` | operational | operating model | The frame rate the VUI gives equals the output frame grid the caller configured. | yes |

## Scope: SEI and timing

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 70 | `SEI-PIC-TIMING` | error | H.264 §D.2.3; SCTE 128-1 §7.2.1.4 | With CpbDpbDelaysPresentFlag or pic_struct_present_flag 1, every access unit shall have one picture timing SEI message; otherwise none. | yes |
| 71 | `SEI-PIC-STRUCT` | error | H.264 §D.2.3, Table D-1 | pic_struct shall agree with field_pic_flag, bottom_field_flag and the field order counts; 7 and 8 need fixed_frame_rate_flag 1; 9 to 15 are reserved. | yes |
| 72 | `SEI-BUFFERING-PERIOD` | error | H.264 §D.2.2 | With NAL or VCL HRD parameters, every IDR access unit and every access unit with a recovery point SEI shall have a buffering period SEI message; without them, none. | yes |
| 73 | `SEI-BP-SPS` | error | H.264 §D.2.2 | seq_parameter_set_id of a buffering period shall be that of the SPS active for the picture. | yes |
| 74 | `SEI-OUTPUT-TIMING` | error | H.264 §E.2.1 (E-78), §C.2.2 | With fixed_frame_rate_flag 1 and picture timing delays, consecutive output times differ by tc × DeltaTfiDivisor (Table E-6). | partly: within a group of pictures |
| 75 | `FIELD-PARITY` | error | H.264 §D.2.3 | With fixed_frame_rate_flag 1, the fields output alternate between top and bottom (the lastFieldBottom process). | yes |
| 76 | `PAN-SCAN` | advisory | SCTE 128-1 §7.2.1.4 | The pan-scan rectangle SEI message is optional but not recommended. | yes |

## Scope: captions, AFD, bars

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 77 | `T35-MARKER` | cable | SCTE 128-1 §8.2, Table 14 | ATSC1_data() ends with marker_bits '1111 1111'. | yes |
| 78 | `T35-IDENTIFIER` | advisory | SCTE 128-1 §8.1.2, Tables 13, 15 | Under country 0xB5 and provider 0x0031, user_identifier is GA94 or DTG1 and user_data_type_code is not reserved; receivers discard anything else. | yes |
| 79 | `CC-SYNTAX` | cable | SCTE 128-1 §8.2.2; CTA-708-E §4.3, Table 2 | cc_data(): the reserved bits are '1', zero_bit is '0', the byte after cc_count is 0xFF, and every construct starts with '1' and '1111'. | yes |
| 80 | `CC-608-FIRST` | cable | CTA-708-E §4.3.1 | CEA-608 pairs (cc_type 0 and 1) come before every DTVCC pair (cc_type 2 and 3) in cc_data(). | yes |
| 81 | `CC-COUNT` | advisory | CTA-708-E §4.3.6 | cc_count per picture fits the fixed 9600 bit/s: at most ceil(600 × display duration in seconds) constructs. | yes |
| 82 | `CC-PRESENCE` | advisory | CTA-708-E §4.3.6 | Once captions are present, cc_data() comes with every picture. | yes |
| 83 | `AFD-SYNTAX` | cable | SCTE 128-1 §8.2.5, Table 18 | afd_data(): zero_bit '0', alignment bits '00 0001', reserved '1111' before active_format. | yes |
| 84 | `AFD-RESERVED` | cable | SCTE 128-1 §8.2.6, Table 19 | active_format 0001, 0101 to 0111 and 1100 are reserved. | yes |
| 85 | `AFD-NOT-RECOMMENDED` | advisory | SCTE 128-1 §8.2.6 | active_format 0010 and 0011 are not recommended. | yes |
| 86 | `BAR-SYNTAX` | cable | SCTE 128-1 §8.2.3, Table 16 | bar_data(): bars in pairs (top with bottom, or left with right, never both pairs), marker_bits '11', reserved '1111'. | yes |
| 87 | `BAR-PAN-SCAN` | cable | SCTE 128-1 §8.2.3 | When bar_data() is present, the pan-scan rectangle SEI message shall not be present. | yes |

## Scope: random access

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 88 | `SRAP-START` | cable | SCTE 128-2 §6.4.1; A/72 Part 1 §7.1.3 | Each group of pictures begins with an SRAP access unit, whose picture is an I or IDR picture. | yes |
| 89 | `SRAP-PARAMS` | cable | SCTE 128-2 §6.4.1; SCTE 128-1 §7.2.1.1 | An SRAP access unit includes exactly one SPS, the active one (with VUI), and the PPS its picture uses. | yes |
| 90 | `SRAP-ORDER` | cable | SCTE 128-2 §6.4.1 | In an SRAP access unit the SPS shall precede every SEI NAL unit. | yes |
| 91 | `SRAP-INTERVAL` | cable | SCTE 128-2 §6.4.2.3 | The decoding times of successive SRAP pictures shall be at most one second apart, with less than two pictures of slack. | yes |
| 92 | `SRAP-INITIAL-DELAY` | cable | SCTE 128-2 §6.4.2.2 | The initial video buffering delay (initial_cpb_removal_delay of the SRAP's buffering period) shall be at most 3 s. | yes |
| 93 | `SRAP-INITIAL-DELAY-FAST` | advisory | SCTE 128-2 §6.4.2.2 | For fast channel change the initial video buffering delay should be at most 1 s. | yes |
| 94 | `SRAP-PTS` | advisory | SCTE 128-2 §6.4.2.2 | For fast channel change PTS of the SRAP picture should be at most its DTS + 0.5 s. | yes |
| 95 | `SRAP-RECONSTRUCT` | cable | SCTE 128-2 §6.4.2.2 | Every picture with PTS ≥ DTS of the SRAP + 0.5 s is fully reconstructable when decoding starts at the SRAP. | partly: an IDR SRAP satisfies it; for an I SRAP only leading pictures are checked, references of later pictures to pictures before the SRAP need the macroblock layer |
| 96 | `GROUP-OPEN` | advisory | operating model; H.264 §D.2.8 | A group that starts with a non-IDR I picture and no recovery point SEI (recovery_frame_cnt 0, exact_match_flag 1) may refer to pictures before it: switching into passthrough there is not known to be clean (GroupVerdict::entry says so; inside a passthrough run it does not matter). | yes |

## Scope: picture order

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 97 | `REORDER-DEPTH` | error | H.264 §E.2.1 | No frame shall be preceded in decoding order and followed in output order by more than max_num_reorder_frames frames (inferred as MaxDpbFrames when absent). | yes |
| 98 | `GROUP-OUTPUT-ORDER` | operational | operating model | No picture of a group is output before a picture of the previous group, so groups can be released one at a time. | yes |
| 99 | `PTS-DTS` | operational | H.222.0 §2.14.3.1; operating model | The caller's presentation time of each access unit is not before its decoding time, and decoding times increase. | yes |

## Scope: HRD

| # | ID | Severity | Clause | Rule | Checked |
|---|---|---|---|---|---|
| 100 | `HRD-OVERFLOW` | error | H.264 §C.3 item 2 | The CPB shall never overflow. | yes |
| 101 | `HRD-UNDERFLOW` | error | H.264 §C.3 item 3 | With low_delay_hrd_flag 0 the CPB shall never underflow: every access unit has fully arrived at its removal time. | yes |
| 102 | `HRD-INITIAL-DELAY` | error | H.264 §C.3 item 1 (C-15, C-16) | At each later buffering period, initial_cpb_removal_delay ≤ Ceil(tg,90) (VBR), or between Floor and Ceil of tg,90 (CBR). | yes |
| 103 | `HRD-DELAY-RANGE` | error | H.264 §D.2.2 | initial_cpb_removal_delay shall be in 1 to 90000 × (CpbSize ÷ BitRate); the sum with initial_cpb_removal_delay_offset shall be constant within a coded video sequence. | yes |
| 104 | `HRD-GRID` | operational | H.264 §C.1.2; operating model | The removal times the picture timing SEI gives (tc × cpb_removal_delay after the last buffering period) equal the caller's decoding times. | yes |
| 105 | `HRD-SCTE-RATE` | cable | SCTE 128-1 §7.2.1.5, Table 10 | BitRate and CpbSize of the NAL HRD shall not exceed 15 Mbit/s and 15 Mbit at level 3.0, 30 Mbit/s and 37.5 Mbit at levels 4.0 and 4.2. | yes |
| 106 | `HRD-PARAMS` | advisory | H.264 §E.2.1 NOTE 14; H.222.0 §2.14.3.1 | Without NAL HRD parameters the stream's CPB conformance cannot be verified from the stream; the verifier uses the parameters configured for it. | yes |
