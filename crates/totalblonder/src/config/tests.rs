//! The loader's rules, each with the error it gives.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use super::*;
use tb_psip::lineup::ServiceType;

pub(crate) const EXAMPLE: &str = include_str!("../../totalblonder.example.toml");

/// One carrier (id 1, to `udp://239.1.1.1:5000`) with a program for each body; program `n`
/// has id `["s", "t", "u", "v", "w", "x"][n - 1]`, channel 20.n, source_id n. `head` comes
/// before, `tail` after (inputs and the like).
pub(crate) fn plant(head: &str, programs: &[&str], tail: &str) -> String {
    let mut t = format!("{head}\n[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n");
    for (k, body) in programs.iter().enumerate() {
        let n = k + 1;
        t += &format!(
            "[[carrier.program]]\nnumber = {n}\nid = \"{}\"\nshort_name = \"P{n}\"\n\
             virtual_channel = \"20.{n}\"\nsource_id = {n}\n{body}\n",
            ["s", "t", "u", "v", "w", "x"][k]
        );
    }
    t + tail
}

/// Two UDP inputs, `in` and `in2`.
const INPUTS: &str = "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n\
                      [[input.udp]]\nid = \"in2\"\nbind = \"127.0.0.1:5002\"\n";

/// A program on input `in`, 480i at 4 Mbit/s plus `video`, with `audio` tracks.
fn live(video: &str, audio: &str) -> String {
    format!(
        "live_input = \"in\"\nvideo = {{ format = \"480i\", max_kbps = 4000{video} }}\naudio = [ {audio} ]"
    )
}

fn err(t: &str) -> String {
    load(t).map(|_| ()).unwrap_err().to_string()
}

/// The key paths the example names, from its TOML and from its commented-out lines (each a
/// TOML fragment under the table it sits in): `carrier[].program[].audio[].rate_kbps`.
pub(crate) fn example_keys(text: &str) -> std::collections::BTreeSet<String> {
    fn walk(prefix: &str, t: &toml::Table, out: &mut std::collections::BTreeSet<String>) {
        for (k, v) in t {
            let p = if prefix.is_empty() {
                k.clone()
            } else {
                format!("{prefix}.{k}")
            };
            out.insert(p.clone());
            match v {
                toml::Value::Table(t) => walk(&p, t, out),
                toml::Value::Array(a) => {
                    for e in a {
                        if let toml::Value::Table(t) = e {
                            out.insert(format!("{p}[]"));
                            walk(&format!("{p}[]"), t, out);
                        }
                    }
                }
                _ => {}
            }
        }
    }
    let mut out = std::collections::BTreeSet::new();
    walk("", &toml::from_str(text).unwrap(), &mut out);
    let mut arrays: std::collections::BTreeSet<String> = Default::default();
    let mut table = String::new();
    let path_of = |name: &str, arrays: &std::collections::BTreeSet<String>| {
        let mut p = String::new();
        let mut so_far = String::new();
        for part in name.split('.') {
            if !so_far.is_empty() {
                so_far.push('.');
                p.push('.');
            }
            so_far.push_str(part);
            p.push_str(part);
            if arrays.contains(&so_far) {
                p.push_str("[]");
            }
        }
        p
    };
    for line in text.lines() {
        let l = line.trim_start().trim_start_matches('#').trim();
        let header = l.split('#').next().unwrap_or("").trim();
        if let Some(name) = header.strip_prefix("[[").and_then(|h| h.strip_suffix("]]")) {
            arrays.insert(name.to_owned());
            table = path_of(name, &arrays);
            out.insert(table.trim_end_matches("[]").to_owned());
            continue;
        }
        if let Some(name) = header.strip_prefix('[').and_then(|h| h.strip_suffix(']'))
            && !name.contains(' ')
            && !name.contains('"')
        {
            table = path_of(name, &arrays);
            out.insert(table.clone());
            continue;
        }
        if line.trim_start().starts_with('#')
            && let Ok(t) = toml::from_str::<toml::Table>(l)
        {
            walk(&table, &t, &mut out);
        }
    }
    out
}

/// Every key the schema accepts is in the example file (set, or in a commented line), and
/// every key the example sets in a settings table has its true default: taking the line out
/// changes nothing, or the key is required (taking it out is an error), or the line says
/// "(not a default)". The example loads without warnings.
#[test]
fn the_example_lists_every_key_with_its_default() {
    // The keys a program inherits are the same at each level: each needs listing once.
    let fold = |keys: std::collections::BTreeSet<String>| -> std::collections::BTreeSet<String> {
        let inherited = [
            "video",
            "audio",
            "standby_input",
            "captions",
            "passthrough",
            "importance",
        ];
        keys.into_iter()
            .map(|k| {
                for level in ["carrier[].program[].", "carrier[]."] {
                    if let Some(rest) = k.strip_prefix(level)
                        && inherited.iter().any(|i| {
                            rest == *i
                                || rest.starts_with(&format!("{i}."))
                                || rest.starts_with(&format!("{i}[]"))
                        })
                    {
                        return format!("defaults.{rest}");
                    }
                }
                k
            })
            .collect()
    };
    let schema = fold(crate::schema_keys::keys::<schema::File>());
    let example = fold(example_keys(EXAMPLE));
    let missing: Vec<&String> = schema.difference(&example).collect();
    assert!(
        missing.is_empty(),
        "keys the example does not list: {missing:#?}"
    );
    let plan = |t: &str| {
        load(t).map(|mut p| {
            p.notes.clear();
            format!("{p:?}")
        })
    };
    let p = load(EXAMPLE).unwrap();
    assert!(p.warnings.is_empty(), "{:?}", p.warnings);
    let whole = plan(EXAMPLE).unwrap();
    let mut data = false;
    let mut wrong = Vec::new();
    for (n, line) in EXAMPLE.lines().enumerate() {
        let t = line.trim_start();
        if t.starts_with("[[") || t.starts_with("[defaults]") || t.starts_with("[telemetry.") {
            data = true;
        } else if t.starts_with('[') {
            data = false;
        }
        let setting = !data
            && !t.starts_with('#')
            && !t.starts_with('[')
            && t.contains(" = ")
            && !line.starts_with(' ');
        if !setting || line.contains("(not a default)") {
            continue;
        }
        let without: String = EXAMPLE
            .lines()
            .enumerate()
            .filter(|(k, _)| *k != n)
            .map(|(_, l)| format!("{l}\n"))
            .collect();
        if let Ok(p) = plan(&without)
            && p != whole
        {
            wrong.push(format!("line {}: {line}", n + 1));
        }
    }
    assert!(wrong.is_empty(), "not the default: {wrong:#?}");
}

/// Every key the schema accepts has a reload class (`reload::KEYS`, SPEC §13.4's table), and
/// every entry of the table names keys of the schema: a new key cannot be left out of the
/// reload's classification, and the table names nothing that is gone.
#[test]
fn every_key_has_a_reload_class() {
    use crate::reload::keys::{KEYS, fold, rule_of};
    let schema: std::collections::BTreeSet<String> = crate::schema_keys::keys::<schema::File>()
        .iter()
        .map(|k| fold(k))
        .collect();
    // (a table is not a change of its own: the diff goes into it, `reload::changed_keys`; a
    // list of tables is, as is each element added or removed)
    let table = |k: &String| schema.iter().any(|s| s.starts_with(&format!("{k}.")));
    let missing: Vec<&String> = schema
        .iter()
        .filter(|k| !table(k) && rule_of(k).is_none())
        .collect();
    assert!(
        missing.is_empty(),
        "keys with no reload class: {missing:#?}"
    );
    let stale: Vec<&str> = KEYS
        .iter()
        .map(|r| r.key)
        .filter(|k| match k.strip_suffix(".*") {
            Some(p) => !schema.iter().any(|s| s.starts_with(p)),
            // (an element of a list: the walk names its keys, `carrier[].id`)
            None if k.ends_with("[]") => !schema.iter().any(|s| s.starts_with(&format!("{k}."))),
            None => !schema.contains(*k),
        })
        .collect();
    assert!(stale.is_empty(), "reload classes of no key: {stale:#?}");
}

#[test]
fn example_loads() {
    let p = load(EXAMPLE).unwrap();
    assert_eq!(p.carriers.len(), 2);
    assert_eq!(p.carriers[0].programs.len(), 2);
    assert_eq!(p.carriers[0].lineup.tsid(), 0x0101);
    assert_eq!(p.carriers[0].rate.bps(), DEFAULT_TS_RATE);
    assert_eq!(p.ratings.len(), 1);
    assert_eq!(p.ratings[0].lookup("Eirin", "R15+"), Some((0, 3)));
    // inherited from [defaults] and the carrier
    let bars = &p.carriers[0].programs[1];
    assert_eq!(
        (bars.format, bars.max_bps, bars.standby.as_deref()),
        (Format::F480i, 4_000_000, Some("loop"))
    );
    assert_eq!(bars.audio.len(), 2);
    assert_eq!(p.carriers[1].programs[0].format, Format::F1080i);
    assert_eq!(p.carriers[1].programs[0].audio[0].kbps, 384);
    assert_eq!(p.carriers[0].interface, Some(0));
    assert_eq!(
        p.carriers[0].programs[0].captions_from,
        crate::config::CaptionsFrom::Input
    );
}

/// Errors name the full key, the program's service id, the line and column, and what is legal.
#[test]
fn errors_carry_their_place() {
    let t = plant(
        "",
        &["video = { format = \"480i\", max_kbps = 4000 }\n\
           audio = [ { language = \"eng\" }, { rate_kbps = 500 } ]"],
        "",
    );
    let e = load(&t).unwrap_err();
    assert_eq!(e.key, "carrier.1.program.1.audio[2].rate_kbps");
    assert_eq!(e.service.as_deref(), Some("s"));
    let line = t
        .lines()
        .position(|l| l.contains("rate_kbps = 500"))
        .unwrap()
        + 1;
    assert_eq!(e.at.map(|a| a.0), Some(line as u32));
    assert!(e.message.contains("448"), "{e}");
    // an inherited value names where it is set
    let t = format!(
        "[defaults]\nvideo = {{ format = \"720x\" }}\n{}",
        plant("", &["video = { max_kbps = 4000 }"], "")
    );
    let e = load(&t).unwrap_err();
    assert_eq!(
        (e.key.as_str(), e.set_in),
        ("carrier.1.program.1.video.format", Some("[defaults]"))
    );
    assert_eq!(e.at, Some((2, 20)));
    // a cross reference
    let e = load(&plant(
        "",
        &["live_input = \"nope\"\nvideo = { format = \"480i\", max_kbps = 4000 }"],
        "",
    ))
    .unwrap_err();
    assert_eq!(e.key, "carrier.1.program.1.live_input");
    assert!(e.message.contains("\"nope\""), "{e}");
    // the parser's own errors have their line
    let e = load("[output]\nbogus = 1\n").unwrap_err();
    assert_eq!(e.at.map(|a| a.0), Some(2));
    assert!(e.message.contains("bogus"), "{e}");
}

/// A program's id names it across the plant (its stream's URL is `/stream/{id}`, SPEC
/// §13.6): the same id on two carriers is refused, as on one; distinct ids on two carriers
/// load.
#[test]
fn a_program_id_is_unique_across_the_plant() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let second = |id: &str| {
        format!(
            "[[carrier]]\nid = 2\ndestination = \"udp://239.1.1.2:5000\"\n\
             [[carrier.program]]\nnumber = 1\nid = \"{id}\"\nshort_name = \"Q\"\n\
             virtual_channel = \"21.1\"\nsource_id = 9\n{v}\n"
        )
    };
    let e = load(&plant("", &[v], &second("s"))).unwrap_err();
    assert_eq!(e.key, "carrier.2.program.1.id");
    assert!(e.message.contains("this program id is used twice"), "{e}");
    let p = load(&plant("", &[v], &second("q"))).unwrap();
    let ids: Vec<&str> = p
        .carriers
        .iter()
        .flat_map(|c| &c.programs)
        .map(|p| p.service.as_str())
        .collect();
    assert_eq!(ids, ["s", "q"]);
}

/// `[control] hosts` is gone (2026-12-07, SPEC §13.1: the server answers whatever name a
/// request gives): a file that sets it is refused as naming an unknown key.
#[test]
fn the_names_the_listeners_answer_to_are_gone() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let e = load(&plant("[control]\nhosts = [\"headend.lan\"]\n", &[v], "")).unwrap_err();
    assert!(
        e.message.contains("unknown field") && e.message.contains("hosts"),
        "{e}"
    );
}

/// One listener (2026-12-07): the control API's, on every address by default; viewing is
/// always on, on it. `[control] guide_bind`, `[tuner] bind` and `[tuner] enabled` are gone,
/// and a file that sets one is refused as naming an unknown key.
#[test]
fn one_listener_and_its_old_keys_refused() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let p = load(&plant("", &[v], "")).unwrap();
    assert_eq!(p.control, Some("0.0.0.0:8090".parse().unwrap()));
    assert_eq!(p.tuner.max_viewers, 8);
    for (table, key) in [
        ("control", "guide_bind = \"0.0.0.0:8091\""),
        ("tuner", "bind = \"0.0.0.0:8092\""),
        ("tuner", "enabled = true"),
        ("tuner", "enabled = false"),
    ] {
        let e = load(&plant(&format!("[{table}]\n{key}\n"), &[v], "")).unwrap_err();
        assert!(e.message.contains("unknown field"), "[{table}] {key}: {e}");
        let name = key.split(' ').next().unwrap();
        assert!(e.message.contains(name), "[{table}] {key}: {e}");
    }
}

/// `[control] token_file` (SPEC §13.1): the file's path as given; by default
/// `totalblonder/api-token` in the user's configuration directory, said as derived; none
/// where the host has no such directory (the server then does not start); an empty path is
/// refused.
#[test]
fn the_token_file() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let home = Host {
        config_home: Some(PathBuf::from("/home/op/.config")),
        ..Host::default()
    };
    let p = load_with(&plant("", &[v], ""), &home).unwrap();
    assert_eq!(
        p.token_file,
        Some(PathBuf::from("/home/op/.config/totalblonder/api-token"))
    );
    assert!(p.notes.iter().any(|n| n.key == "control.token_file"));
    assert_eq!(load(&plant("", &[v], "")).unwrap().token_file, None);
    let given = plant(
        "[control]\ntoken_file = \"/var/lib/totalblonder/api-token\"\n",
        &[v],
        "",
    );
    assert_eq!(
        load_with(&given, &home).unwrap().token_file,
        Some(PathBuf::from("/var/lib/totalblonder/api-token"))
    );
    let e = load(&plant("[control]\ntoken_file = \"\"\n", &[v], "")).unwrap_err();
    assert_eq!(e.key, "control.token_file");
}

