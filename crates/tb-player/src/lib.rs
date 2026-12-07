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
//!   `tb_au_config_len()`, its number in the access unit's description;
//! - `tb_tracks()`, `tb_tracks_len()`: the program's audio tracks and caption services and
//!   the choice of each, as UTF-8 JSON ([`program::tracks_json`]), made anew when they
//!   change; `tb_tracks_version()` counts the changes;
//! - `tb_select_audio(pid)`: plays the audio track of that PID from its next PES packet
//!   (1; 0 if the program has no such track); the video is not touched;
//! - `tb_select_captions(code)`: the caption service to decode for the page (0 off, 1 to 4
//!   CC1 to CC4, 0x100 + n CEA-708 service n);
//! - `tb_caption_next()`: the length of the next change of the chosen service's screen taken
//!   as the current one (0: none), UTF-8 JSON ([`captions::Captions::screen`]) at
//!   `tb_caption_ptr()`, its description at `tb_caption_info()` (\[PTS of the picture it
//!   goes with, or -1; the choice's generation\] as f64).
//!
//! A frame's planes stay owned by the decoder: the worker copies them out before the next
//! `tb_video_next`.
#![deny(unsafe_code)]

use std::cell::RefCell;
use std::collections::VecDeque;

use tb_ac3::player::{Decoder as AudioDecoder, Options as AudioOptions, Status};
use tb_captions::descriptor::CaptionService;
use tb_m2v_decode::{Decoder as VideoDecoder, Frame, Options as VideoOptions};
use tb_media::{CodecId, InputEvent, StreamIndex};
use tb_tsin::psi::Pmt;
use tb_tsin::{DemuxConfig, Demuxer, ProgramSelector};

pub mod captions;
pub mod h264;
pub mod program;

