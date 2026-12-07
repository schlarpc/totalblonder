//! A program's captions from a text subtitle track of its live input (`captions.from =
//! "input_subtitles"`, GUIDE "Captions").
//!
//! The input's decoder thread sees every packet as it arrives (`live::run_decoder`). For a
//! program that captions one of the input's text subtitle tracks ([`crate::config::SubtitlePick`]),
//! it picks the track when the input announces its streams, reads each packet of it as a cue
//! (`tb_subtitles::TextStream`: SubRip, WebVTT or ASS by the stream's extradata), puts the cue
//! on the input's own clock (the run and its milliseconds, `continuity::Continuity::media`, as
//! a subtitle file's cues are) and leaves it in the program's [`CueInbox`]. The program's
//! captioner (`video::Subtitles`) takes the cues from there before each picture. Text needs
//! no decoder: the packets never go to the sandboxed worker.
//!
//! The cues come well before their pictures are shown: the input's pictures are shown about
//! a second after they arrive (`live::HOLD` and the mapper's delay), and a cue arrives with
//! the packets of its start.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use tb_media::{CodecId, Packet, StreamIndex, StreamInfo};
use tb_subtitles::{Cue, TextStream};

use crate::config::SubtitlePick;

/// The most cues an inbox holds (a captioner that does not take them loses the oldest).
const INBOX_MAX: usize = 4096;

#[derive(Debug, Default)]
struct Inbox {
    /// The track the program captions, set by its captioner (none: the program takes no
    /// track now).
    want: Option<SubtitlePick>,
    /// Counts the changes of `want`.
    generation: u64,
    /// Cues and the input's run they are of, in arrival order.
    cues: VecDeque<(u32, Cue)>,
    /// Cues dropped because the inbox was full.
    dropped: u64,
    /// The input's text subtitle tracks, by language, as it last announced its streams (none:
    /// not yet announced).
    tracks: Option<Vec<Option<[u8; 3]>>>,
}

/// Where the input's decoder thread leaves a program's cues (see the module documentation).
#[derive(Debug, Clone, Default)]
pub struct CueInbox(Arc<Mutex<Inbox>>);

impl CueInbox {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inbox> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The program captions this track from now on (`None`: no track); the wish's
    /// generation, which [`CueInbox::release`] takes.
    pub fn want(&self, pick: Option<SubtitlePick>) -> u64 {
        let mut g = self.lock();
        g.want = pick;
        g.generation += 1;
        g.cues.clear();
        g.generation
    }

    /// The wish of generation `generation` is over (its captioner is gone), unless a later
    /// one replaced it.
    pub fn release(&self, generation: u64) {
        let mut g = self.lock();
        if g.generation == generation {
            g.want = None;
            g.generation += 1;
            g.cues.clear();
        }
    }

    /// The track wanted and the generation of that wish.
    pub(crate) fn wanted(&self) -> (Option<SubtitlePick>, u64) {
        let g = self.lock();
        (g.want, g.generation)
    }

    pub(crate) fn push(&self, generation: u64, run: u32, cue: Cue) {
        let mut g = self.lock();
        if g.generation != generation {
            return;
        }
        if g.cues.len() >= INBOX_MAX {
            g.cues.pop_front();
            g.dropped += 1;
        }
        g.cues.push_back((run, cue));
    }

    /// The cues that arrived since the last call.
    pub fn take(&self) -> Vec<(u32, Cue)> {
        self.lock().cues.drain(..).collect()
    }

    /// The live input's text subtitle tracks (their languages, in order) as it last
    /// announced its streams; none before it has (`crate::captions`: whether `auto` has a
    /// track to translate).
    pub fn tracks(&self) -> Option<Vec<Option<[u8; 3]>>> {
        self.lock().tracks.clone()
    }

    pub(crate) fn set_tracks(&self, tracks: Vec<Option<[u8; 3]>>) {
        self.lock().tracks = Some(tracks);
    }
}

/// The decoder thread's side of one program's track: which stream it is, read how.
#[derive(Debug, Default)]
pub struct TrackFeed {
    /// The inbox's generation the choice was made for, and the choice.
    chosen: Option<(u64, Option<StreamIndex>)>,
    /// Readers of the input's text streams.
    readers: HashMap<StreamIndex, TextStream>,
    /// Packets that came before the run they belong to was known.
    waiting: Vec<Packet>,
    /// Packets that were not cues, logged once a session.
    bad_logged: bool,
}

