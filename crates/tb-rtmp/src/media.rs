//! From FLV tags to [`InputEvent`]s: which streams a publisher has, and its packets.
//!
//! An RTMP publisher has one video track and one or more audio tracks (Enhanced RTMP v2
//! multitrack audio: `audioTrackId` 0, the default, and others up to
//! [`MAX_AUDIO_TRACKS`]` - 1`; a track with a higher id is not carried). Their stream indices are
//! fixed: video is [`VIDEO`] (0), audio track `k` is `1 + k` ([`audio_index`]; track 0 is
//! [`AUDIO`]), whether or not the others exist, so an index never changes meaning within a
//! connection. Only video and audio track 0 are waited for before `Streams`; another audio
//! track joins when its configuration arrives (a new `Streams`). The tracks carry no language,
//! so a program's audio tracks take them in id order.
//!
//! **When `Streams` is emitted.** A track is *known* once its configuration is: the sequence
//! header for AVC, HEVC, AV1, VP9, AAC and Opus; the first frame for MP3, PCM, AC-3 and E-AC-3,
//! which have none. Packets of a known track are held (in order) until `Streams` goes out;
//! packets of a track that is not known are dropped and counted. `Streams` is emitted when at
//! least one track is known and every other track is known or *absent*. A track is absent when
//! - `onMetaData` names the other track's codec (`videocodecid` / `audiocodecid`) and not this
//!   one's: ffmpeg's FLV muxer, which the producer uses, writes exactly the ids of the streams it
//!   has, and so does OBS; metadata that names neither says nothing;
//! - its codec is one this crate does not carry;
//! - or the wait is over: the held packets span [`MediaConfig::absent_after_ms`] of media time
//!   (1 s by default), or [`MediaConfig::absent_after`] of wall time has passed since the
//!   first media message (2 s), or the held packets reach [`MediaConfig::max_pending_bytes`]
//!   or [`MediaConfig::max_pending_packets`].
//!
//! Once the wait is over, `Streams` goes out with whatever is known, whichever tracks those are
//! (a publisher with audio on track 1 only is announced with that track). The held packets
//! live in a store that refuses a packet over its caps, so nothing a publisher sends can make
//! the wait hold more than the caps: a refused packet ends the wait.
//!
//! A video-only producer that sends `onMetaData` (as the first producer does) therefore gets `Streams` at its
//! sequence header, with no wait; one without metadata waits one second of its own media.
//!
//! **Later changes.** A sequence header whose codec or bytes differ from the current one, or a
//! track that becomes known after `Streams`, emits `Streams` again with every known track (a
//! reconfiguration for the decoder). An identical repeated sequence header is ignored.
//!
//! **Bounds.** The tracks are a fixed array, and a configuration record can only be stored
//! through `TrackConfig::new`, which refuses one over [`MAX_VIDEO_CONFIG`] or
//! [`MAX_AUDIO_CONFIG`] (the track is then treated as one this crate does not carry). So the
//! configurations a connection can make the assembler keep, and copy into each `Streams`, are
//! at most `MAX_VIDEO_CONFIG + MAX_AUDIO_TRACKS * MAX_AUDIO_CONFIG` bytes (96 KiB). A frame
//! with no data is dropped: a packet always costs the publisher at least a byte of payload.
//!
//! **Timestamps.** RTMP timestamps are milliseconds modulo 2^32; one [`MsUnwrapper`] per
//! connection (shared by both tracks, so they stay on one clock) makes them continuous. Video
//! `pts = dts + CompositionTime`. The time base is [`Rational::MILLIS`].

use std::collections::VecDeque;
use std::time::Duration;

use tb_media::{
    AudioHint, CodecId, InputEvent, Packet, Rational, StreamIndex, StreamInfo, VideoHint,
};

use crate::amf0::Amf0Value;
pub use crate::flv::MAX_AUDIO_TRACKS;
use crate::flv::{self, AudioTag, VideoTag};
use crate::types::RtmpTime;
use crate::unwrap::MsUnwrapper;

/// The stream index of the video track.
pub const VIDEO: StreamIndex = StreamIndex(0);
/// The stream index of the default audio track (`audioTrackId` 0).
pub const AUDIO: StreamIndex = StreamIndex(1);

/// The stream index of audio track `id`.
pub fn audio_index(id: u8) -> StreamIndex {
    StreamIndex(1 + u16::from(id))
}

/// Largest video configuration record carried (an `AVCDecoderConfigurationRecord`, `hvcC`,
/// `av1C` or `vpcC`: parameter sets, a few hundred bytes from real encoders).
pub const MAX_VIDEO_CONFIG: usize = 64 << 10;
/// Largest audio configuration record carried (an AudioSpecificConfig or an OpusHead: tens of
/// bytes).
pub const MAX_AUDIO_CONFIG: usize = 4 << 10;

mod slot {
    use super::{MAX_AUDIO_TRACKS, StreamIndex, audio_index};

