//! The program's map: the one owner of "where an input time is presented now".
//!
//! A program has one timeline for its pictures and its sound (SPEC §5.3, §9.4). Two things can
//! say where it is:
//!
//! - **The pictures' map**: the video gate's run map ([`VideoGate::map`]), while the video gate
//!   has a run (passing, or verifying in the shadow). The input's mapper is held to it, so the
//!   decoded pictures are on it too ([`ProgramMap::pin`]).
//! - **The decoded pictures' map**: the input's mapper (`tb_timeline::Mapper`), following or
//!   locked to the input's clock. It is the program's map whenever the video gate has no run
//!   that the mapper is held to: the video is ineligible or refused, the program has no video
//!   gate, or the pictures slipped and anchor anew.
//!
//! [`ProgramMap::update`] takes both and gives the map now. Once the input is on air (the
//! mapper has a session) it is always defined, whatever the video gate does: the sound can be
//! anchored on it and kept in sync with the pictures that are on air, passed or transcoded.

use crate::mode::Mode;
use crate::video::{InputMap, VideoGate};

/// Where the program's map comes from now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MapSource {
    /// The video gate's run map; the mapper is held to it.
    Pictures,
    /// The input's mapper: the transcoded pictures' map.
    Decoded,
}

/// The program's map (module documentation).
#[derive(Debug, Clone, Default)]
pub struct ProgramMap {
    now: Option<InputMap>,
    source: Option<MapSource>,
    /// The pictures left their map (a slip or a stall): the video gate's next run anchors on
    /// its arrival, not on the old map, and until then the decoded map is the program's.
    fresh: bool,
}

impl ProgramMap {
    /// No map yet.
    pub fn new() -> Self {
        Self::default()
    }

    /// The map now, from the video gate (`None`: the program has no video gate) and the
    /// decoded pictures' map (`None`: the mapper has no session in the input's current
    /// session). The pictures' map while the video gate has a run. Between two runs of an
    /// eligible video stream the pictures' last map stays (the mapper is still held to it).
    /// Otherwise the decoded map, or the last one known while there is none.
    pub fn update(
        &mut self,
        video: Option<&VideoGate>,
        decoded: Option<InputMap>,
    ) -> Option<InputMap> {
        let eligible = video.filter(|v| v.mode() != Mode::Ineligible);
        if let Some(m) = eligible.and_then(VideoGate::map) {
            self.now = Some(m);
            self.source = Some(MapSource::Pictures);
            self.fresh = false;
            return self.now;
        }
        if eligible.is_none() || self.fresh {
            // nothing holds the mapper: it is the program's
            if self.source == Some(MapSource::Pictures) {
                self.source = None;
            }
        }
        if self.source != Some(MapSource::Pictures)
            && let Some(d) = decoded
        {
            self.now = Some(d);
            self.source = Some(MapSource::Decoded);
        }
        self.now
    }

    /// The map now (`None` until one is known in the input's session).
    pub fn now(&self) -> Option<InputMap> {
        self.now
    }

    /// Where the map now comes from.
    pub fn source(&self) -> Option<MapSource> {
        self.source
    }

    /// The map the input's mapper is held to, and the video gate's next run anchors on: the
    /// pictures' (`None`: let go, the mapper follows the input; the video anchors on arrival).
    pub fn pin(&self) -> Option<InputMap> {
        self.now
            .filter(|_| self.source == Some(MapSource::Pictures))
    }

    /// The pictures left their map (a slip, a late or incomplete group, the mapper's session
    /// ended under the pin): the video gate's next run anchors afresh, and until it does the
    /// decoded map is the program's.
    pub fn pictures_moved(&mut self) {
        self.fresh = true;
        if self.source == Some(MapSource::Pictures) {
            self.source = None;
        }
    }

    /// A new input session: no map until one is known again.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tb_timeline::Ticks27;

    fn m(o: i64) -> InputMap {
        InputMap {
            input: 0,
            output: Ticks27(o),
        }
    }

    #[test]
    fn the_decoded_map_without_video_and_after_a_slip() {
        let mut p = ProgramMap::new();
        assert_eq!(p.update(None, None), None);
        assert_eq!(p.update(None, Some(m(5))), Some(m(5)));
        assert_eq!(p.source(), Some(MapSource::Decoded));
        assert_eq!(p.pin(), None);
        // it follows the mapper
        assert_eq!(p.update(None, Some(m(6))), Some(m(6)));
        // and keeps the last one while the mapper has none
        assert_eq!(p.update(None, None), Some(m(6)));
        p.pictures_moved();
        assert_eq!(p.update(None, Some(m(7))), Some(m(7)));
        p.forget();
        assert_eq!(p.now(), None);
    }
}