/// `[defaults]`, a carrier and a program give the same keys; the nearest wins, tables key by
/// key, lists whole.
#[test]
fn programs_inherit_from_the_carrier_and_the_defaults() {
    let t = String::from(
        "[defaults]\nvideo = { format = \"720p\", max_kbps = 8000 }\naudio = [ { language = \"spa\" } ]\n\
         captions = { from = \"input\", services = [ { language = \"spa\" } ] }\nimportance = 2\n\
         [[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\nvideo = { max_kbps = 6000 }\n\
         [[carrier.program]]\nnumber = 1\nid = \"a\"\nshort_name = \"A\"\nvirtual_channel = \"20.1\"\nsource_id = 1\n\
         [[carrier.program]]\nnumber = 2\nid = \"b\"\nshort_name = \"B\"\nvirtual_channel = \"20.2\"\nsource_id = 2\n\
         video = { format = \"480i\" }\naudio = [ { language = \"eng\" }, { language = \"fra\" } ]\nimportance = 0\n",
    );
    let p = load(&t).unwrap();
    let (a, b) = (&p.carriers[0].programs[0], &p.carriers[0].programs[1]);
    assert_eq!(
        (a.format, a.max_bps, a.priority),
        (Format::F720p, 6_000_000, 2)
    );
    assert_eq!(
        (b.format, b.max_bps, b.priority),
        (Format::F480i, 6_000_000, 0)
    );
    assert_eq!(a.audio.len(), 1);
    assert_eq!(b.audio.len(), 2);
    assert_eq!(a.audio[0].lang, Lang::new("spa").unwrap());
    assert!(
        a.captions_from == crate::config::CaptionsFrom::Input
            && b.captions_from == crate::config::CaptionsFrom::Input
    );
    assert_eq!(a.psip.video.captions[0].lang, Lang::new("spa").unwrap());
}

/// One file input may be the standby (or live) input of several programs, and so may a
/// network input (one socket and one decode, SPEC §9.6); refused: one program taking a
/// network input in both roles, and a network input shared with a program that passes its input
/// through, naming the programs.
#[test]
fn inputs_feed_several_programs() {
    let file = "[[input.file]]\nid = \"loop\"\npath = \"/x.ts\"\n";
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let p = load(&plant(
        "[defaults]\nstandby_input = \"loop\"",
        &[v, &format!("{v}\nlive_input = \"loop\"")],
        file,
    ))
    .unwrap();
    assert!(
        p.carriers[0]
            .programs
            .iter()
            .all(|p| p.standby.as_deref() == Some("loop"))
    );
    // a network input shared: the live input of one, the standby of the other
    let p = load(&plant(
        "",
        &[
            &format!("{v}\nlive_input = \"in\""),
            &format!("{v}\nstandby_input = \"in\""),
        ],
        INPUTS,
    ))
    .unwrap();
    assert_eq!(p.carriers[0].programs[1].standby.as_deref(), Some("in"));
    let e = err(&plant(
        "",
        &[
            &format!("{v}\nlive_input = \"in\"\nstandby_input = \"in\""),
            v,
        ],
        INPUTS,
    ));
    assert!(
        e.contains("both the live and the standby input of \"s\""),
        "{e}"
    );
    let e = err(&plant(
        "",
        &[
            &format!("{v}\nlive_input = \"in\""),
            "video = { format = \"480i\", max_kbps = 4000, passthrough = true }\n\
             live_input = \"in\"",
        ],
        INPUTS,
    ));
    assert!(
        e.contains("\"s\" as its live input")
            && e.contains("\"t\" as its live input")
            && e.contains("\"t\" passes its input through"),
        "{e}"
    );
}

/// SPEC §9.4.3: the rasters of each class, which a codec may code, the level's limits of each,
/// and the `raster` key.
#[test]
fn rasters_follow_the_source_where_legal() {
    let h264 = load(&plant("", &[&live(", codec = \"h264\"", "{}")], INPUTS))
        .unwrap()
        .carriers[0]
        .programs[0]
        .codec;
    for codec in [CodecPlan::Mpeg2, h264] {
        for (w, want) in [
            (720, Some(Format::F480i720)),
            (704, Some(Format::F480i)),
            (640, Some(Format::F480i640)),
            (544, Some(Format::F480i544)),
            (528, Some(Format::F480i528)),
            (352, Some(Format::F480i352)),
            (712, None),
        ] {
            assert_eq!(Format::F480i.raster_of(codec, w, 480, NARROW), want, "{w}");
            assert_eq!(
                Format::F480i720.raster_of(codec, w, 480, NARROW),
                want,
                "{w}"
            );
        }
        assert_eq!(
            Format::F1080i.raster_of(codec, 1440, 1080, WIDE),
            Some(Format::F1080i1440)
        );
        assert_eq!(
            Format::F1080p.raster_of(codec, 1440, 1080, WIDE),
            Some(Format::F1080p1440)
        );
        assert_eq!(Format::F1080i.raster_of(codec, 1280, 1080, WIDE), None);
        assert_eq!(Format::F720p.raster_of(codec, 960, 720, WIDE), None);
        assert_eq!(Format::F480i.raster_of(codec, 720, 576, NARROW), None);
    }
    for f in Format::F480i.rasters() {
        assert_eq!(
            (f.class(), f.rx_bps(), f.max_vbv(), f.max_bps(), f.fps()),
            (
                Format::F480i,
                18_000_000,
                112 * 16_384,
                15_000_000,
                (30_000, 1001)
            )
        );
        assert!(f.interlaced());
        // the 16:9 forms come after the rows of the table, and are the same rasters
        let wide = matches!(f, Format::F480iWide | Format::F480i720Wide);
        assert_eq!(f.display_aspect(), if wide { (16, 9) } else { (4, 3) });
        assert_eq!(f.plain().size(), f.size());
        assert_eq!(f.plain().aspect(), NARROW);
    }
    let f = Format::F1080i1440;
    assert_eq!((f.rx_bps(), f.max_vbv()), (72_000_000, 448 * 16_384));
    assert_eq!(
        (Format::F1080i.rx_bps(), Format::F1080i.max_vbv()),
        (96_000_000, 488 * 16_384)
    );
    assert_eq!(Format::F720p.rx_bps(), 96_000_000);
    let p = load(&plant("", &[&live("", "{}")], INPUTS)).unwrap();
    let pp = &p.carriers[0].programs[0];
    assert!(pp.raster_source && pp.follows_raster());
    let dvd = Some(SourceShape::of(720, 480, Some((8, 9))));
    let hd = Some(SourceShape::of(1920, 1080, None));
    assert_eq!(pp.with_source(dvd).format, Format::F480i720);
    assert_eq!(pp.with_source(hd).format, Format::F480iWide);
    assert_eq!(pp.reserved_rasters(), vec![Format::F480i720]);
    let p = load(&plant("", &[&live(", raster = \"format\"", "{}")], INPUTS)).unwrap();
    let pp = &p.carriers[0].programs[0];
    assert!(!pp.follows_raster() && pp.follows_aspect() && pp.follows_input());
    assert_eq!(pp.with_source(dvd).format, Format::F480i);
    assert!(pp.reserved_rasters().is_empty());
    assert!(err(&plant("", &[&live(", raster = \"source\"", "{}")], INPUTS)).contains("\"input\""));
}

const NARROW: DisplayAspect = DisplayAspect::FourByThree;
const WIDE: DisplayAspect = DisplayAspect::SixteenByNine;

/// SPEC §9.4.3: the shape of an input's pictures. 16:9 when wider than the geometric mean of
/// 4:3 and 16:9; without a sample aspect, square samples.
#[test]
fn an_inputs_display_aspect_is_the_nearer_of_the_two() {
    for (w, h, sar, want) in [
        (720, 480, Some((8, 9)), NARROW),
        (720, 480, Some((10, 11)), NARROW),
        (704, 480, Some((10, 11)), NARROW),
        (640, 480, Some((1, 1)), NARROW),
        (640, 480, None, NARROW),
        (720, 480, None, NARROW),
        (720, 480, Some((32, 27)), WIDE),
        (720, 480, Some((40, 33)), WIDE),
        (704, 480, Some((40, 33)), WIDE),
        (640, 480, Some((4, 3)), WIDE),
        (544, 480, Some((80, 51)), WIDE),
        (1920, 1080, None, WIDE),
        (1280, 720, Some((1, 1)), WIDE),
        (1440, 1080, Some((4, 3)), WIDE),
        (1440, 1080, Some((1, 1)), NARROW),
        // 14:9 (1.556) is past the mean (1.540); 3:2 (1.5) is not
        (1400, 900, None, WIDE),
        (1500, 1000, None, NARROW),
        // 2.39:1 film
        (1920, 804, None, WIDE),
        // a sample aspect of 0 is none
        (720, 480, Some((0, 1)), NARROW),
    ] {
        let s = SourceShape::of(w, h, sar);
        assert_eq!((s.size, s.aspect), ((w, h), want), "{w}x{h} {sar:?}");
    }
}

/// SPEC §9.4.3: which 480-line formats exist at 16:9, for each codec, and what a size without
/// a 16:9 row gets. MPEG-2: SCTE 43 Table 3 has aspect_ratio_information 3 at 720 and 704 ×
/// 480 only. H.264: SCTE 128-1 Table 9A has a 16:9 sample aspect (40:33) at the same two.
#[test]
fn a_480_line_frame_is_wide_only_where_the_tables_have_it() {
    let h264 = load(&plant("", &[&live(", codec = \"h264\"", "{}")], INPUTS))
        .unwrap()
        .carriers[0]
        .programs[0]
        .codec;
    for codec in [CodecPlan::Mpeg2, h264] {
        for (w, row, frame) in [
            (720, Some(Format::F480i720Wide), Format::F480i720Wide),
            (704, Some(Format::F480iWide), Format::F480iWide),
            // no 16:9 row: the class's own raster as a 16:9 frame, the picture scaled
            (640, None, Format::F480iWide),
            (544, None, Format::F480iWide),
            (528, None, Format::F480iWide),
            (352, None, Format::F480iWide),
            (1920, None, Format::F480iWide),
        ] {
            let h = if w == 1920 { 1080 } else { 480 };
            assert_eq!(Format::F480i.raster_of(codec, w, h, WIDE), row, "{w}");
            for from in [Format::F480i, Format::F480iWide, Format::F480i720] {
                assert_eq!(from.frame_for(codec, Some((w, h)), WIDE), frame, "{w}");
            }
        }
        // 4:3: the input's raster where it has a row, else the class's own
        assert_eq!(
            Format::F480iWide.frame_for(codec, Some((640, 480)), NARROW),
            Format::F480i640
        );
        assert_eq!(
            Format::F480iWide.frame_for(codec, Some((1440, 1080)), NARROW),
            Format::F480i
        );
        // without a size (the raster is the format's): the class's own, at the aspect
        assert_eq!(
            Format::F480i720.frame_for(codec, None, WIDE),
            Format::F480iWide
        );
        assert_eq!(
            Format::F480i720Wide.frame_for(codec, None, NARROW),
            Format::F480i
        );
        // above 480 lines a frame is 16:9 whatever the input's shape
        assert_eq!(
            Format::F1080i.frame_for(codec, Some((1440, 1080)), NARROW),
            Format::F1080i1440
        );
        assert_eq!(
            Format::F720p.frame_for(codec, Some((640, 480)), NARROW),
            Format::F720p
        );
        for f in Format::F480i.rasters() {
            assert!(f.legal_for(codec), "{}", f.name());
        }
    }
    // what each says in its stream
    assert_eq!(Format::F480i720Wide.aspect_ratio_information(), 3);
    assert_eq!(Format::F480iWide.aspect_ratio_information(), 3);
    assert_eq!(Format::F480i720.aspect_ratio_information(), 2);
    assert_eq!(Format::F1080i.aspect_ratio_information(), 3);
    for (f, idc) in [
        (Format::F480i, 3),
        (Format::F480i720, 3),
        (Format::F480iWide, 5),
        (Format::F480i720Wide, 5),
        (Format::F480i640, 1),
        (Format::F1080i, 1),
        (Format::F1080i1440, 14),
        (Format::F720p, 1),
    ] {
        let row = f.h264().unwrap();
        assert_eq!(
            row.aspect_ratio_idc(Some(f.aspect())),
            Some(idc),
            "{}",
            f.name()
        );
    }
    assert_eq!(Format::F480iWide.shaped(NARROW), Some(Format::F480i));
    assert_eq!(Format::F480i640.shaped(WIDE), None);
    assert_eq!(Format::F1080i.shaped(NARROW), None);
    assert_eq!(Format::F480i720Wide.plain(), Format::F480i720);
    assert_eq!(Format::F1080i1440.plain(), Format::F1080i1440);
}