impl TrackFeed {
    /// The input announced `streams`: the track is chosen again at its next packet, and the
    /// program's inbox (if any) knows its text tracks.
    pub fn streams(&mut self, streams: &[StreamInfo], inbox: Option<&CueInbox>) {
        if let Some(i) = inbox {
            i.set_tracks(
                streams
                    .iter()
                    .filter(|s| s.codec == CodecId::Text)
                    .map(|s| s.language)
                    .collect(),
            );
        }
        self.chosen = None;
        self.waiting.clear();
        self.bad_logged = false;
        self.readers = streams
            .iter()
            .filter(|s| s.codec == CodecId::Text)
            .map(|s| (s.index, TextStream::new(&s.extradata, s.time_base)))
            .collect();
    }

    /// The stream to caption for the inbox's wish, chosen (and logged) when the wish or the
    /// streams changed.
    fn choose(
        &mut self,
        inbox: &CueInbox,
        streams: &[StreamInfo],
        (input, service): (&str, &str),
    ) -> (Option<StreamIndex>, u64) {
        let (want, generation) = inbox.wanted();
        if let Some((g, s)) = self.chosen
            && g == generation
        {
            return (s, generation);
        }
        let texts: Vec<&StreamInfo> = streams
            .iter()
            .filter(|s| s.codec == CodecId::Text)
            .collect();
        let chosen = want.and_then(|w| {
            let langs: Vec<Option<[u8; 3]>> = texts.iter().map(|s| s.language).collect();
            let lang = |l: Option<[u8; 3]>| {
                l.map_or_else(
                    || "und".to_owned(),
                    |l| String::from_utf8_lossy(&l).into_owned(),
                )
            };
            match w.choose(&langs) {
                None => {
                    tracing::warn!(
                        input,
                        service,
                        "subtitles: the input has no text subtitle track, the program has no \
                         captions (bitmap subtitles, PGS, VobSub and DVB, are not read)"
                    );
                    None
                }
                Some((k, fell_back)) => {
                    let s = texts[k];
                    let format = self
                        .readers
                        .get(&s.index)
                        .map_or("?", |r| r.format().name());
                    if fell_back {
                        tracing::warn!(
                            input,
                            service,
                            wanted = lang(Some(w.language)),
                            input_track = w.input_track,
                            "subtitles: no text subtitle track of that {}, the first is taken: \
                             stream {} ({format}, {})",
                            if w.input_track.is_some() {
                                "number"
                            } else {
                                "language"
                            },
                            s.index.0,
                            lang(s.language)
                        );
                    } else {
                        tracing::info!(
                            input,
                            service,
                            "subtitles: captions from text subtitle track {} of {}, stream {} \
                             ({format}, {})",
                            k + 1,
                            texts.len(),
                            s.index.0,
                            lang(s.language)
                        );
                    }
                    Some(s.index)
                }
            }
        });
        self.chosen = Some((generation, chosen));
        (chosen, generation)
    }

    /// A packet of the input as it arrived, stamped on the input's clock (`cont`, after its
    /// `stamp`): a cue for the inbox when it is of the chosen track.
    pub fn packet(
        &mut self,
        p: &Packet,
        inbox: &CueInbox,
        streams: &[StreamInfo],
        cont: &crate::continuity::Continuity,
        names: (&str, &str),
    ) {
        if self.readers.is_empty() {
            // (a program attached to an input that had announced its streams already)
            self.streams(streams, Some(inbox));
        }
        if !self.readers.contains_key(&p.stream) {
            return;
        }
        let (chosen, generation) = self.choose(inbox, streams, names);
        if chosen != Some(p.stream) {
            return;
        }
        if cont.run_due() {
            // (the run this cue is of starts with a picture that has not come yet)
            if self.waiting.len() < 64 {
                self.waiting.push(p.clone());
            }
            return;
        }
        for q in std::mem::take(&mut self.waiting)
            .into_iter()
            .chain(std::iter::once(p.clone()))
        {
            self.cue(&q, inbox, generation, cont, names);
        }
    }