use captions::{Captions, Service};
use program::AudioTrack;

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
    /// The audio streams of the last `Streams`, in PMT order.
    audio_streams: Vec<StreamIndex>,
    /// The audio track the viewer chose, while the program has it.
    audio_choice: Option<StreamIndex>,
    video: VideoDecoder,
    avc: h264::Stream,
    unit: Option<h264::Unit>,
    audio: AudioDecoder,
    input: Vec<u8>,
    /// Decoded frames with their PTS (carried on from the frame before when the PES packet
    /// gave none, by its display duration).
    frames: VecDeque<(Frame, f64)>,
    current: Option<Frame>,
    /// The PTS the next MPEG-2 frame without one gets.
    video_next_pts: Option<f64>,
    captions: Captions,
    caption_out: Vec<u8>,
    caption_info: [f64; 4],
    /// The PMT the tracks were last named from.
    pmt: Option<Pmt>,
    audio_tracks: Vec<AudioTrack>,
    caption_announced: Vec<CaptionService>,
    tracks: String,
    tracks_version: u32,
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
            audio_streams: Vec::new(),
            audio_choice: None,
            video: VideoDecoder::new(VideoOptions::default()),
            avc: h264::Stream::new(),
            unit: None,
            audio: AudioDecoder::new(AudioOptions::default()),
            input: Vec::new(),
            frames: VecDeque::new(),
            current: None,
            video_next_pts: None,
            captions: Captions::new(),
            caption_out: Vec::new(),
            caption_info: [0.0; 4],
            pmt: None,
            audio_tracks: Vec::new(),
            caption_announced: Vec::new(),
            tracks: program::tracks_json(&[], None, &[], None),
            tracks_version: 0,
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
                    self.audio_streams = s
                        .iter()
                        .filter(|s| matches!(s.codec, CodecId::Ac3 | CodecId::Eac3))
                        .map(|s| s.index)
                        .collect();
                    // the viewer's track while the program has it, else the PMT's first
                    if self
                        .audio_choice
                        .is_some_and(|c| !self.audio_streams.contains(&c))
                    {
                        self.audio_choice = None;
                    }
                    let audio = self.audio_choice.or(self.audio_streams.first().copied());
                    self.set_audio(audio);
                }
                InputEvent::Packet(p)
                    if Some(p.stream) == self.video_stream && self.codec == VideoCodec::H264 =>
                {
                    if ev.after_loss {
                        self.avc.reset();
                    }
                    self.avc.push(&p.data, p.pts, p.dts);
                    while let Some(pic) = self.avc.captions.pop_front() {
                        self.captions.coded(pic.pts, pic.dts, pic.cc);
                    }
                }
                InputEvent::Packet(p) if Some(p.stream) == self.video_stream => {
                    if ev.after_loss {
                        self.video.discontinuity();
                    }
                    self.video.push(&p.data, p.pts);
                    while let Some(f) = self.video.next_frame() {
                        let pts = self.frame_pts(&f);
                        self.captions.shown(pts, &f.cc_data);
                        self.frames.push_back((f, pts));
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
            if let Some((f, _)) = self.frames.pop_front() {
                self.video.recycle(f);
            }
        }
        while self.pcm.len() > 256 {
            self.pcm.pop_front();
        }
        self.update_tracks();
        self.update_stats();
    }

    /// A frame's PTS: its own, else the one before's plus that one's display duration (H.262
    /// §6.3.10: one frame period, three field periods with repeat_first_field, two or three
    /// frame periods in a progressive sequence), as the page times frames.
    fn frame_pts(&mut self, f: &Frame) -> f64 {
        let pts = match (f.pts, self.video_next_pts) {
            (Some(p), _) => p as f64,
            (None, Some(n)) => n,
            (None, None) => -1.0,
        };
        if pts >= 0.0 {
            let (num, den) = f.frame_rate;
            let period = 90_000.0 * f64::from(den.max(1)) / f64::from(num.max(1));
            let periods = match (
                f.repeat_first_field,
                f.progressive_sequence,
                f.top_field_first,
            ) {
                (false, _, _) => 1.0,
                (true, false, _) => 1.5,
                (true, true, false) => 2.0,
                (true, true, true) => 3.0,
            };
            self.video_next_pts = Some(pts + period * periods);
        }
        pts
    }

    /// The audio stream to decode from its next PES packet: what was queued of another goes.
    fn set_audio(&mut self, stream: Option<StreamIndex>) {
        if stream == self.audio_stream {
            return;
        }
        self.audio_stream = stream;
        self.audio.reset();
        self.pcm.clear();
        self.audio_pts = None;
        self.audio_next = None;
    }

    /// The viewer's audio track: 1, or 0 if the program has none of that PID.
    fn select_audio(&mut self, pid: u32) -> bool {
        let Some(s) = self
            .audio_streams
            .iter()
            .copied()
            .find(|s| u32::from(s.0) == pid)
        else {
            return false;
        };
        self.audio_choice = Some(s);
        self.set_audio(Some(s));
        self.update_tracks();
        true
    }

    fn select_captions(&mut self, code: u32) -> bool {
        let s = Service::from_code(code);
        if code != 0 && s.is_none() {
            return false;
        }
        self.captions.choose(s);
        self.update_tracks();
        true
    }

    /// Names the tracks anew when the PMT or the caption services seen changed.
    fn update_tracks(&mut self) {
        let pmt = self.demux.pmt();
        if pmt != self.pmt.as_ref() {
            self.pmt = pmt.cloned();
            match &self.pmt {
                Some(p) => {
                    self.audio_tracks = program::audio_tracks(p);
                    self.caption_announced = program::caption_services(p);
                }
                None => {
                    self.audio_tracks.clear();
                    self.caption_announced.clear();
                }
            }
        }
        self.captions.seen_changed = false;
        // (only the streams the demuxer announced can play)
        let audio: Vec<AudioTrack> = self
            .audio_tracks
            .iter()
            .filter(|t| self.audio_streams.contains(&StreamIndex(t.pid)))
            .cloned()
            .collect();
        let entries = program::caption_entries(&self.caption_announced, &self.captions.seen());
        let json = program::tracks_json(
            &audio,
            self.audio_stream.map(|s| s.0),
            &entries,
            self.captions.chosen(),
        );
        if json != self.tracks {
            self.tracks = json;
            self.tracks_version = self.tracks_version.wrapping_add(1);
        }
    }

    fn caption_next(&mut self) -> usize {
        let Some(u) = self.captions.out.pop_front() else {
            return 0;
        };
        self.caption_out = u.screen.into_bytes();
        self.caption_info[0] = u.pts;
        self.caption_info[1] = f64::from(u.generation);
        self.caption_out.len()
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
        let Some((f, pts)) = self.frames.pop_front() else {
            return false;
        };
        let i = &mut self.info;
        i[FrameInfo::Width as usize] = f64::from(f.width);
        i[FrameInfo::Height as usize] = f64::from(f.height);
        i[FrameInfo::Stride as usize] = f.planes.width as f64;
        i[FrameInfo::ChromaStride as usize] = f.planes.cwidth as f64;
        i[FrameInfo::Chroma as usize] = f64::from(f.chroma_format);
        i[FrameInfo::Pts as usize] = pts;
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
        s.video_next_pts = None;
        s.avc.captions.clear();
        s.captions.reset();
    });
}