/// SPEC §9.4.3, the `aspect` key: a program's 480-line frames follow the live input's display
/// aspect by default, at the input's raster where that raster has a row at the aspect; a
/// fixed aspect is the shape of its 480-line formats from the start, and no input changes it;
/// a format above 480 lines is 16:9 whatever the key says, and its 480i rung follows the key.
#[test]
fn the_aspect_key_follows_the_input_or_pins() {
    let dvd43 = Some(SourceShape::of(720, 480, Some((8, 9))));
    let dvd169 = Some(SourceShape::of(720, 480, Some((32, 27))));
    let vga169 = Some(SourceShape::of(640, 480, Some((4, 3))));
    let hd = Some(SourceShape::of(1920, 1080, Some((1, 1))));
    let one = |video: &str| {
        load(&plant("", &[&live(video, "{}")], INPUTS))
            .unwrap()
            .carriers[0]
            .programs[0]
            .clone()
    };
    // the default
    for codec in ["", ", codec = \"h264\""] {
        let p = one(codec);
        assert_eq!(p.aspect, AspectPlan::Input);
        assert!(p.follows_aspect());
        assert_eq!(
            (p.format, p.ladder.clone()),
            (Format::F480i, vec![Format::F480i])
        );
        assert_eq!(p.with_source(None).format, Format::F480i);
        assert_eq!(p.with_source(dvd43).format, Format::F480i720);
        assert_eq!(p.with_source(dvd169).format, Format::F480i720Wide);
        assert_eq!(p.with_source(vga169).format, Format::F480iWide);
        assert_eq!(p.with_source(hd).format, Format::F480iWide);
        // the limits of the format are the raster's
        let w = p.with_source(dvd169);
        let n = p.with_source(dvd43);
        assert_eq!((w.max_bps, w.vbv_bits), (n.max_bps, n.vbv_bits));
        // the encoder's session says the format's aspect
        if let Some(s) = w.h264_params(0) {
            assert_eq!(s.aspect, Some(WIDE));
            assert_eq!(s.check().unwrap().aspect_ratio_idc, 5);
            assert_eq!(
                n.h264_params(0).unwrap().check().unwrap().aspect_ratio_idc,
                3
            );
        }
        // the raster fixed, the aspect followed
        let p = one(&format!("{codec}, raster = \"format\""));
        assert_eq!(p.with_source(dvd43).format, Format::F480i);
        assert_eq!(p.with_source(dvd169).format, Format::F480iWide);
        // pinned 16:9: the format from the start, whatever the input
        let p = one(&format!("{codec}, aspect = \"16:9\""));
        assert_eq!(p.aspect, AspectPlan::Fixed(WIDE));
        assert!(!p.follows_aspect() && p.follows_input());
        assert_eq!(
            (p.format, p.ladder.clone()),
            (Format::F480iWide, vec![Format::F480iWide])
        );
        assert_eq!(p.with_source(None).format, Format::F480iWide);
        assert_eq!(p.with_source(dvd43).format, Format::F480i720Wide);
        assert_eq!(p.with_source(dvd169).format, Format::F480i720Wide);
        assert_eq!(p.with_source(vga169).format, Format::F480iWide);
        // pinned 4:3
        let p = one(&format!("{codec}, aspect = \"4:3\""));
        assert_eq!(p.aspect, AspectPlan::Fixed(NARROW));
        assert_eq!(p.format, Format::F480i);
        assert_eq!(p.with_source(dvd169).format, Format::F480i720);
        assert_eq!(p.with_source(hd).format, Format::F480i);
        // both pinned: no input decides anything
        let p = one(&format!("{codec}, aspect = \"16:9\", raster = \"format\""));
        assert!(!p.follows_input());
        assert_eq!(p.with_source(dvd43).format, Format::F480iWide);
    }
    assert!(err(&plant("", &[&live(", aspect = \"wide\"", "{}")], INPUTS)).contains("\"16:9\""));
    // without a live input the frame is 4:3 unless pinned
    let slate = |video: &str| {
        let prog =
            format!("video = {{ format = \"480i\", max_kbps = 4000{video} }}\naudio = [ {{}} ]");
        load(&plant("", &[&prog], INPUTS)).unwrap().carriers[0].programs[0].clone()
    };
    let p = slate("");
    assert!(!p.follows_input());
    assert_eq!(p.with_source(dvd169).format, Format::F480i);
    assert_eq!(slate(", aspect = \"16:9\"").format, Format::F480iWide);
    // a 720p program: 16:9 itself; its 480i rung follows the key
    let hdp = |video: &str| {
        let prog = format!(
            "live_input = \"in\"\nvideo = {{ format = \"720p\", max_kbps = 12000{video} }}\naudio = [ {{}} ]"
        );
        load(&plant("", &[&prog], INPUTS)).unwrap().carriers[0].programs[0].clone()
    };
    let p = hdp("");
    assert_eq!(p.ladder, vec![Format::F720p, Format::F480i]);
    assert_eq!(p.with_source(dvd43).format, Format::F720p);
    assert_eq!(
        p.at(Format::F480i).with_source(hd).format,
        Format::F480iWide
    );
    assert_eq!(
        p.at(Format::F480i).with_source(dvd43).format,
        Format::F480i720
    );
    let p = hdp(", aspect = \"4:3\"");
    assert_eq!(
        (p.format, p.ladder.clone()),
        (Format::F720p, vec![Format::F720p, Format::F480i])
    );
    assert_eq!(p.at(Format::F480i).with_source(hd).format, Format::F480i);
    let p = hdp(", aspect = \"16:9\"");
    assert_eq!(p.ladder, vec![Format::F720p, Format::F480iWide]);
    // the arenas' reserve is named by the raster
    assert_eq!(p.reserved_rasters(), vec![Format::F480i720]);
}

/// An experiment (GUIDE §13): never in the configuration (a file with an `[experiment]`
/// table is refused, saying where it goes); from its own file, its keys read and checked;
/// an empty file is none.
#[test]
fn experiment_keys() {
    let cfg = |exp: &str| plant(exp, &[&live(", passthrough = true", "{}")], INPUTS);
    let p = load(&cfg("")).unwrap();
    assert_eq!(p.experiment, None);
    let e = load(&cfg("[experiment]\nservices = [\"s\"]\n")).unwrap_err();
    assert!(e.to_string().contains("--experiment FILE"), "{e}");
    assert_eq!(load_experiment("", &p).unwrap(), None);
    assert_eq!(load_experiment("# nothing\n", &p).unwrap(), None);
    let exp = |t: &str| load_experiment(t, &p);
    let e = exp(
        "services = [\"s\"]\nswitch_every_s = 20\npass_block_every_s = 30\n\
         pass_block_for_s = 10\nswitch_gap = \"full\"\nswitch_min_lead_ms = 150\n\
         switch_end_code = false\nswitch_keep_mux_rate = true\n\
         switch_keep_buffer_delay = true\n",
    )
    .unwrap()
    .unwrap();
    assert_eq!(e.switch_every, Some(20 * crate::time::HZ));
    assert_eq!(
        e.pass_block,
        Some((30 * crate::time::HZ, 10 * crate::time::HZ))
    );
    assert_eq!(e.gap, SwitchGap::Full);
    assert_eq!(e.min_lead, 150 * 27_000);
    assert!(!e.end_code && e.keep_mux_rate && e.keep_buffer_delay);
    // production: the fill on, the mux's guard on
    assert!(e.fill_repeats && e.pause_fill && e.dry_guard());
    assert!(!e.continue_timecode && e.pause.is_none());
    assert_eq!((e.overlap, e.pause_key), (None, None));
    let f = exp("services = [\"s\"]\nswitch_fill = \"none\"\n\
         switch_gop_timecode = \"continue\"\nvideo_pause_every_s = 30\nvideo_pause_ms = 200\n\
         video_pause_fill = \"none\"\nvideo_pause_key_ms = 40\nswitch_overlap_ms = 50\n")
    .unwrap()
    .unwrap();
    assert!(!f.fill_repeats && !f.pause_fill && f.continue_timecode && !f.dry_guard());
    assert_eq!(f.pause, Some((30 * crate::time::HZ, 200 * 27_000)));
    assert_eq!(
        (f.pause_key, f.overlap),
        (Some(40 * 27_000), Some(50 * 27_000))
    );
    assert!(e.applies("s") && !e.applies("t"));
    assert_eq!(e.lead(500), 500);
    let d = exp("services = [\"s\"]\nswitch_min_lead_ms = 150\n")
        .unwrap()
        .unwrap();
    assert_eq!(
        (d.gap, d.end_code, d.keep_mux_rate),
        (SwitchGap::Splice, true, false)
    );
    assert!(!d.applies("anything"));
    assert_eq!(d.lead(27_000 * 100), 27_000 * 100);
    assert_eq!(d.lead(27_000 * 400), 27_000 * 150);
    // an experiment names its services: without them it is refused
    for bad in ["services = []", "switch_every_s = 20"] {
        assert!(exp(&format!("{bad}\n")).is_err(), "{bad}");
    }
    for bad in [
        "services = [\"nope\"]",
        "pass_block_every_s = 10",
        "pass_block_every_s = 10\npass_block_for_s = 10",
        "switch_every_s = 0.5",
        "switch_gap = \"wide\"",
        "switch_min_lead_ms = 2000",
        "switch_fill = \"black\"",
        "switch_gop_timecode = \"zero\"",
        "video_pause_every_s = 10",
        "video_pause_every_s = 2\nvideo_pause_ms = 3000",
        "video_pause_fill = \"black\"",
        "video_pause_key_ms = 3000",
        "switch_overlap_ms = 2000",
        "no_such_key = 1",
    ] {
        let services = if bad.starts_with("services") {
            ""
        } else {
            "services = [\"s\"]"
        };
        let e = exp(&format!("{bad}\n{services}\n")).unwrap_err();
        assert!(
            e.to_string().contains("experiment") || e.at.is_some(),
            "{bad}: {e}"
        );
    }
}

/// The example experiment file lists every key an experiment takes.
#[test]
fn the_experiment_example_loads() {
    let text = include_str!("../../experiment.example.toml");
    let f: ExperimentFile = toml::from_str(text).unwrap();
    assert_eq!(f.services, vec!["wall".to_owned()]);
    assert!(f.switch_every_s.is_some() && f.video_pause_key_ms.is_some());
}

/// The passthrough keys: a program, its video and its tracks opt in, the gates' settings have
/// the crate's defaults (the hold derived), the descriptor a passed track is held to is the
/// PMT's, and what cannot work is refused with a message that says why.
#[test]
fn passthrough_keys() {
    let p = load(&plant(
        "",
        &[&live(
            ", passthrough = true",
            "{ passthrough = true }, \
             { language = \"spa\", layout = \"auto\", rate_kbps = 384, passthrough = true, \
               trusted_dialnorm = [20, 31] }, \
             { language = \"fra\", codec = \"eac3\", rate_kbps = 192, passthrough = true, \
               trusted_dialnorm = [24, 24] }",
        )],
        INPUTS,
    ))
    .unwrap();
    let pp = &p.carriers[0].programs[0];
    assert_eq!(
        pp.passthrough,
        Some(VideoPassPlan {
            vbv_delay: tb_passthrough::VbvDelay::Accept
        })
    );
    assert!(pp.psip.video.leak_valid);
    // the hold: the larger of what the gate's limits need and Δ + 1 s
    let gate = tb_passthrough::GateConfig {
        latency: tb_timeline::Ticks27::from_ms(2850),
        ..tb_passthrough::GateConfig::default()
    };
    assert_eq!(p.passthrough.gate, gate);
    use tb_passthrough::{Described, DescribedChannels as C, DescribedRate as R};
    let a = |k: usize| pp.audio[k].passthrough.unwrap();
    assert!(matches!(
        a(0).dialnorm,
        tb_passthrough::DialnormPolicy::Measured(_)
    ));
    assert_eq!(a(2).dialnorm, tb_passthrough::DialnormPolicy::Exactly(24));
    assert_eq!(
        a(0).described,
        Described {
            rate: R::Exactly(192_000),
            bsmod: 0,
            channels: C::Acmod(2)
        }
    );
    assert_eq!(a(1).dialnorm, tb_passthrough::DialnormPolicy::Range(20, 31));
    assert_eq!(
        a(1).described,
        Described {
            rate: R::AtMost(384_000),
            bsmod: 0,
            channels: C::AtMost(6)
        }
    );
    let d = pp.psip.audio[2].codec.eac3().unwrap();
    assert_eq!(a(2).described.channels, C::Eac3(d.number_of_channels));
    assert_eq!(a(2).described.rate, R::AtMost(192_000));
    // one switch for the program, a track opting out
    let p = load(&plant(
        "",
        &[&format!(
            "passthrough = true\n{}",
            live("", "{}, { language = \"spa\", passthrough = false }")
        )],
        INPUTS,
    ))
    .unwrap();
    let pp = &p.carriers[0].programs[0];
    assert!(pp.passthrough.is_some() && pp.audio[0].passthrough.is_some());
    assert!(pp.audio[1].passthrough.is_none());
    let p = load(&plant(
        "",
        &[&live(", passthrough = true, vbv_delay = \"strict\"", "{}")],
        INPUTS,
    ))
    .unwrap();
    assert!(!p.carriers[0].programs[0].psip.video.leak_valid);
    // refused, each with its reason
    assert!(
        err(&plant(
            "",
            &[&live("", "{ trusted_dialnorm = [24, 24] }")],
            INPUTS
        ))
        .contains("passes")
    );
    assert!(
        err(&plant(
            "",
            &[&live(
                "",
                "{ passthrough = true, trusted_dialnorm = [0, 0] }"
            )],
            INPUTS
        ))
        .contains("1..=31")
    );
    assert!(
        err(&plant(
            "",
            &[&live(
                ", passthrough = true, codec = \"h264\", vbv_delay = \"accept\"",
                "{}"
            )],
            INPUTS
        ))
        .contains("vbv_delay is for codec = \"mpeg2\"")
    );
    let no_live = "standby_input = \"in2\"\nvideo = { format = \"480i\", max_kbps = 4000, passthrough = true }";
    assert!(err(&plant("", &[&live("", "{}"), no_live], INPUTS)).contains("needs a live input"));
    // inherited from [defaults]: the program without a live input is named
    let e = err(&plant(
        "[defaults]\npassthrough = true",
        &[
            &live("", "{}"),
            "video = { format = \"480i\", max_kbps = 4000 }",
        ],
        INPUTS,
    ));
    assert!(
        e.contains("set in [defaults]") && e.contains("program.2"),
        "{e}"
    );
    assert!(
        err(&plant(
            "[tuning.passthrough]\nhold_ms = 3000\n[output]\ndelay_ms = 3500\n",
            &[&live(", passthrough = true", "{}")],
            INPUTS
        ))
        .contains("at least 4500")
    );
    assert!(
        err(&plant(
            "[tuning.passthrough]\nhold_ms = 2500\n",
            &[&live(", passthrough = true", "{}")],
            INPUTS
        ))
        .contains("(max_group_ms + max_buffer_delay_ms")
    );
    let p = load(&plant(
        "[tuning.passthrough]\nmax_sound_lead_ms = 10\nmax_sound_lag_ms = 30\n",
        &[&live(", passthrough = true", "{}")],
        INPUTS,
    ))
    .unwrap();
    assert_eq!(
        (
            p.passthrough.gate.max_sound_lead,
            p.passthrough.gate.max_sound_lag
        ),
        (
            tb_timeline::Ticks27::from_ms(10),
            tb_timeline::Ticks27::from_ms(30)
        )
    );
    assert!(
        err(&plant(
            "[tuning.passthrough]\nmax_sound_lead_ms = 10\nmax_sound_lag_ms = 20\n",
            &[&live(", passthrough = true", "{}")],
            INPUTS
        ))
        .contains("at least 32")
    );
    // the statmux's worst case: both programs passing at 15 Mbit/s fill more than the pool of
    // a 20 Mbit/s carrier (the second's floor is a rate its 480i rung can start with while
    // it keeps the passthrough margin of its buffer free: `the_floor_carries_the_first_picture`)
    let two = "live_input = \"in2\"\nvideo = { format = \"1080i\", max_kbps = 15000, min_kbps = 3100, passthrough = true }";
    let head = "[tuning.output]\ncarrier_rate_bps = 20000000\n[statmux]\nenabled = true\n";
    let e = err(&plant(
        head,
        &[&live(", passthrough = true, min_kbps = 1000", "{}"), two],
        INPUTS,
    ));
    assert!(e.contains("worst case"), "{e}");
    load(&plant(
        head,
        &[
            &live(", min_kbps = 1000", "{}"),
            &two.replace(", passthrough = true", ""),
        ],
        INPUTS,
    ))
    .unwrap();
    // a subtitle file with video passthrough loads: a reason in the log, not an error
    let subs = "live_input = \"f\"\ncaptions = { from = \"input_subtitles\" }\n\
                video = { format = \"480i\", max_kbps = 4000, passthrough = true }";
    let file = "[[input.file]]\nid = \"f\"\npath = \"/x.ts\"\n\
                subtitles = [ { path = \"/nonexistent.srt\" } ]\n";
    load(&plant(
        "",
        &[&live("", "{}"), subs],
        &format!("{INPUTS}{file}"),
    ))
    .unwrap();
}

