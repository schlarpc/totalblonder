//! libx264 through its own C API (bindings made at build time from its header).
//!
//! # Settings, and the rule behind each
//!
//! | Setting | Value | Why |
//! |---|---|---|
//! | profile | High (`x264_param_apply_profile "high"`), checked in the SPS | SCTE 128-1 §7.2, Table 6: `profile_idc` 100 |
//! | `analyse.b_transform_8x8` | 1, whatever the preset | x264 writes `profile_idc` 100 only when a High tool is on; see below |
//! | `i_level_idc` | 30, 40 or 42 by the format | SCTE 128-1 Tables 9A-9C (480: 3.0; 1080, 720p, 480p60: 4.0; 1080p60: 4.2) |
//! | `i_dpb_size`, `i_frame_reference` | `MaxFrameBuffers`; refs at most that | SCTE 128-1 §7.2.1.5: `num_ref_frames` ≤ MaxFrameBuffers, `max_dec_frame_buffering` = MaxFrameBuffers (x264 writes it, as `num_ref_frames`) |
//! | `i_keyint_max` | N (the caller's IDR interval) | SCTE 128-2 §6.4.2.3: SRAPs at most 1 s apart; SPEC §8.2: 0.5 s |
//! | `i_scenecut_threshold` | 0 | SPEC §8.2: no scene-cut keyframes; the cadence is the parent's (`i_type` IDR on the pictures it names) |
//! | `b_open_gop`, `b_intra_refresh` | 0, 0 | SPEC §8.2: closed GOP, IDR pictures |
//! | `b_repeat_headers` | 1 | SCTE 128-2 §6.4.1, SCTE 128-1 §7.2.1.1: SPS and PPS in every SRAP (each IDR access unit) |
//! | `b_aud` | 1 | H.222.0 §2.14.1: an access unit delimiter in every access unit |
//! | `b_annexb` | 1 | H.222.0 §2.14: byte stream format in the PES |
//! | timing: `i_timebase` = 1/fps | `num_units_in_tick` = fps_den, `time_scale` = 2·fps_num | SCTE 128-1 Table 11 (29.97: 1001/60000 for P and I; 59.94p: 1001/120000) |
//! | `b_vfr_input` | 0 | SCTE 128-1 Table 7: `fixed_frame_rate_flag` 1 (also for film content: frame doubling and tripling need it, H.264 Table D-1) |
//! | `b_pulldown` | 1 in film mode | x264.h: the timebase is the output frame rate (1001/30000 for 3:2), each picture's duration is its `pic_struct` |
//! | `b_pic_struct` | 1 | SCTE 128-1 §7.2.1.4: picture timing SEI with `pic_struct` in every access unit ("required if picture structure information is carried", as in film mode) |
//! | `b_interlaced`, `b_tff` | MBAFF for interlaced formats | SCTE 128-1 Tables 9A-9B (interlaced rows); no unpaired fields (§7.2.1.3) |
//! | `i_pic_struct` per picture | the picture's (`PicStruct`): x264 4/5 (top/bottom first), 6/7 (three fields), 1 progressive, 8/9 (doubled, tripled) | H.264 Table D-1: `pic_struct` agrees with the fields' order counts |
//! | `b_tff` per picture (interlaced film) | the picture's first field, through `x264_picture_t.param` | H.264 Table D-1: with `pic_struct` 4 or 6 BottomFieldOrderCnt ≤ TopFieldOrderCnt (x264 orders the two fields by `b_tff` alone) |
//! | `vui.i_sar_*` | from `aspect_ratio_idc` 1, 3, 5, 7 or 14 | SCTE 128-1 Tables 9A-9C |
//! | `vui.i_colorprim/transfer/colmatrix` | BT.709 (1) for HD, SMPTE 170M (6) for 480 | SCTE 128-1 §7.2.1.2, the same as the MPEG-2 path |
//! | `vui.i_vidformat`, `b_fullrange` | 0 (component), 0 | as the MPEG-2 path's `video_format` 000 (A/53-4 §6.1.4) |
//! | rate control | CRF under a VBV cap: `i_vbv_max_bitrate` = cap, `i_vbv_buffer_size` = cap × D | SPEC §8.1-§8.2 (capped VBR, D = 0.5 s); kbit rounded down |
//! | `rc.f_vbv_buffer_init` | from the parent (1.0: the mux's queue is empty) | SPEC §8.5: the buffer model continues across a restart |
//! | `rc.b_filler`, `i_nal_hrd` | 0; NONE (VBR when the session asks for HRD) | SPEC §8.2: no filler; see below for HRD |
//! | `rc.i_lookahead` | the preset's, cut so the latency fits 0.6 s | the server presents ~1.1 s after submitting |
//! | `i_threads`, `b_sliced_threads` | the session's, frame threads | latency = lookahead + threads − 1 + sync lookahead, reported |
//!
//! **HRD.** x264 refuses to change the VBV of a stream that signals the NAL HRD ("VBV
//! parameters cannot be changed when NAL HRD is in use", `encoder/ratecontrol.c`; its header
//! says reconfiguring with HRD "will currently generate invalid HRD"). A rate change is what
//! the statmux needs, so by default no HRD is signaled: SCTE 128-1 §7.2.1.4 makes the
//! buffering period SEI optional ("duplicates the functionality defined in the MPEG-2
//! transport level") and allows a picture timing SEI with only `pic_struct`. A session with
//! `hrd` on signals `nal_hrd_parameters` (VBR, `cbr_flag` 0) at its cap and has a fixed rate.
//!
//! **Profile.** x264 does not write the profile it is asked for: `x264_param_apply_profile`
//! only turns off what the profile lacks, and the SPS says the lowest profile whose tools are
//! on (`x264_sps_init`, `encoder/set.c`: High with the 8x8 transform or a quantization
//! matrix, else Main with CABAC, B pictures, interlaced coding or weighted prediction, else
//! Baseline with `constraint_set0` and `constraint_set1`). The `ultrafast` preset turns all of
//! these off, so its SPS was Constrained Baseline (`profile_idc` 66) on a progressive format
//! and Main on an interlaced one, which the parent refused ("opened with another profile or
//! level") and its worker was restarted in a loop. SCTE 128-1 Table 6 allows only 100 or 77
//! on cable, and the server signals and buffers High (`AVC_video_descriptor`, the T-STD's
//! cpbBrNalFactor). A stream that meets the High constraints is High whether or not it uses
//! a High tool (H.264 §A.2.4), so the 8x8 transform is turned on for every preset (the other
//! presets have it already): then the SPS says High, and `ultrafast` stays the fastest.
//!
//! **Film mode.** A picture shown for more than a frame period (two or three fields, two or
//! three frame periods, `SessionParams::film`) is given to x264 with its `pic_struct`; with
//! `b_vfr_input` 0 x264 takes each picture's duration from it (`delta_tfi_divisor` in
//! `encoder/slicetype.c`, H.264 Table E-6) for its rate control and its VBV, whose drain
//! per picture is then the picture's display time (`i_cpb_duration`). The field order of an
//! interlaced picture changes from picture to picture in 3:2 (top first, bottom first,
//! bottom first, top first), and x264 writes the order of the two fields' order counts from
//! its `b_tff` alone (`delta_pic_order_cnt_bottom` ±1, `encoder/encoder.c`): every picture
//! of an interlaced film session therefore carries its own parameters (`x264_picture_t.param`,
//! applied by x264 when it codes that picture, `x264_encoder_reconfig_apply`), the
//! encoder's own with only `b_tff` set to the picture's first field. They are kept with the
//! picture until its access unit is out, and a rate change is written into every one held,
//! so that applying them never undoes it. A progressive picture needs no order (its two
//! fields' order counts are equal, which `pic_struct` 0, 7 and 8 require).

