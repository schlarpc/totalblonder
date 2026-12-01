//! Which of a live input's audio streams feeds which of a program's audio tracks (SPEC §8.3,
//! second audio). An input may carry several audio streams (an MPEG-TS input with an English
//! and a Spanish PID, say); each track takes one, chosen in this order:
//!
//! 1. `input_track = N` in the track's configuration: the input's N-th audio stream (1-based,
//!    in the order the input announces them).
//! 2. The first stream not yet taken whose language is the track's.
//! 3. The main track (the first) still without one: the first stream not yet taken, else the
//!    first stream (shared: the main audio is never silent while the input has audio).
//! 4. Any other track still without one: the first stream not yet taken that has no language
//!    (or `und`), so two unlabeled streams fill the main and second tracks in order.
//! 5. A track still without one carries the main track's stream, as a station without a second
//!    language does; its own downmix makes the layout fit.
//!
//! A stream can feed several tracks (rules 1 and 5). Streams no track takes are not decoded.

use tb_media::StreamIndex;

/// One audio stream of the input, in announcement order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InputAudio {
    /// The stream.
    pub index: StreamIndex,
    /// Its ISO 639-2 language, if the input gives one.
    pub language: Option<[u8; 3]>,
}

/// What one track asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackWant {
    /// The track's language.
    pub language: [u8; 3],
    /// `input_track`: an explicit 1-based position among the input's audio streams.
    pub input_track: Option<u8>,
    /// The track may carry 7.1: its stream is decoded to 7.1 when the source has it, not to
    /// 5.1 (`AudioLayout::SourceWide`).
    pub wide: bool,
}

/// The stream each track takes (`None`: the input has no audio at all, or the explicit
/// position does not exist and nothing else is left).
pub fn assign(streams: &[InputAudio], tracks: &[TrackWant]) -> Vec<Option<StreamIndex>> {
    assign_noting(streams, tracks).0
}