/// A program's floor is a rate its sessions can start with: the first picture of a session,
/// which can be neither skipped nor replaced, fits the buffer at it in every format of the
/// ladder (`tb_m2v_rate`'s blind contract O6 / N4, finding 2). The default is raised to it, a
/// floor given below it is refused, and without the statmux nobody is given the floor.
#[test]
fn the_floor_carries_the_first_picture() {
    let head = "[statmux]\nenabled = true\n";
    let prog = |v: &str| format!("video = {{ format = \"1080i\", max_kbps = 8000{v} }}");
    let floors = |p: &Plant| {
        let plan = &p.carriers[0].programs[0];
        for f in &plan.ladder {
            let at = plan.at(*f);
            let lo = tb_m2v_encoder::tick::start_floor(&crate::video::session_config(&at, 0, 1));
            assert!(at.min_bps >= lo.unwrap(), "{}", f.name());
        }
        plan.min_bps
    };
    // a quarter of the ceiling is 2000; the first picture of 1080i needs 2,050,391 bit/s
    let p = load(&plant(head, &[&prog("")], "")).unwrap();
    assert_eq!(floors(&p), 2_051_000);
    assert!(
        p.notes
            .iter()
            .any(|n| n.key.ends_with("video.min_kbps") && n.value == "2051"),
        "{:?}",
        p.notes
    );
    let e = err(&plant(head, &[&prog(", min_kbps = 2050")], ""));
    assert!(
        e.contains("a 1080i session cannot start below 2051 kbit/s"),
        "{e}"
    );
    assert_eq!(
        floors(&load(&plant(head, &[&prog(", min_kbps = 2051")], "")).unwrap()),
        2_051_000
    );
    // where a quarter is enough, it is the floor as before
    let sd = "video = { format = \"480i\", max_kbps = 8000 }";
    assert_eq!(floors(&load(&plant(head, &[sd], "")).unwrap()), 2_000_000);
    // a program that may pass its input's video keeps a margin of its buffer free: more rate
    // for the same picture
    let pass = format!("live_input = \"in\"\n{}", prog(", passthrough = true"));
    assert_eq!(
        floors(&load(&plant(head, &[&pass], INPUTS)).unwrap()),
        2_367_000
    );
    // without the statmux the program always has its ceiling
    load(&plant(
        "[statmux]\nenabled = false\n",
        &[&prog(", min_kbps = 2000")],
        "",
    ))
    .unwrap();
}

/// The statmux is on unless the lineup says `enabled = false` (the owner, 2026-12-09: a
/// lineup made from the web UI came up with it off, and the UI cannot turn it on).
#[test]
fn the_statmux_is_on_by_default() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    assert!(load(&plant("", &[v], "")).unwrap().statmux.is_some());
    assert!(
        load(&plant("[statmux]\nenabled = false\n", &[v], ""))
            .unwrap()
            .statmux
            .is_none()
    );
}

fn audio_one(audio: &str, extra: &str) -> String {
    plant(
        "",
        &[&format!(
            "{extra}\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]"
        )],
        "",
    )
}

/// `codec = "eac3"`: the plan, the PMT descriptor from the encoder's configuration, the
/// codec's range, the budget and what Stream Info is expected to list.
#[test]
fn eac3_audio() {
    let p = load(&audio_one(
        "{ codec = \"eac3\", layout = \"5.1\", rate_kbps = 500 }, \
         { language = \"spa\", rate_kbps = 192 }, \
         { language = \"fra\", codec = \"eac3\", layout = \"auto\", rate_kbps = 448 }",
        "",
    ))
    .unwrap();
    let c = &p.carriers[0];
    let pp = &c.programs[0];
    assert_eq!(pp.audio[0].codec, tb_ac3::Codec::Eac3);
    assert_eq!(pp.audio[1].codec, tb_ac3::Codec::Ac3);
    let d = pp.psip.audio[0].codec.eac3().unwrap();
    assert_eq!(
        (d.audio_service_type, d.number_of_channels, d.main),
        (0, 4, Some((0, 1)))
    );
    assert_eq!(pp.psip.audio[0].codec.stream_type(), 0x87);
    assert_eq!(pp.psip.audio[1].codec.ac3().map(|d| d.mainid), Some(1));
    let auto = &pp.audio[2];
    assert_eq!(auto.mode_kbps, [96, 192, 448, 448]);
    for m in [1, 2, 6] {
        let cfg = auto.encoder_config(m).unwrap();
        assert_eq!((cfg.codec(), cfg.channels()), (tb_ac3::Codec::Eac3, m));
        assert_eq!(cfg.bit_rate_bps(), auto.kbps_for(m) * 1000);
    }
    let d = pp.psip.audio[2].codec.eac3().unwrap();
    assert_eq!((d.number_of_channels, d.main), (4, Some((2, 2))));
    assert_eq!(audio_ts_bps(500), 517_000);
    let s = stream_info_programs(&c.lineup);
    let kinds: Vec<&str> = s[0].streams.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "MPEG-2 Video",
            EAC3_STREAM_INFO_LABEL,
            "AC3 Audio",
            "Unknown"
        ]
    );
    let rate = |codec: &str, layout: &str, kbps: u32| {
        load(&audio_one(
            &format!(
                "{{ codec = \"{codec}\", layout = \"{layout}\", rate_kbps = {kbps} }}, \
                 {{ language = \"spa\" }}"
            ),
            "",
        ))
        .map(|_| ())
        .map_err(|e| e.to_string())
    };
    assert!(rate("eac3", "stereo", 100).is_ok());
    assert!(rate("ac3", "stereo", 100).is_err());
    assert!(rate("eac3", "5.1", EAC3_MAX_KBPS).is_ok());
    assert!(rate("eac3", "5.1", EAC3_MAX_KBPS + 1).is_err());
    assert!(rate("eac3", "mono", 31).is_err());
    assert!(rate("eac3", "mono", 32).is_ok());
    assert!(rate("eac3", "5.1", 32).is_ok());
    assert!(rate("eac3", "auto", 32).is_ok());
    assert!(rate("dts", "stereo", 192).unwrap_err().contains("\"eac3\""));
    let e = err(&audio_one(
        "{ codec = \"eac3\", layout = \"5.1\", rate_kbps = 384 }",
        "",
    ));
    assert!(
        e.contains("codec = \"ac3\"")
            && e.contains("service_type = \"parameterized\"")
            && e.contains("A/53-3 §5.1.3.1"),
        "{e}"
    );
    // the rate defaults by the layout
    let p = load(&audio_one(
        "{ layout = \"mono\" }, { language = \"spa\", layout = \"5.1\" }, { language = \"fra\", layout = \"auto\" }",
        "",
    ))
    .unwrap();
    let k: Vec<u32> = p.carriers[0].programs[0]
        .audio
        .iter()
        .map(|a| a.kbps)
        .collect();
    assert_eq!(k, [96, 384, 384]);
}

/// `layout = "7.1"` on a program with `service_type = "parameterized"`, refused elsewhere.
#[test]
fn seven_one_audio() {
    let one = |audio: &str, st: &str| {
        plant(
            "",
            &[&format!(
                "{st}\nlive_input = \"in\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\naudio = [ {audio} ]"
            )],
            "[[input.rtmp]]\nid = \"in\"\n[input_secrets]\nin = \"k\"\n",
        )
    };
    let par = "service_type = \"parameterized\"";
    let p = load(&one(
        "{ codec = \"eac3\", layout = \"7.1\", rate_kbps = 768, passthrough = true }, \
         { language = \"spa\", codec = \"eac3\", layout = \"auto\", rate_kbps = 768 }, \
         { language = \"fra\", layout = \"auto\", rate_kbps = 384 }",
        par,
    ))
    .unwrap();
    let c = &p.carriers[0];
    let pp = &c.programs[0];
    let fixed = &pp.audio[0];
    assert_eq!((fixed.channels, fixed.modes()), (8, &[8][..]));
    assert_eq!(fixed.service, tb_ac3::broadcast::ServiceType::Parameterized);
    let cfg = fixed.encoder_config(8).unwrap();
    assert!(matches!(cfg, tb_ac3::AnyConfig::Eac3SevenOne(_)));
    assert_eq!((cfg.channels(), cfg.bit_rate_bps()), (8, 768_000));
    let lp = &c.lineup.programs()[0];
    assert_eq!(lp.channel.service_type, ServiceType::Parameterized);
    let d = lp.audio[0].codec.eac3().unwrap();
    assert_eq!((d.audio_service_type, d.number_of_channels), (0, 5));
    assert_eq!(lp.audio[0].max_channels.get(), 8);
    let pass = fixed.passthrough.unwrap();
    assert_eq!(
        pass.described.channels,
        tb_passthrough::DescribedChannels::Eac3(5)
    );
    let target = crate::pass::audio_target(fixed, 0).unwrap();
    assert_eq!(target.layout, tb_passthrough::Layout::Surround71);
    let auto = &pp.audio[1];
    assert_eq!(auto.modes(), &[1, 2, 6, 8]);
    assert_eq!(auto.mode_kbps, [96, 192, EAC3_MAX_KBPS, 768]);
    let codes: Vec<u8> = [1, 2, 6, 8]
        .iter()
        .map(|&m| auto.eac3_fields(m).unwrap().number_of_channels)
        .collect();
    assert_eq!(codes, [0, 2, 4, 5]);
    assert_eq!(
        (pp.audio[2].channels, pp.audio[2].modes()),
        (6, &[1, 2, 6][..])
    );
    let lists = tb_psip::tables::component_lists(lp);
    let types: Vec<u8> = lists[0]
        .components()
        .iter()
        .map(|c| c.stream_type)
        .collect();
    assert_eq!(types, [0x02, 0x87, 0x81]);
    let e = err(&one(
        "{ codec = \"eac3\", layout = \"7.1\", rate_kbps = 768 }",
        "",
    ));
    assert!(
        e.contains("service_type = \"parameterized\"") && e.contains("§7.1.5"),
        "{e}"
    );
    let e = err(&one("{ layout = \"7.1\", rate_kbps = 448 }", par));
    assert!(e.contains("codec = \"eac3\""), "{e}");
    let e = err(&one(
        "{ codec = \"eac3\", layout = \"7.1\", rate_kbps = 1153 }",
        par,
    ));
    assert!(e.contains("64..=1152"), "{e}");
    assert!(load(&one("{ codec = \"eac3\", layout = \"7.1\" }", par)).is_ok());
    let e = err(&one("{ rate_kbps = 192 }", "service_type = \"atsc3\""));
    assert!(e.contains("\"parameterized\""), "{e}");
}

#[test]
fn ladders() {
    let one = |format: &str, ladder: &str, head: &str| {
        plant(
            head,
            &[&format!(
                "video = {{ format = \"{format}\", max_kbps = 15000{ladder} }}"
            )],
            "",
        )
    };
    let p = load(&one("1080i", "", "")).unwrap();
    let pp = &p.carriers[0].programs[0];
    assert_eq!(pp.ladder, vec![Format::F1080i, Format::F480i]);
    let sd = pp.at(Format::F480i);
    assert_eq!((sd.max_bps, sd.vbv_bits), (15_000_000, 112 * 16_384));
    assert_eq!(sd.min_bps, pp.min_bps);
    assert_eq!(
        load(&one("480i", "", "")).unwrap().carriers[0].programs[0].ladder,
        vec![Format::F480i]
    );
    assert_eq!(
        load(&one("1080i", ", ladder = []", "")).unwrap().carriers[0].programs[0].ladder,
        vec![Format::F1080i]
    );
    assert_eq!(
        load(&one("1080i", ", ladder = [\"720p\", \"480i\"]", ""))
            .unwrap()
            .carriers[0]
            .programs[0]
            .ladder,
        vec![Format::F1080i, Format::F720p, Format::F480i]
    );
    assert!(err(&one("720p", ", ladder = [\"1080i\"]", "")).contains("smaller"));
    assert!(err(&one("720p", "", "[tuning.overload]\nwindow_s = 0\n")).contains("window_s"));
    let c = pp.clone();
    pp.rung.set(1);
    assert_eq!(c.rung.get(), 1);
}