#![allow(
    unsafe_code,
    reason = "the libx264 FFI, each block with its SAFETY comment"
)]

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use tb_encoder_proto::params::{PicStruct, RateCap, Scan, SessionParams, Signaled, sar_of_idc};
use tb_encoder_proto::wire::PicType;

use crate::backend::{Coded, EncodeError, Input, Opened, SessionEncoder};

#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    missing_docs,
    unsafe_op_in_unsafe_fn,
    clippy::all,
    clippy::undocumented_unsafe_blocks,
    reason = "bindgen's output"
)]
mod sys {
    include!(concat!(env!("OUT_DIR"), "/x264.rs"));
}

/// `X264_BUILD` of the header the bindings were made from.
pub const BUILD: u32 = sys::X264_BUILD;

/// What the log callback counts. x264 calls it from its own threads.
#[derive(Debug, Default)]
struct LogSink {
    warnings: AtomicU64,
    errors: AtomicU64,
    /// Lines written to standard error (the parent rate-limits them too).
    printed: AtomicU64,
}

/// Lines of x264's log a worker writes to its standard error at most (the rest is counted).
const MAX_PRINTED: u64 = 50;

/// x264's log: counted, and the first lines written to standard error.
unsafe extern "C" fn log_cb(
    private: *mut c_void,
    level: c_int,
    fmt: *const c_char,
    ap: *mut sys::__va_list_tag,
) {
    // SAFETY: `private` is the `LogSink` this encoder set as `p_log_private`; it lives in a
    // Box owned by the encoder, which outlives every call of x264 (closed before it is
    // dropped). Only atomics are touched through it.
    let sink = unsafe { &*(private as *const LogSink) };
    if level <= sys::X264_LOG_ERROR as c_int {
        sink.errors.fetch_add(1, Ordering::Relaxed);
    } else {
        sink.warnings.fetch_add(1, Ordering::Relaxed);
    }
    if sink.printed.fetch_add(1, Ordering::Relaxed) >= MAX_PRINTED {
        return;
    }
    let mut buf = [0 as c_char; 512];
    // SAFETY: `fmt` and `ap` are x264's format string and its arguments for this call, passed
    // on unchanged once; the buffer and its length are ours, and vsnprintf writes at most
    // that many bytes, NUL included.
    unsafe { sys::vsnprintf(buf.as_mut_ptr(), buf.len() as _, fmt, ap) };
    // SAFETY: vsnprintf NUL-terminated the buffer (it always does for a non-zero size).
    let text = unsafe { CStr::from_ptr(buf.as_ptr()) };
    eprint!("tb-encworker: x264: {}", text.to_string_lossy());
}

