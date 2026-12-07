//! `[tuner]`: viewing, the virtual tuner (SPEC §13.6).

use std::path::PathBuf;

use super::{Cx, Loc, schema, within};
use crate::config::{ConfigError, TunerPlan};

/// The player's files the build installs (the Nix package sets it), when the file names
/// none.
const BUILT_PLAYER_DIR: Option<&str> = option_env!("TB_PLAYER_DIR");

/// The plan of `[tuner]` at `loc`. Viewing is always on (SPEC §13.6): its routes are the
/// control API's, served on its one listener; without a viewer it costs each carrier's mux one
/// look at an empty queue per pump.
pub(super) fn plan(
    cx: &mut Cx,
    loc: &Loc,
    keys: &schema::TunerKeys,
) -> Result<TunerPlan, ConfigError> {
    let (max_viewers, l) = cx.or(&loc.key("max_viewers"), &keys.max_viewers, 8);
    within(&l, max_viewers, 1..=256, " streams")?;
    let (ring_packets, l) = cx.or(&loc.key("ring_packets"), &keys.ring_packets, 8192);
    within(&l, ring_packets, 64..=1 << 20, " packets")?;
    let player_dir = match &keys.player_dir {
        Some(d) => Some(PathBuf::from(d.get_ref())),
        None => {
            let d = BUILT_PLAYER_DIR.map(PathBuf::from);
            cx.derived(
                &loc.key("player_dir"),
                d.as_ref()
                    .map_or("none".to_owned(), |d| d.display().to_string()),
                "the build's (TB_PLAYER_DIR); none: the page answers 404",
            );
            d
        }
    };
    Ok(TunerPlan {
        max_viewers,
        ring_packets,
        player_dir,
    })
}