#[test]
fn rating_system_refusals() {
    let sys = |region: u8, name: &str| {
        format!(
            "[[rating_system]]\nregion = {region}\nname = \"{name}\"\n[[rating_system.dimension]]\nname = \"D\"\nvalues = [ {{ abbrev = \"A\" }} ]\n"
        )
    };
    assert!(load(&sys(16, "X")).is_ok());
    for (t, want) in [
        (sys(1, "X"), "CTA-766"),
        (sys(2, "X"), "CTA-766"),
        (sys(16, "X") + &sys(16, "Y"), "unique"),
        (sys(16, "X") + &sys(17, "X"), "unique"),
        (sys(16, &"n".repeat(33)), "1 to 32"),
    ] {
        let e = err(&t);
        assert!(e.contains(want) && e.contains("rating_system["), "{t}: {e}");
    }
}

/// A lineup whose PMT could outgrow its 1,024-byte section is refused when the configuration
/// is read.
#[test]
fn a_pmt_that_could_outgrow_its_section_is_refused() {
    let tracks = |names: [&str; 3]| {
        names
            .map(|n| format!("{{ layout = \"mono\", label = \"{n}\" }}"))
            .join(", ")
    };
    let sys = |region: u8| {
        format!(
            "[[rating_system]]\nregion = {region}\nname = \"R{region}\"\n[[rating_system.dimension]]\nname = \"D\"\nvalues = [ {{ abbrev = \"A\" }} ]\n"
        )
    };
    let one = "{ layout = \"mono\" }";
    load(&audio_one(
        &tracks(["Main", "Commentary", "Descriptive"]),
        "",
    ))
    .unwrap();
    let long = ["n".repeat(247), "o".repeat(247), "p".repeat(247)];
    let long = tracks([&long[0], &long[1], &long[2]]);
    load(&audio_one(&long, "")).unwrap();
    let three = sys(16) + &sys(17) + &sys(18);
    let e = err(&(audio_one(&long, "") + &three));
    assert!(e.contains("its PMT with a rating"), "{e}");
    load(&(audio_one(one, "") + &three)).unwrap();
    let e = err(&(audio_one(one, "") + &sys(16) + &sys(17) + &sys(18) + &sys(19)));
    assert!(e.contains("carrier 1") && e.contains("its PMT"), "{e}");
}

/// A PCR interval the carrier cannot keep on the wire is refused (H.222.0 §2.7.2;
/// `tb_mux::min_pcr_interval`): at 1 Mbit/s a slot is 1.5 ms, and a PCR that is due may wait
/// two of them and its transport buffer, so the least interval is twice that, 6.2 ms. At
/// the default rate 1 ms is kept.
#[test]
fn a_pcr_interval_the_carrier_cannot_keep_is_refused() {
    let slow =
        |ms: u32| format!("[tuning.output]\ncarrier_rate_bps = 1000000\npcr_interval_ms = {ms}\n");
    let e = err(&plant(&slow(6), &[&live("", "{}")], INPUTS));
    assert!(
        e.contains("pcr_interval_ms = 6 is shorter than carrier 1 keeps") && e.contains("7 ms"),
        "{e}"
    );
    // (7 ms is kept; what is refused then is the budget of a 1 Mbit/s carrier)
    let e = err(&plant(&slow(7), &[&live("", "{}")], INPUTS));
    assert!(
        !e.contains("pcr_interval_ms") && e.contains("SHORT BY"),
        "{e}"
    );
    load(&plant(
        "[tuning.output]\npcr_interval_ms = 1\n",
        &[&live("", "{}")],
        INPUTS,
    ))
    .unwrap();
    load(&plant(
        "[tuning.output]\npcr_interval_ms = 100\n",
        &[&live("", "{}")],
        INPUTS,
    ))
    .unwrap();
}

/// A carrier whose base tables cannot keep their intervals is refused
/// (`tb_mux::carousel::check_tables`; A/53-3 §5.4.1, A/65 Table 7.1), and so is one whose base
/// tables need more than the budget sets aside for all tables: the mux would send them all
/// the same and take the rate from the programs. The MGT lists every EIT and ETT of the guide
/// and repeats within 150 ms: with the longest guide (384 hours, 128 windows) it is 2.9 kB
/// ten times a second on a PID whose smoothing buffer leaks 250 kbit/s.
#[test]
fn tables_that_cannot_keep_their_intervals_are_refused() {
    let guide = |h: u32| format!("[guide]\nlength_h = {h}\n");
    let long = ["n".repeat(247), "o".repeat(247), "p".repeat(247)]
        .map(|n| format!("{{ layout = \"mono\", label = \"{n}\" }}"))
        .join(", ");
    // (no captions: a program that may pass its input's own is held to a PMT with eight
    // caption services, which this arithmetic leaves out)
    let fat = format!(
        "video = {{ format = \"480i\", max_kbps = 2000 }}\naudio = [ {long} ]\n\
         captions = {{ from = \"off\" }}"
    );
    let thin = "video = { format = \"480i\", max_kbps = 2000 }\ncaptions = { from = \"off\" }";
    // the longest guide loads with six programs of one track, and with one of three named ones
    load(&plant(&guide(384), &[thin; 6], "")).unwrap();
    load(&plant(&guide(384), &[&fat], "")).unwrap();
    // six programs of three tracks with the longest names: PMTs of six packets, and a CVCT
    // that names every track. With a four-day guide the base tables need 232 kbit/s, 314
    // with the burst and the guide's quarter
    let e = err(&plant(&guide(96), &[fat.as_str(); 6], ""));
    assert!(
        e.contains("carrier 1")
            && e.contains("need 231954 bit/s")
            && e.contains("gives all tables 300000"),
        "{e}"
    );
    // with the default guide they fit the budget, and the MGT waits behind the CVCT on the
    // PSIP base PID's smoothing buffer: 166 ms
    let e = err(&plant(&guide(24), &[fat.as_str(); 6], ""));
    assert!(
        e.contains("the table Mgt on PID 0x1ffb would come 166 ms") && e.contains("150 ms"),
        "{e}"
    );
    load(&plant(&guide(24), &[fat.as_str(); 3], "")).unwrap();
}

/// The budget: refused with the arithmetic, line by line, and the shortfall.
#[test]
fn budget_errors_show_the_arithmetic() {
    // (without the statmux every program has its ceiling, so the ceilings must fit)
    let off = "[statmux]\nenabled = false\n";
    let six = ["video = { format = \"720p\", max_kbps = 15000 }"; 6];
    let e = err(&plant(off, &six, ""));
    assert!(
        e.contains("carrier rate")
            && e.contains("program 6 video 720p (15000 kbit/s ceiling)")
            && e.contains("SHORT BY"),
        "{e}"
    );
    let p = load(&plant(off, &six[..2], "")).unwrap();
    let b = &p.carriers[0].budget;
    assert_eq!(b[0].bps, DEFAULT_TS_RATE as i64);
    assert_eq!(
        b.iter().map(|l| l.bps).sum::<i64>() - b.last().unwrap().bps,
        b.last().unwrap().bps
    );
}

#[test]
fn refusals() {
    for (t, want) in [
        (
            "[tuning.output]\ncarrier_rate_bps = 39000000\n".to_owned(),
            "too fast",
        ),
        ("[output]\nbogus = 1\n".to_owned(), "unknown field"),
        (
            "[[carrier]]\nid = 17\ndestination = \"udp://239.1.1.1:5000\"\n".to_owned(),
            "1..=16",
        ),
        // (internal constants since 2026-12-08: the keys are gone)
        (
            "[tuning.output]\nmux_lead_ms = 20\n".to_owned(),
            "unknown field",
        ),
        (
            "[tuning.guide]\ngps_leap_seconds = 18\n".to_owned(),
            "unknown field",
        ),
        (
            "[tuning.gpu]\nmotion_neighbors = 1\n".to_owned(),
            "unknown field",
        ),
        (
            "[tuning.decode]\nkeep_decoded_on_gpu = true\n".to_owned(),
            "unknown field",
        ),
        ("[tuning.statmux]\nalpha = 1.5\n".to_owned(), "alpha"),
        (
            "[tuning.statmux]\nmax_step_share = 1.0\n".to_owned(),
            "max_step_share",
        ),
        (
            "[tuning.statmux]\nmin_change_share = -0.1\n".to_owned(),
            "min_change_share",
        ),
        (
            "[[output.interface]]\naddress = \"127.0.0.1\"\nmulticast_ttl = 300\n".to_owned(),
            "multicast_ttl",
        ),
        (
            "[[output.interface]]\naddress = \"127.0.0.1\"\nmulticast_ttl = 0\n".to_owned(),
            "multicast_ttl",
        ),
        (
            "[telemetry.headers]\n\"Bad Name\" = \"x\"\n".to_owned(),
            "header name",
        ),
        (
            "[telemetry.headers]\nX = \"a\\nb\"\n".to_owned(),
            "headers.X",
        ),
        (
            "[telemetry]\nlogs_url = \"http://\"\n".to_owned(),
            "telemetry.logs_url",
        ),
        (
            "[telemetry]\nenabled = true\n".to_owned(),
            "nowhere to send",
        ),
        ("[guide]\nlength_h = 25\n".to_owned(), "multiple of 3"),
        (
            "[guide]\ndaylight_saving = \"none\"\n".to_owned(),
            "\"off\"",
        ),
        ("[input]\ndecode = \"device\"\n".to_owned(), "\"gpu\""),
        ("[tuning.gpu]\nkind = \"metal\"\n".to_owned(), "\"cuda\""),
        ("[modulator]\nenabled = true\n".to_owned(), "modulator.url"),
    ] {
        let e = load(&t).map(|_| ()).expect_err(&t).to_string();
        assert!(e.contains(want), "{t}: {e}");
    }
}

#[test]
fn audio_overhead() {
    assert_eq!(audio_ts_bps(192), 235_000);
    assert_eq!(audio_ts_bps(384), 423_000);
    for kbps in [32, 96, 192, 384, 448] {
        let r = tb_ac3::BitRate::from_kbps(kbps).unwrap();
        assert_eq!(r.frame_bytes(), kbps as usize * 4);
    }
    for kbps in [32, 97, 640] {
        let r = tb_ac3::Eac3BitRate::from_kbps(kbps).unwrap();
        assert_eq!(r.frame_bytes(), kbps as usize * 4);
    }
    assert_eq!(audio_ts_bps(640), 658_000);
}

fn h264_plant(video: &str, extra: &str) -> String {
    plant(
        extra,
        &[
            &format!("video = {{ {video} }}"),
            "video = { format = \"480i\", max_kbps = 4000 }",
        ],
        "",
    )
}

#[test]
fn h264_programs() {
    let p = load(&h264_plant(
        "format = \"1080i\", codec = \"h264\", max_kbps = 12000",
        "",
    ))
    .unwrap();
    let (h, m) = (&p.carriers[0].programs[0], &p.carriers[0].programs[1]);
    assert_eq!(m.codec, CodecPlan::Mpeg2);
    assert_eq!(m.psip.video.codec, VideoCodec::Mpeg2);
    let CodecPlan::H264 {
        preset,
        threads,
        latency_ms,
    } = h.codec
    else {
        panic!("{:?}", h.codec)
    };
    assert_eq!((preset, threads), (X264Preset::Veryfast, 2));
    assert_eq!(latency_ms, 367);
    assert_eq!(
        h.psip.video.codec,
        VideoCodec::H264 {
            profile_idc: 100,
            constraint_flags: 0,
            level_idc: 40
        }
    );
    assert_eq!(h.vbv_bits, 6_000_000);
    assert_eq!(h.buffer_delay(), crate::time::HZ / 2);
    let v = h.mux_video(10_000_000);
    assert_eq!(v.codec, tb_mux::VideoCodec::H264);
    assert!(v.es_priority_on_key && v.mb.is_some());
    assert_eq!(v.rx_bps, 36_000_000);
    let w = m.mux_video(5_000_000);
    // MPEG-2 480i: Main level, MBn BSmux + BSoh + VBVmax − vbv into EBn of the vbv
    // (H.222.0 §2.4.2.3)
    assert_eq!(
        (w.rx_bps, w.mb, w.es_priority_on_key),
        (
            18_000_000,
            Some(tb_mux::Multiplex {
                bytes: (60_000 + 20_000 + 1_835_008 - m.vbv_bits) / 8,
                rbx_bps: 15_000_000,
                eb_bytes: m.vbv_bits / 8,
                within_bytes: None,
            }),
            false
        )
    );
    assert_eq!(h.ladder, vec![Format::F1080i, Format::F480i]);
    let sd = h.at(Format::F480i);
    assert_eq!(sd.codec, h.codec);
    assert_eq!(sd.vbv_bits, sd.max_bps / 2);
    let params = sd.h264_params(3).unwrap();
    assert_eq!((params.width, params.height), (704, 480));
    assert_eq!((params.idr_interval, params.idr_phase), (15, 3));
    assert!(!params.hrd);
    assert_eq!(params.check().unwrap().format.level.idc(), 30);
    let p = load(&h264_plant(
        "format = \"720p\", codec = \"h264\", max_kbps = 8000, preset = \"fast\", threads = 4",
        "[output]\ndelay_ms = 1300",
    ))
    .unwrap();
    let CodecPlan::H264 {
        preset, threads, ..
    } = p.carriers[0].programs[0].codec
    else {
        panic!()
    };
    assert_eq!((preset, threads), (X264Preset::Fast, 4));
}

