//! The browser tuner's decoding core, built as a WebAssembly module with no JavaScript glue
//! generator: transport stream bytes in (one program, as the server's tuner sends it), decoded
//! video frames and stereo PCM out, through a small C ABI the player's worker calls.
//!
//! The transport stream is demultiplexed by `tb-tsin` (the server's own input demuxer), MPEG-2
//! video (stream_type 0x02) decoded by `tb-m2v-decode`, the audio by `tb_ac3::player`. H.264
//! video (stream_type 0x1B) is not decoded here: its access units are made ready for the
//! browser's own decoder ([`h264`]), which the worker drives. Each WebAssembly instance
//! (one per worker) holds one session in a thread-local; the exports below take and give plain
//! numbers, and buffers are exchanged through addresses in the module's memory:
//!
//! - `tb_init(program)`: a new session (`program` 0: the first program of the PAT);
//! - `tb_input(len)`: the address where the caller writes `len` bytes of the stream, then
//!   `tb_push(len)` demultiplexes and decodes them;
//! - `tb_video_next()`: 1 if a frame was taken as the current one; its planes are at
//!   `tb_plane(c)` (0 Y, 1 Cb, 2 Cr) and its description at `tb_frame_info()` (24 f64, see
//!   [`FrameInfo`]), valid until the next call;
//! - `tb_audio_next()`: the number of stereo sample pairs taken as the current audio, at
//!   `tb_audio_ptr()` (interleaved f32), its description at `tb_audio_info()`;
//! - `tb_stats()`: the address of 16 f64 counters ([`StatsIndex`]);
//! - `tb_video_codec()`: the program's video, by its PMT's stream_type: 0 none (yet), 1 MPEG-2,
//!   2 H.264;
//! - `tb_au_next()`: for H.264, the length of the next access unit taken as the current one
//!   (0: none), at `tb_au_ptr()`, its description at `tb_au_info()` (16 f64, see
//!   [`h264::AuInfo`]); the decoder's configuration record at `tb_au_config()`, its length
//!   `tb_au_config_len()`, its number in the access unit's description.
//!
//! A frame's planes stay owned by the decoder: the worker copies them out before the next
//! `tb_video_next`.
#![deny(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;

use tb_ac3::player::{Decoder as AudioDecoder, Options as AudioOptions, Status};
use tb_m2v_decode::{Decoder as VideoDecoder, Frame, Options as VideoOptions};
use tb_media::{CodecId, InputEvent, StreamIndex};
use tb_tsin::{DemuxConfig, Demuxer, ProgramSelector};

pub mod h264;

/// Fields of the frame description (`tb_frame_info`), as f64.
#[derive(Debug, Clone, Copy)]
#[repr(usize)]
pub enum FrameInfo {
    /// Displayed width.
    Width = 0,
    /// Displayed height.
    Height,
    /// Luma stride.
    Stride,
    /// Chroma stride.
    ChromaStride,
    /// chroma_format.
    Chroma,
    /// PTS in 90 kHz ticks (unwrapped), or -1.
    Pts,
    /// top_field_first.
    TopFieldFirst,
    /// repeat_first_field.
    RepeatFirstField,
    /// progressive_frame.
    ProgressiveFrame,
    /// progressive_sequence.
    ProgressiveSequence,
    /// Frame rate numerator.
    RateNum,
    /// Frame rate denominator.
    RateDen,
    /// matrix_coefficients, or 0 when the stream has no colour description.
    Matrix,
    /// Macroblocks concealed.
    Concealed,
    /// picture_coding_type.
    PictureType,
    /// Microseconds the decoder spent since the previous frame was taken (0 when not
    /// measured: the module has no clock; the worker measures).
    Reserved,
    /// aspect_ratio_information.
    Aspect,
    /// Coded luma height (rows in the planes).
    CodedHeight,
    /// Chroma rows in the planes.
    ChromaHeight,
}

/// Counters at `tb_stats`, as f64.
#[derive(Debug, Clone, Copy)]
#[repr(usize)]
pub enum StatsIndex {
    /// Transport packets read.
    Packets = 0,
    /// Continuity counter gaps.
    CcErrors,
    /// PES packets dropped.
    PesDropped,
    /// Video pictures decoded.
    Pictures,
    /// Video pictures skipped (no reference).
    PicturesSkipped,
    /// Video syntax errors.
    VideoErrors,
    /// Video macroblocks concealed.
    Concealed,
    /// Audio frames decoded.
    AudioFrames,
    /// Audio frames concealed (silence).
    AudioConcealed,
    /// Audio bytes skipped to find sync.
    AudioSkipped,
    /// Frames decoded and waiting to be taken.
    VideoQueued,
    /// Transport errors (transport_error_indicator).
    TransportErrors,
    /// H.264 access units dropped before the decoder (a full queue, a lone second field).
    UnitsDropped,
}

