//! `[tuner]`: the virtual tuner's listener (SPEC §13.6). Its keys are checked whether or not
//! it is on, so a file that turns it on later is not refused for a value it had all along.

use std::net::SocketAddr;
use std::path::PathBuf;

use super::{Cx, Loc, schema, socket, within};
use crate::config::{ConfigError, TunerPlan};

/// The player's files the build installs (the Nix package sets it), when the file names
/// none.
const BUILT_PLAYER_DIR: Option<&str> = option_env!("TB_PLAYER_DIR");

/// The plan of `[tuner]` at `loc`; `None` while it is off. `taken`: the control API's and the
/// guide listener's addresses, which it may not share.
pub(super) fn plan(
    cx: &mut Cx,
    loc: &Loc,
    keys: &schema::TunerKeys,
    taken: [Option<SocketAddr>; 2],
) -> Result<Option<TunerPlan>, ConfigError> {
    let (on, _) = cx.or(&loc.key("enabled"), &keys.enabled, false);
    let (bind, l) = cx.or(&loc.key("bind"), &keys.bind, "127.0.0.1:8092".to_owned());
    let bind = socket(&l, &bind)?;
    if on && taken.contains(&Some(bind)) {
        return Err(l.err(format!(
            "{bind} is the control API's or the guide listener's address: the tuner needs an \
             address of its own"
        )));
    }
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
    Ok(on.then_some(TunerPlan {
        bind,
        max_viewers,
        ring_packets,
        player_dir,
    }))
}