#[test]
fn h264_refusals() {
    for (video, extra, want) in [
        (
            "format = \"1080i\", codec = \"vp9\", max_kbps = 8000",
            "",
            "\"h264\"",
        ),
        (
            "format = \"1080i\", max_kbps = 8000, preset = \"fast\"",
            "",
            "x264's",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000, preset = \"placebo\"",
            "",
            "preset",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 0",
            "",
            "threads",
        ),
        (
            "format = \"480i\", codec = \"h264\", max_kbps = 12000",
            "",
            "max_kbps",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 24000",
            "",
            "max_kbps",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
            "[output]\ndelay_ms = 700\n",
            "delay_ms",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 8",
            "",
            "threads",
        ),
    ] {
        let e = err(&h264_plant(video, extra));
        assert!(e.contains(want), "{video}: {e}");
    }
    // film mode: pictures of three fields take more of Δ; threads are derived to fit (one),
    // and two given are refused
    let film = |video: &str, extra: &str| h264_plant(&format!("{video}, film = true"), extra);
    let e = err(&film(
        "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 2",
        "",
    ));
    assert!(e.contains("film mode") && e.contains("delay_ms"), "{e}");
    for (video, extra) in [
        ("format = \"1080i\", codec = \"h264\", max_kbps = 8000", ""),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000, threads = 1",
            "",
        ),
        (
            "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
            "[output]\ndelay_ms = 1300\n",
        ),
        (
            "format = \"720p\", codec = \"h264\", max_kbps = 8000",
            "[output]\ndelay_ms = 1300\n",
        ),
        ("format = \"1080p\", codec = \"h264\", max_kbps = 8000", ""),
    ] {
        let p = load(&film(video, extra)).unwrap();
        let plan = &p.carriers[0].programs[0];
        assert!(plan.film, "{video}");
        let s = plan.h264_params(0).unwrap();
        assert_eq!(s.film, plan.format != Format::F1080p, "{video}");
        s.check().unwrap();
    }
    let p = load(&film(
        "format = \"1080i\", codec = \"h264\", max_kbps = 8000",
        "",
    ))
    .unwrap();
    assert!(matches!(
        p.carriers[0].programs[0].codec,
        CodecPlan::H264 { threads: 1, .. }
    ));
    let p = load(&h264_plant(
        "format = \"720p\", codec = \"h264\", max_kbps = 8000",
        "[output]\ndelay_ms = 1300\n",
    ))
    .unwrap();
    let CodecPlan::H264 { latency_ms, .. } = p.carriers[0].programs[0].codec else {
        panic!()
    };
    assert!(latency_ms <= tb_encoder_client::proto::params::MAX_LATENCY_MS);
    load(&h264_plant(
        "format = \"480i\", codec = \"h264\", max_kbps = 11400",
        "",
    ))
    .unwrap();
    load(&h264_plant(
        "format = \"1080i\", codec = \"h264\", max_kbps = 23000",
        "",
    ))
    .unwrap();
}

#[test]
fn h264_in_the_carrier_budget() {
    let three = |k: u32| {
        let v = format!("video = {{ format = \"1080i\", codec = \"h264\", max_kbps = {k} }}");
        plant("[statmux]\nenabled = false\n", &[&v, &v, &v], "")
    };
    assert!(err(&three(13000)).contains("SHORT BY"));
    load(&three(11000)).unwrap();
}

/// The modulator's desired state is the whole box (SPEC §10.2): a carrier sent to the network
/// has its slot, every other slot is empty (cleared on the box); `carriers_on` follows the
/// carriers configured; the carrier rate follows the module's modulation. The keys of the
/// ownership design are gone, and so is the mode (the supervisor always applies).
#[test]
fn the_modulator() {
    use tb_eqam::plan::SlotConfig;
    use tb_eqam::types::Slot;
    let s = |n| Slot::new(n).unwrap();
    let modules = |m1: &str| {
        format!(
            "[[modulator_plan.rf_module]]\nfirst_rf_channel = 2\n{m1}\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 10\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 6\n\
             [[modulator_plan.rf_module]]\nfirst_rf_channel = 140\n"
        )
    };
    let m = |extra: &str, m1: &str| {
        format!(
            "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\ncredentials_file = \"/x\"\n\
             [modulator_plan]\nlevel_dbmv = 40\n{extra}\n{}",
            modules(m1)
        )
    };
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let two = |head: &str| {
        format!(
            "{}[[carrier]]\nid = 2\ndestination = \"file:/tmp/c2.ts\"\n",
            plant(head, &[v], "")
        )
    };
    let d = load(&two(&m("", ""))).unwrap().device.unwrap();
    assert!(matches!(
        d.desired.streams.get(s(1)),
        SlotConfig::Assigned { .. }
    ));
    // a carrier written to a file, and a slot no carrier names: empty
    assert_eq!(d.desired.streams.get(s(2)), &SlotConfig::Empty);
    assert_eq!(d.desired.streams.get(s(3)), &SlotConfig::Empty);
    assert_eq!(d.desired.streams.name_text(s(1)), "TB1");
    // carriers_on derived: carrier 1 on, the others (file or absent) off
    assert_eq!(
        d.desired.rf.modules()[0].carriers_on,
        [true, false, false, false]
    );
    // the mode is gone (2026-12-08): named as removed, whatever its value
    for mode in ["report", "apply"] {
        let e = err(&two(&m(&format!("mode = \"{mode}\""), "")));
        assert!(
            e.contains("modulator_plan.mode") && e.contains("removed"),
            "{e}"
        );
    }
    for gone in [
        "clear_slots = [3]",
        "owner = \"LAB\"",
        "write_rf_plan = true",
    ] {
        let e = err(&two(&m(gone, "")));
        let key = gone.split(' ').next().unwrap();
        assert!(e.contains(key), "{gone}: {e}");
    }
    // the rate by modulation, refusals by the module
    let p = load(&two(&m("", "modulation = \"64b\""))).unwrap();
    assert_eq!(p.carriers[0].rate.bps(), 26_800_000);
    assert_eq!(p.carriers[0].rate.bps(), default_rate(QAM64_PAYLOAD));
    assert_eq!(default_rate(QAM256_PAYLOAD), DEFAULT_TS_RATE);
    assert_eq!(max_rate(QAM256_PAYLOAD), MAX_TS_RATE);
    let e = err(&two(&format!(
        "[tuning.output]\ncarrier_rate_bps = 38600000\n{}",
        m("", "modulation = \"64b\"")
    )));
    assert!(e.contains("26970350") && e.contains("at most"), "{e}");
    assert!(err(&two(&m("", "modulation = \"256a\""))).contains("payload rate is not known"));
    let e = err(&two(&m("", "carriers_on = [false, true, true, true]")));
    assert!(e.contains("carriers_on") && e.contains("carrier 1"), "{e}");
    assert!(
        err(&two(&format!(
            "[tuning.modulator]\nstatus_interval_s = 5\n{}",
            m("", "")
        )))
        .contains("status_interval_s")
    );
    // the interface a carrier leaves on: its modulator port's
    let p = load(&two(&format!(
        "[[output.interface]]\naddress = \"127.0.0.2\"\nmodulator_port = 2\n\
         [[output.interface]]\naddress = \"127.0.0.1\"\nmodulator_port = 1\n{}",
        m("", "")
    )))
    .unwrap();
    assert_eq!(p.carriers[0].interface, Some(1));
    let e = err(&plant(
        "[[output.interface]]\naddress = \"127.0.0.2\"\n[[output.interface]]\naddress = \"127.0.0.3\"",
        &[v],
        "",
    ));
    assert!(e.contains("leaves on no interface"), "{e}");
}

/// What the loader used to change or drop without a word is now an error, or a warning with
/// the key named.
#[test]
fn silent_changes_are_errors_or_warnings() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    // captions: a track with from = "input" is refused
    let e = err(&plant(
        "",
        &[&format!(
            "{v}\ncaptions = {{ from = \"input\", services = [ {{ input_track = 1 }} ] }}"
        )],
        "",
    ));
    assert!(e.contains("captions.services[1].input_track"), "{e}");
    // a language that is not ISO 639-2
    let e = err(&audio_one("{ language = \"xyz\" }", ""));
    assert!(e.contains("ISO 639-2") && e.contains("\"xyz\""), "{e}");
    load(&audio_one("{ language = \"qaa\" }", "")).unwrap();
    // the statmux's keys with the statmux off: warnings naming them
    let p = load(&plant(
        "[statmux]\nenabled = false\n[tuning.statmux]\nalpha = 0.5",
        &["video = { format = \"480i\", max_kbps = 4000, min_kbps = 2000, weight = 2.0 }"],
        "",
    ))
    .unwrap();
    let w = p.warnings.join("\n");
    assert!(
        w.contains("tuning.statmux.alpha")
            && w.contains("video.min_kbps")
            && w.contains("video.weight"),
        "{w}"
    );
    assert!(
        load(&plant(
            "[statmux]\nenabled = true\n[tuning.statmux]\nalpha = 0.5",
            &[v],
            ""
        ))
        .unwrap()
        .warnings
        .is_empty()
    );
}

/// Each kind of input takes its own keys and no other.
#[test]
fn an_input_takes_only_the_keys_of_its_kind() {
    let ok = load(
        "[[input.srt]]\nid = \"a\"\n\
         [[input.file]]\nid = \"b\"\npath = \"/x.ts\"\n\
         [[input.udp]]\nid = \"c\"\nbind = \"0.0.0.0:5000\"\nsender = \"10.0.0.1\"\n\
         [[input.hls]]\nid = \"d\"\nurl = \"https://h/x.m3u8\"\nmax_variant_kbps = 8000\n\
         [[input.rtmp]]\nid = \"e\"\n\
         [input_secrets]\na = \"0123456789\"\ne = \"k\"\n",
    )
    .unwrap();
    assert_eq!(ok.inputs.len(), 5);
    for (bad, key) in [
        (
            "[[input.file]]\nid = \"b\"\npath = \"/x.ts\"\npassphrase = \"0123456789\"\n",
            "passphrase",
        ),
        (
            "[[input.hls]]\nid = \"d\"\nurl = \"https://h/x\"\nbind = \"0.0.0.0:1\"\n",
            "bind",
        ),
        (
            "[[input.udp]]\nid = \"c\"\nbind = \"0.0.0.0:5000\"\nbuffer_ms = 200\n",
            "buffer_ms",
        ),
        ("[[input.rtmp]]\nid = \"e\"\n", "[input_secrets] \"e\""),
        ("[[input.rtmp]]\nid = \"e\"\nkey = \"k\"\n", "key"),
        // (RTMP and SRT inputs are on the host's one listener of their kind: [listen])
        (
            "[[input.rtmp]]\nid = \"e\"\nbind = \"0.0.0.0:1935\"\n",
            "bind",
        ),
        (
            "[[input.srt]]\nid = \"a\"\nbind = \"0.0.0.0:9000\"\n",
            "bind",
        ),
        ("[[input.srt]]\nid = \"a\"\nbuffer_ms = 200\n", "buffer_ms"),
        ("[[input.tcp]]\nid = \"f\"\n", "tcp"),
        (
            "[[input.file]]\nid = \"b\"\npath = \"/x\"\n[[input.udp]]\nid = \"b\"\nbind = \"0.0.0.0:1\"\n",
            "twice",
        ),
        (
            "[[input.udp]]\nid = \"c\"\nbind = \"nowhere\"\n",
            "address and port",
        ),
    ] {
        let e = err(bad);
        assert!(e.contains(key), "{bad}: {e}");
    }
}

/// Secrets do not reach a printed plan.
#[test]
fn secrets_are_redacted_wherever_a_plan_is_printed() {
    let p = load(
        "[telemetry.headers]\nAuthorization = \"Bearer hunter2-token\"\n\
         [[input.srt]]\nid = \"a\"\n\
         [[input.rtmp]]\nid = \"b\"\n\
         [input_secrets]\na = \"correct horse battery\"\nb = \"sekritkey\"\n",
    )
    .unwrap();
    let printed = format!("{p:?}\n{}", explain::text(&p));
    for secret in ["hunter2", "correct horse", "sekritkey"] {
        assert!(!printed.contains(secret), "{secret} in {printed}");
    }
    assert!(printed.contains("<redacted: 20 characters>"), "{printed}");
    assert_eq!(
        p.telemetry.exporter().headers,
        vec![(
            "Authorization".to_owned(),
            "Bearer hunter2-token".to_owned()
        )]
    );
}

/// The state file defaults to the state directory.
#[test]
fn the_state_file_defaults_to_the_state_directory() {
    let host = Host {
        state_directory: Some(PathBuf::from("/var/lib/totalblonder")),
        ..Host::default()
    };
    assert_eq!(
        load_with("", &host).unwrap().state,
        Some(PathBuf::from("/var/lib/totalblonder/state.json"))
    );
    assert_eq!(
        load_with("[state]\nfile = \"/srv/s.json\"\n", &host)
            .unwrap()
            .state,
        Some(PathBuf::from("/srv/s.json"))
    );
    assert_eq!(load("").unwrap().state, None);
}

/// The example with its modulator on (the supervisor's tests).
pub(crate) fn example_with_modulator() -> String {
    let mut t = EXAMPLE.to_owned();
    for (from, to) in [
        ("enabled = false\n# url = ", "enabled = true\nurl = "),
        ("\n# credentials_file = ", "\ncredentials_file = "),
        ("\n# level_dbmv = 40 ", "\nlevel_dbmv = 40 "),
    ] {
        assert!(t.contains(from), "{from}");
        t = t.replacen(from, to, 1);
    }
    for ch in [2, 10, 6, 140] {
        t += &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n");
    }
    t
}

/// `[modulator.program_table]` (SPEC §10.4): the patch is on unless turned off; the interval and the alarm have their defaults and bounds; the key the
/// alarm had before is gone.
#[test]
fn the_program_table_patch_is_on_by_default() {
    use std::time::Duration;
    let example = example_with_modulator();
    let d = load(&example).unwrap().device.unwrap();
    assert!(d.table_patch.enabled);
    assert_eq!(d.table_patch.check_interval, Duration::from_secs(6 * 3600));
    assert_eq!(
        d.supervisor.table_uncleared_limit,
        Some(Duration::from_secs(24 * 3600))
    );
    // the example's three lines are the defaults: without the table, the same plan
    let cut: String = example
        .lines()
        .filter(|l| {
            !["patch = ", "check_interval_min = ", "alarm_after_h = "]
                .iter()
                .any(|k| l.starts_with(k))
        })
        .map(|l| format!("{l}\n"))
        .collect();
    assert_ne!(cut, example);
    assert_eq!(load(&cut).unwrap().device.unwrap(), d);
    let with = |from: &str, to: &str| {
        assert!(example.contains(from), "{from}");
        example.replacen(from, to, 1)
    };
    let off = load(&with("patch = true ", "patch = false "))
        .unwrap()
        .device
        .unwrap();
    assert!(!off.table_patch.enabled);
    let quiet = load(&with("alarm_after_h = 24 ", "alarm_after_h = 0 "))
        .unwrap()
        .device
        .unwrap();
    assert_eq!(quiet.supervisor.table_uncleared_limit, None);
    for (from, to, says) in [
        (
            "check_interval_min = 360 ",
            "check_interval_min = 4 ",
            "5..=720",
        ),
        (
            "check_interval_min = 360 ",
            "check_interval_min = 721 ",
            "5..=720",
        ),
        (
            "alarm_after_h = 24 ",
            "alarm_after_h = 6 ",
            "must be longer than",
        ),
        ("alarm_after_h = 24 ", "alarm_after_h = 9000 ", "0..=8760"),
        (
            "patch = true ",
            "defect_d_limit_h = 24\npatch = true ",
            "defect_d_limit_h",
        ),
    ] {
        let e = err(&with(from, to));
        assert!(e.contains(says), "{to}: {e}");
    }
    // an alarm no longer than the interval is fine with the patch off: nothing is checked
    let t = with("patch = true ", "patch = false ")
        .replace("alarm_after_h = 24 ", "alarm_after_h = 1 ");
    assert!(load(&t).is_ok());
}