    /// A track of the connection: the video track, or an audio track the assembler has a slot
    /// for. An audio one is made only by [`Which::audio`], so its id indexes the track array.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) enum Which {
        Video,
        Audio(AudioSlot),
    }

    /// An `audioTrackId` below [`MAX_AUDIO_TRACKS`].
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct AudioSlot(u8);

    impl AudioSlot {
        pub(super) fn get(self) -> usize {
            usize::from(self.0)
        }
    }

    impl Which {
        /// Audio track `id`, if the assembler carries it.
        pub(super) fn audio(id: u8) -> Option<Self> {
            (usize::from(id) < MAX_AUDIO_TRACKS).then_some(Self::Audio(AudioSlot(id)))
        }

        pub(super) fn index(self) -> StreamIndex {
            match self {
                Self::Video => super::VIDEO,
                Self::Audio(s) => audio_index(s.0),
            }
        }
    }
}
use slot::Which;

/// What a held packet counts beyond its payload (its struct and queue slot, rounded up).
pub const PACKET_OVERHEAD: usize = 128;

/// When to stop waiting for a track (see the module documentation).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaConfig {
    /// Media time held packets may span before missing tracks are declared absent.
    pub absent_after_ms: u32,
    /// Wall time after the first media message before missing tracks are declared absent.
    pub absent_after: Duration,
    /// Most bytes held while waiting: payloads plus [`PACKET_OVERHEAD`] per packet, so that a
    /// flood of empty frames is bounded too.
    pub max_pending_bytes: usize,
    /// Most packets held while waiting. Two seconds of video and eight audio tracks are under
    /// two thousand.
    pub max_pending_packets: usize,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            absent_after_ms: 1000,
            absent_after: Duration::from_secs(2),
            max_pending_bytes: 8 << 20,
            max_pending_packets: 4096,
        }
    }
}

/// Counters of what the assembler dropped or ignored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaStats {
    /// Frames of a track whose configuration was not yet known.
    pub dropped_before_config: u64,
    /// Tags that could not be parsed (dropped).
    pub malformed: u64,
    /// Tags of codecs or layouts not carried.
    pub unsupported: u64,
    /// Sequence headers identical to the current one.
    pub repeated_config: u64,
    /// Times `Streams` was emitted.
    pub announcements: u64,
    /// Audio tags of a track whose id is [`MAX_AUDIO_TRACKS`] or more (dropped).
    pub tracks_over_cap: u64,
    /// Configuration records over [`MAX_VIDEO_CONFIG`] or [`MAX_AUDIO_CONFIG`] (refused).
    pub oversized_config: u64,
    /// Frames with no data (dropped).
    pub empty_frames: u64,
    /// Packets dropped because the held packets were at their cap and no track was known to
    /// announce (cannot happen while only packets of known tracks are held; counted, not
    /// trusted).
    pub dropped_over_cap: u64,
}

/// What `onMetaData` said, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Metadata {
    /// `width` and `height`, `framerate`.
    pub video: VideoHint,
    /// `audiosamplerate`, `audiochannels` / `stereo`.
    pub audio: AudioHint,
    /// `videocodecid` present.
    pub names_video: bool,
    /// `audiocodecid` present.
    pub names_audio: bool,
}

impl Metadata {
    /// Read an `onMetaData` object (or ECMA array).
    pub fn from_amf(v: &Amf0Value) -> Self {
        let num = |k: &str| v.get(k).and_then(Amf0Value::as_f64);
        let dim = |k: &str| {
            num(k)
                .filter(|x| x.is_finite() && *x >= 1.0 && *x <= 65_535.0)
                .map(|x| x as u32)
        };
        let channels = num("audiochannels")
            .filter(|x| x.is_finite() && *x >= 1.0 && *x <= 64.0)
            .map(|x| x as u8)
            .or_else(|| match v.get("stereo") {
                Some(Amf0Value::Boolean(true)) => Some(2),
                Some(Amf0Value::Boolean(false)) => Some(1),
                _ => None,
            });
        Self {
            video: VideoHint {
                width: dim("width"),
                height: dim("height"),
                frame_rate: num("framerate").and_then(frame_rate),
            },
            audio: AudioHint {
                sample_rate: num("audiosamplerate")
                    .filter(|x| x.is_finite() && *x >= 1.0 && *x <= 1.0e6)
                    .map(|x| x as u32),
                channels,
            },
            names_video: v.get("videocodecid").is_some(),
            names_audio: v.get("audiocodecid").is_some(),
        }
    }
}