/// The address of the tracks' JSON (UTF-8, `tb_tracks_len()` bytes).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_tracks() -> u32 {
    with(0, |s| addr(s.tracks.as_bytes()))
}

/// The length in bytes of the tracks' JSON.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_tracks_len() -> u32 {
    with(0, |s| s.tracks.len() as u32)
}

/// A count of the changes of the tracks' JSON.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_tracks_version() -> u32 {
    with(0, |s| s.tracks_version)
}

/// Plays the audio track of PID `pid` from its next PES packet: 1, or 0 if there is none.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_select_audio(pid: u32) -> u32 {
    with(0, |s| u32::from(s.select_audio(pid)))
}

/// Decodes caption service `code` for the page (0 off, 1 to 4 CC1 to CC4, 0x100 + n CEA-708
/// service n): 1, or 0 for a code that names none.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_select_captions(code: u32) -> u32 {
    with(0, |s| u32::from(s.select_captions(code)))
}

/// Takes the next change of the chosen caption service's screen: its length in bytes, 0 if
/// none.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_caption_next() -> u32 {
    with(0, |s| s.caption_next() as u32)
}

/// The address of the current caption screen (UTF-8 JSON).
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_caption_ptr() -> u32 {
    with(0, |s| addr(&s.caption_out))
}