/// [`assign`], and the tracks (0-based) that carry the main track's stream for want of their
/// own (rule 5): a second language the input does not have.
pub fn assign_noting(
    streams: &[InputAudio],
    tracks: &[TrackWant],
) -> (Vec<Option<StreamIndex>>, Vec<usize>) {
    let mut out: Vec<Option<StreamIndex>> = vec![None; tracks.len()];
    let mut taken = vec![false; streams.len()];
    // 1. explicit positions
    for (k, t) in tracks.iter().enumerate() {
        if let Some(n) = t.input_track
            && let Some(i) = usize::from(n).checked_sub(1)
            && let Some(s) = streams.get(i)
        {
            out[k] = Some(s.index);
            taken[i] = true;
        }
    }
    // 2. language
    for (k, t) in tracks.iter().enumerate() {
        if out[k].is_some() {
            continue;
        }
        if let Some(i) =
            (0..streams.len()).find(|&i| !taken[i] && streams[i].language == Some(t.language))
        {
            out[k] = Some(streams[i].index);
            taken[i] = true;
        }
    }
    // 3. the main track takes what is left first, else shares the first stream
    if let Some(None) = out.first() {
        if let Some(i) = (0..streams.len()).find(|&i| !taken[i]) {
            out[0] = Some(streams[i].index);
            taken[i] = true;
        } else if let Some(s) = streams.first() {
            out[0] = Some(s.index);
        }
    }
    // 4. unlabeled streams, in order
    let unlabeled = |l: Option<[u8; 3]>| l.is_none_or(|l| &l == b"und");
    for o in out.iter_mut().skip(1).filter(|o| o.is_none()) {
        if let Some(i) = (0..streams.len()).find(|&i| !taken[i] && unlabeled(streams[i].language)) {
            *o = Some(streams[i].index);
            taken[i] = true;
        }
    }
    // 5. the main track's stream
    let main = out.first().copied().flatten();
    let mut fell = Vec::new();
    for (k, o) in out.iter_mut().enumerate().skip(1) {
        if o.is_none() && main.is_some() {
            *o = main;
            fell.push(k);
        }
    }
    (out, fell)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A second-language track the input has no stream for carries the main audio, and is
    /// named, so the server can say so (`audio_tracks_on_main_audio`).
    #[test]
    fn a_track_on_the_main_audio_is_named() {
        let streams = [s(0, Some(b"eng"))];
        let (out, fell) = assign_noting(&streams, &[t(b"eng"), t(b"spa")]);
        assert_eq!(out, vec![Some(StreamIndex(0)), Some(StreamIndex(0))]);
        assert_eq!(fell, vec![1]);
        let streams = [s(0, Some(b"eng")), s(1, Some(b"spa"))];
        assert!(
            assign_noting(&streams, &[t(b"eng"), t(b"spa")])
                .1
                .is_empty()
        );
        // no audio at all: nothing to carry, nothing named
        assert!(assign_noting(&[], &[t(b"eng"), t(b"spa")]).1.is_empty());
    }

    fn s(i: u16, lang: Option<&[u8; 3]>) -> InputAudio {
        InputAudio {
            index: StreamIndex(i),
            language: lang.copied(),
        }
    }
    fn t(lang: &[u8; 3]) -> TrackWant {
        TrackWant {
            language: *lang,
            input_track: None,
            wide: false,
        }
    }
    fn ix(v: &[Option<u16>]) -> Vec<Option<StreamIndex>> {
        v.iter().map(|o| o.map(StreamIndex)).collect()
    }

    #[test]
    fn languages_pick_their_streams_in_any_order() {
        let streams = [s(0x45, Some(b"spa")), s(0x44, Some(b"eng"))];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa")]),
            ix(&[Some(0x44), Some(0x45)])
        );
    }

    #[test]
    fn one_unlabeled_stream_feeds_every_track() {
        // RTMP: one audio stream, no language. The second track carries the main audio.
        let streams = [s(1, None)];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa")]),
            ix(&[Some(1), Some(1)])
        );
    }

    #[test]
    fn unlabeled_streams_fill_tracks_in_order() {
        let streams = [s(1, None), s(2, Some(b"und")), s(3, None)];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa"), t(b"fra")]),
            ix(&[Some(1), Some(2), Some(3)])
        );
    }

    #[test]
    fn a_missing_language_falls_back_to_the_main_stream_not_another_language() {
        // A French stream is not passed off as Spanish.
        let streams = [s(1, Some(b"eng")), s(2, Some(b"fra"))];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa")]),
            ix(&[Some(1), Some(1)])
        );
    }

    #[test]
    fn the_main_track_takes_any_stream_when_its_language_is_absent() {
        let streams = [s(1, Some(b"fra")), s(2, Some(b"spa"))];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa")]),
            ix(&[Some(1), Some(2)])
        );
    }

    #[test]
    fn explicit_positions_win_and_may_share() {
        let streams = [
            s(10, Some(b"eng")),
            s(11, Some(b"eng")),
            s(12, Some(b"spa")),
        ];
        let mut dv = t(b"eng");
        dv.input_track = Some(2);
        assert_eq!(
            assign(&streams, &[t(b"eng"), dv, t(b"spa")]),
            ix(&[Some(10), Some(11), Some(12)])
        );
        // A position past the end is ignored.
        let mut far = t(b"spa");
        far.input_track = Some(9);
        assert_eq!(
            assign(&streams, &[t(b"eng"), far]),
            ix(&[Some(10), Some(12)])
        );
    }

    /// One stream in the second track's language: the second track takes it, and the main
    /// track shares it rather than going silent.
    #[test]
    fn the_main_track_is_never_left_without_audio() {
        let streams = [s(1, Some(b"spa"))];
        assert_eq!(
            assign(&streams, &[t(b"eng"), t(b"spa")]),
            ix(&[Some(1), Some(1)])
        );
    }

    #[test]
    fn no_audio_no_tracks_fed() {
        assert_eq!(assign(&[], &[t(b"eng"), t(b"spa")]), ix(&[None, None]));
        assert_eq!(assign(&[s(1, None)], &[]), ix(&[]));
    }
}