/// What x264 reads of a picture after the call that took it, alive until its access unit has
/// come out: its SEI payloads (written when it codes the picture) and, in interlaced film
/// mode, its parameters (applied when it codes the picture).
#[derive(Default)]
struct Hold {
    _bytes: Vec<Vec<u8>>,
    _payloads: Option<Box<[sys::x264_sei_payload_t]>>,
    param: Option<Box<sys::x264_param_t>>,
}

/// An open libx264 encoder.
pub struct X264 {
    h: NonNull<sys::x264_t>,
    log: Box<LogSink>,
    held: BTreeMap<u64, Hold>,
    opened: Opened,
    /// Last rate applied (to skip a reconfig that changes nothing).
    cap: RateCap,
    /// The session's scan and film mode (which `pic_struct` a picture may have).
    scan: Scan,
    film: bool,
    /// Interlaced film: the encoder's parameters as opened (with the cap in force), from
    /// which each picture's own are made.
    base: Option<Box<sys::x264_param_t>>,
}

/// x264's `pic_struct_e` of a display structure (its values are H.264's plus one: 0 is its
/// "auto").
fn x264_pic_struct(p: PicStruct) -> c_int {
    (match p {
        PicStruct::Frame => sys::pic_struct_e_PIC_STRUCT_PROGRESSIVE,
        PicStruct::TopBottom => sys::pic_struct_e_PIC_STRUCT_TOP_BOTTOM,
        PicStruct::BottomTop => sys::pic_struct_e_PIC_STRUCT_BOTTOM_TOP,
        PicStruct::TopBottomTop => sys::pic_struct_e_PIC_STRUCT_TOP_BOTTOM_TOP,
        PicStruct::BottomTopBottom => sys::pic_struct_e_PIC_STRUCT_BOTTOM_TOP_BOTTOM,
        PicStruct::Double => sys::pic_struct_e_PIC_STRUCT_DOUBLE,
        PicStruct::Triple => sys::pic_struct_e_PIC_STRUCT_TRIPLE,
    }) as c_int
}