/// The address of the current caption screen's description: \[PTS, generation\] as f64.
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub extern "C" fn tb_caption_info() -> u32 {
    with(0, |s| addr(&s.caption_info))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;

    // The server's own viewer streams (`/stream/<id>` of a local plant on bagel, 2026-12-06,
    // cut at a PAT, about 2.8 s each): one file input with two audio streams, English a 440 Hz
    // tone and Spanish a 1 kHz tone, made into a 480i MPEG-2 program and a 480i H.264 one
    // (x264, MBAFF), each with two AC-3 tracks (eng, spa) and captions from a SubRip file of
    // a 0.6 s cue every 1.2 s ("Cue N", "<i>at T ms</i>"), sent as CC1 and CEA-708 service 1.
    const MPEG2_TS: &[u8] = include_bytes!("testdata/server_mpeg2_captions.ts");
    const H264_TS: &[u8] = include_bytes!("testdata/server_h264_captions.ts");

    /// What a session gives out for a stream: the frames' PTS (decoded MPEG-2 frames or H.264
    /// access units), the caption updates (PTS, JSON), the audio's tone per PES packet decoded
    /// (Hz, by zero crossings of the left channel) and the tracks' JSON at the end.
    struct Run {
        frames: Vec<f64>,
        captions: Vec<(f64, String)>,
        tones: Vec<f64>,
        tracks: String,
    }

    /// Plays `ts` through a session in pieces as the worker does, choosing caption service
    /// `captions` once the PMT is in, and audio PID `switch` from the middle of the stream.
    fn play(ts: &[u8], captions: u32, switch: Option<(u32, &mut usize)>) -> Run {
        let mut s = Session::new(0);
        let mut r = Run {
            frames: Vec::new(),
            captions: Vec::new(),
            tones: Vec::new(),
            tracks: String::new(),
        };
        let mut chosen = false;
        let mut switch = switch;
        let pieces: Vec<&[u8]> = ts.chunks(188 * 32).collect();
        for (k, c) in pieces.iter().enumerate() {
            if k == pieces.len() / 2
                && let Some((pid, at)) = switch.as_mut()
            {
                assert!(s.select_audio(*pid));
                **at = r.tones.len();
            }
            s.input = c.to_vec();
            s.push(c.len());
            if !chosen && s.demux.pmt().is_some() {
                assert!(s.select_captions(captions));
                chosen = true;
            }
            while s.video_next() {
                r.frames.push(s.info[FrameInfo::Pts as usize]);
            }
            while s.au_next() > 0 {
                r.frames
                    .push(s.unit.as_ref().unwrap().info[h264::AuInfo::Pts as usize]);
            }
            while s.audio_next() > 0 {
                let rate = s.audio_info[0];
                let left: Vec<f32> = s.audio_out.iter().step_by(2).copied().collect();
                let z = left
                    .windows(2)
                    .filter(|w| (w[0] < 0.0) != (w[1] < 0.0))
                    .count();
                r.tones.push(z as f64 / 2.0 / (left.len() as f64 / rate));
            }
            while s.caption_next() > 0 {
                let text = String::from_utf8(s.caption_out.clone()).unwrap();
                r.captions.push((s.caption_info[0], text));
            }
        }
        r.tracks = s.tracks.clone();
        r
    }

    /// The text of a caption screen's JSON (spans joined, rows by `|`).
    fn text(screen: &str) -> String {
        let mut rows = Vec::new();
        for row in screen.split(r#"{"row":"#).skip(1) {
            let mut line = String::new();
            for span in row.split(r#"{"t":""#).skip(1) {
                line.push_str(&span[..span.find('"').unwrap()]);
            }
            rows.push(line.trim().to_owned());
        }
        rows.join("|")
    }

    fn median(v: &[f64]) -> f64 {
        let mut v = v.to_vec();
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
    }

    /// Both programs name their tracks from the PMT the server writes: the two AC-3 tracks by
    /// language, the second a second audio program; CC1 (announced, no language: A/65 §6.9.2)
    /// and service 1 (English), both carried.
    #[test]
    fn the_servers_programs_name_their_tracks() {
        for (ts, pids) in [(MPEG2_TS, (52, 53)), (H264_TS, (68, 69))] {
            let r = play(ts, 0, None);
            let want = format!(
                concat!(
                    r#"{{"audio":[{{"pid":{},"codec":"AC-3","language":"eng","role":"main","label":"English"}},"#,
                    r#"{{"pid":{},"codec":"AC-3","language":"spa","role":"second-audio","label":"Spanish (SAP)"}}],"#,
                    r#""audioSelected":{},"captions":[{{"id":"cc1","kind":"608","label":"CC1","language":null,"#,
                    r#""present":true,"announced":true,"easyReader":false,"wide":false}},"#,
                    r#"{{"id":"s1","kind":"708","label":"Service 1 (English)","language":"eng","#,
                    r#""present":true,"announced":true,"easyReader":false,"wide":true}}],"captionSelected":null}}"#
                ),
                pids.0, pids.1, pids.0
            );
            assert_eq!(r.tracks, want);
        }
    }

    /// The captions follow the pictures: in both programs, through CC1 and through service 1,
    /// the cue of 7.2 s appears with one picture and goes 0.6 s later (18 frame periods of
    /// 29.97 Hz, CTA-608-E B.11.2), each update carrying the PTS of a picture the session gives
    /// out, and the four agree on those times.
    #[test]
    fn the_servers_captions_change_with_their_pictures() {
        let mut times = Vec::new();
        for ts in [MPEG2_TS, H264_TS] {
            for service in [1, 0x101] {
                let r = play(ts, service, None);
                let shown = r
                    .captions
                    .iter()
                    .position(|(_, s)| text(s) == "Cue 7|at 7200 ms")
                    .unwrap_or_else(|| panic!("{service:#x}: {:?}", r.captions));
                let (on, _) = r.captions[shown];
                let (off, gone) = &r.captions[shown + 1];
                assert_eq!(text(gone), "", "{service:#x}");
                assert_eq!(off - on, 18.0 * 3003.0, "{service:#x}");
                for t in [on, *off] {
                    assert!(
                        r.frames.contains(&t),
                        "{service:#x}: {t} is a picture's PTS"
                    );
                }
                let screen = &r.captions[shown].1;
                let italic = if service == 1 {
                    r#"{"t":" at 7200 ms","i":true"#
                } else {
                    r#"{"t":"at 7200 ms","i":true"#
                };
                assert!(screen.contains(italic), "{screen}");
                times.push((on, *off));
            }
        }
        assert!(times.windows(2).all(|w| w[0] == w[1]), "{times:?}");
    }

    /// Another audio track mid-stream: the tone changes from the English track's 440 Hz to
    /// the Spanish track's 1 kHz, and the pictures given out are those of a run without the
    /// switch.
    #[test]
    fn the_audio_track_switches_without_touching_the_video() {
        for (ts, spa) in [(MPEG2_TS, 53), (H264_TS, 69)] {
            let plain = play(ts, 0, None);
            let mut at = 0;
            let r = play(ts, 0, Some((spa, &mut at)));
            assert_eq!(r.frames, plain.frames);
            assert!(
                at > 10 && r.tones.len() > at + 10,
                "{at} of {}",
                r.tones.len()
            );
            let before = median(&r.tones[..at]);
            let after = median(&r.tones[at..]);
            assert!((before - 440.0).abs() < 15.0, "{before}");
            assert!((after - 1000.0).abs() < 15.0, "{after}");
            assert!(r.tracks.contains(&format!(r#""audioSelected":{spa},"#)));
            // the PMT has no such PID: refused
            assert!(!Session::new(0).select_audio(spa));
        }
    }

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