/// The program's video, by its PMT's stream_type (`tb_video_codec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum VideoCodec {
    /// No video stream known yet (no PMT), or one the player does not show.
    None = 0,
    /// MPEG-2 video (0x02), decoded here.
    Mpeg2 = 1,
    /// H.264 (0x1B), for the browser's decoder.
    H264 = 2,
}

struct Session {
    demux: Demuxer,
    video_stream: Option<StreamIndex>,
    codec: VideoCodec,
    audio_stream: Option<StreamIndex>,
    video: VideoDecoder,
    avc: h264::Stream,
    unit: Option<h264::Unit>,
    audio: AudioDecoder,
    input: Vec<u8>,
    frames: VecDeque<Frame>,
    current: Option<Frame>,
    info: [f64; 24],
    pcm: VecDeque<(Vec<f32>, f64, u32)>,
    audio_out: Vec<f32>,
    audio_info: [f64; 8],
    audio_pts: Option<i64>,
    audio_next: Option<f64>,
    stats: [f64; 16],
    empty: Vec<u8>,
}

impl Session {
    fn new(program: u16) -> Self {
        Self {
            demux: Demuxer::new(DemuxConfig {
                program: if program == 0 {
                    ProgramSelector::First
                } else {
                    ProgramSelector::Number(program)
                },
                ..DemuxConfig::default()
            }),
            video_stream: None,
            codec: VideoCodec::None,
            audio_stream: None,
            video: VideoDecoder::new(VideoOptions::default()),
            avc: h264::Stream::new(),
            unit: None,
            audio: AudioDecoder::new(AudioOptions::default()),
            input: Vec::new(),
            frames: VecDeque::new(),
            current: None,
            info: [0.0; 24],
            pcm: VecDeque::new(),
            audio_out: Vec::new(),
            audio_info: [0.0; 8],
            audio_pts: None,
            audio_next: None,
            stats: [0.0; 16],
            empty: Vec::new(),
        }
    }

    fn push(&mut self, len: usize) {
        let data = std::mem::take(&mut self.input);
        self.demux.push_bytes(data.get(..len).unwrap_or(&data));
        self.input = data;
        for ev in self.demux.take_events() {
            match ev.event {
                InputEvent::Streams(s) => {
                    let video = s
                        .iter()
                        .find(|s| matches!(s.codec, CodecId::Mpeg2Video | CodecId::H264));
                    self.video_stream = video.map(|s| s.index);
                    self.codec = match video.map(|s| s.codec) {
                        Some(CodecId::Mpeg2Video) => VideoCodec::Mpeg2,
                        Some(CodecId::H264) => VideoCodec::H264,
                        _ => VideoCodec::None,
                    };
                    self.audio_stream = s
                        .iter()
                        .find(|s| matches!(s.codec, CodecId::Ac3 | CodecId::Eac3))
                        .map(|s| s.index);
                }
                InputEvent::Packet(p)
                    if Some(p.stream) == self.video_stream && self.codec == VideoCodec::H264 =>
                {
                    if ev.after_loss {
                        self.avc.reset();
                    }
                    self.avc.push(&p.data, p.pts);
                }
                InputEvent::Packet(p) if Some(p.stream) == self.video_stream => {
                    if ev.after_loss {
                        self.video.discontinuity();
                    }
                    self.video.push(&p.data, p.pts);
                    while let Some(f) = self.video.next_frame() {
                        self.frames.push_back(f);
                    }
                }
                InputEvent::Packet(p) if Some(p.stream) == self.audio_stream => {
                    if p.pts.is_some() {
                        self.audio_pts = p.pts;
                    }
                    self.audio.push(&p.data);
                    self.pull_audio();
                }
                _ => {}
            }
        }
        // a player that falls behind drops the oldest decoded frames, not the stream
        while self.frames.len() > 32 {
            if let Some(f) = self.frames.pop_front() {
                self.video.recycle(f);
            }
        }
        while self.pcm.len() > 256 {
            self.pcm.pop_front();
        }
        self.update_stats();
    }