    fn cue(
        &mut self,
        p: &Packet,
        inbox: &CueInbox,
        generation: u64,
        cont: &crate::continuity::Continuity,
        (input, service): (&str, &str),
    ) {
        let Some(r) = self.readers.get(&p.stream) else {
            return;
        };
        let c = match r.cue(p) {
            Ok(c) => c,
            Err(e) => {
                if !self.bad_logged {
                    self.bad_logged = true;
                    tracing::warn!(input, service, "subtitles: {e} (said once a session)");
                }
                return;
            }
        };
        // the cue's times on the input's own clock: the run, and ms from its first picture
        let ticks = |t: tb_subtitles::Millis| t.0.saturating_mul(27_000);
        let (Some((run, start)), Some((_, end))) =
            (cont.media(ticks(c.start)), cont.media(ticks(c.end)))
        else {
            return;
        };
        if end <= start || c.lines.iter().all(tb_subtitles::Line::is_blank) {
            return;
        }
        inbox.push(
            generation,
            run,
            Cue {
                start: tb_subtitles::Millis(start),
                end: tb_subtitles::Millis(end),
                ..c
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;
    use tb_media::{Rational, VideoHint};

    fn info(index: u16, codec: CodecId, lang: Option<&[u8; 3]>, extra: &[u8]) -> StreamInfo {
        StreamInfo {
            index: StreamIndex(index),
            codec,
            time_base: Rational::MILLIS,
            extradata: extra.to_vec(),
            video: VideoHint::default(),
            audio: Default::default(),
            language: lang.copied(),
        }
    }

    fn pkt(stream: u16, pts: i64, dur: Option<i64>, data: &str) -> Packet {
        Packet {
            stream: StreamIndex(stream),
            pts: Some(pts),
            dts: None,
            duration: dur,
            keyframe: true,
            data: data.as_bytes().to_vec(),
        }
    }

    #[test]
    fn picks_by_language_or_number_and_times_cues_by_the_run() {
        let streams = vec![
            info(0, CodecId::H264, None, b""),
            info(1, CodecId::Text, Some(b"eng"), b""),
            info(2, CodecId::Text, Some(b"spa"), b"[Script Info]\n"),
        ];
        let inbox = CueInbox::default();
        inbox.want(Some(SubtitlePick {
            language: *b"spa",
            input_track: None,
        }));
        let mut feed = TrackFeed::default();
        feed.streams(&streams, Some(&inbox));
        let mut cont = crate::continuity::Continuity::new();
        cont.announced();
        // (each packet arrives at its time: the input's clock runs with the wall clock)
        let t0 = Instant::now();
        let arrival = |p: &Packet| t0 + std::time::Duration::from_millis(p.pts.unwrap_or(0) as u64);
        let names = ("in", "svc");
        // a cue before the run's first picture waits for it
        let mut q = pkt(2, 10_500, Some(1000), "0,0,Default,,0,0,0,,Hola");
        cont.follow(&mut q, Rational::MILLIS);
        feed.packet(&q, &inbox, &streams, &cont, names);
        assert!(inbox.take().is_empty());
        // the English track is not the one
        let mut e = pkt(1, 10_600, Some(1000), "Hello");
        cont.follow(&mut e, Rational::MILLIS);
        feed.packet(&e, &inbox, &streams, &cont, names);
        // the first picture at 10 s starts run 1
        let mut v = pkt(0, 10_000, None, "");
        let at = arrival(&v);
        cont.stamp(&mut v, Rational::MILLIS, true, true, at);
        let mut q = pkt(2, 12_000, Some(500), "0,0,Default,,0,0,0,,{\\i1}otra");
        cont.follow(&mut q, Rational::MILLIS);
        feed.packet(&q, &inbox, &streams, &cont, names);
        let got = inbox.take();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, 1);
        assert_eq!((got[0].1.start.0, got[0].1.end.0), (500, 1500));
        assert_eq!(got[0].1.text(), "Hola");
        assert_eq!((got[1].1.start.0, got[1].1.end.0), (2000, 2500));
        // by number: the first text track; a new wish drops what was waiting
        inbox.want(Some(SubtitlePick {
            language: *b"spa",
            input_track: Some(1),
        }));
        let mut e = pkt(1, 13_000, Some(1000), "<u>Hello</u>");
        cont.follow(&mut e, Rational::MILLIS);
        feed.packet(&e, &inbox, &streams, &cont, names);
        let got = inbox.take();
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].1.text(), "Hello");
        // a packet without a duration is no cue; no wish, no cues
        let mut e = pkt(1, 14_000, None, "x");
        cont.follow(&mut e, Rational::MILLIS);
        feed.packet(&e, &inbox, &streams, &cont, names);
        inbox.want(None);
        let mut e = pkt(1, 15_000, Some(10), "y");
        cont.follow(&mut e, Rational::MILLIS);
        feed.packet(&e, &inbox, &streams, &cont, names);
        assert!(inbox.take().is_empty());
    }

    #[test]
    fn choosing() {
        let p = SubtitlePick {
            language: *b"fra",
            input_track: None,
        };
        let t = [Some(*b"eng"), None, Some(*b"fra")];
        assert_eq!(p.choose(&t), Some((2, false)));
        assert_eq!(p.choose(&t[..2]), Some((0, true)));
        assert_eq!(p.choose(&[]), None);
        let n = SubtitlePick {
            input_track: Some(2),
            ..p
        };
        assert_eq!(n.choose(&t), Some((1, false)));
        let n = SubtitlePick {
            input_track: Some(9),
            ..p
        };
        assert_eq!(n.choose(&t), Some((0, true)));
    }
}
