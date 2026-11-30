//! libx264 through its own C API (bindings made at build time from its header).
//!
//! # Settings, and the rule behind each
//!
//! | Setting | Value | Why |
//! |---|---|---|
//! | profile | High (`x264_param_apply_profile "high"`), checked in the SPS | SCTE 128-1 §7.2, Table 6: `profile_idc` 100 |
//! | `i_level_idc` | 30, 40 or 42 by the format | SCTE 128-1 Tables 9A-9C (480: 3.0; 1080, 720p, 480p60: 4.0; 1080p60: 4.2) |
//! | `i_dpb_size`, `i_frame_reference` | `MaxFrameBuffers`; refs at most that | SCTE 128-1 §7.2.1.5: `num_ref_frames` ≤ MaxFrameBuffers, `max_dec_frame_buffering` = MaxFrameBuffers (x264 writes it, as `num_ref_frames`) |
//! | `i_keyint_max` | N (the caller's IDR interval) | SCTE 128-2 §6.4.2.3: SRAPs at most 1 s apart; SPEC §8.2: 0.5 s |
//! | `i_scenecut_threshold` | 0 | SPEC §8.2: no scene-cut keyframes; the cadence is the parent's (`i_type` IDR on the pictures it names) |
//! | `b_open_gop`, `b_intra_refresh` | 0, 0 | SPEC §8.2: closed GOP, IDR pictures |
//! | `b_repeat_headers` | 1 | SCTE 128-2 §6.4.1, SCTE 128-1 §7.2.1.1: SPS and PPS in every SRAP (each IDR access unit) |
//! | `b_aud` | 1 | H.222.0 §2.14.1: an access unit delimiter in every access unit |
//! | `b_annexb` | 1 | H.222.0 §2.14: byte stream format in the PES |
//! | timing: `i_timebase` = 1/fps | `num_units_in_tick` = fps_den, `time_scale` = 2·fps_num | SCTE 128-1 Table 11 (29.97: 1001/60000 for P and I; 59.94p: 1001/120000) |
//! | `b_vfr_input` | 0 | SCTE 128-1 Table 7: `fixed_frame_rate_flag` 1 |
//! | `b_pic_struct` | 1 | SCTE 128-1 §7.2.1.4: picture timing SEI with `pic_struct` in every access unit (3/4 for interlaced frames by field order, 0 progressive) |
//! | `b_interlaced`, `b_tff` | MBAFF for interlaced formats | SCTE 128-1 Tables 9A-9B (interlaced rows); no unpaired fields (§7.2.1.3) |
//! | `i_pic_struct` per picture | 4/5 (top/bottom first) interlaced, 1 progressive | H.264 Table D-1: `pic_struct` agrees with the fields' order counts |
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

#![allow(
    unsafe_code,
    reason = "the libx264 FFI, each block with its SAFETY comment"
)]

use std::collections::BTreeMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU64, Ordering};

use tb_encoder_proto::params::{RateCap, Scan, SessionParams, Signaled, sar_of_idc};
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

/// SEI payloads of a picture, alive until its access unit has come out (x264 writes them
/// when it codes the picture, after the call that took it).
struct SeiHold {
    _bytes: Vec<Vec<u8>>,
    _payloads: Box<[sys::x264_sei_payload_t]>,
}

/// An open libx264 encoder.
pub struct X264 {
    h: NonNull<sys::x264_t>,
    log: Box<LogSink>,
    sei: BTreeMap<u64, SeiHold>,
    opened: Opened,
    /// Last rate applied (to skip a reconfig that changes nothing).
    cap: RateCap,
    /// The `pic_struct` of every picture, given explicitly (x264's `pic_struct_e`).
    pic_struct: c_int,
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
            sei: BTreeMap::new(),
            opened: Opened {
                latency_frames: 0,
                reorder: 0,
                profile_idc: 0,
                level_idc: 0,
            },
            cap: params.cap,
            pic_struct: match params.scan {
                Scan::Progressive => sys::pic_struct_e_PIC_STRUCT_PROGRESSIVE as c_int,
                Scan::InterlacedTff => sys::pic_struct_e_PIC_STRUCT_TOP_BOTTOM as c_int,
                Scan::InterlacedBff => sys::pic_struct_e_PIC_STRUCT_BOTTOM_TOP as c_int,
            },
        };
        // what the encoder made of the parameters
        // SAFETY: a zeroed struct is a valid destination; x264 fills it from the open handle.
        let mut cur: sys::x264_param_t = unsafe { std::mem::zeroed() };
        // SAFETY: the open handle and a destination of the right type.
        unsafe { sys::x264_encoder_parameters(enc.h.as_ptr(), &mut cur) };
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
            // the field order on every picture, not left to x264's default: its POC order of
            // the two fields and the pic_struct of the timing SEI then agree (H.264 Table D-1)
            pin.i_pic_struct = self.pic_struct;
            pin.i_pts = i64::try_from(inp.seq).map_err(|_| err("seq"))?;
            pin.opaque = inp.seq as usize as *mut c_void;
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
                self.sei.insert(
                    inp.seq,
                    SeiHold {
                        _bytes: bytes,
                        _payloads: payloads,
                    },
                );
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
        // which x264 copies before it returns; its SEI payloads live in `self.sei` until the
        // picture's access unit comes out (x264 writes them when it codes the picture). The
        // NAL array is x264's, valid until the next call on the handle.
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
        let coded = Coded {
            bytes,
            seq,
            idr: pout.i_type as u32 == sys::X264_TYPE_IDR,
            pic_type,
            qp: (pout.i_qpplus1 - 1).max(0) as f32,
        };
        let r = emit(coded);
        self.sei.remove(&seq);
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