/// A frame rate in frames per second as a rational: integers exactly, the NTSC family
/// (`n * 1000 / 1001`) exactly, anything else to a thousandth.
fn frame_rate(f: f64) -> Option<Rational> {
    if !f.is_finite() || !(0.5..=1000.0).contains(&f) {
        return None;
    }
    let r = f.round();
    if (f - r).abs() < 1e-3 {
        return Rational::new(r as u32, 1).ok();
    }
    let n = (f * 1.001).round();
    if (f - n * 1000.0 / 1001.0).abs() < 1e-3 {
        return Rational::new(n as u32 * 1000, 1001).ok();
    }
    Rational::new((f * 1000.0).round() as u32, 1000).ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackConfig {
    codec: CodecId,
    extradata: Vec<u8>,
    audio: AudioHint,
}

impl TrackConfig {
    /// A configuration, unless its record is larger than a real one can be. The only way to
    /// make one, so no track holds a larger record.
    fn new(codec: CodecId, extradata: Vec<u8>, audio: AudioHint) -> Option<Self> {
        let max = match codec.kind() {
            tb_media::MediaKind::Video => MAX_VIDEO_CONFIG,
            _ => MAX_AUDIO_CONFIG,
        };
        (extradata.len() <= max).then_some(Self {
            codec,
            extradata,
            audio,
        })
    }
}

#[derive(Debug, Clone, Default)]
struct Track {
    config: Option<TrackConfig>,
    unsupported: bool,
}

/// The packets held until `Streams` goes out. It cannot hold more than its caps (bytes, with
/// [`PACKET_OVERHEAD`] per packet, and a count): [`Held::push`] gives the packet back instead,
/// and the caller has to announce or drop it. There is no other way in.
#[derive(Debug, Clone)]
struct Held {
    packets: VecDeque<Packet>,
    bytes: usize,
    max_bytes: usize,
    max_packets: usize,
}

impl Held {
    fn new(max_bytes: usize, max_packets: usize) -> Self {
        Self {
            packets: VecDeque::new(),
            bytes: 0,
            max_bytes,
            max_packets,
        }
    }

    fn cost(p: &Packet) -> usize {
        p.data.len().saturating_add(PACKET_OVERHEAD)
    }

    /// Hold `p`, or give it back when it does not fit.
    fn push(&mut self, p: Packet) -> Result<(), Packet> {
        let bytes = self.bytes.saturating_add(Self::cost(&p));
        if self.packets.len() >= self.max_packets || bytes > self.max_bytes {
            return Err(p);
        }
        self.bytes = bytes;
        self.packets.push_back(p);
        Ok(())
    }

    /// Drop the packets of `stream`; returns how many.
    fn drop_stream(&mut self, stream: StreamIndex) -> usize {
        let before = self.packets.len();
        self.packets.retain(|p| p.stream != stream);
        self.bytes = self.packets.iter().map(Self::cost).sum();
        before - self.packets.len()
    }

    /// Everything held, in order; the store is empty afterwards.
    fn take(&mut self) -> VecDeque<Packet> {
        self.bytes = 0;
        std::mem::take(&mut self.packets)
    }
}

/// Assembles one connection's media into events.
#[derive(Debug, Clone)]
pub struct Assembler {
    config: MediaConfig,
    video: Track,
    /// By `audioTrackId`.
    audio: [Track; MAX_AUDIO_TRACKS],
    meta: Metadata,
    announced: bool,
    gave_up_waiting: bool,
    held: Held,
    first_dts: Option<i64>,
    first_wall: Option<Duration>,
    unwrap: MsUnwrapper,
    stats: MediaStats,
}

impl Assembler {
    /// A fresh assembler.
    pub fn new(config: MediaConfig) -> Self {
        Self {
            config,
            video: Track::default(),
            audio: Default::default(),
            meta: Metadata::default(),
            announced: false,
            gave_up_waiting: false,
            held: Held::new(config.max_pending_bytes, config.max_pending_packets),
            first_dts: None,
            first_wall: None,
            unwrap: MsUnwrapper::new(),
            stats: MediaStats::default(),
        }
    }

    /// Counters.
    pub fn stats(&self) -> MediaStats {
        self.stats
    }

    /// `Streams` has been emitted at least once.
    pub fn announced(&self) -> bool {
        self.announced
    }

    /// `onMetaData` arrived.
    pub fn on_metadata(&mut self, meta: Metadata, now: Duration, out: &mut Vec<InputEvent>) {
        self.meta = meta;
        self.maybe_announce(now, out);
    }

    /// A video message.
    pub fn on_video(
        &mut self,
        now: Duration,
        ts: RtmpTime,
        payload: &[u8],
        out: &mut Vec<InputEvent>,
    ) {
        let dts = self.unwrap.unwrap(ts);
        self.first_wall.get_or_insert(now);
        match flv::parse_video(payload) {
            Err(_) => self.stats.malformed += 1,
            Ok(VideoTag::Unsupported { .. }) => {
                self.stats.unsupported += 1;
                if self.video.config.is_none() {
                    self.video.unsupported = true;
                }
            }
            Ok(VideoTag::Info | VideoTag::SequenceEnd { .. }) => {}
            Ok(VideoTag::SequenceStart { codec, config }) => {
                let c = TrackConfig::new(codec, config, AudioHint::default());
                self.set_config(Which::Video, c, out);
            }
            Ok(VideoTag::Frame { data, .. }) if data.is_empty() => self.stats.empty_frames += 1,
            Ok(VideoTag::Frame {
                codec,
                key,
                cts,
                data,
            }) => {
                if self.video.config.as_ref().map(|c| c.codec) != Some(codec) {
                    self.stats.dropped_before_config += 1;
                } else {
                    let p = Packet {
                        stream: VIDEO,
                        pts: Some(dts.saturating_add(i64::from(cts))),
                        dts: Some(dts),
                        duration: None,
                        keyframe: key,
                        data,
                    };
                    self.push(p, dts, out);
                }
            }
        }
        self.maybe_announce(now, out);
    }

    /// An audio message.
    pub fn on_audio(
        &mut self,
        now: Duration,
        ts: RtmpTime,
        payload: &[u8],
        out: &mut Vec<InputEvent>,
    ) {
        let dts = self.unwrap.unwrap(ts);
        self.first_wall.get_or_insert(now);
        match flv::parse_audio_tracks(payload) {
            Err(_) => self.stats.malformed += 1,
            Ok(tracks) => {
                for (id, tag) in tracks {
                    self.on_audio_tag(id, dts, tag, out);
                }
            }
        }
        self.maybe_announce(now, out);
    }

    fn on_audio_tag(&mut self, id: u8, dts: i64, tag: AudioTag, out: &mut Vec<InputEvent>) {
        let Some(which) = Which::audio(id) else {
            // More tracks than a program can take.
            self.stats.tracks_over_cap += 1;
            return;
        };
        let index = which.index();
        match tag {
            AudioTag::Unsupported { .. } => {
                self.stats.unsupported += 1;
                let track = self.track(which);
                if track.config.is_none() {
                    track.unsupported = true;
                }
            }
            AudioTag::Info => {}
            AudioTag::SequenceStart { codec, config } => {
                let (rate, ch) = match codec {
                    CodecId::Aac => flv::audio_specific_config(&config),
                    CodecId::Opus => flv::opus_head(&config),
                    _ => None,
                }
                .unwrap_or_default();
                let hint = AudioHint {
                    sample_rate: (rate > 0).then_some(rate),
                    channels: (ch > 0).then_some(ch),
                };
                let c = TrackConfig::new(codec, config, hint);
                self.set_config(which, c, out);
            }
            AudioTag::Frame { data, .. } if data.is_empty() => self.stats.empty_frames += 1,
            AudioTag::Frame {
                codec,
                header,
                data,
            } => {
                let needs_config = matches!(codec, CodecId::Aac | CodecId::Opus);
                let current = self.track(which).config.as_ref().map(|c| c.codec);
                if current != Some(codec) && !needs_config {
                    // Codecs with no sequence header are configured by their first frame.
                    let hint = if header.rate > 0 {
                        AudioHint {
                            sample_rate: Some(header.rate),
                            channels: Some(header.channels),
                        }
                    } else {
                        AudioHint::default()
                    };
                    let c = TrackConfig::new(codec, Vec::new(), hint);
                    self.set_config(which, c, out);
                }
                if self.track(which).config.as_ref().map(|c| c.codec) != Some(codec) {
                    self.stats.dropped_before_config += 1;
                } else {
                    let p = Packet {
                        stream: index,
                        pts: Some(dts),
                        dts: Some(dts),
                        duration: None,
                        keyframe: true,
                        data,
                    };
                    self.push(p, dts, out);
                }
            }
        }
    }

    /// Time passes (wall-clock wait for a missing track).
    pub fn on_tick(&mut self, now: Duration, out: &mut Vec<InputEvent>) {
        self.maybe_announce(now, out);
    }

    /// The session is ending: announce whatever is known and release held packets, so that
    /// nothing received is lost before `End`.
    pub fn finish(&mut self, out: &mut Vec<InputEvent>) {
        if !self.announced && self.any_known() {
            self.announce(out);
        }
    }

    /// Some track's configuration is known, so there is something to announce.
    fn any_known(&self) -> bool {
        self.video.config.is_some() || self.audio.iter().any(|t| t.config.is_some())
    }

    fn track(&mut self, which: Which) -> &mut Track {
        match which {
            Which::Video => &mut self.video,
            Which::Audio(slot) => &mut self.audio[slot.get()],
        }
    }

    /// A track's configuration arrived: `None` when its record was refused as too large.
    fn set_config(&mut self, which: Which, c: Option<TrackConfig>, out: &mut Vec<InputEvent>) {
        let Some(c) = c else {
            // Like a codec that is not carried: the track is not waited for.
            let t = self.track(which);
            if t.config.is_none() {
                t.unsupported = true;
            }
            self.stats.oversized_config += 1;
            return;
        };
        let t = self.track(which);
        if t.config.as_ref() == Some(&c) {
            self.stats.repeated_config += 1;
            return;
        }
        let had = t.config.replace(c).is_some();
        t.unsupported = false;
        if self.announced {
            self.announce(out);
        } else if had {
            // Held packets of the old configuration would be misdescribed: drop them.
            self.stats.dropped_before_config += self.held.drop_stream(which.index()) as u64;
        }
    }

    fn push(&mut self, p: Packet, dts: i64, out: &mut Vec<InputEvent>) {
        if self.announced {
            out.push(InputEvent::Packet(p));
            return;
        }
        let first = *self.first_dts.get_or_insert(dts);
        if dts.saturating_sub(first) >= i64::from(self.config.absent_after_ms) {
            self.gave_up_waiting = true;
        }
        let Err(p) = self.held.push(p) else { return };
        // The store is full: the wait is over. A held packet's track is known, so there is
        // something to announce, and the packet that did not fit follows the held ones.
        self.gave_up_waiting = true;
        if self.any_known() {
            self.announce(out);
            out.push(InputEvent::Packet(p));
        } else {
            self.stats.dropped_over_cap += 1;
        }
    }

    fn absent(&self, t: &Track, named_other: bool, named_self: bool) -> bool {
        t.unsupported || self.gave_up_waiting || (named_other && !named_self)
    }

    fn maybe_announce(&mut self, now: Duration, out: &mut Vec<InputEvent>) {
        if self.announced {
            return;
        }
        if let Some(t0) = self.first_wall
            && now.saturating_sub(t0) >= self.config.absent_after
        {
            self.gave_up_waiting = true;
        }
        if !self.any_known() {
            // Nothing to announce, and nothing is held either (only packets of known tracks
            // are).
            return;
        }
        let (nv, na) = (self.meta.names_video, self.meta.names_audio);
        let v = &self.video;
        let v_ok = v.config.is_some() || self.absent(v, na, nv);
        // Track 0 is the default audio track: the one waited for.
        let a = &self.audio[0];
        let a_ok = a.config.is_some() || self.absent(a, nv, na);
        // Once the wait is over, whatever is known is announced, whichever tracks those are.
        if self.gave_up_waiting || (v_ok && a_ok) {
            self.announce(out);
        }
    }

    fn announce(&mut self, out: &mut Vec<InputEvent>) {
        let mut streams = Vec::new();
        if let Some(c) = &self.video.config {
            streams.push(StreamInfo {
                index: VIDEO,
                codec: c.codec,
                time_base: Rational::MILLIS,
                extradata: c.extradata.clone(),
                video: self.meta.video,
                audio: AudioHint::default(),
                language: None,
            });
        }
        for (id, t) in (0u8..).zip(&self.audio) {
            let Some(c) = &t.config else { continue };
            // onMetaData's audio fields describe the default track (Enhanced RTMP v2).
            let audio = if id == 0 {
                AudioHint {
                    sample_rate: c.audio.sample_rate.or(self.meta.audio.sample_rate),
                    channels: c.audio.channels.or(self.meta.audio.channels),
                }
            } else {
                c.audio
            };
            streams.push(StreamInfo {
                index: audio_index(id),
                codec: c.codec,
                time_base: Rational::MILLIS,
                extradata: c.extradata.clone(),
                video: VideoHint::default(),
                audio,
                language: None,
            });
        }
        out.push(InputEvent::Streams(streams));
        self.stats.announcements += 1;
        self.announced = true;
        out.extend(self.held.take().into_iter().map(InputEvent::Packet));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AVC_SEQ: &[u8] = &[0x17, 0, 0, 0, 0, 1, 0x64, 0, 0x1F];
    const AAC_SEQ: &[u8] = &[0xAF, 0, 0x12, 0x10];

    fn key(cts: u8) -> Vec<u8> {
        vec![0x17, 1, 0, 0, cts, 0, 0, 0, 1, 0x65]
    }

    fn streams(ev: &[InputEvent]) -> Vec<Vec<CodecId>> {
        ev.iter()
            .filter_map(|e| match e {
                InputEvent::Streams(s) => Some(s.iter().map(|s| s.codec).collect()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn video_only_with_metadata_is_immediate() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let meta = Amf0Value::EcmaArray(vec![
            ("width".into(), Amf0Value::Number(1920.0)),
            ("height".into(), Amf0Value::Number(1080.0)),
            ("framerate".into(), Amf0Value::Number(29.97)),
            ("videocodecid".into(), Amf0Value::Number(7.0)),
        ]);
        let t = Duration::ZERO;
        a.on_metadata(Metadata::from_amf(&meta), t, &mut ev);
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::H264]]);
        let InputEvent::Streams(s) = &ev[0] else {
            panic!()
        };
        assert_eq!(s[0].video.width, Some(1920));
        assert_eq!(
            s[0].video.frame_rate,
            Some(Rational::new(30000, 1001).unwrap())
        );
        assert_eq!(s[0].extradata, &AVC_SEQ[5..]);
        a.on_video(t, RtmpTime(0), &key(66), &mut ev);
        let InputEvent::Packet(p) = &ev[1] else {
            panic!()
        };
        assert_eq!((p.dts, p.pts, p.keyframe), (Some(0), Some(66), true));
    }

    /// An Enhanced RTMP v2 audio Multitrack message (ManyTracks, one FourCC): `tracks` are
    /// `(id, body)`.
    fn multitrack(packet_type: u8, fourcc: &[u8; 4], tracks: &[(u8, &[u8])]) -> Vec<u8> {
        let mut m = vec![0x95, (1 << 4) | packet_type];
        m.extend_from_slice(fourcc);
        for (id, body) in tracks {
            m.push(*id);
            let n = body.len() as u32;
            m.extend_from_slice(&[(n >> 16) as u8, (n >> 8) as u8, n as u8]);
            m.extend_from_slice(body);
        }
        m
    }

    /// Two AAC tracks in one stream of messages: the default one is waited for, both are
    /// announced (track 1 as stream 2), and each frame lands on its own stream.
    #[test]
    fn multitrack_audio_becomes_one_stream_per_track() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        let asc: &[u8] = &[0x12, 0x10];
        a.on_audio(
            t,
            RtmpTime(0),
            &multitrack(0, b"mp4a", &[(0, asc), (1, asc)]),
            &mut ev,
        );
        assert_eq!(
            streams(&ev),
            [vec![CodecId::H264, CodecId::Aac, CodecId::Aac]]
        );
        let InputEvent::Streams(s) = &ev[0] else {
            panic!()
        };
        assert_eq!(
            s.iter().map(|s| s.index).collect::<Vec<_>>(),
            [VIDEO, AUDIO, audio_index(1)]
        );
        ev.clear();
        a.on_audio(
            t,
            RtmpTime(21),
            &multitrack(1, b"mp4a", &[(0, &[1, 2]), (1, &[3, 4, 5])]),
            &mut ev,
        );
        let got: Vec<(StreamIndex, Vec<u8>)> = ev
            .iter()
            .filter_map(|e| match e {
                InputEvent::Packet(p) => Some((p.stream, p.data.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(got, [(AUDIO, vec![1, 2]), (audio_index(1), vec![3, 4, 5])]);
        // A truncated track is malformed, not a crash.
        let mut bad = multitrack(1, b"mp4a", &[(0, &[1, 2, 3])]);
        bad.truncate(bad.len() - 1);
        a.on_audio(t, RtmpTime(42), &bad, &mut ev);
        assert_eq!(a.stats().malformed, 1);
    }

    fn packet(stream: StreamIndex, size: usize) -> Packet {
        Packet {
            stream,
            pts: None,
            dts: None,
            duration: None,
            keyframe: true,
            data: vec![0; size],
        }
    }

    /// The store refuses what does not fit, by bytes (with the overhead) and by count, and
    /// holds exactly what it accepted.
    #[test]
    fn held_store_refuses_over_its_caps() {
        let mut h = Held::new(3 * (100 + PACKET_OVERHEAD), 1000);
        for _ in 0..3 {
            assert!(h.push(packet(AUDIO, 100)).is_ok());
        }
        assert!(h.push(packet(AUDIO, 0)).is_err(), "even an empty packet");
        assert_eq!((h.packets.len(), h.bytes), (3, 3 * (100 + PACKET_OVERHEAD)));
        assert_eq!(h.drop_stream(AUDIO), 3);
        assert_eq!(h.bytes, 0);
        let mut h = Held::new(usize::MAX, 2);
        assert!(h.push(packet(VIDEO, 1)).is_ok());
        assert!(h.push(packet(VIDEO, 1)).is_ok());
        assert!(h.push(packet(VIDEO, 1)).is_err());
        assert_eq!(h.take().len(), 2);
        assert!(h.push(packet(VIDEO, 1)).is_ok());
    }

    /// The audit's input: Enhanced RTMP multitrack audio on track 1 only, with video and audio
    /// track 0 never configured. It used to be held without limit (40 MB against the 8 MiB
    /// cap); now the wait ends like any other and the track is announced.
    #[test]
    fn audio_on_track_1_only_is_announced_not_held_forever() {
        let frame = multitrack(1, b".mp3", &[(1, &[0u8; 1000])]);
        // By media time: the second frame is a second after the first.
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let mut most = 0;
        for i in 0..40_000u32 {
            a.on_audio(Duration::ZERO, RtmpTime(i * 1000), &frame, &mut ev);
            most = most.max(a.held.bytes);
        }
        assert!(a.announced());
        assert_eq!(streams(&ev), [vec![CodecId::MpegAudio]]);
        assert_eq!(ev.len(), 40_001, "every frame was passed on");
        assert!(most <= 2 * (1000 + PACKET_OVERHEAD), "held {most} bytes");
        // By wall time.
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        a.on_audio(Duration::ZERO, RtmpTime(0), &frame, &mut ev);
        assert!(ev.is_empty());
        a.on_tick(Duration::from_secs(2), &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::MpegAudio]]);
        assert_eq!(ev.len(), 2);
        // By the caps alone: time stands still (neither timeout can fire), and the store is
        // never over its cap. The frame that does not fit ends the wait.
        let config = MediaConfig::default();
        let mut a = Assembler::new(config);
        let mut ev = Vec::new();
        let mut most = (0, 0);
        for _ in 0..40_000u32 {
            a.on_audio(Duration::ZERO, RtmpTime(0), &frame, &mut ev);
            most = (most.0.max(a.held.bytes), most.1.max(a.held.packets.len()));
        }
        assert!(most.0 <= config.max_pending_bytes && most.1 <= config.max_pending_packets);
        assert_eq!(
            most.1, config.max_pending_packets,
            "the count cap was the one reached"
        );
        assert!(a.announced());
        assert_eq!(ev.len(), 40_001);
        assert_eq!((a.held.bytes, a.held.packets.len()), (0, 0));
        // The byte cap, with a count cap out of reach.
        let config = MediaConfig {
            max_pending_packets: usize::MAX,
            ..MediaConfig::default()
        };
        let mut a = Assembler::new(config);
        let mut ev = Vec::new();
        let mut most = 0;
        for _ in 0..40_000u32 {
            a.on_audio(Duration::ZERO, RtmpTime(0), &frame, &mut ev);
            most = most.max(a.held.bytes);
        }
        assert!(most <= config.max_pending_bytes && most > config.max_pending_bytes - 2000);
        assert_eq!(ev.len(), 40_001);
    }

    /// The audit's amplification input: a megabyte of four-byte empty tracks used to become
    /// 250,000 tags a message. A message holds at most `MAX_AUDIO_TRACKS` tracks now.
    #[test]
    fn a_message_of_tiny_tracks_is_malformed_not_amplified() {
        let mut m = vec![0x95, 0x11];
        m.extend_from_slice(b".mp3");
        for _ in 0..250_000 {
            m.extend_from_slice(&[0, 0, 0, 0]); // track 0, size 0
        }
        assert!(flv::parse_audio_tracks(&m).is_err());
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        a.on_audio(Duration::ZERO, RtmpTime(0), &m, &mut ev);
        a.on_audio(Duration::from_secs(10), RtmpTime(5000), &m, &mut ev);
        assert!(ev.is_empty(), "{} events", ev.len());
        assert_eq!(a.stats().malformed, 2);
        // The most a message can hold: every track with a frame, and one event each.
        let body = [0xFFu8, 0xFB];
        let tracks: Vec<(u8, &[u8])> = (0..MAX_AUDIO_TRACKS as u8)
            .map(|i| (i, &body[..]))
            .collect();
        let full = multitrack(1, b".mp3", &tracks);
        assert_eq!(
            flv::parse_audio_tracks(&full).map(|t| t.len()),
            Ok(MAX_AUDIO_TRACKS)
        );
        let mut over = tracks.clone();
        over.push((0, &body[..]));
        assert!(flv::parse_audio_tracks(&multitrack(1, b".mp3", &over)).is_err());
        // Empty frames cost nothing to send and make no packets (and do not configure MP3).
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let empty: Vec<(u8, &[u8])> = (0..MAX_AUDIO_TRACKS as u8).map(|i| (i, &[][..])).collect();
        a.on_audio(
            Duration::ZERO,
            RtmpTime(0),
            &multitrack(1, b".mp3", &empty),
            &mut ev,
        );
        a.on_audio(Duration::from_secs(10), RtmpTime(5000), &[0x2F], &mut ev);
        assert!(ev.is_empty() && !a.any_known());
        assert_eq!(a.stats().empty_frames, MAX_AUDIO_TRACKS as u64 + 1);
    }

    /// The audit's configuration input: 256 audio tracks, each with a large configuration, all
    /// copied into every `Streams`. Tracks at or over the cap have no slot, a record over its
    /// cap is refused, and what `Streams` carries is bounded by the two.
    #[test]
    fn tracks_and_configuration_records_are_capped() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        let big = vec![0x12u8; 100_000];
        for id in 0..=255u8 {
            a.on_audio(
                t,
                RtmpTime(0),
                &multitrack(0, b"mp4a", &[(id, &big)]),
                &mut ev,
            );
        }
        let mut video = vec![0x17, 0, 0, 0, 0];
        video.extend_from_slice(&big);
        a.on_video(t, RtmpTime(0), &video, &mut ev);
        assert!(ev.is_empty() && !a.any_known());
        assert_eq!(a.stats().oversized_config, MAX_AUDIO_TRACKS as u64 + 1);
        assert_eq!(a.stats().tracks_over_cap, 256 - MAX_AUDIO_TRACKS as u64);
        // Records at their caps are carried, on the tracks that exist.
        let audio = vec![0x12u8; MAX_AUDIO_CONFIG];
        for id in 0..=255u8 {
            a.on_audio(
                t,
                RtmpTime(0),
                &multitrack(0, b"mp4a", &[(id, &audio)]),
                &mut ev,
            );
        }
        video.truncate(5 + MAX_VIDEO_CONFIG);
        a.on_video(t, RtmpTime(0), &video, &mut ev);
        let Some(InputEvent::Streams(s)) = ev.last() else {
            panic!("no Streams")
        };
        assert_eq!(s.len(), 1 + MAX_AUDIO_TRACKS);
        let carried: usize = s.iter().map(|s| s.extradata.len()).sum();
        assert_eq!(
            carried,
            MAX_VIDEO_CONFIG + MAX_AUDIO_TRACKS * MAX_AUDIO_CONFIG
        );
        // A frame of a track with no slot is dropped, whatever its codec.
        ev.clear();
        a.on_audio(
            t,
            RtmpTime(0),
            &multitrack(1, b".mp3", &[(200, &[1, 2, 3])]),
            &mut ev,
        );
        assert!(ev.is_empty());
    }

    #[test]
    fn audio_and_video_wait_for_both() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        a.on_video(t, RtmpTime(0), &key(0), &mut ev);
        assert!(ev.is_empty());
        a.on_audio(t, RtmpTime(0), AAC_SEQ, &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::H264, CodecId::Aac]]);
        let InputEvent::Streams(s) = &ev[0] else {
            panic!()
        };
        assert_eq!(s[1].audio.sample_rate, Some(44100));
        assert_eq!(ev.len(), 2, "the held key frame follows");
    }

    #[test]
    fn missing_audio_times_out_by_media_time_and_wall_time() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        for i in 0..30u32 {
            a.on_video(t, RtmpTime(i * 33), &key(0), &mut ev);
        }
        assert!(ev.is_empty());
        a.on_video(t, RtmpTime(1000), &key(0), &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::H264]]);
        assert_eq!(ev.len(), 32);
        // A late audio track reconfigures.
        a.on_audio(t, RtmpTime(1000), AAC_SEQ, &mut ev);
        assert_eq!(
            streams(&ev),
            [vec![CodecId::H264], vec![CodecId::H264, CodecId::Aac]]
        );

        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        a.on_video(Duration::from_millis(10), RtmpTime(0), AVC_SEQ, &mut ev);
        a.on_tick(Duration::from_millis(2000), &mut ev);
        assert!(ev.is_empty());
        a.on_tick(Duration::from_millis(2010), &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::H264]]);
    }

    #[test]
    fn changed_sequence_header_reannounces_and_repeats_do_not() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        let meta = Amf0Value::object([("videocodecid", Amf0Value::Number(7.0))]);
        a.on_metadata(Metadata::from_amf(&meta), t, &mut ev);
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        a.on_video(t, RtmpTime(0), AVC_SEQ, &mut ev);
        assert_eq!(streams(&ev).len(), 1);
        let mut other = AVC_SEQ.to_vec();
        other.push(9);
        a.on_video(t, RtmpTime(0), &other, &mut ev);
        assert_eq!(streams(&ev).len(), 2);
        assert_eq!(a.stats().repeated_config, 1);
    }

    #[test]
    fn frames_before_config_are_dropped_and_mp3_configures_itself() {
        let mut a = Assembler::new(MediaConfig::default());
        let mut ev = Vec::new();
        let t = Duration::ZERO;
        a.on_audio(t, RtmpTime(0), &[0xAF, 1, 1, 2], &mut ev);
        assert_eq!(a.stats().dropped_before_config, 1);
        let meta = Amf0Value::object([("audiocodecid", Amf0Value::Number(2.0))]);
        a.on_metadata(Metadata::from_amf(&meta), t, &mut ev);
        a.on_audio(t, RtmpTime(0), &[0x2F, 0xFF, 0xFB], &mut ev);
        assert_eq!(streams(&ev), [vec![CodecId::MpegAudio]]);
        let InputEvent::Streams(s) = &ev[0] else {
            panic!()
        };
        assert_eq!(s[0].index, AUDIO);
        assert_eq!(s[0].audio.channels, Some(2));
    }

    #[test]
    fn frame_rates() {
        assert_eq!(frame_rate(30.0), Rational::new(30, 1).ok());
        assert_eq!(frame_rate(59.94), Rational::new(60000, 1001).ok());
        assert_eq!(frame_rate(23.976), Rational::new(24000, 1001).ok());
        assert_eq!(frame_rate(12.5), Rational::new(25, 2).ok());
        assert_eq!(frame_rate(f64::NAN), None);
    }
}
