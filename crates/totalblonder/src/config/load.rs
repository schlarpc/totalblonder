//! The loader: the file's schema ([`super::schema`]) into the plan the server runs
//! ([`super::Plant`]). Every rule that can be checked without the host is checked here, each
//! error made at its place ([`Loc`]); every default taken and every value derived is noted for
//! the explained plan ([`super::Note`]).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::PathBuf;

use tb_mux::{QAM256_PAYLOAD, TsRate};
use tb_output::frame::PerDatagram;
use tb_psip::build::GuideConfig;
use tb_psip::descriptor::{Ac3Descriptor, Eac3Descriptor};
use tb_psip::gps::{DstRule, LeapSeconds};
use tb_psip::lineup::{
    Audio, AudioCodec, Carrier, Channel, ChannelNumber, EsPid, EtmLocation, Program, ProgramNumber,
    ServiceType, SourceId, Video, VideoCodec,
};
use tb_psip::text::{Lang, Mss, ShortName};

use super::error::{Lines, Loc, parse_error};
use super::schema::{self, AudioKeys, CaptionsKeys, File, Inherit, O, S, VideoKeys};
use super::*;

mod tuner;

/// What the loader keeps while it goes: notes for the explained plan, warnings.
struct Cx {
    notes: Vec<Note>,
    warnings: Vec<String>,
}

impl Cx {
    /// `v`, or `default` (noted as the default taken at `loc`).
    fn or<T: Clone + std::fmt::Debug>(&mut self, loc: &Loc, v: &O<T>, default: T) -> (T, Loc) {
        match v {
            Some(s) => (s.get_ref().clone(), loc.at(s.span())),
            None => {
                self.notes.push(Note {
                    key: loc.path().to_owned(),
                    value: format!("{default:?}"),
                    why: match loc.origin() {
                        Some(o) => format!("default, in the value set in {o}"),
                        None => "default".into(),
                    },
                });
                (default, loc.clone())
            }
        }
    }

    /// Notes a derived value.
    fn derived(&mut self, loc: &Loc, value: impl std::fmt::Display, why: impl Into<String>) {
        self.notes.push(Note {
            key: loc.path().to_owned(),
            value: value.to_string(),
            why: why.into(),
        });
    }
}

/// `v` among `legal` (lower-case strings), or an error naming them.
fn one_of<'a>(loc: &Loc, v: &str, legal: &[&'a str]) -> Result<&'a str, ConfigError> {
    legal
        .iter()
        .find(|l| **l == v)
        .copied()
        .ok_or_else(|| loc.err(format!("{v:?}: one of {}", quoted(legal))))
}