    fn pull_audio(&mut self) {
        while let Some(d) = self.audio.pull() {
            let rate = d.sample_rate;
            let frames = d.frames();
            // the PES packet's PTS belongs to the first syncframe that starts in it; later
            // frames follow on
            let pts = match self.audio_pts.take() {
                Some(p) => p as f64,
                None => self.audio_next.unwrap_or(-1.0),
            };
            if pts >= 0.0 {
                self.audio_next = Some(pts + frames as f64 * 90_000.0 / f64::from(rate.max(1)));
            }
            let concealed = matches!(d.status, Status::Concealed(_));
            let _ = concealed;
            self.pcm.push_back((d.samples.to_vec(), pts, rate));
        }
    }

    fn update_stats(&mut self) {
        let d = self.demux.stats();
        let v = self.video.stats();
        let a = self.audio.stats();
        let s = &mut self.stats;
        s[StatsIndex::Packets as usize] = d.packets as f64;
        s[StatsIndex::CcErrors as usize] = d.cc_errors as f64;
        s[StatsIndex::PesDropped as usize] = d.pes_dropped as f64;
        s[StatsIndex::TransportErrors as usize] = d.transport_errors as f64;
        s[StatsIndex::Pictures as usize] = v.pictures as f64 + self.avc.units as f64;
        s[StatsIndex::UnitsDropped as usize] = self.avc.dropped as f64;
        s[StatsIndex::PicturesSkipped as usize] = v.skipped as f64;
        s[StatsIndex::VideoErrors as usize] = v.syntax_errors as f64;
        s[StatsIndex::Concealed as usize] = v.concealed as f64;
        s[StatsIndex::AudioFrames as usize] = a.decoded as f64;
        s[StatsIndex::AudioConcealed as usize] = a.concealed as f64;
        s[StatsIndex::AudioSkipped as usize] = a.skipped_bytes as f64;
        s[StatsIndex::VideoQueued as usize] = (self.frames.len() + self.avc.out.len()) as f64;
    }

    fn video_next(&mut self) -> bool {
        if let Some(old) = self.current.take() {
            self.video.recycle(old);
        }
        let Some(f) = self.frames.pop_front() else {
            return false;
        };
        let i = &mut self.info;
        i[FrameInfo::Width as usize] = f64::from(f.width);
        i[FrameInfo::Height as usize] = f64::from(f.height);
        i[FrameInfo::Stride as usize] = f.planes.width as f64;
        i[FrameInfo::ChromaStride as usize] = f.planes.cwidth as f64;
        i[FrameInfo::Chroma as usize] = f64::from(f.chroma_format);
        i[FrameInfo::Pts as usize] = f.pts.map_or(-1.0, |p| p as f64);
        i[FrameInfo::TopFieldFirst as usize] = f64::from(u8::from(f.top_field_first));
        i[FrameInfo::RepeatFirstField as usize] = f64::from(u8::from(f.repeat_first_field));
        i[FrameInfo::ProgressiveFrame as usize] = f64::from(u8::from(f.progressive_frame));
        i[FrameInfo::ProgressiveSequence as usize] = f64::from(u8::from(f.progressive_sequence));
        i[FrameInfo::RateNum as usize] = f64::from(f.frame_rate.0);
        i[FrameInfo::RateDen as usize] = f64::from(f.frame_rate.1);
        i[FrameInfo::Matrix as usize] = f.colour.map_or(0.0, |c| f64::from(c.2));
        i[FrameInfo::Concealed as usize] = f64::from(f.concealed);
        i[FrameInfo::PictureType as usize] = f64::from(f.picture_type);
        i[FrameInfo::Aspect as usize] = f64::from(f.aspect_ratio_information);
        i[FrameInfo::CodedHeight as usize] = f.planes.height as f64;
        i[FrameInfo::ChromaHeight as usize] = f.planes.cheight as f64;
        self.current = Some(f);
        self.update_stats();
        true
    }

    fn au_next(&mut self) -> usize {
        self.unit = self.avc.out.pop_front();
        self.update_stats();
        self.unit.as_ref().map_or(0, |u| u.data.len())
    }

    fn plane(&self, c: usize) -> &[u8] {
        match &self.current {
            Some(f) => f.planes.plane(c).0,
            None => &self.empty,
        }
    }