/// The GPU kind follows the host unless set; the spare cores follow its cores.
#[test]
fn the_host_decides_what_the_file_leaves_open() {
    let hip = Host {
        gpu: Some(GpuKind::Hip),
        cpus: 32,
        ..Host::default()
    };
    let p = load_with("", &hip).unwrap();
    assert_eq!(p.video, VideoDevice::Hip(0));
    assert_eq!(p.spare_cpu_cores, 8.0);
    assert!(
        p.notes
            .iter()
            .any(|n| n.key == "tuning.gpu.kind" && n.why.contains("AMD"))
    );
    assert_eq!(
        load_with("[tuning.gpu]\nkind = \"ref\"\n", &hip)
            .unwrap()
            .video,
        VideoDevice::Ref
    );
}

/// The explained plan says every derived value and why, and two plans compare.
#[test]
fn the_plan_is_explained_and_comparable() {
    let p = load(EXAMPLE).unwrap();
    let t = explain::text(&p);
    for want in [
        "tsid: 0x0101",
        "rate_bps: 38600000",
        "carrier.1.rate_bps = 38600000 (modulation \"256b\" (no modulator configured) payload",
        "tuning.passthrough.hold_ms = 2850",
        "carrier.2.program.1.audio[1].rate_kbps = 384 (the rate of layout \"5.1\")",
        "carrier.2.program.1.audio[1].language = \"eng\" (default)",
    ] {
        assert!(t.contains(want), "{want} not in:\n{t}");
    }
    assert!(t.contains("left"), "{t}");
    assert_eq!(load(EXAMPLE).unwrap(), p);
    assert_ne!(
        load(&EXAMPLE.replace("max_kbps = 8000", "max_kbps = 7000")).unwrap(),
        p
    );
}

/// `[tuning.output] start_audio_lead_ms` is gone (SPEC §5.6: a start's video goes first): a
/// file that sets it is refused as naming an unknown key.
#[test]
fn the_audio_lead_is_refused() {
    let e = err("[tuning.output]\nstart_audio_lead_ms = 800\n");
    assert!(e.contains("start_audio_lead_ms"), "{e}");
}

/// The default ladders are made from the formats' work (SPEC §12.1): each rung sheds at
/// least a fifth of the work of the rung above.
#[test]
fn default_ladders_from_the_work_of_formats() {
    use Format::*;
    let m2 = CodecPlan::Mpeg2;
    // the work, macroblocks per second
    assert_eq!(
        [
            F1080i, F1080p, F720p, F1080i1440, F480i720, F480i, F480i544, F480i352
        ]
        .map(Format::work),
        [
            244_555, 244_555, 215_784, 183_416, 40_459, 39_560, 30_569, 19_780
        ]
    );
    assert_eq!(default_ladder(F1080i, m2, false), [F1080i, F480i]);
    assert_eq!(default_ladder(F1080p, m2, false), [F1080p, F480i]);
    assert_eq!(default_ladder(F720p, m2, false), [F720p, F480i]);
    assert_eq!(default_ladder(F480i, m2, false), [F480i]);
    // 1440x1080 only when it is turned on, and only under its own class
    assert_eq!(
        default_ladder(F1080i, m2, true),
        [F1080i, F1080i1440, F480i]
    );
    assert_eq!(
        default_ladder(F1080p, m2, true),
        [F1080p, F1080p1440, F480i]
    );
    assert_eq!(default_ladder(F720p, m2, true), [F720p, F480i]);
    assert_eq!(default_ladder(F480i, m2, true), [F480i]);
    // every rung of every default ladder sheds a fifth at least, and no rung has a shorter
    // frame period than the top (720p is never under 1080i: 11.8 % less work, twice the
    // pictures)
    for top in [F1080i, F1080p, F720p, F480i] {
        for on in [false, true] {
            let l = default_ladder(top, m2, on);
            for w in l.windows(2) {
                assert!(w[1].work() * 5 <= w[0].work() * 4, "{l:?}");
                assert!(w[1].size().0 < w[0].size().0);
            }
            assert!(!l[1..].contains(&F720p));
        }
    }
    // the setting, and a ladder that names the raster itself
    let one = |video: &str, head: &str| plant(head, &[&format!("video = {{ {video} }}")], "");
    let ladder = |text: String| load(&text).unwrap().carriers[0].programs[0].ladder.clone();
    let hd = "format = \"1080i\", max_kbps = 15000";
    assert_eq!(ladder(one(hd, "")), [F1080i, F480i]);
    assert_eq!(
        ladder(one(hd, "[overload]\nladder_1440 = true\n")),
        [F1080i, F1080i1440, F480i]
    );
    assert_eq!(
        ladder(one(&format!("{hd}, ladder = [\"1080i1440\"]"), "")),
        [F1080i, F1080i1440]
    );
    assert!(
        err(&one(
            "format = \"720p\", max_kbps = 9000, ladder = [\"1080i1440\"]",
            ""
        ))
        .contains("smaller")
    );
    assert!(err(&one(&format!("{hd}, ladder = [\"480i544\"]"), "")).contains("1080i1440"));
}

/// A rung is a ceiling for a program that follows its input's raster (SPEC §9.4.3): the
/// coded width is the smaller of the rung's and the input's.
#[test]
fn a_rung_is_a_ceiling_for_the_inputs_raster() {
    use Format::*;
    let text = plant(
        "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5004\"\n[overload]\nladder_1440 = true\n",
        &["live_input = \"in\"\nvideo = { format = \"1080i\", max_kbps = 15000 }"],
        "",
    );
    let p = load(&text).unwrap();
    let pp = &p.carriers[0].programs[0];
    assert!(pp.follows_raster());
    assert_eq!(pp.ladder, [F1080i, F1080i1440, F480i]);
    let at = |rung: Format, (w, h): (u32, u32), sar: Option<(u32, u32)>| {
        pp.at(rung)
            .with_source(Some(SourceShape::of(w, h, sar)))
            .format
    };
    // the top rung: the input's raster where it is legal, as before
    assert_eq!(at(F1080i, (1920, 1080), None), F1080i);
    assert_eq!(at(F1080i, (1440, 1080), Some((4, 3))), F1080i1440);
    // the 1440 rung: an input of 1920 is coded at 1440 (not back at 1920); one of 1440 as it is
    assert_eq!(at(F1080i1440, (1920, 1080), None), F1080i1440);
    assert_eq!(at(F1080i1440, (1440, 1080), Some((4, 3))), F1080i1440);
    // the 480i rung: its ceiling is the class's widest raster, 720; narrower inputs as they
    // are; its display aspect is the input's (SPEC §9.4.3), so an HD input's is 16:9
    assert_eq!(at(F480i, (720, 480), Some((8, 9))), F480i720);
    assert_eq!(at(F480i, (720, 480), Some((32, 27))), F480i720Wide);
    assert_eq!(at(F480i, (704, 480), Some((10, 11))), F480i);
    assert_eq!(at(F480i, (544, 480), Some((40, 33))), F480i544);
    assert_eq!(at(F480i, (1920, 1080), None), F480iWide);
    assert_eq!(
        [
            F1080i,
            F1080i1440,
            F720p,
            F480i,
            F480iWide,
            F480i720Wide,
            F480i544
        ]
        .map(Format::ceiling),
        [1920, 1440, 1280, 720, 720, 720, 544]
    );
}

/// `captions.from = "input_subtitles"`: a text subtitle track of the live input, by
/// language (the service's) or by `input_track`; both CEA-608 CC1 and CEA-708 service 1 are
/// announced in that language. Refused: no live input, `input_track` 0, `input_track` with
/// another `from`.
#[test]
fn captions_from_an_input_subtitle_track() {
    let p = load(&plant(
        INPUTS,
        &[
            &format!(
                "{}\ncaptions = {{ from = \"input_subtitles\", services = [ {{ language = \"spa\" }} ] }}",
                live("", "{ language = \"eng\" }")
            ),
            &format!(
                "{}\ncaptions = {{ from = \"input_subtitles\", services = [ {{ input_track = 2 }} ] }}",
                live("", "{ language = \"eng\" }")
            ),
        ],
        "",
    ))
    .unwrap();
    let (a, b) = (&p.carriers[0].programs[0], &p.carriers[0].programs[1]);
    assert_eq!(
        a.caption_services,
        [SubtitlePick {
            language: *b"spa",
            input_track: None
        }]
    );
    assert_eq!(
        b.caption_services,
        [SubtitlePick {
            language: *b"eng",
            input_track: Some(2)
        }]
    );
    assert!(
        a.captioned()
            && a.subtitle_files.is_empty()
            && a.captions_from == crate::config::CaptionsFrom::InputSubtitles
    );
    assert_eq!(a.psip.video.captions.len(), 2);
    assert_eq!(a.psip.video.captions[0].lang, Lang::new("spa").unwrap());
    let j = crate::config::explain::json(&p);
    let s = j.to_string();
    assert!(
        s.contains("\"input_subtitles\"") && s.contains("bitmap subtitles"),
        "{s}"
    );
    let no_live = plant(
        INPUTS,
        &["video = { format = \"480i\", max_kbps = 4000 }\n\
           captions = { from = \"input_subtitles\" }"],
        "",
    );
    assert!(
        err(&no_live).contains("needs a live_input"),
        "{}",
        err(&no_live)
    );
    let zero = plant(
        INPUTS,
        &[&format!(
            "{}\ncaptions = {{ from = \"input_subtitles\", services = [ {{ input_track = 0 }} ] }}",
            live("", "{ language = \"eng\" }")
        )],
        "",
    );
    assert!(err(&zero).contains("from 1"), "{}", err(&zero));
    let other = plant(
        INPUTS,
        &[&format!(
            "{}\ncaptions = {{ from = \"input\", services = [ {{ input_track = 1 }} ] }}",
            live("", "{ language = \"eng\" }")
        )],
        "",
    );
    assert!(err(&other).contains("input_subtitles"), "{}", err(&other));
}

/// CTA-708-E §4.5: "There shall be at most one CEA-608 datastream signaled" (A/65 §6.9.2's
/// entries are its metadata): one `digital_cc` 0 entry whichever fields carry CEA-608, its
/// `line21_field` 0 when field 1 is among them, then one entry per CEA-708 service.
#[test]
fn one_cea608_entry_for_both_fields() {
    use tb_captions::switch::Services;
    use tb_psip::descriptor::CaptionKind;
    let kinds = |field: [bool; 2], dtvcc: u8| -> Vec<CaptionKind> {
        crate::config::caption_services(Services { field, dtvcc }, &[Lang::ENG])
            .into_iter()
            .map(|c| c.kind)
            .collect()
    };
    let n = |k| CaptionKind::Digital(tb_psip::descriptor::ServiceNumber::new(k).unwrap());
    assert_eq!(
        kinds([true, true], 0b11),
        [CaptionKind::Line21 { field2: false }, n(1), n(2)]
    );
    assert_eq!(
        kinds([true, false], 0),
        [CaptionKind::Line21 { field2: false }]
    );
    assert_eq!(
        kinds([false, true], 0),
        [CaptionKind::Line21 { field2: true }]
    );
    assert_eq!(kinds([false, false], 0b1), [n(1)]);
    assert!(kinds([false, false], 0).is_empty());
}