fn quoted(v: &[&str]) -> String {
    v.iter()
        .map(|s| format!("{s:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A value within `range`, or an error naming it.
fn within<T: PartialOrd + std::fmt::Display>(
    loc: &Loc,
    v: T,
    range: std::ops::RangeInclusive<T>,
    what: &str,
) -> Result<T, ConfigError> {
    if range.contains(&v) {
        Ok(v)
    } else {
        Err(loc.err(format!(
            "{v} is outside {}..={}{what}",
            range.start(),
            range.end()
        )))
    }
}

fn socket(loc: &Loc, v: &str) -> Result<SocketAddr, ConfigError> {
    v.parse().map_err(|_| {
        loc.err(format!(
            "{v:?} is not an address and port (\"0.0.0.0:1935\")"
        ))
    })
}

/// The default carrier rate under a modulation's payload `payload`: 0.54 % less (the room the
/// EQAM-420B was measured to need for its own packets with five programs, times two), rounded
/// down to 100 kbit/s. 38,600,000 for 256-QAM Annex B ([`DEFAULT_TS_RATE`]).
pub fn default_rate(payload: u64) -> u64 {
    (payload - payload * 54 / 10_000) / 100_000 * 100_000
}

/// The highest carrier rate under a payload: 0.3 % less ([`MAX_TS_RATE`] for 256B).
pub fn max_rate(payload: u64) -> u64 {
    payload - payload * 3 / 1000
}

/// The kinds of video format the file names.
fn format_of(loc: &Loc, s: &str) -> Result<Format, ConfigError> {
    Ok(match s {
        "1080i" => Format::F1080i,
        "1080p" => Format::F1080p,
        "720p" => Format::F720p,
        "480i" => Format::F480i,
        _ => {
            return Err(loc.err(format!(
                "{s:?}: one of \"1080i\" (29.97), \"1080p\" (29.97), \"720p\" (59.94), \"480i\" \
                 (29.97)"
            )));
        }
    })
}

/// A format of a ladder: a format's name, or the 1440×1080 raster of a 1080-line format.
fn rung_of(loc: &Loc, s: &str) -> Result<Format, ConfigError> {
    Ok(match s {
        "1080i1440" => Format::F1080i1440,
        "1080p1440" => Format::F1080p1440,
        _ => {
            return format_of(loc, s).map_err(|_| {
                loc.err(format!(
                    "{s:?}: one of \"1080i\", \"1080p\", \"720p\", \"480i\", or a 1440x1080 \
                     raster, \"1080i1440\" or \"1080p1440\""
                ))
            });
        }
    })
}

/// An input's `speed` (film mode, `crate::speed`): `None` for its own speed.
fn speed_of(loc: &Loc, v: &O<String>) -> Result<Option<crate::speed::Speed>, ConfigError> {
    match v {
        None => Ok(None),
        Some(s) => crate::speed::Speed::parse(s.get_ref()).map_err(|e| loc.of("speed", s).err(e)),
    }
}

/// `speed` on a live network input, said before the schema's "unknown field": a live
/// input's pace is its producer's, so only a file or a VOD playlist can be played at another.
fn live_speed(text: &str, lines: &Lines) -> Result<(), ConfigError> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Probe {
        input: Kinds,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Kinds {
        rtmp: Vec<One>,
        udp: Vec<One>,
        srt: Vec<One>,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct One {
        id: Option<String>,
        speed: Option<S<toml::Value>>,
    }
    let Ok(p) = toml::from_str::<Probe>(text) else {
        return Ok(());
    };
    let li = Loc::root(lines.clone()).key("input");
    for (kind, list) in [
        ("rtmp", &p.input.rtmp),
        ("udp", &p.input.udp),
        ("srt", &p.input.srt),
    ] {
        for x in list {
            if let Some(v) = &x.speed {
                return Err(li
                    .key(kind)
                    .key(x.id.clone().unwrap_or_default())
                    .key("speed")
                    .at(v.span())
                    .err(
                        "a live input plays at its producer's pace: speed (film mode) is for                          [[input.file]] and for VOD playlists of [[input.hls]]",
                    ));
            }
        }
    }
    Ok(())
}

/// Keys a program's `captions` had, said where they went, at their place, before the schema's
/// "unknown field": `captions.file` is a file input's (GUIDE §5 "Files": a subtitle file is
/// matched to its input's own time, so it is given to that input); `captions.language` and
/// `captions.input_track` are each caption service's (`captions.services`).
fn moved_keys(text: &str, lines: &Lines) -> Result<(), ConfigError> {
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Probe {
        defaults: Level,
        carrier: Vec<Carrier>,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Level {
        captions: Option<Captions>,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Carrier {
        id: Option<toml::Value>,
        captions: Option<Captions>,
        program: Vec<Program>,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Program {
        id: Option<String>,
        captions: Option<Captions>,
    }
    #[derive(serde::Deserialize, Default)]
    #[serde(default)]
    struct Captions {
        file: Option<S<toml::Value>>,
        language: Option<S<toml::Value>>,
        input_track: Option<S<toml::Value>>,
    }
    // (a file the probe cannot read is the schema's to refuse)
    let Ok(p) = toml::from_str::<Probe>(text) else {
        return Ok(());
    };
    let root = Loc::root(lines.clone());
    let refuse = |loc: Loc, c: &Option<Captions>| {
        let Some(c) = c else { return Ok(()) };
        if let Some(v) = &c.file {
            return Err(loc.key("captions").key("file").at(v.span()).err(
                "a subtitle file is given to its file input: [[input.file]] subtitles = [ { \
                 path = \"...\" } ]",
            ));
        }
        for (k, v) in [("language", &c.language), ("input_track", &c.input_track)] {
            if let Some(v) = v {
                return Err(loc.key("captions").key(k).at(v.span()).err(format!(
                    "a caption service's: captions = {{ services = [ {{ {k} = ... }} ] }}"
                )));
            }
        }
        Ok(())
    };
    refuse(root.key("defaults"), &p.defaults.captions)?;
    for c in &p.carrier {
        let id = c.id.as_ref().map_or_else(String::new, ToString::to_string);
        let lc = root.key("carrier").key(id);
        refuse(lc.clone(), &c.captions)?;
        for q in &c.program {
            let id = q.id.clone().unwrap_or_default();
            refuse(lc.key("program").key(&id).service(&id), &q.captions)?;
        }
    }
    Ok(())
}

/// Parses and validates a configuration into the plan the server runs: a function of the text
/// and of what [`Host`] says, nothing else.
pub fn load_with(text: &str, host: &Host) -> Result<Plant, ConfigError> {
    let lines = Lines::of(text);
    // (an `[experiment]` table is not configuration: say where it goes)
    if let Ok(t) = toml::from_str::<toml::Table>(text)
        && t.contains_key("experiment")
    {
        return Err(Loc::root(lines).key("experiment").err(
            "an experiment is not part of the configuration: put its keys in a file of their \
             own and start the server with --experiment FILE",
        ));
    }
    moved_keys(text, &lines)?;
    live_speed(text, &lines)?;
    let f: File = toml::from_str(text).map_err(|e| parse_error(&lines, &e))?;
    let root = Loc::root(lines);
    let mut cx = Cx {
        notes: Vec::new(),
        warnings: Vec::new(),
    };

    // ---------------------------------------------------------------- [output], [tuning.output]
    let lo = root.key("output");
    let (delay_ms, l) = cx.or(&lo.key("delay_ms"), &f.output.delay_ms, 1100);
    within(&l, delay_ms, 600..=5000, " ms")?;
    let (self_check, _) = cx.or(&lo.key("self_check"), &f.output.self_check, true);
    let to = root.key("tuning").key("output");
    let t = &f.tuning.output;
    let (pcr_interval_ms, l) = cx.or(&to.key("pcr_interval_ms"), &t.pcr_interval_ms, 30);
    within(
        &l,
        pcr_interval_ms,
        1..=100,
        " ms (H.222.0 §2.7.2: at most 100)",
    )?;
    // (how far the mux runs ahead of the pacer)
    let lead_ms = 20;
    let (null_floor, l) = cx.or(&to.key("null_floor_share"), &t.null_floor_share, 0.02);
    if !(0.0..0.5).contains(&null_floor) {
        return Err(l.err(format!("{null_floor} must be in [0, 0.5)")));
    }
    // (seven packets to a datagram: the most a 1500-byte MTU holds)
    let per = PerDatagram::SEVEN;
    if let Some(r) = &t.carrier_rate_bps {
        // each carrier checks it against its own module's payload; none may be faster than
        // 256-QAM Annex B's
        let l = to.of("carrier_rate_bps", r);
        let max = max_rate(QAM256_PAYLOAD);
        if *r.get_ref() > max || TsRate::new(*r.get_ref()).is_none() {
            return Err(l.err(format!(
                "{} is too fast: at most {max}, at least 1000000",
                r.get_ref()
            )));
        }
    }
    // A start's preamble of tables and PCR (SPEC §5.6): long enough for every PMT to go before
    // the streams (the carousel sends it every 100 ms); the modulator's re-buffer is moved
    // off the pictures by the audio's lead below, not by this (a longer preamble was measured
    // on the plant to change nothing but the time to the first picture). At most 3 s, so the
    // streams begin within TR 101 290's 5 s (item 1.6) with the buffer delay and the audio.
    let preamble_ms = 200;

    // ---------------------------------------------------------------- [guide], [tuning.guide]
    let lg = root.key("guide");
    let tg = root.key("tuning").key("guide");
    // GPS − UTC (A/65 §6.1): the leap seconds since 1980, 18 since 2017-01-01. None has been
    // announced since (IERS Bulletin C), and leap seconds end by 2035 (CGPM 2022, Resolution 4).
    let leap = LeapSeconds(18);
    let (dst, l) = cx.or(
        &lg.key("daylight_saving"),
        &f.guide.daylight_saving,
        "us".to_owned(),
    );
    let dst = match one_of(&l, &dst, &["us", "off"])? {
        "off" => DstRule::None,
        _ => DstRule::Us,
    };
    let (hours, l) = cx.or(&lg.key("length_h"), &f.guide.length_h, 24);
    if hours == 0 || hours % 3 != 0 || hours > 384 {
        return Err(l.err(format!("{hours}: a multiple of 3, 3..=384")));
    }
    let g = GuideConfig::default();
    let guide = GuideConfig {
        windows: (hours / 3) as u8,
        ett_unique_extension: cx
            .or(
                &tg.key("ett_unique_extension"),
                &f.tuning.guide.ett_unique_extension,
                g.ett_unique_extension,
            )
            .0,
        placeholders: cx
            .or(
                &tg.key("placeholders"),
                &f.tuning.guide.placeholders,
                g.placeholders,
            )
            .0,
        service_location: cx
            .or(
                &tg.key("service_location"),
                &f.tuning.guide.service_location,
                g.service_location,
            )
            .0,
    };
    let schedule = f
        .guide
        .schedule_file
        .as_ref()
        .map(|s| PathBuf::from(s.get_ref()));

    // ---------------------------------------------------------------- [gpu], [input], decoding
    let tgpu = root.key("tuning").key("gpu");
    let (index, _) = cx.or(&root.key("gpu").key("index"), &f.gpu.index, 0);
    let (kind, l) = cx.or(&tgpu.key("kind"), &f.tuning.gpu.kind, "auto".to_owned());
    let video = match one_of(&l, &kind, &["auto", "cuda", "hip", "ref"])? {
        "cuda" => VideoDevice::Cuda(index),
        "hip" => VideoDevice::Hip(index),
        "ref" => VideoDevice::Ref,
        _ => {
            let (d, why) = match host.gpu {
                Some(GpuKind::Hip) => (
                    VideoDevice::Hip(index),
                    "an AMD card (/dev/kfd) on this host",
                ),
                Some(GpuKind::Cuda) => (
                    VideoDevice::Cuda(index),
                    "an NVIDIA card (/dev/nvidiactl) on this host",
                ),
                None => (
                    VideoDevice::Cuda(index),
                    "no GPU seen on this host: NVIDIA assumed",
                ),
            };
            cx.derived(&l, format!("{d:?}"), why);
            d
        }
    };
    let (blocks, l) = cx.or(
        &tgpu.key("transform_blocks"),
        &f.tuning.gpu.transform_blocks,
        "auto".to_owned(),
    );
    let transform_blocks = match blocks.as_str() {
        "auto" => TransformBlocks::Auto,
        "usual" => TransformBlocks::Usual,
        x => match x.parse() {
            Ok(n) if tb_device::kernel::XF_BLOCKS.contains(&n) => TransformBlocks::Fixed(n),
            _ => {
                return Err(l.err(format!(
                    "{x:?}: \"auto\", \"usual\", or one of \"8\", \"16\", \"32\", \"64\""
                )));
            }
        },
    };
    let (sums, l) = cx.or(
        &tgpu.key("motion_sums"),
        &f.tuning.gpu.motion_sums,
        "auto".to_owned(),
    );
    let motion_sums = match sums.as_str() {
        "auto" => MotionSums::Auto,
        "usual" => MotionSums::Usual,
        x => match tb_device::kernel::Sad::from_name(x) {
            Some(s) => MotionSums::Fixed(s),
            None => {
                return Err(l.err(format!(
                    "{x:?}: \"auto\", \"usual\", \"plain\" or \"accumulated\""
                )));
            }
        },
    };
    // (after its own motion search a macroblock also tries what its left neighbor found: on
    // an RTX 2000 Ada one neighbor costs nothing, a second saves 0.5 % more bit rate for 4 to
    // 10 % of a tick, GUIDE §14)
    let motion_neighbors = tb_m2v_encoder::SessionConfig::default().smooth;
    // (a start that finds no timing kept for its card, driver and kernels times them first)
    let time_kernels_at_start = true;
    let (extent_mib, l) = cx.or(
        &tgpu.key("extent_mib"),
        &f.tuning.gpu.extent_mib,
        DEFAULT_EXTENT_MIB,
    );
    if !(64..=1024).contains(&extent_mib) {
        return Err(l.err(format!("{extent_mib}: 64 to 1024")));
    }
    let (spare_extents, extents_at_start, move_mib) = (DEFAULT_SPARE_EXTENTS, 0, DEFAULT_MOVE_MIB);
    let li = root.key("input");
    let (decode_on, l) = cx.or(&li.key("decode"), &f.input.decode, "gpu".to_owned());
    let decode = match (one_of(&l, &decode_on, &["gpu", "cpu"])?, video) {
        ("cpu", _) | (_, VideoDevice::Ref) => DecodePlan::Host,
        (_, VideoDevice::Hip(_)) => DecodePlan::Device {
            hw: tb_decoder_client::proto::wire::HwDecode::Vaapi,
        },
        _ => DecodePlan::Device {
            hw: tb_decoder_client::proto::wire::HwDecode::Cuda,
        },
    };
    let td = root.key("tuning").key("decode");
    let t = &f.tuning.decode;
    let (pool_mib, l) = cx.or(&td.key("decode_pool_mib"), &t.decode_pool_mib, 256);
    within(&l, pool_mib, 16..=4096, " MiB")?;
    let card = matches!(decode, DecodePlan::Device { .. }).then_some(CardPlan {
        region_bytes: pool_mib << 20,
    });
    let (inputs_per_worker, l) = cx.or(&td.key("inputs_per_worker"), &t.inputs_per_worker, 1);
    within(&l, inputs_per_worker, 1..=32, "")?;
    let (ready_workers, l) = cx.or(&td.key("ready_workers"), &t.ready_workers, 4);
    within(&l, ready_workers, 0..=64, "")?;
    let spare_cpu_cores = match &t.spare_cpu_cores {
        Some(c) => within(
            &td.of("spare_cpu_cores", c),
            *c.get_ref(),
            0.1..=1024.0,
            " cores",
        )?,
        None => {
            let c = (host.cpus as f64 / 4.0).max(2.0);
            cx.derived(
                &td.key("spare_cpu_cores"),
                c,
                format!("a quarter of this host's {} cores, 2 at least", host.cpus),
            );
            c
        }
    };
    let (clock, l) = cx.or(&li.key("clock"), &f.input.clock, "follow".to_owned());
    // TODO: "lock" is the better map by every measurement so far (lip sync at 0 ms where
    // "follow" drifts to 17 ms; the 50-program hour gate; RTMP, SRT, UDP and HLS producers 50
    // and 300 parts per million off, over a network with jitter and loss). It stays off until
    // the owner turns it on, and until the lock's reference is the packets' arrival (TODO in
    // `live`). Then "follow" and the skew estimator behind it can go.
    let input_clock_locked = one_of(&l, &clock, &["follow", "lock"])? == "lock";

    // ---------------------------------------------------------------- [control], [state]
    let lc = root.key("control");
    let (control_on, _) = cx.or(&lc.key("enabled"), &f.control.enabled, true);
    let (bind, l) = cx.or(&lc.key("bind"), &f.control.bind, "0.0.0.0:8090".to_owned());
    let bind = socket(&l, &bind)?;
    let control = control_on.then_some(bind);
    // The API's token (SPEC §13.1): read at start, or made there (`crate::token`).
    let token_file = match &f.control.token_file {
        Some(t) => {
            let l = lc.key("token_file").at(t.span());
            if t.get_ref().is_empty() {
                return Err(l.err("a path: where the control API's token is kept"));
            }
            Some(PathBuf::from(t.get_ref()))
        }
        None => {
            let d = host
                .config_home
                .as_ref()
                .map(|c| crate::token::default_file(c));
            cx.derived(
                &lc.key("token_file"),
                d.as_ref()
                    .map_or("none".to_owned(), |d| d.display().to_string()),
                "totalblonder/api-token in $XDG_CONFIG_HOME, else in $HOME/.config; none: the \
                 server does not start",
            );
            d
        }
    };
    // The web UI's files (SPEC §13.8): the file's, else the build's.
    let ui_dir = match &f.control.ui_dir {
        Some(d) => Some(PathBuf::from(d.get_ref())),
        None => {
            let d = option_env!("TB_UI_DIR").map(PathBuf::from);
            cx.derived(
                &lc.key("ui_dir"),
                d.as_ref()
                    .map_or("none".to_owned(), |d| d.display().to_string()),
                "the build's (TB_UI_DIR); none: /ui/ answers 404",
            );
            d
        }
    };
    let tuner = tuner::plan(&mut cx, &root.key("tuner"), &f.tuner)?;
    let state = match &f.state.file {
        Some(s) => Some(PathBuf::from(s.get_ref())),
        None => {
            let d = host
                .state_directory
                .as_ref()
                .map(|d| d.join(crate::tables::STATE_FILE_NAME));
            cx.derived(
                &root.key("state").key("file"),
                d.as_ref()
                    .map_or("none".to_owned(), |d| d.display().to_string()),
                "$STATE_DIRECTORY (systemd's StateDirectory=); none: nothing is kept",
            );
            d
        }
    };

    // ---------------------------------------------------------------- inputs
    // (the one RTMP and the one SRT listener, every input of the kind's: `[listen]`)
    let lsn = root.key("listen");
    let listen_at = |k: &str, v: &O<String>, default: &str| -> Result<SocketAddr, ConfigError> {
        match v {
            Some(v) => socket(&lsn.of(k, v), v.get_ref()),
            None => Ok(default
                .parse()
                .unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)))),
        }
    };
    let rtmp_at = listen_at("rtmp", &f.listen.rtmp, crate::config::DEFAULT_RTMP_LISTEN)?;
    let srt_at = listen_at("srt", &f.listen.srt, crate::config::DEFAULT_SRT_LISTEN)?;
    let (srt_ms, srt_l) = cx.or(
        &root.key("input").key("srt_buffer_ms"),
        &f.input.srt_buffer_ms,
        200,
    );
    within(&srt_l, srt_ms, 20..=5000, " ms")?;
    let mut inputs = Vec::new();
    let mut input_kind: HashMap<String, (&'static str, Loc)> = HashMap::new();
    {
        let i = &f.input;
        let mut add =
            |cx_loc: Loc, id: &S<String>, kind: &'static str| -> Result<Loc, ConfigError> {
                let loc = cx_loc.key(id.get_ref()).at(id.span());
                if input_kind
                    .insert(id.get_ref().clone(), (kind, loc.clone()))
                    .is_some()
                {
                    return Err(loc.err("this input id is used twice"));
                }
                Ok(loc)
            };
        for x in &i.rtmp {
            let loc = add(li.key("rtmp"), &x.get_ref().id, "rtmp")?;
            let x = x.get_ref();
            inputs.push(InputPlan::Rtmp {
                id: x.id.get_ref().clone(),
                bind: rtmp_at,
                app: x
                    .app
                    .as_ref()
                    .map_or_else(|| "live".to_owned(), |a| a.get_ref().clone()),
                key: tb_rtmp::StreamKey::from(
                    f.input_secrets
                        .get(x.id.get_ref())
                        .map(|k| k.get_ref().clone())
                        .or_else(|| host.made_secrets.get(x.id.get_ref()).cloned())
                        .ok_or_else(|| {
                            loc.err(format!(
                                "no stream key: add [input_secrets] {:?} = \"…\" to the host \
                                 file, or set [lineup] file",
                                x.id.get_ref()
                            ))
                        })?,
                ),
            });
        }
        // (the one RTMP listener tells its inputs apart by application and stream key)
        let mut pairs: HashMap<(String, String), String> = HashMap::new();
        for p in &inputs {
            if let InputPlan::Rtmp { id, app, key, .. } = p
                && let Some(other) =
                    pairs.insert((app.clone(), key.expose().to_owned()), id.clone())
            {
                return Err(li.key("rtmp").key(id).err(format!(
                    "input {other:?} has the same application and stream key"
                )));
            }
        }
        for x in &i.udp {
            let loc = add(li.key("udp"), &x.get_ref().id, "udp")?;
            let x = x.get_ref();
            inputs.push(InputPlan::TsUdp {
                id: x.id.get_ref().clone(),
                bind: socket(&loc.of("bind", &x.bind), x.bind.get_ref())?,
                source: match &x.sender {
                    Some(s) => Some(s.get_ref().parse().map_err(|_| {
                        loc.of("sender", s)
                            .err(format!("{:?} is not an IP address", s.get_ref()))
                    })?),
                    None => None,
                },
            });
        }
        for x in &i.srt {
            add(li.key("srt"), &x.get_ref().id, "srt")?;
            let x = x.get_ref();
            let passphrase = match f.input_secrets.get(x.id.get_ref()) {
                None => host
                    .made_secrets
                    .get(x.id.get_ref())
                    .and_then(|p| SrtPassphrase::new(p.clone())),
                Some(p) => Some(SrtPassphrase::new(p.get_ref().clone()).ok_or_else(|| {
                    root.key("input_secrets")
                        .of(x.id.get_ref(), p)
                        .err("the passphrase must be 10 to 79 characters")
                })?),
            };
            inputs.push(InputPlan::Srt {
                id: x.id.get_ref().clone(),
                bind: srt_at,
                passphrase,
                latency: std::time::Duration::from_millis(srt_ms),
            });
        }
        for x in &i.hls {
            let loc = add(li.key("hls"), &x.get_ref().id, "hls")?;
            let x = x.get_ref();
            let url = url::Url::parse(x.url.get_ref())
                .ok()
                .filter(|u| matches!(u.scheme(), "http" | "https"))
                .ok_or_else(|| loc.of("url", &x.url).err("not an http:// or https:// URL"))?;
            inputs.push(InputPlan::Hls {
                id: x.id.get_ref().clone(),
                url,
                max_bandwidth: x.max_variant_kbps.as_ref().map(|k| k.get_ref() * 1000),
                speed: speed_of(&loc, &x.speed)?,
            });
        }
        for x in &i.file {
            let loc = add(li.key("file"), &x.get_ref().id, "file")?;
            let x = x.get_ref();
            let speed = speed_of(&loc, &x.speed)?;
            let mut subtitles = Vec::new();
            for (k, s) in x.subtitles.iter().flatten().enumerate() {
                let sl = loc.key("subtitles").nth(k + 1);
                let s = s.get_ref();
                let language = match &s.language {
                    Some(l) => Some(language(&sl.of("language", l), l.get_ref())?.bytes()),
                    None => None,
                };
                subtitles.push(crate::config::SubtitleFile {
                    path: PathBuf::from(s.path.get_ref()),
                    language,
                    speed,
                });
            }
            inputs.push(InputPlan::File {
                id: x.id.get_ref().clone(),
                path: PathBuf::from(x.path.get_ref()),
                subtitles,
                speed,
            });
        }
    }

    // a secret no input takes
    for id in f.input_secrets.keys() {
        if !matches!(input_kind.get(id), Some(("rtmp" | "srt", _))) {
            cx.warnings.push(format!(
                "input_secrets.{id} names no RTMP or SRT input: it has no effect"
            ));
        }
    }

    let lineup = lineup_plan(&root, &f, &inputs)?;

    // ---------------------------------------------------------------- [statmux], [overload]
    let (statmux_on, _) = cx.or(
        &root.key("statmux").key("enabled"),
        &f.statmux.enabled,
        true,
    );
    let ts = root.key("tuning").key("statmux");
    let t = &f.tuning.statmux;
    let (alpha, l) = cx.or(&ts.key("alpha"), &t.alpha, 0.85);
    if !(0.0..=1.0).contains(&alpha) {
        return Err(l.err(format!("{alpha} must be in [0, 1]")));
    }
    let (max_step, l) = cx.or(&ts.key("max_step_share"), &t.max_step_share, 0.15);
    if !(0.0..1.0).contains(&max_step) {
        return Err(l.err(format!("{max_step} must be in [0, 1)")));
    }
    let (min_change, l) = cx.or(&ts.key("min_change_share"), &t.min_change_share, 0.03);
    if !(0.0..1.0).contains(&min_change) {
        return Err(l.err(format!("{min_change} must be in [0, 1)")));
    }
    if !statmux_on {
        for (k, v) in [
            ("alpha", t.alpha.is_some()),
            ("max_step_share", t.max_step_share.is_some()),
            ("min_change_share", t.min_change_share.is_some()),
        ] {
            if v {
                cx.warnings.push(format!(
                    "tuning.statmux.{k} is set and the statmux is off (statmux.enabled = false): \
                     it has no effect"
                ));
            }
        }
    }
    let lov = root.key("overload");
    let tov = root.key("tuning").key("overload");
    let (ov_on, _) = cx.or(&lov.key("enabled"), &f.overload.enabled, true);
    let (ladder_1440, _) = cx.or(&lov.key("ladder_1440"), &f.overload.ladder_1440, false);
    let (recover_s, lr) = cx.or(&lov.key("recover_s"), &f.overload.recover_s, 300.0);
    let (window_s, lw) = cx.or(&tov.key("window_s"), &f.tuning.overload.window_s, 10.0);
    let (threshold, lt) = cx.or(
        &tov.key("threshold_share"),
        &f.tuning.overload.threshold_share,
        0.02,
    );
    if window_s.is_nan() || window_s < 1.0 {
        return Err(lw.err(format!("{window_s} must be at least 1 s")));
    }
    if recover_s.is_nan() || recover_s < window_s {
        return Err(lr.err(format!(
            "{recover_s} must be at least tuning.overload.window_s ({window_s})"
        )));
    }
    if !(threshold > 0.0 && threshold < 1.0) {
        return Err(lt.err(format!("{threshold} must be in (0, 1)")));
    }
    let (headroom, lh) = cx.or(
        &tov.key("headroom_share"),
        &f.tuning.overload.headroom_share,
        0.1,
    );
    if !(0.0..=0.5).contains(&headroom) {
        return Err(lh.err(format!("{headroom} must be in [0, 0.5]")));
    }
    let overload = OverloadPlan {
        enabled: ov_on,
        window: (window_s * crate::time::HZ as f64) as u64,
        threshold,
        recover: (recover_s * crate::time::HZ as f64) as u64,
        headroom,
    };

    // ---------------------------------------------------------------- [tuning.passthrough]
    let pass = pass_plan(
        &mut cx,
        &root.key("tuning").key("passthrough"),
        &f.tuning.passthrough,
        delay_ms,
    )?;

    // ---------------------------------------------------------------- the modulator's modules
    let lm = root.key("modulator");
    let lmp = root.key("modulator_plan");
    let (mod_on, _) = cx.or(&lm.key("enabled"), &f.modulator.enabled, false);
    let modules = if !f.modulator_plan.rf_module.is_empty() {
        Some(rf_modules(&mut cx, &lmp, &f, &f.carrier)?)
    } else {
        None
    };

    // ---------------------------------------------------------------- interfaces
    let mut interfaces = Vec::new();
    let mut ports: HashMap<u8, usize> = HashMap::new();
    for (k, i) in f.output.interface.iter().enumerate() {
        let loc = lo.key("interface").nth(k + 1).at(i.span());
        let i = i.get_ref();
        let address: Ipv4Addr = i.address.get_ref().parse().map_err(|_| {
            loc.of("address", &i.address)
                .err(format!("{:?} is not an IPv4 address", i.address.get_ref()))
        })?;
        if interfaces
            .iter()
            .any(|x: &InterfacePlan| x.address == address)
        {
            return Err(loc
                .of("address", &i.address)
                .err("this address is listed twice"));
        }
        let (ttl, l) = cx.or(&loc.key("multicast_ttl"), &i.multicast_ttl, 1);
        within(&l, ttl, 1..=255, " (IP_MULTICAST_TTL)")?;
        if let Some(p) = &i.modulator_port {
            let l = loc.of("modulator_port", p);
            within(
                &l,
                *p.get_ref(),
                1..=2,
                " (GIGE1 takes slots 1-8, GIGE2 slots 9-16)",
            )?;
            if ports.insert(*p.get_ref(), k).is_some() {
                return Err(l.err("two interfaces reach the same modulator port"));
            }
        }
        interfaces.push(InterfacePlan {
            address,
            ttl,
            modulator_port: i.modulator_port.as_ref().map(|p| *p.get_ref()),
        });
    }

    // ---------------------------------------------------------------- carriers and programs
    let mut carriers = Vec::new();
    let mut seen = Seen::default();
    let mut users: BTreeMap<String, Vec<(String, &'static str)>> = BTreeMap::new();
    for c in &f.carrier {
        let cl = root.key("carrier");
        let id = *c.get_ref().id.get_ref();
        let cloc = cl.key(id).at(c.span());
        let plan = carrier(
            &mut cx,
            &cloc,
            c.get_ref(),
            &f,
            Cfg {
                delay_ms,
                pcr_ms: pcr_interval_ms,
                motion_neighbors,
                null_floor,
                statmux: statmux_on,
                ladder_1440,
                modules: modules.as_ref(),
                interfaces: &interfaces,
                ports: &ports,
                inputs: &input_kind,
                input_plans: &inputs,
            },
            &mut seen,
            &mut users,
        )?;
        carriers.push(plan);
    }
    // A network input is one socket and one decoder, whatever the number of programs it feeds
    // (SPEC §9.6): each program has its own mapper session and audio routes on it. A file
    // input is read by each program on its own. Refused: a program that takes one network
    // input in both roles, and a network input shared by a program that passes its input through (its
    // gates hold the packets longer, rest the decoder while the video passes and pin the
    // mapper to their own map: one decode cannot serve them and another program).
    for (id, u) in &users {
        let Some((kind, loc)) = input_kind.get(id) else {
            continue;
        };
        let list = || {
            u.iter()
                .map(|(s, role)| format!("{s:?} as its {role} input"))
                .collect::<Vec<_>>()
                .join(", ")
        };
        if *kind != "file"
            && let Some((s, _)) = u
                .iter()
                .find(|(s, r)| u.iter().any(|(t, q)| t == s && q != r))
        {
            return Err(loc.err(format!(
                "this input is both the live and the standby input of {s:?}"
            )));
        }
        if u.len() > 1 && *kind != "file" {
            let passes: Vec<&String> = u
                .iter()
                .map(|(s, _)| s)
                .filter(|s| {
                    carriers
                        .iter()
                        .flat_map(|c| &c.programs)
                        .any(|p| &p.service == *s && p.opted_in())
                })
                .collect();
            if let Some(s) = passes.first() {
                return Err(loc.err(format!(
                    "this {kind} input feeds {} ({}), and {s:?} passes its input through: give \
                     {s:?} an input of its own, or turn its passthrough off",
                    u.len(),
                    list()
                )));
            }
        }
        // (film mode: what passes through is the input's own stream, at its own speed)
        if inputs.iter().any(|i| i.id() == id && i.speed().is_some())
            && let Some((s, _)) = u.iter().find(|(s, _)| {
                carriers
                    .iter()
                    .flat_map(|c| &c.programs)
                    .any(|p| &p.service == s && p.opted_in())
            })
        {
            return Err(loc.err(format!(
                "this input has a speed (film mode), and {s:?} passes its input through: a \
                 stream passed through keeps its own speed. Turn {s:?}'s passthrough off, or \
                 give it an input without speed"
            )));
        }
    }

    // ---------------------------------------------------------------- ratings
    let mut ratings: Vec<tb_psip::rating::RatingSystem> = Vec::new();
    for (k, r) in f.rating_system.iter().enumerate() {
        let loc = root.key("rating_system").nth(k + 1).at(r.span());
        let r = r.get_ref();
        let dims = r
            .dimensions
            .iter()
            .map(|d| tb_psip::rating::RatingDimension {
                name: d.name.clone(),
                graduated: d.graduated,
                values: d
                    .values
                    .iter()
                    .map(|v| tb_psip::rating::RatingValue {
                        abbrev: v.abbrev.clone(),
                        text: v.text.clone(),
                    })
                    .collect(),
            })
            .collect();
        let sys =
            tb_psip::rating::RatingSystem::new(r.region, &r.name, dims).map_err(|e| loc.wrap(e))?;
        tb_psip::tables::rrt(&sys, tb_ts::section::Version::new(0))
            .map_err(|e| loc.err(format!("rating system {} ({}): {e}", r.region, r.name)))?;
        if ratings
            .iter()
            .any(|o| o.region() == sys.region() || o.name() == sys.name())
        {
            return Err(loc.err(format!(
                "rating system {} ({}): region and name must be unique",
                r.region, r.name
            )));
        }
        ratings.push(sys);
    }
    for c in &carriers {
        c.lineup.check_ratings(&ratings).map_err(|e| {
            root.key("carrier")
                .key(c.id)
                .err(format!("carrier {}: {e}", c.id))
        })?;
    }

    // The tables of each carrier as its lineup makes them (no guide events, no rating of a
    // current event): the mux keeps the base tables' intervals whatever they need
    // (`tb_mux::carousel::budget_for`), so a carrier is refused when they need more than its
    // budget sets aside for all tables, or when one of them cannot keep its interval at any
    // budget (the MGT behind a long CVCT on the PSIP base PID's smoothing buffer).
    for c in &carriers {
        let cloc = root.key("carrier").key(c.id);
        // (any time will do: 2023-11-14)
        let now = tb_psip::gps::GpsSeconds::from_unix(1_700_000_000, leap)
            .ok_or_else(|| cloc.err("no GPS time"))?;
        let set = tb_psip::build::build_with_ratings(
            &c.lineup,
            &[],
            &guide,
            &ratings,
            now,
            leap,
            &mut tb_psip::version::Versions::new(),
        )
        .map_err(|e| cloc.err(format!("carrier {}: its tables: {e}", c.id)))?;
        let t = tb_mux::carousel::check_tables(
            &set,
            tb_mux::Periods::default(),
            Some(tb_mux::SttConfig { leap, dst }),
            c.rate,
        );
        if t.budget_bps > tb_mux::TABLE_BUDGET_BPS {
            return Err(cloc.err(format!(
                "carrier {}: its PAT, PMTs, MGT, CVCT, STT and RRTs need {} bit/s at their \
                 intervals, and with the burst and the guide's share {} bit/s; the carrier's \
                 budget gives all tables {}. Fewer programs on the carrier, fewer or \
                 shorter audio labels, a shorter guide, or fewer rating systems",
                c.id,
                t.base_demand_bps,
                t.budget_bps,
                tb_mux::TABLE_BUDGET_BPS
            )));
        }
        if let Some(s) = t.slow.first() {
            return Err(cloc.err(format!(
                "carrier {}: the table {} on PID {:#06x} would come {} ms after the one \
                 before, and the standards allow {} ms (A/53-3 §5.4.1, A/65 Table 7.1): the \
                 tables of its PID are too long for its buffer. Fewer programs on the carrier",
                c.id,
                s.kind.map_or("STT".to_owned(), |k| format!("{k:?}")),
                s.pid.get(),
                s.gap / 27_000,
                s.limit / 27_000
            )));
        }
    }

    // ---------------------------------------------------------------- output plan, muxes
    let output = OutputPlan {
        per,
        pcr_interval_ms,
        lead_ms,
        delay_ms,
        interfaces,
        null_floor,
        self_check,
        preamble_ms,
    };
    // The muxes refuse a configuration the rules above let through (a PID, an overbooked
    // carrier): each carrier's mux configuration is built here as the runtime builds it.
    for c in &carriers {
        let cfg = crate::carrier::mux_config(c, &output, 0, leap, dst, statmux_on);
        tb_mux::Mux::new(cfg).map_err(|e| {
            root.key("carrier")
                .key(c.id)
                .err(format!("the mux refuses it: {e}"))
        })?;
    }

    // (an experiment comes from its own file, `load_experiment`)
    let experiment = None;
    // (a lineup with no [modulator_plan] at all, a new install's: the box is not supervised
    // until the plan is made, and a reload that adds it starts the supervisor. Until
    // 2026-12-08 such a server did not start: "modulator_plan.level_dbmv: needed when the
    // modulator is on", while the lineup is made through the web UI of the server that
    // could not start)
    let mp = &f.modulator_plan;
    let no_plan = mp.level_dbmv.is_none() && mp.rf_module.is_empty();
    let device_waiting = (mod_on && no_plan).then(|| {
        String::from("the modulator has no plan yet: it is not supervised until one is applied")
    });
    if let Some(w) = &device_waiting {
        device_host(&lm, &f)?;
        cx.warnings.push(w.clone());
    }
    let device = if mod_on && !no_plan {
        Some(device_plan(
            &mut cx,
            (&lm, &lmp),
            &root.key("tuning").key("modulator"),
            &f,
            modules,
            &carriers,
        )?)
    } else {
        if !mod_on && f.modulator.url.is_some() {
            cx.warnings.push(
                "modulator.url is set and the modulator is off \
                 (modulator.enabled = false): no supervisor runs"
                    .into(),
            );
        }
        None
    };
    let telemetry = telemetry_plan(
        &mut cx,
        &root.key("telemetry"),
        &root.key("tuning").key("telemetry"),
        &f,
    )?;
    Ok(Plant {
        device_waiting,
        output,
        leap,
        dst,
        guide,
        video,
        transform_blocks,
        motion_sums,
        time_kernels_at_start,
        extents: ExtentPlan {
            bytes: extent_mib << 20,
            spare: spare_extents,
            at_start: extents_at_start,
            move_bytes: move_mib << 20,
        },
        decode,
        card,
        inputs_per_worker,
        ready_workers,
        spare_cpu_cores,
        input_clock_locked,
        control,
        token_file,
        ui_dir,
        tuner,
        state,
        device,
        schedule,
        statmux: statmux_on.then_some(StatmuxPlan {
            alpha,
            max_step,
            hysteresis: min_change,
        }),
        carriers,
        inputs,
        ratings,
        overload,
        telemetry,
        passthrough: pass,
        experiment,
        lineup,
        warnings: cx.warnings,
        notes: cx.notes,
    })
}

/// `[lineup]` and `[listen]` (SPEC §13.5.1): where the lineup is kept, the paths a lineup file
/// may name (`file_dirs`) and the ports its inputs may listen on. The fence holds for the
/// lineup's keys only where they come from a lineup file (`[lineup] file`): the single-file
/// mode's one file is the host's.
fn lineup_plan(root: &Loc, f: &File, inputs: &[InputPlan]) -> Result<LineupPlan, ConfigError> {
    use std::path::{Component, Path};
    let ll = root.key("lineup");
    let abs = |k: &str, v: &S<String>| -> Result<PathBuf, ConfigError> {
        let p = PathBuf::from(v.get_ref());
        if p.is_absolute() {
            Ok(p)
        } else {
            Err(ll.of(k, v).err("an absolute path"))
        }
    };
    let file = f.lineup.file.as_ref().map(|v| abs("file", v)).transpose()?;
    let seed = f.lineup.seed.as_ref().map(|v| abs("seed", v)).transpose()?;
    if seed.is_some() && file.is_none() {
        return Err(ll.key("seed").err("lineup.seed needs lineup.file"));
    }
    let mut file_dirs = Vec::new();
    if let Some(d) = &f.lineup.file_dirs {
        for x in d.get_ref() {
            let p = PathBuf::from(x);
            if !p.is_absolute() || p.components().any(|c| c == Component::ParentDir) {
                return Err(ll
                    .of("file_dirs", d)
                    .err(format!("{x:?}: an absolute path without \"..\"")));
            }
            file_dirs.push(p);
        }
    }
    if file.is_some() {
        let fence = |loc: Loc, v: &S<String>, p: &str| -> Result<(), ConfigError> {
            let path = Path::new(p);
            let inside = path.is_absolute()
                && !path.components().any(|c| c == Component::ParentDir)
                && file_dirs.iter().any(|d| path.starts_with(d));
            if inside {
                return Ok(());
            }
            Err(loc.at(v.span()).err(format!(
                "{p:?} is not inside an allowed directory ({})",
                if file_dirs.is_empty() {
                    "none given".to_owned()
                } else {
                    file_dirs
                        .iter()
                        .map(|d| d.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            )))
        };
        let li = root.key("input").key("file");
        for x in &f.input.file {
            let x = x.get_ref();
            let lx = li.key(x.id.get_ref());
            fence(lx.key("path"), &x.path, x.path.get_ref())?;
            for (k, s) in x.subtitles.iter().flatten().enumerate() {
                let s = s.get_ref();
                fence(
                    lx.key("subtitles").nth(k + 1).key("path"),
                    &s.path,
                    s.path.get_ref(),
                )?;
            }
        }
        if let Some(v) = &f.guide.schedule_file {
            fence(root.key("guide").key("schedule_file"), v, v.get_ref())?;
        }
        for c in &f.carrier {
            let c = c.get_ref();
            let lc = root.key("carrier").key(c.id.get_ref());
            if let Some(p) = c.destination.get_ref().strip_prefix("file:") {
                fence(lc.key("destination"), &c.destination, p)?;
            }
        }
    }
    // (the one RTMP and the one SRT listener; each UDP input on a port of its own, among
    // those the host opened)
    let lsn = root.key("listen");
    let at_or = |k: &str, v: &O<String>, d: SocketAddr| match v {
        Some(v) => socket(&lsn.of(k, v), v.get_ref()),
        None => Ok(d),
    };
    let rtmp = at_or("rtmp", &f.listen.rtmp, LineupPlan::default().rtmp)?;
    let srt = at_or("srt", &f.listen.srt, LineupPlan::default().srt)?;
    let udp_ports = f.listen.udp_ports.as_ref().map(|v| v.get_ref().clone());
    let srt_runs = inputs.iter().any(|i| matches!(i, InputPlan::Srt { .. }));
    let mut udp_taken: HashMap<u16, &str> = HashMap::new();
    for i in inputs {
        let InputPlan::TsUdp { bind, .. } = i else {
            continue;
        };
        let at = || root.key("input").key("udp").key(i.id()).key("bind");
        if let Some(other) = udp_taken.insert(bind.port(), i.id()) {
            return Err(at().err(format!("port {} is input {other:?}'s", bind.port())));
        }
        if srt_runs && bind.port() == srt.port() {
            return Err(at().err(format!("port {} is the SRT listener's", bind.port())));
        }
        if let Some(open) = &udp_ports
            && !open.contains(&bind.port())
        {
            return Err(at().err(format!(
                "port {} is not open on this host for UDP inputs; open ports: {}",
                bind.port(),
                open.iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            )));
        }
    }
    Ok(LineupPlan {
        file,
        seed,
        file_dirs,
        rtmp,
        srt,
        udp_ports,
    })
}

/// What every carrier is checked against.
#[derive(Clone, Copy)]
struct Cfg<'a> {
    delay_ms: u64,
    pcr_ms: u64,
    /// The motion neighbors every program's sessions are opened with.
    motion_neighbors: u8,
    null_floor: f64,
    statmux: bool,
    /// `[overload] ladder_1440`: 1440×1080 is a rung of the default ladders.
    ladder_1440: bool,
    modules: Option<&'a [ModuleKeys; 4]>,
    interfaces: &'a [InterfacePlan],
    ports: &'a HashMap<u8, usize>,
    inputs: &'a HashMap<String, (&'static str, Loc)>,
    /// The inputs, planned.
    input_plans: &'a [InputPlan],
}

/// Uniqueness across the plant.
#[derive(Default)]
struct Seen {
    ids: HashSet<u8>,
    tsids: HashSet<u16>,
    dests: HashSet<String>,
    channels: HashSet<ChannelNumber>,
    source_ids: HashSet<SourceId>,
    services: HashSet<String>,
    /// The id of the next program, in the file's order (1 first).
    next_program: u32,
}

/// One RF module as the loader resolved it.
#[derive(Debug, Clone, Copy)]
pub(super) struct ModuleKeys {
    pub plan: tb_eqam::plan::ModulePlan,
}

/// The four RF modules, by position; `carriers_on` from the carriers configured unless given.
fn rf_modules(
    cx: &mut Cx,
    lm: &Loc,
    f: &File,
    carriers: &[S<schema::CarrierKeys>],
) -> Result<[ModuleKeys; 4], ConfigError> {
    use tb_eqam::plan::ModulePlan;
    use tb_eqam::types::FirstChannel;
    if f.modulator_plan.rf_module.len() != 4 {
        return Err(lm.key("rf_module").err(format!(
            "{} given: exactly four, modules 1, 2, 3, 4 in that order",
            f.modulator_plan.rf_module.len()
        )));
    }
    let network: HashSet<u8> = carriers
        .iter()
        .filter(|c| !c.get_ref().destination.get_ref().starts_with("file:"))
        .map(|c| *c.get_ref().id.get_ref())
        .collect();
    let mut out = Vec::new();
    for (k, m) in f.modulator_plan.rf_module.iter().enumerate() {
        let n = k + 1;
        let loc = lm.key("rf_module").nth(n).at(m.span());
        let m = m.get_ref();
        let first = FirstChannel::new(*m.first_rf_channel.get_ref())
            .map_err(|e| loc.of("first_rf_channel", &m.first_rf_channel).wrap(e))?;
        let (modulation, l) = cx.or(&loc.key("modulation"), &m.modulation, "256b".to_owned());
        let qam = one_of(
            &l,
            &modulation,
            &["256b", "64b", "16a", "32a", "64a", "128a", "256a"],
        )?
        .to_uppercase()
        .parse()
        .map_err(|e| l.wrap(e))?;
        let (plan, l) = cx.or(&loc.key("channel_plan"), &m.channel_plan, "std".to_owned());
        let map = one_of(&l, &plan, &["std", "hrc", "irc"])?
            .to_uppercase()
            .parse()
            .map_err(|e| l.wrap(e))?;
        let derived: [bool; 4] =
            std::array::from_fn(|i| network.contains(&((k * 4 + i + 1) as u8)));
        let carriers_on = match &m.carriers_on {
            Some(v) => {
                for (i, on) in v.get_ref().iter().enumerate() {
                    if !on && derived[i] {
                        return Err(loc.of("carriers_on", v).err(format!(
                            "turns carrier {} off, and carrier {} (slot {}) is configured: turn \
                             it on, or remove the carrier",
                            ["A", "B", "C", "D"][i],
                            k * 4 + i + 1,
                            k * 4 + i + 1
                        )));
                    }
                }
                *v.get_ref()
            }
            None => {
                cx.derived(
                    &loc.key("carriers_on"),
                    format!("{derived:?}"),
                    "on where a carrier is configured",
                );
                derived
            }
        };
        out.push(ModuleKeys {
            plan: ModulePlan {
                first_channel: first,
                qam,
                map,
                carriers_on,
            },
        });
    }
    Ok([out[0], out[1], out[2], out[3]])
}

/// The program's inherited keys at the three levels, nearest first.
struct Levels<'a> {
    at: [(&'a Inherit, &'static str); 3],
}

/// A view of a carrier's or program's inherited keys as an [`Inherit`].
fn inherit_of(
    video: &Option<VideoKeys>,
    audio: &Option<Vec<S<AudioKeys>>>,
    standby_input: &O<String>,
    captions: &Option<CaptionsKeys>,
    passthrough: &O<bool>,
    importance: &O<i32>,
) -> Inherit {
    Inherit {
        video: video.clone(),
        audio: audio.clone(),
        standby_input: standby_input.clone(),
        captions: captions.clone(),
        passthrough: passthrough.clone(),
        importance: importance.clone(),
    }
}

impl<'a> Levels<'a> {
    /// The nearest level's value of a key, and where it is set ("" for the program itself).
    fn get<T>(&self, f: impl Fn(&'a Inherit) -> Option<&'a T>) -> Option<(&'a T, &'static str)> {
        self.at.iter().find_map(|(i, o)| f(i).map(|v| (v, *o)))
    }
    fn video<T>(&self, f: impl Fn(&'a VideoKeys) -> &'a O<T>) -> Option<(&'a S<T>, &'static str)> {
        self.get(|i| i.video.as_ref().and_then(|v| f(v).as_ref()))
    }
    fn captions<T>(
        &self,
        f: impl Fn(&'a CaptionsKeys) -> &'a O<T>,
    ) -> Option<(&'a S<T>, &'static str)> {
        self.get(|i| i.captions.as_ref().and_then(|v| f(v).as_ref()))
    }
}

/// The place of an inherited value: the program's key, the value's span, and where it is set.
fn inherited<T>(loc: &Loc, key: &str, v: Option<(&S<T>, &'static str)>) -> Loc {
    match v {
        Some((s, "")) => loc.key(key).at(s.span()),
        Some((s, o)) => loc.key(key).at(s.span()).set_in(o),
        None => loc.key(key),
    }
}

#[allow(clippy::too_many_arguments, reason = "one carrier's whole context")]
fn carrier(
    cx: &mut Cx,
    cloc: &Loc,
    c: &schema::CarrierKeys,
    f: &File,
    cfg: Cfg<'_>,
    seen: &mut Seen,
    users: &mut BTreeMap<String, Vec<(String, &'static str)>>,
) -> Result<CarrierPlan, ConfigError> {
    let id = *c.id.get_ref();
    if !(1..=16).contains(&id) || !seen.ids.insert(id) {
        return Err(cloc.of("id", &c.id).err(format!("{id}: 1..=16 and unique")));
    }
    let tsid = match &c.tsid {
        Some(t) => *t.get_ref(),
        None => {
            let t = 0x0100 + u16::from(id);
            cx.derived(&cloc.key("tsid"), format!("{t:#06x}"), "0x0100 + id");
            t
        }
    };
    if !seen.tsids.insert(tsid) {
        return Err(cloc
            .key("tsid")
            .err(format!("TSID {tsid:#x} is used twice")));
    }
    let dloc = cloc.of("destination", &c.destination);
    let destination = parse_dest(&dloc, c.destination.get_ref())?;
    if !seen.dests.insert(format!("{destination:?}")) {
        return Err(dloc.err("this destination is used twice"));
    }
    let network = !matches!(destination, Destination::File(_));
    // the carrier's rate: the module's modulation, less the measured margin
    let slot_module = usize::from((id - 1) / 4);
    let (payload, modulation) = match cfg.modules {
        Some(m) if network => {
            let q = m[slot_module].plan.qam;
            // (the file's spelling of the modulation: `Qam256B` is "256b")
            let name = format!("{q:?}").trim_start_matches("Qam").to_lowercase();
            let p = match q {
                tb_eqam::types::QamMode::Qam256B => QAM256_PAYLOAD,
                tb_eqam::types::QamMode::Qam64B => QAM64_PAYLOAD,
                _ => {
                    return Err(cloc.err(format!(
                        "carrier {id} goes out on RF module {} in {name}, whose payload rate is \
                         not known: use \"256b\" or \"64b\" for that module",
                        slot_module + 1
                    )));
                }
            };
            (p, format!("modulation {name:?}"))
        }
        _ => (
            QAM256_PAYLOAD,
            "modulation \"256b\" (no modulator configured)".to_owned(),
        ),
    };
    let rl = cloc.key("rate_bps");
    let rate_bps = match &f.tuning.output.carrier_rate_bps {
        Some(r) => {
            let l = Loc::clone(&rl).at(r.span());
            if *r.get_ref() > max_rate(payload) {
                return Err(l.err(format!(
                    "tuning.output.carrier_rate_bps {} is too fast for carrier {id} ({modulation}, \
                     payload {payload} bit/s): at most {}",
                    r.get_ref(),
                    max_rate(payload)
                )));
            }
            *r.get_ref()
        }
        None => {
            let r = default_rate(payload);
            cx.derived(
                &rl,
                r,
                format!("{modulation} payload {payload} bit/s less 0.54 %, to 100 kbit/s"),
            );
            r
        }
    };
    let rate = TsRate::new(rate_bps)
        .ok_or_else(|| rl.err(format!("{rate_bps} is outside 1..=200 Mbit/s")))?;
    // the interface it leaves on
    let interface = if !network {
        None
    } else if let Some(&k) = cfg.ports.get(&if id <= 8 { 1 } else { 2 }) {
        cx.derived(
            &cloc.key("interface"),
            cfg.interfaces[k].address,
            format!(
                "the interface of modulator port {} (slots {})",
                if id <= 8 { 1 } else { 2 },
                if id <= 8 { "1-8" } else { "9-16" }
            ),
        );
        Some(k)
    } else if cfg.interfaces.len() == 1 {
        cx.derived(
            &cloc.key("interface"),
            cfg.interfaces[0].address,
            "the only interface",
        );
        Some(0)
    } else if cfg.interfaces.is_empty() {
        None
    } else {
        return Err(cloc.err(format!(
            "carrier {id} leaves on no interface: give the interface that reaches its \
             modulator port modulator_port = {}",
            if id <= 8 { 1 } else { 2 }
        )));
    };
    if c.program.len() > 6 {
        return Err(cloc.key("program").err(format!(
            "{} programs: at most 6 in a carrier (MPTS mode)",
            c.program.len()
        )));
    }
    let carrier_keys = inherit_of(
        &c.video,
        &c.audio,
        &c.standby_input,
        &c.captions,
        &c.passthrough,
        &c.importance,
    );
    // a &'static str per carrier, for the notes of inherited values
    let origin: &'static str = CARRIER_NAMES[usize::from(id.saturating_sub(1)).min(15)];
    let mut programs = Vec::new();
    let mut budget = Budget::new(rate_bps, cfg.null_floor);
    for p in &c.program {
        let prog = p.get_ref();
        let number = *prog.number.get_ref();
        let ploc = cloc
            .key("program")
            .key(number)
            .at(p.span())
            .service(prog.id.get_ref());
        let program_keys = inherit_of(
            &prog.video,
            &prog.audio,
            &prog.standby_input,
            &prog.captions,
            &prog.passthrough,
            &prog.importance,
        );
        let levels = Levels {
            at: [
                (&program_keys, ""),
                (&carrier_keys, origin),
                (&f.defaults, "[defaults]"),
            ],
        };
        let plan = program(cx, &ploc, prog, &levels, cfg, seen, users, &mut budget)?;
        programs.push(plan);
    }
    // The PCR interval is the most between two PCRs on the wire (H.222.0 §2.7.2), and the
    // mux refuses one this carrier cannot keep (`tb_mux::min_pcr_interval`: a PCR that is
    // due may wait a slot for each program and for room in its video transport buffer).
    for p in &programs {
        let least = tb_mux::min_pcr_interval(rate, programs.len(), p.mux_video(0).rx_bps);
        if cfg.pcr_ms * 27_000 < least {
            return Err(cloc.err(format!(
                "tuning.output.pcr_interval_ms = {} is shorter than carrier {id} keeps at {} \
                 bit/s with {} programs: at least {} ms (H.222.0 §2.7.2)",
                cfg.pcr_ms,
                rate.bps(),
                programs.len(),
                least.div_ceil(27_000),
            )));
        }
    }
    budget.finish(cloc, &programs, cfg)?;
    let lineup = Carrier::new(tsid, programs.iter().map(|p| p.psip.clone()).collect())
        .map_err(|e| cloc.wrap(e))?;
    Ok(CarrierPlan {
        id: crate::ids::CarrierId::new(id),
        rate,
        destination,
        lineup,
        programs,
        interface,
        video_pool_ts: budget.video_pool_ts,
        budget: budget.lines,
    })
}

const CARRIER_NAMES: [&str; 16] = [
    "carrier 1",
    "carrier 2",
    "carrier 3",
    "carrier 4",
    "carrier 5",
    "carrier 6",
    "carrier 7",
    "carrier 8",
    "carrier 9",
    "carrier 10",
    "carrier 11",
    "carrier 12",
    "carrier 13",
    "carrier 14",
    "carrier 15",
    "carrier 16",
];

/// A carrier's budget as it is added up, line by line (the explained plan prints it, and a
/// budget error shows it).
struct Budget {
    lines: Vec<BudgetLine>,
    usable: u64,
    fixed: u64,
    video: u64,
    video_pool_ts: u64,
}

impl Budget {
    fn new(rate: u64, null_floor: f64) -> Self {
        let usable = (rate as f64 * (1.0 - null_floor)) as u64;
        Budget {
            lines: vec![
                BudgetLine::new("carrier rate", rate as i64),
                BudgetLine::new(
                    format!("null floor ({:.1} %)", null_floor * 100.0),
                    -((rate - usable) as i64),
                ),
            ],
            usable,
            fixed: 0,
            video: 0,
            video_pool_ts: 0,
        }
    }

    fn audio(&mut self, what: String, bps: u64) {
        self.fixed += bps;
        self.lines.push(BudgetLine::new(what, -(bps as i64)));
    }

    fn video(&mut self, what: String, bps: u64) {
        self.video += bps;
        self.lines.push(BudgetLine::new(what, -(bps as i64)));
    }

    /// Tables, the totals, and the check; with the statmux and video passthrough, the worst
    /// case of the pool.
    fn finish(
        &mut self,
        cloc: &Loc,
        programs: &[ProgramPlan],
        cfg: Cfg<'_>,
    ) -> Result<(), ConfigError> {
        self.fixed += tb_mux::TABLE_BUDGET_BPS;
        self.lines.push(BudgetLine::new(
            "tables (PAT, PMTs, PSIP and the guide)",
            -(tb_mux::TABLE_BUDGET_BPS as i64),
        ));
        self.video_pool_ts = self.usable.saturating_sub(self.fixed);
        let left = self.usable as i64 - (self.fixed + self.video) as i64;
        self.lines.push(BudgetLine::new(
            if left >= 0 { "left" } else { "SHORT BY" },
            left,
        ));
        if left < 0 {
            return Err(cloc.err(format!(
                "the programs need {} bit/s and the carrier has {} after the null floor; lower \
                 max_kbps (or min_kbps with the statmux), audio rates, or move a program:\n{}",
                self.fixed + self.video,
                self.usable,
                render_budget(&self.lines)
            )));
        }
        if cfg.statmux && programs.iter().any(|p| p.passthrough.is_some()) {
            let overhead = video_overhead_ts(programs, cfg.pcr_ms);
            let pool = pool_es(self.video_pool_ts, overhead);
            let params: Vec<tb_statmux::ProgramParams> = programs
                .iter()
                .map(|p| tb_statmux::ProgramParams {
                    min_bps: p.min_bps,
                    max_bps: p.max_bps,
                    weight: p.weight,
                })
                .collect();
            let ceilings: Vec<Option<u64>> = programs
                .iter()
                .map(|p| p.passthrough.map(|_| p.max_bps))
                .collect();
            tb_statmux::check_worst_case(pool, &params, &ceilings).map_err(|e| {
                cloc.err(format!(
                    "with video passthrough the statmux must be able to fund every passing \
                     program at its max_kbps beside the others' min_kbps: {e}"
                ))
            })?;
        }
        Ok(())
    }
}

#[allow(clippy::too_many_arguments, reason = "one program's whole context")]
fn program(
    cx: &mut Cx,
    ploc: &Loc,
    p: &schema::ProgramKeys,
    lv: &Levels<'_>,
    cfg: Cfg<'_>,
    seen: &mut Seen,
    users: &mut BTreeMap<String, Vec<(String, &'static str)>>,
    budget: &mut Budget,
) -> Result<ProgramPlan, ConfigError> {
    let n = *p.number.get_ref();
    let service = p.id.get_ref().clone();
    let nloc = ploc.of("number", &p.number);
    let number = ProgramNumber::new(n).ok_or_else(|| nloc.err("0: program numbers are 1..=6"))?;
    within(&nloc, n, 1..=6, "")?;
    if !seen.services.insert(service.clone()) {
        return Err(ploc.of("id", &p.id).err("this program id is used twice"));
    }
    let base = 0x30 + 0x10 * (n - 1);
    // identity
    let (st, l) = cx.or(
        &ploc.key("service_type"),
        &p.service_type,
        "digital_tv".to_owned(),
    );
    let service_type = match one_of(&l, &st, &["digital_tv", "parameterized"])? {
        "parameterized" => ServiceType::Parameterized,
        _ => ServiceType::DigitalTv,
    };
    let parameterized = service_type == ServiceType::Parameterized;
    let vloc = ploc.of("virtual_channel", &p.virtual_channel);
    let channel = ChannelNumber::parse(p.virtual_channel.get_ref())
        .ok_or_else(|| vloc.err("not major.minor (\"20.1\")"))?;
    if !seen.channels.insert(channel) {
        return Err(vloc.err(format!("channel {channel} is used twice")));
    }
    let sloc = ploc.of("source_id", &p.source_id);
    let source_id =
        SourceId::new(*p.source_id.get_ref()).ok_or_else(|| sloc.err("must be 1..=4095"))?;
    if !seen.source_ids.insert(source_id) {
        return Err(sloc.err("this source_id is used twice"));
    }
    let short_name = ShortName::new(p.short_name.get_ref()).map_err(|_| {
        ploc.of("short_name", &p.short_name).err(format!(
            "{:?}: 1 to 7 characters, no NUL (a character outside the Basic Multilingual \
             Plane, such as an emoji, counts as two)",
            p.short_name.get_ref()
        ))
    })?;
    // inputs
    let live = p
        .live_input
        .as_ref()
        .map(|s| (s.get_ref().clone(), ploc.of("live_input", s)));
    let standby_v = lv.get(|i| i.standby_input.as_ref());
    let standby = standby_v.map(|(s, _)| {
        (
            s.get_ref().clone(),
            inherited(ploc, "standby_input", standby_v),
        )
    });
    for ((id, l), role) in live
        .iter()
        .map(|x| (x, "live"))
        .chain(standby.iter().map(|x| (x, "standby")))
    {
        if !cfg.inputs.contains_key(id) {
            return Err(l.err(format!("no input has the id {id:?}")));
        }
        users
            .entry(id.clone())
            .or_default()
            .push((service.clone(), role));
    }
    // video
    let fv = lv.video(|v| &v.format);
    let floc = inherited(ploc, "video.format", fv);
    // (none set at any level: 480i, the format six programs fit a carrier in; until
    // 2026-12-08 a refusal whose words were the file's keys, which the web UI does not show)
    let format = match fv {
        Some((s, _)) => format_of(&floc, s.get_ref())?,
        None => {
            cx.derived(
                &floc,
                "480i",
                "none set: the format six programs fit a carrier in",
            );
            Format::F480i
        }
    };
    let fl = lv.video(|v| &v.film);
    let film = fl.is_some_and(|(s, _)| *s.get_ref());
    let codec = codec_plan(cx, ploc, lv, format, cfg.delay_ms, film)?;
    let mk = lv.video(|v| &v.max_kbps);
    let mloc = inherited(ploc, "video.max_kbps", mk);
    // (none set at any level: by the format's height, as the example sets them, within the
    // codec's limit)
    let max_kbps = match mk {
        Some((v, _)) => *v.get_ref(),
        None => {
            let by_height = match format.size().1 {
                h if h >= 1080 => 15_000,
                h if h >= 720 => 10_000,
                _ => 4_000,
            };
            let k = by_height.min(codec.max_bps(format) / 1000);
            cx.derived(
                &mloc,
                k,
                format!("none set: the usual ceiling of {}", format.name()),
            );
            k
        }
    };
    let max_bps = max_kbps * 1000;
    if max_bps < 1_000_000 || max_bps > codec.max_bps(format) {
        return Err(mloc.err(format!(
            "{max_kbps} kbit/s: {} in {} takes 1000 to {} kbit/s (1 to {} Mb/s)",
            format.name(),
            codec.codec().name(),
            codec.max_bps(format) / 1000,
            codec.max_bps(format) / 1_000_000
        )));
    }
    let vbv_bits = codec.vbv_bits(format, max_bps);
    // audio
    let audio_v = lv.get(|i| i.audio.as_ref());
    // (no level sets `audio`: one track that takes the input's main audio in its layout,
    // `layout = "auto"`; `audio = []` set somewhere is a program without sound. Until
    // 2026-12-08 a program none set was silent, unsaid)
    let follow: Vec<S<AudioKeys>> = vec![toml::Spanned::new(
        0..0,
        AudioKeys {
            layout: Some(toml::Spanned::new(0..0, "auto".to_owned())),
            ..AudioKeys::default()
        },
    )];
    if audio_v.is_none() {
        cx.derived(
            &ploc.key("audio"),
            "one track, layout auto",
            "none set: the input's main audio, in its layout",
        );
    }
    let tracks: &[S<AudioKeys>] = audio_v.map_or(follow.as_slice(), |(a, _)| a.as_slice());
    let aorigin = audio_v.map_or("", |(_, o)| o);
    if tracks.len() > 3 {
        return Err(ploc
            .key("audio")
            .err(format!("{} tracks: at most 3", tracks.len())));
    }
    let pass_all = lv.get(|i| i.passthrough.as_ref());
    let pass_default = pass_all.is_some_and(|(s, _)| *s.get_ref());
    let svc_kind = if parameterized {
        tb_ac3::broadcast::ServiceType::Parameterized
    } else {
        tb_ac3::broadcast::ServiceType::DigitalTelevision
    };
    let mut audio = Vec::new();
    let mut ps_audio = Vec::new();
    for (k, a) in tracks.iter().enumerate() {
        let aloc = ploc.key("audio").nth(k + 1).at(a.span()).set_in(aorigin);
        let (plan, desc) = track(
            cx,
            &aloc,
            k,
            a.get_ref(),
            parameterized,
            svc_kind,
            pass_default && live.is_some(),
            live.is_some(),
            pass_all.map(|(_, o)| o),
        )?;
        budget.audio(
            format!("program {n} audio {} ({} kbit/s)", k + 1, plan.kbps),
            audio_ts_bps(plan.kbps),
        );
        ps_audio.push(Audio {
            pid: EsPid::new(base + 4 + k as u16).map_err(|e| aloc.wrap(e))?,
            codec: desc,
            audio_type: 0,
            component_name: a.get_ref().label.as_ref().map(|s| Mss::eng(s.get_ref())),
            max_channels: tb_psip::descriptor::MaxChannels::new(plan.channels)
                .ok_or_else(|| aloc.err("audio channels"))?,
        });
        audio.push(plan);
    }
    if !parameterized && !audio.is_empty() && !audio.iter().any(|a| a.codec == tb_ac3::Codec::Ac3) {
        return Err(ploc.key("audio").err(
            "every audio track is E-AC-3, and service_type \"digital_tv\" needs an AC-3 main \
             track (A/53-3 §5.1.3.1): add a track with codec = \"ac3\", or set service_type = \
             \"parameterized\"",
        ));
    }
    // captions
    let cfrom = lv.captions(|c| &c.from);
    let cloc = inherited(ploc, "captions.from", cfrom);
    let from = match cfrom {
        Some((s, _)) if s.get_ref() == "file" => {
            return Err(cloc.err(
                "\"file\" is not a source: give the subtitle file to its file input \
                 ([[input.file]] subtitles) and use \"auto\" or \"input_subtitles\"",
            ));
        }
        Some((s, _)) => one_of(
            &cloc,
            s.get_ref(),
            &["auto", "off", "input", "input_subtitles"],
        )?,
        None => "auto",
    };
    let captions_from = match from {
        "off" => CaptionsFrom::Off,
        "input" => CaptionsFrom::Input,
        "input_subtitles" => CaptionsFrom::InputSubtitles,
        _ => CaptionsFrom::Auto,
    };
    // (the live input's subtitle files: text subtitle tracks of it, GUIDE §5 "Files")
    let subtitle_files: Vec<crate::config::SubtitleFile> = live
        .as_ref()
        .and_then(|(id, _)| cfg.input_plans.iter().find(|i| i.id() == id))
        .map(|i| match i {
            InputPlan::File { subtitles, .. } => subtitles.clone(),
            _ => Vec::new(),
        })
        .unwrap_or_default();
    // The program's caption services (GUIDE "Captions"): service 1 on CC1 and CEA-708 service
    // 1, service 2 on CC3 and service 2, services 3 to 6 on CEA-708 alone
    // (`captioner::track_of`); each in its language, from the live input's text subtitle
    // track it names. With `input` and `off` the list gives the languages of the input's own.
    let sv = lv.captions(|c| &c.services);
    let sloc = inherited(ploc, "captions.services", sv);
    let given: Vec<(Loc, &schema::CaptionServiceKeys)> = match sv {
        Some((s, _)) => s
            .get_ref()
            .iter()
            .enumerate()
            .map(|(k, e)| (sloc.nth(k + 1).at(e.span()), e.get_ref()))
            .collect(),
        None => Vec::new(),
    };
    if sv.is_some() && given.is_empty() {
        return Err(sloc.err("at least one service; for no captions, from = \"off\""));
    }
    if given.len() > crate::captioner::MAX_SERVICES {
        return Err(sloc.err(format!(
            "{} services: at most {} (CEA-708's standard services 1 to 6, CTA-708-E §6.1)",
            given.len(),
            crate::captioner::MAX_SERVICES
        )));
    }
    let mut caption_services: Vec<crate::config::SubtitlePick> = Vec::new();
    let mut caption_langs: Vec<Lang> = Vec::new();
    for (l, e) in &given {
        let lang = match &e.language {
            Some(v) => language(&l.of("language", v), v.get_ref())?,
            None => Lang::ENG,
        };
        let input_track = match &e.input_track {
            Some(n) if *n.get_ref() == 0 => {
                return Err(l
                    .of("input_track", n)
                    .err("input_track counts the input's text subtitle tracks from 1"));
            }
            Some(n) if !matches!(from, "input_subtitles" | "auto") => {
                return Err(l.of("input_track", n).err(format!(
                    "a subtitle track with captions.from = {from:?}: set captions.from = \
                     \"input_subtitles\" or \"auto\""
                )));
            }
            Some(n) => Some(*n.get_ref()),
            None => None,
        };
        let pick = crate::config::SubtitlePick {
            language: lang.bytes(),
            input_track,
        };
        if caption_services.contains(&pick) {
            return Err(l.err(
                "two services take the same track: give each its own language or input_track",
            ));
        }
        caption_services.push(pick);
        caption_langs.push(lang);
    }
    if given.is_empty() {
        caption_services.push(crate::config::SubtitlePick {
            language: Lang::ENG.bytes(),
            input_track: None,
        });
        caption_langs.push(Lang::ENG);
    }
    if from == "input_subtitles" && live.is_none() {
        return Err(cloc.err("\"input_subtitles\" needs a live_input"));
    }
    // A subtitle file of caption bytes (SCC, MCC) carries its own channels and services: the
    // program's one service may take it, not one of several. The files are the input's first
    // tracks, so which file a service names is known here (`config::resolve`, without the
    // fallback that only a program's one service has).
    if caption_services.len() > 1 && matches!(from, "input_subtitles" | "auto") {
        let langs: Vec<Option<[u8; 3]>> = subtitle_files.iter().map(|f| f.language).collect();
        for (k, r) in crate::config::resolve(&caption_services, &langs)
            .iter()
            .enumerate()
        {
            let Some((f, _)) = r else { continue };
            let bytes = std::fs::read_to_string(&subtitle_files[*f].path)
                .ok()
                .and_then(|t| tb_captions::bytes::sniff(&t));
            if bytes.is_some() {
                return Err(given[k].0.err(format!(
                    "{} is caption bytes (SCC or MCC) with its own channels: one service only",
                    subtitle_files[*f].path.display()
                )));
            }
        }
    }
    // The caption services the program may announce: its PMT is held to its size with them
    // (`tb_psip::lineup::Carrier::new`), and it announces those it sends as it sends them
    // (`tb_psip::build::OnAir::captions`, `crate::captions`). Those it makes from text tracks:
    // each service's channel and CEA-708 service (`captioner::sent_of`). A subtitle file of
    // caption bytes sends what it carries, told by its content as the captioner tells it (an
    // SCC file is CEA-608 alone); a file not readable now is announced as any subtitle file
    // (the check of the paths says it cannot be read). The input's own: both fields and the
    // standard services.
    use tb_captions::switch::Services;
    let made = (0..caption_services.len()).fold(Services::NONE, |a, i| {
        a.union(crate::captioner::sent_of(i).services)
    });
    let bytes: Vec<Services> = subtitle_files
        .iter()
        .filter_map(|f| std::fs::read_to_string(&f.path).ok())
        .filter_map(|t| tb_captions::bytes::parse(&t))
        .map(|b| b.sent().services)
        .collect();
    let services = match captions_from {
        CaptionsFrom::Off => Services::NONE,
        CaptionsFrom::InputSubtitles => bytes.iter().fold(made, |a, b| a.union(*b)),
        // (the input's own: both fields and the standard services; with auto, its text
        // tracks' are among them)
        CaptionsFrom::Input | CaptionsFrom::Auto => Services {
            field: [true, true],
            dtvcc: 0x3F,
        },
    };
    let captions = crate::config::caption_services(services, &caption_langs);
    let psip = Program {
        number,
        pmt_pid: EsPid::new(base).map_err(|e| ploc.wrap(e))?,
        video: Video {
            pid: EsPid::new(base + 1).map_err(|e| ploc.wrap(e))?,
            codec: VideoCodec::Mpeg2,
            captions,
            leak_valid: false,
        },
        audio: ps_audio,
        rating: None,
        channel: Channel {
            number: channel,
            short_name,
            long_name: p.long_name.as_ref().map(|s| Mss::eng(s.get_ref())),
            source_id,
            service_type,
            hidden: false,
            hide_guide: false,
            etm: EtmLocation::None,
        },
    };
    // the statmux's keys
    let mn = lv.video(|v| &v.min_kbps);
    let wt = lv.video(|v| &v.weight);
    if !cfg.statmux {
        for (k, v) in [
            ("video.min_kbps", mn.is_some()),
            ("video.weight", wt.is_some()),
        ] {
            if v {
                cx.warnings.push(format!(
                    "{}: {k} has no effect while the statmux is off",
                    ploc.path()
                ));
            }
        }
    }
    // (the default is settled below, with the program's formats: `start_floor`)
    let min_bps = match mn {
        Some((s, _)) => s.get_ref() * 1000,
        None => (max_bps / 4).max(1_000_000),
    };
    if min_bps == 0 || min_bps > max_bps {
        return Err(
            inherited(ploc, "video.min_kbps", mn).err(format!("must be 1..=max_kbps ({max_kbps})"))
        );
    }
    let weight = match wt {
        Some((s, _)) => *s.get_ref(),
        None => 1.0,
    };
    if weight.is_nan() || weight <= 0.0 {
        return Err(inherited(ploc, "video.weight", wt).err("must be positive"));
    }
    // ladder
    let mut ladder = vec![format];
    let ld = lv.video(|v| &v.ladder);
    let lloc = inherited(ploc, "video.ladder", ld);
    match ld {
        None => ladder = default_ladder(format, codec, cfg.ladder_1440),
        Some((list, _)) => {
            for s in list.get_ref() {
                let f = rung_of(&lloc, s)?;
                if let CodecPlan::H264 { .. } = codec
                    && f.h264().is_none()
                {
                    return Err(lloc.err(format!("{s} is not an H.264 format of SCTE 128-1")));
                }
                let (w, _) = f.size();
                let (lw, _) = ladder[ladder.len() - 1].size();
                if w >= lw || ladder.contains(&f) {
                    return Err(lloc.err(format!(
                        "{:?}: each format smaller than the one before",
                        list.get_ref()
                    )));
                }
                ladder.push(f);
            }
        }
    }
    // passthrough of the video
    let vp = lv.video(|v| &v.passthrough);
    let video_pass = match vp {
        Some((s, _)) => *s.get_ref(),
        None => pass_default,
    };
    let vbv = lv.video(|v| &v.vbv_delay);
    let passthrough = if video_pass {
        if live.is_none() {
            let why = match (vp, pass_all) {
                (Some(_), _) => inherited(ploc, "video.passthrough", vp),
                (None, pa) => inherited(ploc, "passthrough", pa),
            };
            return Err(
                why.err("passthrough needs a live input: set live_input, or passthrough = false")
            );
        }
        let vbv_delay = match (vbv, codec) {
            (None, _) => tb_passthrough::VbvDelay::Accept,
            (Some((s, _)), CodecPlan::Mpeg2) => match one_of(
                &inherited(ploc, "video.vbv_delay", vbv),
                s.get_ref(),
                &["accept", "strict"],
            )? {
                "strict" => tb_passthrough::VbvDelay::Strict,
                _ => tb_passthrough::VbvDelay::Accept,
            },
            (Some(_), _) => {
                return Err(inherited(ploc, "video.vbv_delay", vbv)
                    .err("vbv_delay is for codec = \"mpeg2\" only"));
            }
        };
        Some(VideoPassPlan { vbv_delay })
    } else {
        None
    };
    let mut psip = psip;
    psip.video.leak_valid = codec == CodecPlan::Mpeg2
        && passthrough.is_some_and(|v| v.vbv_delay == tb_passthrough::VbvDelay::Accept);
    let rs = lv.video(|v| &v.raster);
    let raster_source = match rs {
        Some((s, _)) => {
            one_of(
                &inherited(ploc, "video.raster", rs),
                s.get_ref(),
                &["input", "format"],
            )? == "input"
        }
        None => true,
    };
    // the display aspect of its 480-line frames: a fixed one is the shape of its 480-line
    // formats from the start (SPEC §9.4.3)
    let av = lv.video(|v| &v.aspect);
    let aspect = match av {
        Some((s, _)) => match one_of(
            &inherited(ploc, "video.aspect", av),
            s.get_ref(),
            &["input", "4:3", "16:9"],
        )? {
            "4:3" => AspectPlan::Fixed(DisplayAspect::FourByThree),
            "16:9" => AspectPlan::Fixed(DisplayAspect::SixteenByNine),
            _ => AspectPlan::Input,
        },
        None => AspectPlan::Input,
    };
    if let AspectPlan::Fixed(a) = aspect {
        for f in ladder.iter_mut() {
            *f = f.shaped(a).unwrap_or(*f);
        }
    }
    let format = ladder[0];
    let imp = lv.get(|i| i.importance.as_ref());
    seen.next_program = seen.next_program.max(1);
    let id = crate::ids::ProgramId::new(seen.next_program);
    seen.next_program += 1;
    let mut plan = ProgramPlan {
        audio_follows: audio_v.is_none(),
        id,
        service: service.clone(),
        psip,
        format,
        codec,
        max_bps,
        min_bps,
        weight,
        vbv_bits,
        priority: imp.map_or(0, |(s, _)| *s.get_ref()),
        audio,
        live: live.map(|(s, _)| s),
        subtitle_files,
        caption_services,
        caption_languages: caption_langs,
        captions_from,
        standby: standby.map(|(s, _)| s),
        ladder,
        passthrough,
        raster_source,
        aspect,
        rung: Rung::default(),
        film,
        motion_neighbors: cfg.motion_neighbors,
    };
    h264_checks(ploc, &mut plan, cfg.pcr_ms)?;
    // The floor is a rate a session may start with (the statmux grants a program its floor at
    // a start, a join, a format step, a return from passthrough): it carries the first
    // picture of every format the program may open an MPEG-2 session in.
    let (need, at) = start_floor(&plan).map_err(|e| mloc.err(e))?;
    match mn {
        Some(_) if cfg.statmux && plan.min_bps < need => {
            return Err(inherited(ploc, "video.min_kbps", mn).err(format!(
                "{}: a {} session cannot start below {} kbit/s at max_kbps {max_kbps}: {} or \
                 more, or leave it out",
                plan.min_bps / 1000,
                at.name(),
                need.div_ceil(1000),
                need.div_ceil(1000),
            )));
        }
        Some(_) => {}
        None => {
            let raised = plan.min_bps < need;
            // (within the ceiling: a session opens at it, so it is at least `need`)
            plan.min_bps = plan.min_bps.max(need.div_ceil(1000) * 1000);
            if cfg.statmux {
                cx.derived(
                    &ploc.key("video.min_kbps"),
                    plan.min_bps / 1000,
                    if raised {
                        format!(
                            "what the first picture of a {} session needs (more than a quarter \
                             of max_kbps)",
                            at.name()
                        )
                    } else {
                        "a quarter of max_kbps, 1000 at least".to_owned()
                    },
                );
            }
        }
    }
    let v = if cfg.statmux {
        plan.ts_bps_for(plan.min_bps, cfg.pcr_ms)
    } else {
        plan.video_ts_bps(cfg.pcr_ms)
    };
    budget.video(
        format!(
            "program {n} video {} ({} kbit/s {})",
            format.name(),
            if cfg.statmux {
                plan.min_bps
            } else {
                plan.max_bps
            } / 1000,
            if cfg.statmux { "floor" } else { "ceiling" }
        ),
        v,
    );
    Ok(plan)
}

/// The lowest rate at which every MPEG-2 session the program may open carries its first
/// picture, and the format that needs it: the largest
/// [`tb_m2v_encoder::tick::start_floor`] over the formats of its ladder and, where it follows
/// its input's raster, their rasters (each with the ceiling and buffer the program has in it,
/// [`ProgramPlan::at`]; the session as the server opens it, `video::session_config`). 0 for
/// an H.264 program, whose encoder has its own buffer model. An error where a session could
/// not be opened at all.
fn start_floor(plan: &ProgramPlan) -> Result<(u64, Format), String> {
    let mut need = (0, plan.format);
    if plan.codec != CodecPlan::Mpeg2 {
        return Ok(need);
    }
    for f in &plan.ladder {
        let rasters: &[Format] = if plan.raster_source { f.rasters() } else { &[] };
        for f in rasters.iter().chain([f]) {
            let c = crate::video::session_config(&plan.at(*f), 0, 1);
            let lo = tb_m2v_encoder::tick::start_floor(&c)
                .map_err(|e| format!("a {} session: {e}", f.name()))?;
            if lo > need.0 {
                need = (lo, *f);
            }
        }
    }
    Ok(need)
}

/// An ISO 639-2 language code.
fn language(loc: &Loc, code: &str) -> Result<Lang, ConfigError> {
    if !crate::iso639::is_code(code) {
        return Err(loc.err(format!(
            "{code:?} is not an ISO 639-2 code (three lower-case letters such as \"eng\")"
        )));
    }
    Lang::new(code).map_err(|e| loc.wrap(e))
}

/// The audio tracks of a program whose audio follows its live input
/// ([`ProgramPlan::audio_follows`], SPEC §8.3) when the input carries audio streams in the
/// languages `langs` (in its order; `None`: a stream without one): one track per stream, at
/// most three, each `layout = "auto"` in its stream's language (else English), the first the
/// input's main audio (the routing's rules), each other the input's stream at its place
/// (`input_track`). Made as the file's tracks are (`track`), with the program's service type
/// and passthrough, on its PIDs (+4, +5, +6). With no stream: the one track of the file.
pub fn follow_audio(
    plan: &ProgramPlan,
    langs: &[Option<[u8; 3]>],
) -> Result<(Vec<AudioPlan>, Vec<Audio>), String> {
    let mut cx = Cx {
        notes: Vec::new(),
        warnings: Vec::new(),
    };
    let root = Loc::root(Lines::of(""));
    let ploc = root
        .key("carrier")
        .key("program")
        .key(&plan.service)
        .key("audio");
    let first = plan.audio.first().ok_or("the program has no audio track")?;
    let svc = first.service;
    let parameterized = svc == tb_ac3::broadcast::ServiceType::Parameterized;
    let pass = first.passthrough.is_some();
    let base = plan.psip.pmt_pid.pid().get();
    let n = langs.len().clamp(1, 3);
    let mut plans = Vec::new();
    let mut entries = Vec::new();
    for k in 0..n {
        let lang = langs
            .get(k)
            .copied()
            .flatten()
            .and_then(|b| std::str::from_utf8(&b).ok().map(str::to_owned))
            .filter(|c| crate::iso639::is_code(c));
        let keys = AudioKeys {
            language: lang.map(|l| toml::Spanned::new(0..0, l)),
            layout: Some(toml::Spanned::new(0..0, "auto".to_owned())),
            input_track: (k > 0)
                .then(|| toml::Spanned::new(0..0, u8::try_from(k + 1).unwrap_or(3))),
            ..AudioKeys::default()
        };
        let aloc = ploc.nth(k + 1);
        let (p, desc) = track(
            &mut cx,
            &aloc,
            k,
            &keys,
            parameterized,
            svc,
            pass,
            plan.live.is_some(),
            None,
        )
        .map_err(|e| e.to_string())?;
        entries.push(Audio {
            pid: EsPid::new(base + 4 + k as u16).map_err(|e| e.to_string())?,
            codec: desc,
            audio_type: 0,
            component_name: None,
            max_channels: tb_psip::descriptor::MaxChannels::new(p.channels)
                .ok_or("audio channels")?,
        });
        plans.push(p);
    }
    Ok((plans, entries))
}

/// One audio track: its plan and its PMT descriptor.
#[allow(clippy::too_many_arguments, reason = "one track's whole context")]
fn track(
    cx: &mut Cx,
    aloc: &Loc,
    k: usize,
    a: &AudioKeys,
    parameterized: bool,
    service: tb_ac3::broadcast::ServiceType,
    pass_default: bool,
    has_live: bool,
    pass_origin: Option<&'static str>,
) -> Result<(AudioPlan, AudioCodec), ConfigError> {
    let (lang_s, l) = cx.or(&aloc.key("language"), &a.language, "eng".to_owned());
    let lang = language(&l, &lang_s)?;
    let (codec_s, cl) = cx.or(&aloc.key("codec"), &a.codec, "ac3".to_owned());
    let codec = match one_of(&cl, &codec_s, &["ac3", "eac3"])? {
        "eac3" => tb_ac3::Codec::Eac3,
        _ => tb_ac3::Codec::Ac3,
    };
    let (layout, ll) = cx.or(&aloc.key("layout"), &a.layout, "stereo".to_owned());
    let layout = one_of(&ll, &layout, &["mono", "stereo", "5.1", "7.1", "auto"])?;
    let (channels, acmod) = match layout {
        "mono" => (1u8, 1u8),
        "stereo" => (2, 2),
        "5.1" => (6, 7),
        "auto" if codec == tb_ac3::Codec::Eac3 && parameterized => (8, 7),
        "auto" => (6, 7),
        _ => (8, 7),
    };
    if layout == "7.1" && codec != tb_ac3::Codec::Eac3 {
        return Err(
            ll.err("\"7.1\" needs codec = \"eac3\": AC-3 codes at most 5.1 (A/52 §5.4.2.3)")
        );
    }
    if layout == "7.1" && !parameterized {
        return Err(ll.err(
            "\"7.1\" needs service_type = \"parameterized\" on the program: \"digital_tv\" \
             allows at most 5.1 (A/53-6 §7.1.5)",
        ));
    }
    // the rate: given, or by the layout (the widest mode's for auto)
    let kbps = match &a.rate_kbps {
        Some(r) => *r.get_ref(),
        None => {
            let r = match channels {
                1 => 96,
                2 => 192,
                6 => 384,
                _ => 768,
            };
            cx.derived(
                &aloc.key("rate_kbps"),
                r,
                format!("the rate of layout {layout:?}"),
            );
            r
        }
    };
    let rl = match &a.rate_kbps {
        Some(r) => aloc.of("rate_kbps", r),
        None => aloc.key("rate_kbps"),
    };
    let idx = match codec {
        tb_ac3::Codec::Ac3 => AC3_RATES
            .iter()
            .position(|&r| r == kbps)
            .filter(|&i| i <= 15)
            .ok_or_else(|| {
                rl.err(format!(
                    "{kbps} is not an AC-3 rate up to 448 (A/52 Table 5.18): {}",
                    AC3_RATES[..16]
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
            })?,
        tb_ac3::Codec::Eac3 => {
            let (min, max) = if channels == 8 {
                (EAC3_SEVEN_ONE_MIN_KBPS, EAC3_SEVEN_ONE_MAX_KBPS)
            } else {
                (32, EAC3_MAX_KBPS)
            };
            within(
                &rl,
                kbps,
                min..=max,
                &format!(" kbit/s for E-AC-3 {layout}"),
            )?;
            0
        }
    };
    let auto = layout == "auto";
    if a.input_track.as_ref().is_some_and(|t| *t.get_ref() == 0) {
        return Err(aloc.key("input_track").err("counts from 1"));
    }
    let plan = AudioPlan {
        lang,
        codec,
        channels,
        kbps,
        input_track: a.input_track.as_ref().map(|t| *t.get_ref()),
        auto,
        mode_kbps: match (auto, channels) {
            (true, 8) => [kbps.min(96), kbps.min(192), kbps.min(EAC3_MAX_KBPS), kbps],
            (true, _) => [kbps.min(96), kbps.min(192), kbps, kbps],
            _ => [kbps; 4],
        },
        service,
        passthrough: None,
    };
    let mut widest = None;
    for &m in plan.modes() {
        let cfg = plan.encoder_config(m).map_err(|e| {
            rl.err(format!(
                "{codec_s} {layout} at {} kbit/s cannot be coded: {e}",
                plan.kbps_for(m)
            ))
        })?;
        widest = Some(cfg);
    }
    let priority = if k == 0 { 1 } else { 2 };
    let (codec_desc, described) = match widest {
        Some(tb_ac3::AnyConfig::Eac3(_) | tb_ac3::AnyConfig::Eac3SevenOne(_)) => {
            let f = plan
                .eac3_fields(usize::from(channels))
                .ok_or_else(|| aloc.err("no E-AC-3 descriptor for its stream"))?;
            (
                AudioCodec::Eac3(Eac3Descriptor {
                    audio_service_type: f.audio_service_type,
                    number_of_channels: f.number_of_channels,
                    main: Some((k as u8, priority)),
                    asvc: None,
                    lang,
                }),
                tb_passthrough::Described {
                    rate: tb_passthrough::DescribedRate::AtMost(kbps * 1000),
                    bsmod: f.audio_service_type,
                    channels: if auto {
                        let code = |c: usize| plan.eac3_fields(c).map(|f| f.number_of_channels);
                        let n = f.number_of_channels;
                        let five = code(6).unwrap_or(n);
                        tb_passthrough::DescribedChannels::Eac3Any([
                            code(1).unwrap_or(n),
                            code(2).unwrap_or(n),
                            five,
                            if channels == 8 {
                                code(8).unwrap_or(n)
                            } else {
                                five
                            },
                        ])
                    } else {
                        tb_passthrough::DescribedChannels::Eac3(f.number_of_channels)
                    },
                },
            )
        }
        _ => (
            AudioCodec::Ac3(Ac3Descriptor {
                bit_rate_index: idx as u8,
                surround_mode: 0,
                bsmod: 0,
                acmod,
                max_channels: auto.then_some(6),
                rate_upper_limit: auto,
                mainid: k as u8,
                priority,
                asvcflags: 0,
                lang,
            }),
            tb_passthrough::Described {
                rate: if auto {
                    tb_passthrough::DescribedRate::AtMost(kbps * 1000)
                } else {
                    tb_passthrough::DescribedRate::Exactly(kbps * 1000)
                },
                bsmod: 0,
                channels: if auto {
                    tb_passthrough::DescribedChannels::AtMost(6)
                } else {
                    tb_passthrough::DescribedChannels::Acmod(acmod)
                },
            },
        ),
    };
    let passes = match &a.passthrough {
        Some(s) => *s.get_ref(),
        None => pass_default,
    };
    let passthrough = match (passes, &a.trusted_dialnorm) {
        (false, None) => None,
        (false, Some(d)) => {
            return Err(aloc
                .of("trusted_dialnorm", d)
                .err("is for a track that passes (passthrough = true)"));
        }
        (true, d) => {
            if !has_live {
                let at = match (&a.passthrough, pass_origin) {
                    (Some(s), _) => aloc.of("passthrough", s),
                    (None, Some(o)) => aloc.key("passthrough").set_in(o),
                    (None, None) => aloc.key("passthrough"),
                };
                return Err(at.err("passthrough needs a live input"));
            }
            let dialnorm = match d {
                None => tb_passthrough::DialnormPolicy::default(),
                Some(r) => {
                    let [lo, hi] = *r.get_ref();
                    if !((1..=31).contains(&lo) && (lo..=31).contains(&hi)) {
                        return Err(aloc
                            .of("trusted_dialnorm", r)
                            .err("[low, high] within 1..=31; one value is [v, v]"));
                    }
                    if lo == hi {
                        tb_passthrough::DialnormPolicy::Exactly(lo)
                    } else {
                        tb_passthrough::DialnormPolicy::Range(lo, hi)
                    }
                }
            };
            Some(AudioPassPlan {
                dialnorm,
                described,
            })
        }
    };
    Ok((
        AudioPlan {
            passthrough,
            ..plan
        },
        codec_desc,
    ))
}

/// A program's codec and its encoder's settings. `delay_ms` is Δ.
fn codec_plan(
    cx: &mut Cx,
    ploc: &Loc,
    lv: &Levels<'_>,
    format: Format,
    delay_ms: u64,
    film: bool,
) -> Result<CodecPlan, ConfigError> {
    let cv = lv.video(|v| &v.codec);
    let cloc = inherited(ploc, "video.codec", cv);
    let pv = lv.video(|v| &v.preset);
    let tv = lv.video(|v| &v.threads);
    match cv.map_or("mpeg2", |(s, _)| s.get_ref().as_str()) {
        "mpeg2" => {
            if pv.is_some() || tv.is_some() {
                let at = if pv.is_some() {
                    inherited(ploc, "video.preset", pv)
                } else {
                    inherited(ploc, "video.threads", tv)
                };
                return Err(at.err("preset and threads are x264's: for codec = \"h264\""));
            }
            Ok(CodecPlan::Mpeg2)
        }
        "h264" => {
            let ploc2 = inherited(ploc, "video.preset", pv);
            let preset = match pv {
                None => X264Preset::Veryfast,
                Some((name, _)) => X264Preset::ALL
                    .into_iter()
                    .find(|p| p.name() == name.get_ref())
                    .ok_or_else(|| {
                        let names: Vec<&str> = X264Preset::ALL.iter().map(|p| p.name()).collect();
                        ploc2.err(format!("{:?}: one of {}", name.get_ref(), quoted(&names)))
                    })?,
            };
            if format.h264().is_none() {
                return Err(
                    inherited(ploc, "video.format", lv.video(|v| &v.format)).err(format!(
                        "{} is not an H.264 format of SCTE 128-1 Tables 9A-9C",
                        format.name()
                    )),
                );
            }
            let longest = format.longest_halves(film);
            let latency_ms = h264_latency_ms(delay_ms, format.fps(), longest);
            let frames = h264_pictures_in(latency_ms, format.fps(), longest);
            let max = tb_encoder_client::proto::params::MAX_THREADS;
            // x264's delay: its lookahead (at least its B pictures), a picture more for each
            // frame thread, and with frame threads its B pictures and one more again
            // (tb-encworker); it must fit what Δ leaves, in pictures of the longest kind.
            let need = |t: u64| X264_BFRAMES + (t - 1) + if t > 1 { X264_BFRAMES + 1 } else { 0 };
            let fits = |t: u64| {
                latency_ms >= tb_encoder_client::proto::params::MIN_LATENCY_MS && frames >= need(t)
            };
            let tloc = inherited(ploc, "video.threads", tv);
            let threads = match tv {
                Some((t, _)) => {
                    let t = *t.get_ref();
                    if t == 0 || t > max {
                        return Err(tloc.err(format!("{t}: 1..={max}")));
                    }
                    t
                }
                None => {
                    // the most that fit, two at most (each is about a picture of delay more)
                    let t = if fits(2) { 2 } else { 1 };
                    cx.derived(&tloc, t, format!("x264 frame threads that fit what output.delay_ms = {delay_ms} leaves ({latency_ms} ms), two at most"));
                    t
                }
            };
            let t = u64::from(threads);
            if !fits(t) {
                let (n, d) = (u64::from(format.fps().0), u64::from(format.fps().1));
                let wanted = (need(t) * 1000 * d * longest)
                    .div_ceil(2 * n)
                    .max(tb_encoder_client::proto::params::MIN_LATENCY_MS);
                let pictures = if longest > 2 { " (film mode)" } else { "" };
                return Err(tloc.err(format!(
                    "an H.264 encoder with {threads} threads needs about {wanted} ms of delay at \
                     {}{pictures}, and output.delay_ms = {delay_ms} leaves it {latency_ms} ms: \
                     raise output.delay_ms or lower threads",
                    format.name()
                )));
            }
            Ok(CodecPlan::H264 {
                preset,
                threads,
                latency_ms,
            })
        }
        x => Err(cloc.err(format!("{x:?}: one of \"mpeg2\", \"h264\""))),
    }
}

/// The rules of an H.264 program that need its whole plan, at every rung of its ladder: the
/// encoder's session (SCTE 128-1's formats and Table 10's limits, `SessionParams::check`) and
/// the transport rate within what the T-STD's MBn drains (H.222.0 §2.14.3.1). Sets the
/// program's PSIP video to High profile at the highest level of its ladder (a stream may use a
/// lower one, H.222.0 §2.6.65).
fn h264_checks(ploc: &Loc, p: &mut ProgramPlan, pcr_ms: u64) -> Result<(), ConfigError> {
    let CodecPlan::H264 { .. } = p.codec else {
        return Ok(());
    };
    let loc = ploc.key("video");
    let mut level = 0;
    for &f in &p.ladder {
        let rung = p.at(f);
        let params = rung
            .h264_params(0)
            .ok_or_else(|| loc.err(format!("{} has no H.264 format", f.name())))?;
        let signaled = params
            .check()
            .map_err(|e| loc.err(format!("H.264 at {}: {e}", f.name())))?;
        let tstd = p
            .codec
            .tstd(f)
            .ok_or_else(|| loc.err(format!("no T-STD for {}", f.name())))?;
        let ts = rung.video_ts_bps(pcr_ms);
        if ts > tstd.max_ts_bps() {
            return Err(loc.key("max_kbps").err(format!(
                "H.264 {} at max_kbps {} needs {ts} bit/s of transport, more than MBn drains at \
                 level {} ({} bit/s, H.222.0 §2.14.3.1)",
                f.name(),
                rung.max_bps / 1000,
                signaled.format.level.idc(),
                tstd.max_ts_bps()
            )));
        }
        level = level.max(signaled.format.level.idc());
    }
    p.psip.video.codec = VideoCodec::H264 {
        profile_idc: H264_PROFILE_IDC,
        constraint_flags: H264_CONSTRAINT_FLAGS,
        level_idc: level,
    };
    Ok(())
}

fn parse_dest(loc: &Loc, s: &str) -> Result<Destination, ConfigError> {
    let addr = |a: &str| -> Result<SocketAddrV4, ConfigError> {
        a.parse()
            .map_err(|_| loc.err(format!("{a:?} is not an IPv4 address and port")))
    };
    if let Some(a) = s.strip_prefix("udp://") {
        Ok(Destination::Udp(addr(a)?))
    } else if let Some(a) = s.strip_prefix("rtp://") {
        Ok(Destination::Rtp(addr(a)?))
    } else if let Some(p) = s.strip_prefix("file:") {
        Ok(Destination::File(PathBuf::from(p)))
    } else {
        Err(loc.err(format!(
            "{s:?}: udp://a.b.c.d:port, rtp://a.b.c.d:port or file:/path.ts"
        )))
    }
}

/// `[tuning.passthrough]` into the gates' settings; the hold derived unless set.
fn pass_plan(
    cx: &mut Cx,
    loc: &Loc,
    f: &schema::TunePassthrough,
    delay_ms: u64,
) -> Result<PassPlan, ConfigError> {
    use tb_timeline::Ticks27;
    let g = tb_passthrough::GateConfig::default();
    let ms = |t: Ticks27| (t.0 / 27_000) as u64;
    let mut get = |k: &str,
                   v: &O<u64>,
                   d: u64,
                   range: std::ops::RangeInclusive<u64>|
     -> Result<u64, ConfigError> {
        let (x, l) = cx.or(&loc.key(k), v, d);
        within(&l, x, range, " ms")
    };
    let settle = get("settle_ms", &f.settle_ms, ms(g.hysteresis), 0..=3_600_000)?;
    let resume = get(
        "resume_after_slip_ms",
        &f.resume_after_slip_ms,
        ms(g.resume_after_slip),
        0..=3_600_000,
    )?;
    let claim = get(
        "claim_notice_ms",
        &f.claim_notice_ms,
        ms(g.claim_notice),
        1..=30_000,
    )?;
    let slack = get("min_slack_ms", &f.min_slack_ms, ms(g.min_slack), 0..=30_000)?;
    let drift = get("max_drift_ms", &f.max_drift_ms, ms(g.max_drift), 1..=30_000)?;
    let group = get("max_group_ms", &f.max_group_ms, 1000, 1..=30_000)?;
    let bdelay = get(
        "max_buffer_delay_ms",
        &f.max_buffer_delay_ms,
        1000,
        1..=10_000,
    )?;
    let lead = get(
        "max_sound_lead_ms",
        &f.max_sound_lead_ms,
        ms(g.max_sound_lead),
        0..=1000,
    )?;
    let lag = get(
        "max_sound_lag_ms",
        &f.max_sound_lag_ms,
        ms(g.max_sound_lag),
        0..=1000,
    )?;
    if lead + lag < 32 {
        return Err(loc
            .key("max_sound_lead_ms")
            .err("max_sound_lead_ms and max_sound_lag_ms together at least 32"));
    }
    let (deep, _) = cx.or(&loc.key("deep_groups"), &f.deep_groups, g.deep_groups);
    let (mib, l) = cx.or(
        &loc.key("max_group_mib"),
        &f.max_group_mib,
        g.max_group_bytes >> 20,
    );
    within(&l, mib, 1..=256, " MiB")?;
    let (aus, l) = cx.or(&loc.key("max_group_aus"), &f.max_group_aus, g.max_group_aus);
    within(&l, aus, 1..=100_000, "")?;
    let (decode_while, _) = cx.or(
        &loc.key("decode_while_passing"),
        &f.decode_while_passing,
        false,
    );
    // A group is released only once it is complete and verified, the claim notice before its
    // first access unit may enter the mux (DTS − D), with min_slack to spare; and the encoder
    // path of an opted-in program takes Δ and the jitter buffer's second on its own.
    let room = group + bdelay + claim + slack + 100;
    let floor = delay_ms + 1000;
    let hold = match &f.hold_ms {
        Some(h) => {
            let l = loc.of("hold_ms", h);
            let h = within(&l, *h.get_ref(), 1..=30_000, " ms")?;
            if h < room {
                return Err(l.err(format!(
                    "{h}: at least {room} (max_group_ms + max_buffer_delay_ms + \
                     claim_notice_ms + min_slack_ms + 100)"
                )));
            }
            if h < floor {
                return Err(l.err(format!("{h}: at least {floor} (output.delay_ms + 1000)")));
            }
            h
        }
        None => {
            let h = room.max(floor);
            cx.derived(
                &loc.key("hold_ms"),
                h,
                format!(
                    "the larger of max_group_ms + max_buffer_delay_ms + claim_notice_ms + \
                     min_slack_ms + 100 ({room}) and output.delay_ms + 1000 ({floor})"
                ),
            );
            h
        }
    };
    let t = |v: u64| Ticks27((v * 27_000) as i64);
    Ok(PassPlan {
        gate: tb_passthrough::GateConfig {
            latency: t(hold),
            hysteresis: t(settle),
            resume_after_slip: t(resume),
            claim_notice: t(claim),
            min_slack: t(slack),
            max_drift: t(drift),
            deep_groups: deep,
            max_group_bytes: mib << 20,
            max_group_aus: aus,
            max_sound_lead: t(lead),
            max_sound_lag: t(lag),
            ..g
        },
        max_group: group * 27_000,
        max_buffer_delay: bdelay * 27_000,
        decode_while_passing: decode_while,
    })
}

fn telemetry_plan(
    cx: &mut Cx,
    loc: &Loc,
    tl: &Loc,
    f: &File,
) -> Result<TelemetryPlan, ConfigError> {
    let t = &f.telemetry;
    let (on, _) = cx.or(&loc.key("enabled"), &t.enabled, false);
    let url = |k: &str, u: &O<String>| -> Result<Option<String>, ConfigError> {
        match u {
            Some(s)
                if !url::Url::parse(s.get_ref())
                    .is_ok_and(|p| matches!(p.scheme(), "http" | "https")) =>
            {
                Err(loc.of(k, s).err("not an http:// or https:// URL"))
            }
            Some(s) => Ok(Some(s.get_ref().clone())),
            None => Ok(None),
        }
    };
    let logs = url("logs_url", &t.logs_url)?;
    let metrics = url("metrics_url", &t.metrics_url)?;
    if !on && (logs.is_some() || metrics.is_some()) {
        cx.warnings.push(
            "telemetry.logs_url or metrics_url is set and telemetry is off (telemetry.enabled = \
             false): nothing is exported"
                .into(),
        );
    }
    if on && logs.is_none() && metrics.is_none() {
        return Err(loc
            .key("enabled")
            .err("telemetry is on with nowhere to send: set logs_url, metrics_url or both"));
    }
    let (level, l) = cx.or(&loc.key("log_level"), &t.log_level, "info".to_owned());
    let log_level = match one_of(&l, &level, &["trace", "debug", "info", "warn", "error"])? {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warn" => tracing::Level::WARN,
        "error" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    };
    let tt = &f.tuning.telemetry;
    let (every, l) = cx.or(&tl.key("metrics_interval_s"), &tt.metrics_interval_s, 10);
    within(&l, every, 1..=3600, " s")?;
    let (timeout, l) = cx.or(&tl.key("timeout_s"), &tt.timeout_s, 5);
    within(&l, timeout, 1..=300, " s")?;
    for (k, v) in &t.headers {
        let token = |c: char| c.is_ascii_alphanumeric() || "!#$%&'*+-.^_`|~".contains(c);
        if k.is_empty() || !k.chars().all(token) {
            return Err(loc
                .key("headers")
                .err(format!("{k:?} is not an HTTP header name")));
        }
        if !v
            .chars()
            .all(|c| c == ' ' || c == '\t' || c.is_ascii_graphic())
        {
            return Err(loc
                .key("headers")
                .key(k)
                .err("the value has characters a header cannot carry"));
        }
    }
    let (logs, metrics) = if on { (logs, metrics) } else { (None, None) };
    let (service_name, _) = cx.or(
        &loc.key("service_name"),
        &t.service_name,
        "totalblonder".to_owned(),
    );
    let export = tb_telemetry::Config {
        logs,
        metrics,
        log_level,
        metrics_interval: std::time::Duration::from_secs(every),
        timeout: std::time::Duration::from_secs(timeout),
        service_name,
        instance: t.instance_name.as_ref().map(|s| s.get_ref().clone()),
        resource: t.resource.clone().into_iter().collect(),
        headers: Vec::new(),
    };
    let summary = match &tt.summary_interval_s {
        Some(s) => *s.get_ref(),
        None => {
            let s = if export.logs.is_some() { 10 } else { 0 };
            cx.derived(
                &tl.key("summary_interval_s"),
                s,
                "10 when logs are exported, else never (0)",
            );
            s
        }
    };
    Ok(TelemetryPlan {
        headers: t
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), Secret(v.clone())))
            .collect(),
        summaries: (summary > 0).then(|| std::time::Duration::from_secs(summary)),
        export,
    })
}

/// The host file's `[modulator]` keys a supervisor needs, its `url` and `credentials_file`,
/// checked whether or not the lineup has a plan for the box yet.
fn device_host<'f>(lm: &Loc, f: &'f File) -> Result<(&'f S<String>, &'f S<String>), ConfigError> {
    let m = &f.modulator;
    let need = |k: &str| {
        lm.key(k)
            .err("needed when the modulator is on (modulator.enabled = true)")
    };
    let url = m.url.as_ref().ok_or_else(|| need("url"))?;
    let ul = lm.of("url", url);
    match url::Url::parse(url.get_ref()) {
        Ok(u)
            if u.scheme() == "http"
                && u.host().is_some()
                && u.path() == "/"
                && u.query().is_none() => {}
        _ => return Err(ul.err("http://host or http://host:port, nothing after it")),
    }
    let creds = m
        .credentials_file
        .as_ref()
        .ok_or_else(|| need("credentials_file"))?;
    Ok((url, creds))
}

/// The modulator's supervisor (SPEC §10, `[modulator]` and `[modulator_plan]`).
fn device_plan(
    cx: &mut Cx,
    (lm, lp): (&Loc, &Loc),
    tm: &Loc,
    f: &File,
    modules: Option<[ModuleKeys; 4]>,
    carriers: &[CarrierPlan],
) -> Result<DevicePlan, ConfigError> {
    use tb_eqam::plan::{DesiredState, RfPlan, SlotConfig, StreamTable};
    use tb_eqam::supervisor::SupervisorConfig;
    use tb_eqam::types::{OutputLevel, Proto, Slot, StreamUrl};
    let m = &f.modulator;
    let need = |at: &Loc, k: &str| {
        at.key(k)
            .err("needed when the modulator is on (modulator.enabled = true)")
    };
    let (url, creds) = device_host(lm, f)?;
    let mp = &f.modulator_plan;
    let level = mp
        .level_dbmv
        .as_ref()
        .ok_or_else(|| need(lp, "level_dbmv"))?;
    let level =
        OutputLevel::new(*level.get_ref()).map_err(|e| lp.of("level_dbmv", level).wrap(e))?;
    let modules = modules.ok_or_else(|| need(lp, "rf_module"))?;
    let rf =
        RfPlan::new(level, modules.map(|m| m.plan)).map_err(|e| lp.key("rf_module").wrap(e))?;
    let (every, l) = cx.or(
        &tm.key("status_interval_s"),
        &f.tuning.modulator.status_interval_s,
        30,
    );
    within(&l, every, 10..=3600, " s")?;
    // The whole stream table (SPEC §10.2): a carrier sent to the network has its slot; every
    // other slot is empty, and is cleared on the box whatever it holds.
    let mut streams = StreamTable::new();
    let mut programs = BTreeMap::new();
    for c in carriers {
        let (proto, a) = match &c.destination {
            Destination::Udp(a) => (Proto::Udp, a),
            Destination::Rtp(a) => (Proto::Rtp, a),
            Destination::File(_) => continue,
        };
        let cl = Loc::clone(lm).key("carrier").key(c.id);
        let url = StreamUrl::new(proto, *a.ip(), a.port()).map_err(|e| cl.wrap(e))?;
        let slot = Slot::new(c.id.get()).map_err(|e| cl.wrap(e))?;
        streams = streams
            .with(slot, SlotConfig::Assigned { url })
            .map_err(|e| cl.wrap(e))?;
        programs.insert(slot, stream_info_programs(&c.lineup));
    }
    // The program table (SPEC §10.4): the patch, how often it is checked, and when a table
    // not known to be cleared is an alarm.
    let pl = lm.key("program_table");
    let pt = &m.program_table;
    let (patch, _) = cx.or(&pl.key("patch"), &pt.patch, true);
    let default_min = tb_eqam::table_patch::DEFAULT_CHECK_INTERVAL.as_secs() / 60;
    let (check_min, l) = cx.or(
        &pl.key("check_interval_min"),
        &pt.check_interval_min,
        default_min,
    );
    within(&l, check_min, 5..=720, " min")?;
    let (alarm_h, l) = cx.or(&pl.key("alarm_after_h"), &pt.alarm_after_h, 24);
    within(&l, alarm_h, 0..=8760, " h (0: no alarm)")?;
    if patch && alarm_h != 0 && alarm_h * 60 <= check_min {
        return Err(l.err(format!(
            "{alarm_h} h must be longer than check_interval_min ({check_min} min)"
        )));
    }
    Ok(DevicePlan {
        base_url: url.get_ref().trim_end_matches('/').to_owned(),
        credentials_file: PathBuf::from(creds.get_ref()),
        supervisor: SupervisorConfig {
            status_interval: std::time::Duration::from_secs(every),
            table_uncleared_limit: (alarm_h != 0)
                .then(|| std::time::Duration::from_secs(alarm_h * 3600)),
            ..SupervisorConfig::default()
        },
        table_patch: tb_eqam::table_patch::PatchConfig {
            enabled: patch,
            check_interval: std::time::Duration::from_secs(check_min * 60),
        },
        desired: DesiredState {
            rf,
            streams,
            programs,
        },
    })
}