/// The display structure of x264's `pic_struct_e`, if it is one a frame can have.
fn from_x264_pic_struct(v: c_int) -> Option<PicStruct> {
    PicStruct::ALL
        .into_iter()
        .find(|p| x264_pic_struct(*p) == v)
}

// SAFETY: the encoder handle is used from one thread at a time (the worker's loop owns it);
// x264's own threads are internal to the library.
unsafe impl Send for X264 {}

fn err(what: &str) -> EncodeError {
    EncodeError(what.to_owned())
}

fn cstr(s: &str) -> Result<std::ffi::CString, EncodeError> {
    std::ffi::CString::new(s).map_err(|_| err("a name with a NUL"))
}

impl X264 {
    /// Opens an encoder for the session; `vbv_init` is the starting fullness (0 to 1].
    pub fn open(
        params: &SessionParams,
        signaled: &Signaled,
        vbv_init: f32,
    ) -> Result<Self, EncodeError> {
        let log = Box::new(LogSink::default());
        // SAFETY: x264_param_t is a plain C struct; all-zero is a valid value to pass to
        // x264_param_default_preset, which fills every field.
        let mut p: sys::x264_param_t = unsafe { std::mem::zeroed() };
        let preset = cstr(params.preset.name())?;
        // SAFETY: a valid parameter struct and a NUL-terminated preset name; no tune.
        if unsafe { sys::x264_param_default_preset(&mut p, preset.as_ptr(), std::ptr::null()) } < 0
        {
            return Err(err("x264_param_default_preset"));
        }
        let (fps_n, fps_d) = params.rate.rational();
        let mfb = c_int::from(signaled.format.max_frame_buffers);
        // the High tool by which x264 says High in the SPS (see the module's text: `ultrafast`
        // turns it off and wrote Constrained Baseline, which SCTE 128-1 Table 6 does not allow)
        p.analyse.b_transform_8x8 = 1;
        p.i_threads = c_int::from(params.threads);
        p.b_sliced_threads = 0;
        p.i_width = params.width as c_int;
        p.i_height = params.height as c_int;
        p.i_csp = sys::X264_CSP_I420 as c_int;
        p.i_bitdepth = 8;
        p.i_level_idc = c_int::from(signaled.format.level.idc());
        p.i_fps_num = fps_n;
        p.i_fps_den = fps_d;
        p.i_timebase_num = fps_d;
        p.i_timebase_den = fps_n;
        p.b_vfr_input = 0;
        p.b_pulldown = c_int::from(params.film);
        p.b_interlaced = c_int::from(params.scan.interlaced());
        p.b_tff = c_int::from(params.scan != Scan::InterlacedBff);
        p.b_pic_struct = 1;
        if params.scan.interlaced() {
            // x264 has no weighted prediction with interlaced coding (it would turn it off
            // and say so)
            p.analyse.i_weighted_pred = sys::X264_WEIGHTP_NONE as c_int;
        }
        let (sw, sh) = sar_of_idc(signaled.aspect_ratio_idc).ok_or_else(|| err("aspect"))?;
        p.vui.i_sar_width = c_int::from(sw);
        p.vui.i_sar_height = c_int::from(sh);
        p.vui.i_vidformat = 0;
        p.vui.b_fullrange = 0;
        p.vui.i_colorprim = c_int::from(signaled.color.primaries);
        p.vui.i_transfer = c_int::from(signaled.color.transfer);
        p.vui.i_colmatrix = c_int::from(signaled.color.matrix);
        p.i_keyint_max = c_int::from(params.idr_interval);
        p.i_scenecut_threshold = 0;
        p.b_open_gop = 0;
        p.b_intra_refresh = 0;
        p.i_frame_reference = p.i_frame_reference.clamp(1, mfb);
        p.i_dpb_size = mfb;
        p.b_aud = 1;
        p.b_repeat_headers = 1;
        p.b_annexb = 1;
        p.i_nal_hrd = if params.hrd {
            sys::X264_NAL_HRD_VBR as c_int
        } else {
            sys::X264_NAL_HRD_NONE as c_int
        };
        p.rc.i_rc_method = sys::X264_RC_CRF as c_int;
        p.rc.f_rf_constant = f32::from(params.crf);
        p.rc.i_vbv_max_bitrate = params.cap.x264_kbps() as c_int;
        p.rc.i_vbv_buffer_size = params.cap.x264_kbit() as c_int;
        p.rc.f_vbv_buffer_init = vbv_init.clamp(0.01, 1.0);
        p.rc.b_filler = 0;
        // the latency: max(bframes, lookahead) + threads - 1 + sync lookahead (bframes + 1
        // with frame threads) must fit the session's bound
        let budget = i32::from(signaled.max_latency_frames);
        let sync = if p.i_threads > 1 { p.i_bframe + 1 } else { 0 };
        let room = budget - (p.i_threads - 1) - sync;
        if room < p.i_bframe.max(1) {
            return Err(err("too many threads for the latency bound"));
        }
        p.rc.i_lookahead = p.rc.i_lookahead.min(room);
        p.pf_log = Some(log_cb);
        p.p_log_private = (&*log as *const LogSink).cast_mut().cast();
        p.i_log_level = sys::X264_LOG_WARNING as c_int;
        let high = cstr("high")?;
        // SAFETY: a valid parameter struct and a NUL-terminated profile name.
        if unsafe { sys::x264_param_apply_profile(&mut p, high.as_ptr()) } < 0 {
            return Err(err("x264_param_apply_profile high"));
        }
        // SAFETY: the parameters are complete; x264 copies them. The log sink they point to
        // is boxed and kept with the handle until after x264_encoder_close.
        let h = NonNull::new(unsafe { sys::x264_encoder_open(&mut p) })
            .ok_or_else(|| err("x264_encoder_open"))?;
        let mut enc = Self {
            h,
            log,
            held: BTreeMap::new(),
            opened: Opened {
                latency_frames: 0,
                reorder: 0,
                profile_idc: 0,
                level_idc: 0,
            },
            cap: params.cap,
            scan: params.scan,
            film: params.film,
            base: None,
        };
        // what the encoder made of the parameters
        // SAFETY: a zeroed struct is a valid destination; x264 fills it from the open handle.
        let mut cur: sys::x264_param_t = unsafe { std::mem::zeroed() };
        // SAFETY: the open handle and a destination of the right type.
        unsafe { sys::x264_encoder_parameters(enc.h.as_ptr(), &mut cur) };
        if params.film && params.scan.interlaced() {
            // (x264_encoder_parameters clears `opaque`; `param_free` stays unset: x264 frees
            // nothing of ours)
            let mut base = Box::new(cur);
            base.param_free = None;
            enc.base = Some(base);
        }
        // SAFETY: the open handle.
        let latency = unsafe { sys::x264_encoder_maximum_delayed_frames(enc.h.as_ptr()) };
        let reorder = if cur.i_bframe > 0 {
            if cur.i_bframe_pyramid > 0 { 2 } else { 1 }
        } else {
            0
        };
        let (profile_idc, level_idc) = enc.sps_profile_level()?;
        enc.opened = Opened {
            latency_frames: u16::try_from(latency).map_err(|_| err("latency"))?,
            reorder,
            profile_idc,
            level_idc,
        };
        if latency > budget {
            return Err(err("latency above the bound"));
        }
        Ok(enc)
    }