/// GUIDE §4 "Captions": a program's caption services, `captions.services`, 1 to 6, each in
/// its language and on the track it names; refused: none, seven, two on one track, a track
/// number with `input` or `off`, the old `captions.language`, and a subtitle file of caption
/// bytes (SCC, MCC) taken by one of several services. The PMT's caption_service_descriptor
/// is A/65 §6.9.2 Table 6.26's, byte by byte: one CEA-608 entry (CTA-708-E §4.5), then each
/// CEA-708 service in its own language.
#[test]
fn several_caption_services() {
    let dir = tempfile::tempdir().unwrap();
    let scc = dir.path().join("m.scc");
    std::fs::write(&scc, "Scenarist_SCC V1.0\n\n00:00:01;00\t9420 9420\n").unwrap();
    let file = format!(
        "[[input.file]]\nid = \"movie\"\npath = \"/srv/m.mkv\"\n\
         subtitles = [ {{ path = \"/srv/m.en.srt\", language = \"eng\" }}, \
         {{ path = \"{}\", language = \"fra\" }} ]\n",
        scc.display()
    );
    let prog = |captions: &str| {
        format!(
            "live_input = \"movie\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\n\
             captions = {captions}"
        )
    };
    let two = prog(
        "{ from = \"input_subtitles\", services = [ { language = \"eng\" }, \
         { language = \"spa\", input_track = 3 } ] }",
    );
    let p = load(&plant(&file, &[&two], "")).unwrap();
    let q = &p.carriers[0].programs[0];
    let spa = Lang::new("spa").unwrap();
    assert_eq!(q.caption_languages, [Lang::ENG, spa]);
    assert_eq!(
        q.caption_services,
        [
            SubtitlePick {
                language: *b"eng",
                input_track: None
            },
            SubtitlePick {
                language: *b"spa",
                input_track: Some(3)
            }
        ]
    );
    // the PMT's most: the CEA-608 stream (CC1 and CC3), services 1 and 2
    let d = tb_psip::descriptor::Descriptor::CaptionService(q.psip.video.captions.clone());
    let mut b = Vec::new();
    d.write(&mut b).unwrap();
    assert_eq!(
        b,
        [
            0x86, 19, 0xE3, // tag, 1 + 6 x 3, reserved '111' and number_of_services 3
            b'e', b'n', b'g', 0x7E, 0x7F, 0xFF, // digital_cc 0, '1', '11111', line21_field 0
            b'e', b'n', b'g', 0xC1, 0x7F, 0xFF, // digital_cc 1, '1', service 1; wide
            b's', b'p', b'a', 0xC2, 0x7F, 0xFF, // service 2 in Spanish
        ]
    );
    // as a receiver reads them back
    let back = tb_captions::descriptor::parse_caption_service_descriptor(&b[2..]);
    assert_eq!(back.len(), 3);
    assert_eq!(back[2].language, *b"spa");
    // six; the default one; the input's own announced in the services' languages
    let six = prog(
        "{ services = [ { language = \"eng\" }, { language = \"spa\" }, \
         { language = \"deu\" }, { language = \"ita\" }, { language = \"por\" }, \
         { language = \"jpn\" } ] }",
    );
    let p = load(&plant(&file, &[&six, &prog("{ from = \"input\" }")], "")).unwrap();
    assert_eq!(p.carriers[0].programs[0].caption_services.len(), 6);
    assert_eq!(p.carriers[0].programs[1].caption_languages, [Lang::ENG]);
    let input =
        prog("{ from = \"input\", services = [ { language = \"eng\" }, { language = \"spa\" } ] }");
    let p = load(&plant(&file, &[&input], "")).unwrap();
    let c = &p.carriers[0].programs[0].psip.video.captions;
    assert_eq!(c.len(), 7, "{c:?}");
    assert_eq!(
        (c[1].lang, c[2].lang, c[3].lang),
        (Lang::ENG, spa, Lang::ENG)
    );
    // refused
    for (captions, words) in [
        ("{ services = [] }", "at least one service"),
        (
            "{ services = [ { language = \"eng\" }, { language = \"spa\" }, { language = \"deu\" }, \
             { language = \"ita\" }, { language = \"por\" }, { language = \"jpn\" }, \
             { language = \"fra\" } ] }",
            "at most 6",
        ),
        (
            "{ services = [ { language = \"spa\" }, { language = \"spa\" } ] }",
            "same track",
        ),
        (
            "{ from = \"off\", services = [ { input_track = 1 } ] }",
            "captions.services[1].input_track",
        ),
        (
            "{ language = \"spa\" }",
            "captions = { services = [ { language",
        ),
        ("{ services = [ { language = \"spanish\" } ] }", "ISO 639-2"),
        (
            "{ services = [ { language = \"eng\" }, { language = \"fra\" } ] }",
            "caption bytes",
        ),
        (
            "{ services = [ { language = \"eng\" }, { input_track = 2 } ] }",
            "caption bytes",
        ),
    ] {
        let e = err(&plant(&file, &[&prog(captions)], ""));
        assert!(e.contains(words), "{captions}: {e}");
    }
    // the file of caption bytes taken by a program's one service: what it carries
    let one = prog("{ services = [ { language = \"fra\" } ] }");
    load(&plant(&file, &[&one], "")).unwrap();
}

/// Film mode (GUIDE §5 "Frame rates"): `speed` on a file input and an HLS input, `"film"` or a
/// ratio from 1/2 to 2, carried to its subtitle files; refused on a live network input, out
/// of range, and where a program passes the input through.
#[test]
fn film_mode_speed() {
    use crate::speed::Speed;
    let prog = |input: &str| {
        format!("live_input = \"{input}\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\n")
    };
    let inputs = "[[input.file]]\nid = \"f\"\npath = \"/srv/m.mkv\"\nspeed = \"film\"\n\
                  subtitles = [ { path = \"/srv/m.srt\" } ]\n\
                  [[input.hls]]\nid = \"h\"\nurl = \"https://example.com/v.m3u8\"\n\
                  speed = \"24/25\"\n\
                  [[input.file]]\nid = \"g\"\npath = \"/srv/n.ts\"\nspeed = \"1\"\n";
    let p = load(&plant(inputs, &[&prog("f"), &prog("h"), &prog("g")], "")).unwrap();
    let speed = |id: &str| p.inputs.iter().find(|i| i.id() == id).unwrap().speed();
    assert_eq!(speed("f"), Some(Speed::FILM));
    assert_eq!(speed("h"), Speed::new(24, 25));
    assert_eq!(speed("g"), None, "its own speed");
    let progs = &p.carriers[0].programs;
    assert_eq!(progs[0].subtitle_files[0].speed, Some(Speed::FILM));
    // refused: on a live input, out of range, not a number, with passthrough
    for (kind, keys) in [
        ("rtmp", ""),
        ("udp", "bind = \"127.0.0.1:5000\"\n"),
        ("srt", ""),
    ] {
        let t = plant(
            &format!("[[input.{kind}]]\nid = \"x\"\n{keys}speed = \"film\"\n"),
            &[&prog("x")],
            "",
        );
        let e = err(&t);
        assert!(
            e.contains(&format!("input.{kind}.x.speed")) && e.contains("producer's pace"),
            "{e}"
        );
    }
    for bad in ["\"3\"", "\"1/3\"", "\"0.96\"", "\"fast\""] {
        let t = plant(
            &format!("[[input.file]]\nid = \"f\"\npath = \"/m.ts\"\nspeed = {bad}\n"),
            &[&prog("f")],
            "",
        );
        let e = err(&t);
        assert!(e.contains("input.file.f.speed"), "{bad}: {e}");
    }
    let t = plant(
        "[[input.file]]\nid = \"f\"\npath = \"/m.ts\"\nspeed = \"film\"\n",
        &[&format!("{}passthrough = true\n", prog("f"))],
        "",
    );
    let e = err(&t);
    assert!(e.contains("keeps its own speed"), "{e}");
}

/// GUIDE §5 "Files": a subtitle file is given to its file input (`[[input.file]]
/// subtitles`), where it is a text subtitle track of that input, before the input's own; a
/// program whose live input it is takes it as any text track. A program's `captions.file`
/// and `captions.from = "file"` are refused, each naming the input's key.
#[test]
fn a_subtitle_file_is_its_file_input_s() {
    let file = "[[input.file]]\nid = \"movie\"\npath = \"/srv/m.mkv\"\n\
                subtitles = [ { path = \"/srv/m.en.srt\", language = \"eng\" }, \
                { path = \"/srv/m.es.srt\" } ]\n";
    let prog = |captions: &str| {
        format!(
            "live_input = \"movie\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}\n\
             captions = {captions}"
        )
    };
    let p = load(&plant(
        file,
        &[
            &prog("{ from = \"auto\" }"),
            &prog("{ from = \"input_subtitles\", services = [ { input_track = 2 } ] }"),
            &prog("{ from = \"off\" }"),
        ],
        "",
    ))
    .unwrap();
    let want = [
        crate::config::SubtitleFile {
            path: "/srv/m.en.srt".into(),
            language: Some(*b"eng"),
            speed: None,
        },
        crate::config::SubtitleFile {
            path: "/srv/m.es.srt".into(),
            language: None,
            speed: None,
        },
    ];
    match &p.inputs[0] {
        crate::config::InputPlan::File { subtitles, .. } => assert_eq!(subtitles, &want),
        i => panic!("{i:?}"),
    }
    let progs = &p.carriers[0].programs;
    // every program on the input has its files; those that make captions take a track of them
    for q in progs {
        assert_eq!(q.subtitle_files, want);
    }
    assert_eq!(
        progs[1].caption_services,
        [SubtitlePick {
            language: *b"eng",
            input_track: Some(2)
        }]
    );
    assert!(!progs[2].makes_captions());
    // a file input's subtitle language is an ISO 639-2 code
    let bad = file.replace("\"eng\"", "\"english\"");
    let e = err(&plant(bad.as_str(), &[&prog("{ from = \"auto\" }")], ""));
    assert!(
        e.contains("input.file.movie.subtitles[1].language") && e.contains("ISO 639-2"),
        "{e}"
    );
    // refused on a program: captions.file (at any level), and from = "file"
    for (head, body) in [
        (
            "",
            prog("{ from = \"input_subtitles\", file = \"/srv/m.srt\" }"),
        ),
        (
            "[defaults]\ncaptions = { file = \"/srv/m.srt\" }\n",
            prog("{ from = \"auto\" }"),
        ),
    ] {
        let e = err(&plant(&format!("{head}{file}"), &[&body], ""));
        assert!(
            e.contains("captions.file") && e.contains("[[input.file]] subtitles"),
            "{e}"
        );
    }
    let e = err(&plant(file, &[&prog("{ from = \"file\" }")], ""));
    assert!(
        e.contains("captions.from") && e.contains("[[input.file]] subtitles"),
        "{e}"
    );
}

/// A program no level sets `audio` for follows its input (SPEC §8.3): one track, the input's
/// main audio in its layout, until the input says what it carries; then one track per stream,
/// at most three, each in its stream's language (English without one), the first the main
/// audio, the others the input's stream at their place, on the program's PIDs. `audio = []`
/// set is a program without sound, which does not follow.
#[test]
fn audio_follows_the_input_when_none_is_set() {
    let p = load(&plant(
        "",
        &["live_input = \"in\"\nvideo = { format = \"480i\", max_kbps = 4000 }"],
        INPUTS,
    ))
    .unwrap();
    let q = &p.carriers[0].programs[0];
    assert!(q.audio_follows);
    assert_eq!(q.audio.len(), 1);
    assert!(
        q.audio[0].auto && q.audio[0].input_track.is_none(),
        "{:?}",
        q.audio[0]
    );
    let (plans, entries) =
        follow_audio(q, &[Some(*b"spa"), None, Some(*b"fra"), Some(*b"deu")]).unwrap();
    assert_eq!(plans.len(), 3);
    assert_eq!(
        plans.iter().map(|a| a.lang.bytes()).collect::<Vec<_>>(),
        [*b"spa", *b"eng", *b"fra"]
    );
    assert_eq!(
        plans.iter().map(|a| a.input_track).collect::<Vec<_>>(),
        [None, Some(2), Some(3)]
    );
    assert!(plans.iter().all(|a| a.auto));
    assert_eq!(
        entries
            .iter()
            .map(|e| e.pid.pid().get())
            .collect::<Vec<_>>(),
        [0x34, 0x35, 0x36]
    );
    // a tag that is no language: English
    let (plans, _) = follow_audio(q, &[Some(*b"XX1")]).unwrap();
    assert_eq!(plans[0].lang.bytes(), *b"eng");
    // set empty: no sound, not following
    let p = load(&plant(
        "",
        &["live_input = \"in\"\naudio = []\nvideo = { format = \"480i\", max_kbps = 4000 }"],
        INPUTS,
    ))
    .unwrap();
    let q = &p.carriers[0].programs[0];
    assert!(!q.audio_follows && q.audio.is_empty());
}

/// The modulator on in the host file and no `[modulator_plan]` in the lineup (a new install,
/// whose lineup is made through the web UI): the plan loads, the box is not supervised, and
/// the plan says why; the host's own modulator keys are still checked. A plan given then
/// supervises it. Until 2026-12-08 it was refused ("modulator_plan.level_dbmv: needed when
/// the modulator is on"), so the NixOS module's build failed for a host with the modulator on
/// and no seed lineup, the setup GUIDE §11 calls the essentials.
#[test]
fn the_modulator_on_with_no_plan_waits_for_one() {
    let host =
        "[modulator]\nenabled = true\nurl = \"http://10.0.0.1\"\ncredentials_file = \"/x\"\n";
    let p = load(host).unwrap();
    assert!(p.device.is_none());
    let why = p.device_waiting.as_deref().unwrap();
    assert!(why.contains("no plan yet"), "{why}");
    // the host's keys: checked all the same
    let e = load("[modulator]\nenabled = true\n")
        .map(|_| ())
        .unwrap_err();
    assert!(e.to_string().contains("modulator.url"), "{e}");
    // a plan given: supervised
    let mut planned = host.to_owned();
    planned += "[modulator_plan]\nlevel_dbmv = 40\n";
    for ch in [2, 10, 6, 140] {
        planned += &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n");
    }
    let p = load(&planned).unwrap();
    assert!(p.device.is_some() && p.device_waiting.is_none());
    // part of a plan is a plan, and is checked as one
    let mut modules = host.to_owned();
    for ch in [2, 10, 6, 140] {
        modules += &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n");
    }
    let e = load(&modules).map(|_| ()).unwrap_err();
    assert!(e.to_string().contains("level_dbmv"), "{e}");
}

/// GUIDE §9.1: the EQAM-420B takes carriers 1–8 on GIGE1 and 9–16 on GIGE2, so the slot
/// decides the interface a carrier leaves on, and a carrier has no key to choose another
/// (walkthrough 2026-12-08, F12: carriers 5 and 13 set to each other's port went dark; the
/// owner: "so why is it an option?").
#[test]
fn a_carrier_leaves_by_its_slot_s_modulator_port() {
    let v = "video = { format = \"480i\", max_kbps = 4000 }";
    let ifaces = "[[output.interface]]\naddress = \"127.0.0.1\"\nmodulator_port = 1\n\
                  [[output.interface]]\naddress = \"127.0.0.2\"\nmodulator_port = 2\n";
    let on = |carrier: u8, extra: &str| {
        plant(ifaces, &[v], "").replacen(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n",
            &format!(
                "[[carrier]]\nid = {carrier}\ndestination = \"udp://239.1.1.1:5000\"\n{extra}"
            ),
            1,
        )
    };
    assert_eq!(load(&on(1, "")).unwrap().carriers[0].interface, Some(0));
    assert_eq!(load(&on(8, "")).unwrap().carriers[0].interface, Some(0));
    assert_eq!(load(&on(9, "")).unwrap().carriers[0].interface, Some(1));
    assert_eq!(load(&on(16, "")).unwrap().carriers[0].interface, Some(1));
    let e = err(&on(5, "interface_address = \"127.0.0.2\"\n"));
    assert!(e.contains("interface_address"), "{e}");
}