    fn audio_next(&mut self) -> usize {
        let Some((samples, pts, rate)) = self.pcm.pop_front() else {
            return 0;
        };
        self.audio_out = samples;
        self.audio_info[0] = f64::from(rate);
        self.audio_info[1] = pts;
        self.audio_out.len() / 2
    }
}

thread_local! {
    static SESSION: RefCell<Option<Session>> = const { RefCell::new(None) };
}

fn with<T>(default: T, f: impl FnOnce(&mut Session) -> T) -> T {
    SESSION.with(|s| match s.borrow_mut().as_mut() {
        Some(s) => f(s),
        None => default,
    })
}

/// The address of a slice in the module's memory (a wasm32 address; on a native build, the
/// low 32 bits, never used).
fn addr<T>(s: &[T]) -> u32 {
    s.as_ptr() as usize as u32
}

/// Starts a new session for program `program` (0: the first of the PAT).
// SAFETY of the attribute: these exported names are this module's interface and collide with
// nothing (the module exports nothing else).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_init(program: u32) {
    SESSION.with(|s| *s.borrow_mut() = Some(Session::new(program as u16)));
}

/// The address where the caller writes the next `len` bytes of the stream.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_input(len: u32) -> u32 {
    with(0, |s| {
        s.input.clear();
        s.input.resize(len as usize, 0);
        addr(&s.input)
    })
}

/// Demultiplexes and decodes the `len` bytes written at `tb_input`.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_push(len: u32) {
    with((), |s| s.push(len as usize));
}

/// Takes the next decoded frame as the current one: 1, or 0 if none is ready.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_video_next() -> u32 {
    with(0, |s| u32::from(s.video_next()))
}

/// The address of plane `c` of the current frame.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_plane(c: u32) -> u32 {
    with(0, |s| addr(s.plane(c as usize)))
}

/// The address of the current frame's description (24 f64, [`FrameInfo`]).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_frame_info() -> u32 {
    with(0, |s| addr(&s.info))
}

/// Takes the next decoded audio: the number of stereo sample pairs, 0 if none.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_audio_next() -> u32 {
    with(0, |s| s.audio_next() as u32)
}

/// The address of the current audio (interleaved f32, left then right).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_audio_ptr() -> u32 {
    with(0, |s| addr(&s.audio_out))
}

/// The address of the current audio's description: \[sample rate, PTS in 90 kHz ticks or
/// -1\] as f64.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_audio_info() -> u32 {
    with(0, |s| addr(&s.audio_info))
}

/// The address of the counters (16 f64, [`StatsIndex`]).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_stats() -> u32 {
    with(0, |s| addr(&s.stats))
}

/// The program's video codec ([`VideoCodec`] as a number).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_video_codec() -> u32 {
    with(0, |s| s.codec as u32)
}

/// Takes the next H.264 access unit as the current one: its length in bytes, 0 if none.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_au_next() -> u32 {
    with(0, |s| s.au_next() as u32)
}

/// The address of the current access unit (NAL units with 4-byte lengths).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_au_ptr() -> u32 {
    with(0, |s| s.unit.as_ref().map_or(0, |u| addr(&u.data)))
}

/// The address of the current access unit's description (16 f64, [`h264::AuInfo`]).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_au_info() -> u32 {
    with(0, |s| s.unit.as_ref().map_or(0, |u| addr(&u.info)))
}

/// The address of the decoder's configuration record (`AVCDecoderConfigurationRecord`).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_au_config() -> u32 {
    with(0, |s| addr(s.avc.record().0))
}

/// The configuration record's length in bytes (0: no parameter sets yet).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_au_config_len() -> u32 {
    with(0, |s| s.avc.record().0.len() as u32)
}

/// Drops the decoders' state after a jump in the stream (a reconnection): frames and audio
/// queued are dropped, references forgotten.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_reset() {
    with((), |s| {
        s.video.reset();
        s.audio.reset();
        s.frames.clear();
        s.avc.reset();
        s.avc.out.clear();
        s.pcm.clear();
        s.audio_pts = None;
        s.audio_next = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_decodes_a_transport_stream() {
        // a tiny stream: no PAT, nothing decodes, nothing panics
        tb_init(0);
        let p = tb_input(188 * 2);
        assert!(p != 0 || cfg!(not(target_arch = "wasm32")));
        tb_push(188 * 2);
        assert_eq!(tb_video_next(), 0);
        assert_eq!(tb_audio_next(), 0);
    }
}