    /// `profile_idc` and `level_idc` of the SPS the encoder writes.
    fn sps_profile_level(&mut self) -> Result<(u8, u8), EncodeError> {
        let mut nal: *mut sys::x264_nal_t = std::ptr::null_mut();
        let mut n: c_int = 0;
        // SAFETY: the open handle; x264 points `nal` at `n` NAL units it owns until the next
        // call on the handle.
        if unsafe { sys::x264_encoder_headers(self.h.as_ptr(), &mut nal, &mut n) } < 0
            || nal.is_null()
        {
            return Err(err("x264_encoder_headers"));
        }
        for i in 0..usize::try_from(n).unwrap_or(0) {
            // SAFETY: `i` < `n`, the array x264 returned.
            let u = unsafe { &*nal.add(i) };
            if u.i_type != sys::nal_unit_type_e_NAL_SPS as c_int || u.i_payload < 8 {
                continue;
            }
            // SAFETY: `p_payload` holds `i_payload` bytes (at least 8, checked).
            let b = unsafe { std::slice::from_raw_parts(u.p_payload, u.i_payload as usize) };
            // start code (4), NAL header (1), profile_idc, constraint flags, level_idc
            return Ok((b[5], b[7]));
        }
        Err(err("no SPS"))
    }
}

impl Drop for X264 {
    fn drop(&mut self) {
        // SAFETY: the handle x264_encoder_open returned, closed once; the log sink is dropped
        // after this (fields drop after the body).
        unsafe { sys::x264_encoder_close(self.h.as_ptr()) };
    }
}

impl SessionEncoder for X264 {
    fn opened(&self) -> Opened {
        self.opened
    }

    fn encode(
        &mut self,
        input: Option<Input<'_>>,
        emit: &mut dyn FnMut(Coded<'_>) -> Result<(), EncodeError>,
    ) -> Result<(), EncodeError> {
        // SAFETY: x264_picture_t is a plain C struct; x264_picture_init sets every field.
        let mut pin: sys::x264_picture_t = unsafe { std::mem::zeroed() };
        // SAFETY: a valid destination.
        unsafe { sys::x264_picture_init(&mut pin) };
        let have_input = input.is_some();
        if let Some(inp) = input {
            let allowed = if self.film {
                inp.pic_struct.interlaced() == self.scan.interlaced()
            } else {
                inp.pic_struct == PicStruct::ordinary(self.scan)
            };
            if !allowed {
                return Err(err("a pic_struct the session does not allow"));
            }
            pin.img.i_csp = sys::X264_CSP_I420 as c_int;
            pin.img.i_plane = 3;
            for i in 0..3 {
                pin.img.i_stride[i] = inp.picture.strides[i];
                // (x264 only reads an input picture: it copies it into its own frame)
                pin.img.plane[i] = inp.picture.planes[i].cast_mut();
            }
            pin.i_type = if inp.idr {
                sys::X264_TYPE_IDR as c_int
            } else {
                sys::X264_TYPE_AUTO as c_int
            };
            // the display structure on every picture, not left to x264's default: its POC
            // order of the two fields and the pic_struct of the timing SEI then agree (H.264
            // Table D-1), and its duration is the picture's (b_vfr_input 0)
            pin.i_pic_struct = x264_pic_struct(inp.pic_struct);
            pin.i_pts = i64::try_from(inp.seq).map_err(|_| err("seq"))?;
            pin.opaque = inp.seq as usize as *mut c_void;
            let mut hold = Hold::default();
            if let Some(base) = &self.base {
                // interlaced film: this picture's field order (see the module's text)
                let mut p = Box::new(**base);
                p.b_tff = c_int::from(!inp.pic_struct.bottom_first());
                // (x264 reads the parameters when it codes the picture, after this call: the
                // box is kept in the hold until the access unit is out, and does not move)
                pin.param = &mut *p;
                hold.param = Some(p);
            }
            if !inp.sei.is_empty() {
                let bytes: Vec<Vec<u8>> = inp.sei.iter().map(|s| s.payload.clone()).collect();
                let mut payloads: Box<[sys::x264_sei_payload_t]> = inp
                    .sei
                    .iter()
                    .zip(&bytes)
                    .map(|(s, b)| sys::x264_sei_payload_t {
                        payload_size: b.len() as c_int,
                        payload_type: c_int::from(s.payload_type),
                        // (x264 only reads the payload)
                        payload: b.as_ptr().cast_mut(),
                    })
                    .collect();
                pin.extra_sei.num_payloads = payloads.len() as c_int;
                pin.extra_sei.payloads = payloads.as_mut_ptr();
                // no sei_free: the hold below owns the memory, until the access unit is out
                pin.extra_sei.sei_free = None;
                hold._bytes = bytes;
                hold._payloads = Some(payloads);
            }
            if hold.param.is_some() || hold._payloads.is_some() {
                self.held.insert(inp.seq, hold);
            }
        }
        let mut nal: *mut sys::x264_nal_t = std::ptr::null_mut();
        let mut n: c_int = 0;
        // SAFETY: x264_picture_t is a plain C struct written by x264 below.
        let mut pout: sys::x264_picture_t = unsafe { std::mem::zeroed() };
        let pin_ptr: *mut sys::x264_picture_t = if have_input {
            &mut pin
        } else {
            std::ptr::null_mut()
        };
        // SAFETY: the open handle; `pin` points at the slot's planes, which stay mapped and
        // which x264 copies before it returns; its SEI payloads and its parameters live in
        // `self.held` until the picture's access unit comes out (x264 writes the SEI and
        // applies the parameters when it codes the picture). The NAL array is x264's, valid
        // until the next call on the handle.
        let size = unsafe {
            sys::x264_encoder_encode(self.h.as_ptr(), &mut nal, &mut n, pin_ptr, &mut pout)
        };
        if size < 0 {
            return Err(err("x264_encoder_encode"));
        }
        if size == 0 || n == 0 || nal.is_null() {
            return Ok(());
        }
        // SAFETY: x264 returned `n` > 0 NAL units; with b_annexb their payloads are one
        // contiguous run of `size` bytes from the first (x264.h, x264_encoder_encode).
        let bytes = unsafe { std::slice::from_raw_parts((*nal).p_payload, size as usize) };
        let seq = pout.opaque as usize as u64;
        let pic_type = match pout.i_type as u32 {
            sys::X264_TYPE_IDR | sys::X264_TYPE_I => PicType::I,
            sys::X264_TYPE_P => PicType::P,
            sys::X264_TYPE_BREF => PicType::BRef,
            sys::X264_TYPE_B => PicType::B,
            _ => return Err(err("an unknown picture type")),
        };
        let pic_struct =
            from_x264_pic_struct(pout.i_pic_struct).ok_or_else(|| err("an unknown pic_struct"))?;
        let coded = Coded {
            bytes,
            seq,
            idr: pout.i_type as u32 == sys::X264_TYPE_IDR,
            pic_type,
            pic_struct,
            qp: (pout.i_qpplus1 - 1).max(0) as f32,
        };
        let r = emit(coded);
        self.held.remove(&seq);
        r
    }

    fn set_rate(&mut self, cap: &RateCap) -> Result<(), EncodeError> {
        if *cap == self.cap {
            return Ok(());
        }
        // SAFETY: a zeroed struct is a valid destination; x264 fills it from the handle.
        let mut p: sys::x264_param_t = unsafe { std::mem::zeroed() };
        // SAFETY: the open handle.
        unsafe { sys::x264_encoder_parameters(self.h.as_ptr(), &mut p) };
        p.rc.i_vbv_max_bitrate = cap.x264_kbps() as c_int;
        p.rc.i_vbv_buffer_size = cap.x264_kbit() as c_int;
        // SAFETY: the open handle and a complete parameter struct (x264 copies what it takes;
        // the log pointers in it are the encoder's own, unchanged).
        if unsafe { sys::x264_encoder_reconfig(self.h.as_ptr(), &mut p) } < 0 {
            return Err(err("x264_encoder_reconfig"));
        }
        self.cap = *cap;
        // the parameters of pictures not yet coded, and of those to come, carry the new cap:
        // x264 applies them after the reconfiguration, which they must not undo
        let held = self
            .held
            .values_mut()
            .filter_map(|h| h.param.as_deref_mut());
        for q in self.base.as_deref_mut().into_iter().chain(held) {
            q.rc.i_vbv_max_bitrate = p.rc.i_vbv_max_bitrate;
            q.rc.i_vbv_buffer_size = p.rc.i_vbv_buffer_size;
        }
        Ok(())
    }

    fn delayed(&self) -> usize {
        // SAFETY: the open handle.
        let n = unsafe { sys::x264_encoder_delayed_frames(self.h.as_ptr()) };
        usize::try_from(n).unwrap_or(0)
    }

    fn log_counts(&self) -> (u64, u64) {
        (
            self.log.warnings.load(Ordering::Relaxed),
            self.log.errors.load(Ordering::Relaxed),
        )
    }
}
