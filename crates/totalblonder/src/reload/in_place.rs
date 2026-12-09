//! Every key the reload classes table marks *in place* (`keys::KEYS`, SPEC §13.4) is carried
//! from the file to what runs: a reload that changes that key alone is reported as a change
//! (`applied`, with an action), the generation steps by one, the plan that runs
//! (`Targets::running`, what `GET /api/config` explains) is the new file's, and the thread
//! that uses the key has it. And the other way: a reload of the same files, or of files that
//! differ only in a comment, is `unchanged`, with no action, no step and no new generation, and
//! gives no thread anything.
//!
//! The cases are one per key the schema walk names (`schema_keys`), at each level a program
//! inherits it from; a key classed in place with no case here fails
//! `every_in_place_key_has_a_case`, so a new one cannot be left out.
//!
//! Found by these tests on 2026-12-06: `[lineup]` and `[listen]`, which `plan::plan` took into
//! the plan it checks and put nowhere in the `Plan` it returns, so a reload that changed one
//! alone was `unchanged` and never reached the plan that runs (as `[tuner]`'s keys before
//! fffed621); and `[tuning.decode] ready_workers` and `[modulator.program_table]`, applied but
//! missing from `GET /api/config`.

#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

use super::{Outcome, Reloader, Report};
use crate::config::{Host, Plant, source};
use crate::reload::keys::{Effect, effect_of};
use crate::video::HubReload;

/// The files of a server: a host file with a lineup file, the modulator's supervisor on in
/// report mode, statmux on, one carrier of one program captioned from the subtitle file of its
/// live file input. The keys a program inherits (its floor and weight, importance, captions)
/// are given at `level` alone (0: `[defaults]`, 1: the carrier, 2: the program).
struct Files {
    dir: tempfile::TempDir,
    host: String,
    lineup: String,
}

impl Files {
    fn new(level: usize) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path();
        for sub in ["files", "files2", "player", "player2"] {
            std::fs::create_dir(d.join(sub)).unwrap();
        }
        for f in ["files/a.srt", "files/b.srt", "files2/c.srt"] {
            std::fs::write(d.join(f), "1\n00:00:01,000 --> 00:00:02,000\nx\n").unwrap();
        }
        std::fs::write(d.join("files/f.ts"), []).unwrap();

        std::fs::write(d.join("eqam"), "Admin\npw\nGuest\npw\n").unwrap();
        let p = d.display();
        let host = format!(
            "[tuning.gpu]\nkind = \"ref\"\n\
             [tuning.decode]\nready_workers = 4\nspare_cpu_cores = 2.0\n\
             [[output.interface]]\naddress = \"127.0.0.1\"\nmulticast_ttl = 1\n\
             [tuning.statmux]\nalpha = 0.85\nmax_step_share = 0.15\nmin_change_share = 0.03\n\
             [tuning.overload]\nwindow_s = 10.0\nthreshold_share = 0.05\nheadroom_share = 0.1\n\
             [tuner]\nmax_viewers = 8\nring_packets = 8192\nplayer_dir = \"{p}/player\"\n\
             [modulator]\nenabled = true\nurl = \"http://127.0.0.1:1\"\n\
             credentials_file = \"{p}/eqam\"\n\
             [modulator.program_table]\npatch = true\ncheck_interval_min = 360\n\
             alarm_after_h = 24\n\
             [lineup]\nfile = \"{p}/lineup.toml\"\nfile_dirs = [\"{p}/files\"]\n\
             [listen]\nrtmp = \"127.0.0.1:47101\"\nsrt = \"127.0.0.1:47103\"\nudp_ports = [47102]\n"
        );
        // (the keys a program inherits, given at `level` alone)
        let limits = "min_kbps = 1000, weight = 1.0";
        let given = |l: usize| {
            if l == level {
                "importance = 0\ncaptions = { from = \"input_subtitles\", services = [ { language = \"eng\" } ] }\n"
                    .to_owned()
            } else {
                String::new()
            }
        };
        let video = |l: usize| if l == level { limits } else { "" };
        let mut lineup = format!(
            "[statmux]\nenabled = true\n\
             [overload]\nenabled = true\nrecover_s = 300.0\n\
             [defaults]\n{}video = {{ {} }}\n\
             [modulator_plan]\nmode = \"report\"\nlevel_dbmv = 40\n\
             [[input.file]]\nid = \"f\"\npath = \"{p}/files/f.ts\"\n\
             subtitles = [ {{ path = \"{p}/files/a.srt\" }} ]\n",
            given(0),
            video(0)
        );
        for ch in [2, 10, 6, 140] {
            lineup += &format!("[[modulator_plan.rf_module]]\nfirst_rf_channel = {ch}\n");
        }
        lineup += &format!(
            "[[carrier]]\nid = 1\ndestination = \"udp://239.1.1.1:5000\"\n{}\
             video = {{ {} }}\n\
             [[carrier.program]]\nnumber = 1\nid = \"s\"\nshort_name = \"S\"\n\
             virtual_channel = \"20.1\"\nsource_id = 1\nlive_input = \"f\"\n{}\
             video = {{ format = \"480i\", max_kbps = 4000{}{} }}\n",
            given(1),
            video(1),
            given(2),
            if level == 2 { ", " } else { "" },
            video(2)
        );
        let f = Files { dir, host, lineup };
        f.write();
        f
    }

    fn path(&self, p: &str) -> PathBuf {
        self.dir.path().join(p)
    }

    fn host_path(&self) -> PathBuf {
        self.path("config.toml")
    }

    fn write(&self) {
        std::fs::write(self.host_path(), &self.host).unwrap();
        std::fs::write(self.path("lineup.toml"), &self.lineup).unwrap();
    }

    /// The plan of the files as they are, loaded as a start loads them.
    fn plant(&self) -> Plant {
        let r = source::read(&self.host_path()).unwrap();
        crate::config::load_with(&r.text, &Host::default()).unwrap()
    }
}

/// `text` with `from` replaced by `to`, once; `from` must be there.
fn edit(text: &mut String, from: &str, to: &str) {
    assert!(text.contains(from), "{from:?} is not in\n{text}");
    *text = text.replacen(from, to, 1);
}

/// A server's reload transaction on [`Files`], with every thread it gives changes to
/// replaced by what a test can read.
struct Server {
    files: Files,
    r: Reloader,
    running: Arc<Mutex<Plant>>,
    status: super::SharedStatus,
    hub: Receiver<HubReload>,
    priority: crate::decode::Priority,
    table: crate::device::DeviceDesired,
    /// A carrier's multicast socket on the file's interface, as the runtime registers it.
    sink: tb_output::sink::UdpSink,
}

impl Server {
    fn new(level: usize) -> Self {
        Self::of(Files::new(level))
    }

    /// The server that runs `files` as they are written.
    fn of(files: Files) -> Self {
        let read = source::read(&files.host_path()).unwrap();
        // (as a start: with the keys the server keeps for RTMP and SRT inputs)
        let host = Host {
            made_secrets: crate::secrets::fill(&read.text, crate::secrets::Make::Keep).unwrap(),
            ..Host::default()
        };
        let plant = crate::config::load_with(&read.text, &host).unwrap();
        let (hub, hub_rx) = std::sync::mpsc::sync_channel(64);
        let (audio, audio_rx) = std::sync::mpsc::channel();
        let (car, car_rx) = std::sync::mpsc::sync_channel(64);
        std::mem::forget((audio_rx, car_rx));
        let c = &plant.carriers[0];
        let service = c.programs[0].service.clone();
        let priority = crate::decode::Priority::new(c.programs[0].priority);
        let d = plant.device.clone().unwrap();
        let table = crate::device::DeviceDesired::new(
            d.desired.clone(),
            crate::device::TableSettings::of(&d),
        );
        let job = (
            crate::device::Supervised {
                base: d.base_url.clone(),
                accounts: tb_eqam::types::Accounts {
                    admin: tb_eqam::types::Credentials::new("Admin", "pw").unwrap(),
                    read_only: Some(tb_eqam::types::Credentials::new("Guest", "pw").unwrap()),
                },
                supervisor: d.supervisor.clone(),
                unit: None,
            },
            table.clone(),
        );
        let running = Arc::new(Mutex::new(plant.clone()));
        let status = super::SharedStatus::default();
        let sink = tb_output::sink::UdpSink::new(
            std::net::SocketAddrV4::new(std::net::Ipv4Addr::new(239, 1, 1, 1), 5000),
            None,
            1,
        )
        .unwrap();
        let ttls = super::TtlTargets::default();
        ttls.lock()
            .unwrap()
            .push((Some(0), sink.ttl_handle().unwrap()));
        let mut r = Reloader::new(
            read.text,
            plant.clone(),
            super::Targets {
                ttl: Some(ttls),
                hub: Some(hub),
                tables: crate::tables::TablesMailbox::default(),
                priorities: [(service, priority.clone())].into_iter().collect(),
                running: running.clone(),
                carriers: vec![(
                    c.id,
                    crate::on_air::CarrierTables::new(c, tb_psip::version::Versions::new()),
                )],
                audio: Some(super::AudioTargets {
                    tx: audio,
                    carriers: vec![super::AudioCarrier {
                        id: c.id,
                        tx: car,
                        stc0: 0,
                        flex: None,
                    }],
                    wiring: std::collections::HashMap::new(),
                    busy: std::collections::HashMap::new(),
                    pass_busy: std::collections::HashMap::new(),
                    removed: Vec::new(),
                }),
                // (synthetic: no decoder worker is looked for; no program's ends are given
                // it, so it runs no input)
                inputs: Some(Arc::new(Mutex::new(crate::inputs::InputSet::new(
                    crate::inputs::Backend::Synthetic(crate::time::VirtualClock::new(0)),
                    Arc::new(std::sync::atomic::AtomicBool::new(false)),
                    (0, 0, None),
                    plant.passthrough.clone(),
                    Vec::new(),
                    crate::control::SeriesGroup::default(),
                )))),
                factory: None,
                services: None,
                device: Some(crate::device::Supervision::new(Some(job))),
                carrier_factory: None,
                table_joins: None,
                ended: Vec::new(),
            },
            super::ReloadStats::default(),
            status.clone(),
            1_800_000_000,
        );
        r.host = Some(Host::default());
        Server {
            files,
            r,
            running,
            status,
            hub: hub_rx,
            priority,
            table,
            sink,
        }
    }

    fn reload(&mut self) -> Report {
        self.files.write();
        self.r.reload(&self.files.host_path(), 1_800_000_000)
    }

    fn generation(&self) -> u64 {
        self.status.lock().unwrap().generation
    }

    fn running(&self) -> Plant {
        self.running.lock().unwrap().clone()
    }

    /// The messages the video hub was sent since the last call.
    fn hub_sent(&self) -> Vec<HubReload> {
        self.hub.try_iter().collect()
    }
}

/// What a case changes, and what the thread that uses the key must have afterwards.
struct Case {
    /// The key as the schema walk names it.
    key: &'static str,
    /// Where the files give the keys a program inherits ([`Files::new`]).
    level: usize,
    /// The change, made to the files.
    change: fn(&mut Files),
    /// What the server has afterwards (the plan that runs is checked for every case).
    taken: fn(&Server, &Report, &[HubReload]),
}

fn program_change(hub: &[HubReload], what: fn(&super::ProgramChange) -> bool) {
    assert!(
        hub.iter()
            .flat_map(|m| &m.programs)
            .any(|(c, _)| c.service == "s" && what(c)),
        "the hub was not given the program's change"
    );
}

fn limits(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.limits);
    let q = &s.running().carriers[0].programs[0];
    let got = hub
        .iter()
        .flat_map(|m| &m.programs)
        .map(|(c, _)| (c.plan.min_bps, c.plan.weight.to_bits()))
        .next_back()
        .unwrap();
    assert_eq!(got, (q.min_bps, q.weight.to_bits()));
}

fn importance(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.priority);
    assert_eq!(s.priority.get(), 7);
    assert_eq!(s.running().carriers[0].programs[0].priority, 7);
}

fn captions(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert_eq!(p.subtitle_files[0].path, s.files.path("files/b.srt"));
}

fn caption_file_language(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert_eq!(p.subtitle_files[0].language, Some(*b"spa"));
}

fn no_caption_files(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    assert!(
        s.running().carriers[0].programs[0]
            .subtitle_files
            .is_empty()
    );
}

/// The program's captions line (`captions = { from = "input_subtitles", ... }`, at whichever
/// level) made `to`.
fn set_captions(f: &mut Files, to: &str) {
    let a = f
        .lineup
        .find("captions = { from = \"input_subtitles\"")
        .unwrap();
    let b = a + f.lineup[a..].find('\n').unwrap();
    f.lineup.replace_range(a..b, to);
}

fn captions_from(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert_eq!(p.captions_from, crate::config::CaptionsFrom::Input);
    assert!(!p.makes_captions());
}

fn captions_language(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert!(
        p.psip
            .video
            .captions
            .iter()
            .all(|c| c.lang == tb_psip::text::Lang::new("spa").unwrap())
    );
}

fn caption_services_two(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert_eq!(
        p.caption_languages,
        [
            tb_psip::text::Lang::ENG,
            tb_psip::text::Lang::new("spa").unwrap()
        ]
    );
}

fn captions_track(s: &Server, _: &Report, hub: &[HubReload]) {
    program_change(hub, |c| c.captions && !c.video);
    let p = &s.running().carriers[0].programs[0];
    assert_eq!(
        p.caption_services,
        [crate::config::SubtitlePick {
            language: *b"eng",
            input_track: Some(2)
        }]
    );
}

fn statmux(s: &Server, _: &Report, hub: &[HubReload]) {
    let want = s.running().statmux;
    assert!(want.is_some());
    assert!(hub.iter().any(|m| m.statmux == want), "the hub's statmux");
}

fn overload(s: &Server, _: &Report, hub: &[HubReload]) {
    let want = Some(s.running().overload);
    assert!(hub.iter().any(|m| m.overload == want), "the hub's governor");
}

fn program_table(s: &Server, _: &Report, _: &[HubReload]) {
    let d = s.running().device.unwrap();
    let (generation, t) = s.table.table();
    assert_eq!(
        generation, 1,
        "the supervisor was given the table's settings once"
    );
    assert_eq!(t, crate::device::TableSettings::of(&d));
}

/// Viewing's settings, which each request reads from the plan that runs (SPEC §13.6).
fn tuner(s: &Server, _: &Report, _: &[HubReload]) {
    let t = s.running().tuner;
    assert!(
        (t.max_viewers, t.ring_packets, t.player_dir) != (8, 8192, Some(s.files.path("player")))
    );
}

fn ready_workers(s: &Server, r: &Report, _: &[HubReload]) {
    assert_eq!(s.running().ready_workers, 2);
    assert!(
        r.actions
            .iter()
            .any(|a| a.contains("decoder workers kept ready ahead: 2")),
        "{:?}",
        r.actions
    );
}

fn spare_cpu_cores(s: &Server, r: &Report, _: &[HubReload]) {
    assert!((s.running().spare_cpu_cores - 3.0).abs() < 1e-9);
    assert!(
        r.actions.iter().any(|a| a.contains("3 cores kept idle")),
        "{:?}",
        r.actions
    );
}

fn multicast_ttl(s: &Server, r: &Report, _: &[HubReload]) {
    assert_eq!(s.running().output.interfaces[0].ttl, 8);
    // (the socket the carrier sends on has it)
    assert_eq!(s.sink.ttl_handle().unwrap().get().unwrap().unwrap(), 8);
    assert!(
        r.actions.iter().any(|a| a.contains("multicast TTL: 8")),
        "{:?}",
        r.actions
    );
}

fn lineup_file(s: &Server, _: &Report, _: &[HubReload]) {
    let want = s.files.path("lineup2.toml");
    assert_eq!(s.running().lineup.file.as_deref(), Some(want.as_path()));
    // (the API reads and writes the new file from now on)
    let now = s.r.lineup();
    assert_eq!(now.lock().unwrap().file.as_deref(), Some(want.as_path()));
}

fn lineup_seed(s: &Server, _: &Report, _: &[HubReload]) {
    let want = s.files.path("seed.toml");
    assert_eq!(s.running().lineup.seed.as_deref(), Some(want.as_path()));
}

fn file_dirs(s: &Server, _: &Report, _: &[HubReload]) {
    assert_eq!(
        s.running().lineup.file_dirs,
        vec![s.files.path("files"), s.files.path("files2")]
    );
}

fn listen(s: &Server, _: &Report, _: &[HubReload]) {
    let l = s.running().lineup;
    assert!((l.rtmp.port(), l.srt.port(), l.udp_ports) != (47101, 47103, Some(vec![47102])));
}

macro_rules! at_levels {
    ($key:literal, $from:literal, $to:literal, $taken:ident) => {
        [
            Case {
                key: concat!("defaults.", $key),
                level: 0,
                change: |f| edit(&mut f.lineup, $from, $to),
                taken: $taken,
            },
            Case {
                key: concat!("carrier[].", $key),
                level: 1,
                change: |f| edit(&mut f.lineup, $from, $to),
                taken: $taken,
            },
            Case {
                key: concat!("carrier[].program[].", $key),
                level: 2,
                change: |f| edit(&mut f.lineup, $from, $to),
                taken: $taken,
            },
        ]
    };
}

fn cases() -> Vec<Case> {
    let mut v = Vec::new();
    v.extend(at_levels!(
        "video.min_kbps",
        "min_kbps = 1000",
        "min_kbps = 1500",
        limits
    ));
    v.extend(at_levels!(
        "video.weight",
        "weight = 1.0",
        "weight = 2.0",
        limits
    ));
    v.extend(at_levels!(
        "importance",
        "importance = 0",
        "importance = 7",
        importance
    ));
    v.extend(at_levels!(
        "captions.services[].language",
        "{ language = \"eng\" } ]",
        "{ language = \"spa\" } ]",
        captions_language
    ));
    v.extend(at_levels!(
        "captions.services[].input_track",
        "{ language = \"eng\" } ]",
        "{ language = \"eng\", input_track = 2 } ]",
        captions_track
    ));
    v.extend(at_levels!(
        "captions.services[]",
        "{ language = \"eng\" } ]",
        "{ language = \"eng\" }, { language = \"spa\" } ]",
        caption_services_two
    ));
    v.extend([
        Case {
            level: 2,
            key: "input.file[].subtitles[].path",
            change: |f| edit(&mut f.lineup, "files/a.srt", "files/b.srt"),
            taken: captions,
        },
        Case {
            level: 2,
            key: "input.file[].subtitles[].language",
            change: |f| edit(&mut f.lineup, "a.srt\" }", "a.srt\", language = \"spa\" }"),
            taken: caption_file_language,
        },
        Case {
            level: 2,
            key: "input.file[].subtitles[]",
            change: |f| {
                let a = f.path("files/a.srt").display().to_string();
                edit(
                    &mut f.lineup,
                    &format!("subtitles = [ {{ path = \"{a}\" }} ]\n"),
                    "",
                );
            },
            taken: no_caption_files,
        },
    ]);
    for (level, from) in [
        (0, "defaults.captions.from"),
        (1, "carrier[].captions.from"),
        (2, "carrier[].program[].captions.from"),
    ] {
        v.push(Case {
            key: from,
            level,
            change: |f| {
                set_captions(
                    f,
                    "captions = { from = \"input\", services = [ { language = \"eng\" } ] }",
                )
            },
            taken: captions_from,
        });
    }
    v.extend([
        Case {
            level: 2,
            key: "tuner.max_viewers",
            change: |f| edit(&mut f.host, "max_viewers = 8", "max_viewers = 3"),
            taken: tuner,
        },
        Case {
            level: 2,
            key: "tuner.ring_packets",
            change: |f| edit(&mut f.host, "ring_packets = 8192", "ring_packets = 4096"),
            taken: tuner,
        },
        Case {
            level: 2,
            key: "tuner.player_dir",
            change: |f| edit(&mut f.host, "/player\"", "/player2\""),
            taken: tuner,
        },
        Case {
            level: 2,
            key: "overload.enabled",
            change: |f| {
                edit(
                    &mut f.lineup,
                    "[overload]\nenabled = true",
                    "[overload]\nenabled = false",
                )
            },
            taken: overload,
        },
        Case {
            level: 2,
            key: "overload.recover_s",
            change: |f| edit(&mut f.lineup, "recover_s = 300.0", "recover_s = 120.0"),
            taken: overload,
        },
        Case {
            level: 2,
            key: "tuning.overload.window_s",
            change: |f| edit(&mut f.host, "window_s = 10.0", "window_s = 20.0"),
            taken: overload,
        },
        Case {
            level: 2,
            key: "tuning.overload.threshold_share",
            change: |f| {
                edit(
                    &mut f.host,
                    "threshold_share = 0.05",
                    "threshold_share = 0.1",
                )
            },
            taken: overload,
        },
        Case {
            level: 2,
            key: "tuning.overload.headroom_share",
            change: |f| edit(&mut f.host, "headroom_share = 0.1", "headroom_share = 0.2"),
            taken: overload,
        },
        Case {
            level: 2,
            key: "tuning.statmux.alpha",
            change: |f| edit(&mut f.host, "alpha = 0.85", "alpha = 0.5"),
            taken: statmux,
        },
        Case {
            level: 2,
            key: "tuning.statmux.max_step_share",
            change: |f| edit(&mut f.host, "max_step_share = 0.15", "max_step_share = 0.3"),
            taken: statmux,
        },
        Case {
            level: 2,
            key: "tuning.statmux.min_change_share",
            change: |f| {
                edit(
                    &mut f.host,
                    "min_change_share = 0.03",
                    "min_change_share = 0.05",
                )
            },
            taken: statmux,
        },
        Case {
            level: 2,
            key: "tuning.decode.ready_workers",
            change: |f| edit(&mut f.host, "ready_workers = 4", "ready_workers = 2"),
            taken: ready_workers,
        },
        Case {
            level: 2,
            key: "tuning.decode.spare_cpu_cores",
            change: |f| {
                edit(
                    &mut f.host,
                    "spare_cpu_cores = 2.0",
                    "spare_cpu_cores = 3.0",
                )
            },
            taken: spare_cpu_cores,
        },
        Case {
            level: 2,
            key: "output.interface[].multicast_ttl",
            change: |f| edit(&mut f.host, "multicast_ttl = 1", "multicast_ttl = 8"),
            taken: multicast_ttl,
        },
        Case {
            level: 2,
            key: "modulator.program_table.patch",
            change: |f| edit(&mut f.host, "patch = true", "patch = false"),
            taken: program_table,
        },
        Case {
            level: 2,
            key: "modulator.program_table.check_interval_min",
            change: |f| {
                edit(
                    &mut f.host,
                    "check_interval_min = 360",
                    "check_interval_min = 60",
                )
            },
            taken: program_table,
        },
        Case {
            level: 2,
            key: "modulator.program_table.alarm_after_h",
            change: |f| edit(&mut f.host, "alarm_after_h = 24", "alarm_after_h = 0"),
            taken: program_table,
        },
        Case {
            level: 2,
            key: "lineup.file",
            change: |f| {
                std::fs::write(f.path("lineup2.toml"), &f.lineup).unwrap();
                edit(&mut f.host, "/lineup.toml\"", "/lineup2.toml\"");
            },
            taken: lineup_file,
        },
        Case {
            level: 2,
            key: "lineup.seed",
            change: |f| {
                std::fs::write(f.path("seed.toml"), &f.lineup).unwrap();
                let seed = format!("seed = \"{}\"\nfile_dirs", f.path("seed.toml").display());
                edit(&mut f.host, "file_dirs", &seed);
            },
            taken: lineup_seed,
        },
        Case {
            level: 2,
            key: "lineup.file_dirs",
            change: |f| {
                let to = format!("/files\", \"{}\"]", f.path("files2").display());
                edit(&mut f.host, "/files\"]", &to);
            },
            taken: file_dirs,
        },
        Case {
            level: 2,
            key: "listen.rtmp",
            change: |f| edit(&mut f.host, ":47101", ":47105"),
            taken: listen,
        },
        Case {
            level: 2,
            key: "listen.srt",
            change: |f| edit(&mut f.host, ":47103", ":47106"),
            taken: listen,
        },
        Case {
            level: 2,
            key: "listen.udp_ports",
            change: |f| edit(&mut f.host, "[47102]", "[47102, 47104]"),
            taken: listen,
        },
    ]);
    v
}

/// The keys the schema walk names that a reload takes in place.
fn in_place_keys() -> Vec<String> {
    let schema: Vec<String> = crate::config::typed_keys().into_keys().collect();
    // (a list of tables is its elements, added or taken out, `input.file[].subtitles[]`, and
    // their keys; a list of values is one key, `lineup.file_dirs`, not its elements)
    let tables = |k: &str| schema.iter().any(|s| s.starts_with(&format!("{k}[].")));
    schema
        .iter()
        .filter(|k| match k.strip_suffix("[]") {
            Some(l) => tables(l) || !schema.iter().any(|s| s == l),
            None => !schema.iter().any(|s| s.starts_with(&format!("{k}."))) && !tables(k),
        })
        .filter(|k| effect_of(k) == Effect::InPlace)
        .cloned()
        .collect()
}

/// One case: the change alone is applied, reported and taken; the same files again change
/// nothing.
fn check(case: &Case) {
    let key = case.key;
    let mut s = Server::new(case.level);
    let before = s.running();
    let generation = s.generation();
    // (the files as they are: nothing to do, and no thread is given anything)
    let r = s.reload();
    assert_eq!(r.result, Outcome::Unchanged, "{key}: the same files: {r:?}");
    assert!(r.actions.is_empty() && r.keys.is_empty(), "{key}: {r:?}");
    assert_eq!(s.generation(), generation, "{key}: the same files");
    assert!(s.hub_sent().is_empty(), "{key}: the same files");
    (case.change)(&mut s.files);
    s.files.write();
    let want = s.files.plant();
    assert_ne!(want, before, "{key}: the case changes nothing in the plan");
    let r = s.reload();
    // reported: the key, in place, and nothing else
    assert!(
        r.changes.iter().any(|c| c.key == key),
        "{key}: not among the changed keys: {:?}",
        r.keys
    );
    assert!(
        r.changes.iter().all(|c| c.effect == Effect::InPlace),
        "{key}: {:?}",
        r.keys
    );
    // applied, with what it does said, the generation one more
    assert_eq!(r.result, Outcome::Applied, "{key}: {r:?}");
    assert!(!r.actions.is_empty(), "{key}: no action: {r:?}");
    assert_eq!(s.generation(), generation + 1, "{key}: the generation");
    // the plan that runs is the new file's, and `GET /api/config` explains it
    let runs = s.running();
    assert!(runs == want, "{key}: the plan that runs is not the file's");
    assert!(*s.r.plant() == want, "{key}: the reload's own plan");
    assert_ne!(
        crate::config::explain::json(&runs),
        crate::config::explain::json(&before),
        "{key}: /api/config shows no change"
    );
    // the thread that uses it has it
    let hub = s.hub_sent();
    (case.taken)(&s, &r, &hub);
    // the same files again: nothing more
    let table = s.table.table().0;
    let r = s.reload();
    assert_eq!(r.result, Outcome::Unchanged, "{key}: again: {r:?}");
    assert!(
        r.actions.is_empty() && r.keys.is_empty(),
        "{key}: again: {r:?}"
    );
    assert_eq!(s.generation(), generation + 1, "{key}: again");
    assert!(s.hub_sent().is_empty(), "{key}: again");
    assert_eq!(s.table.table().0, table, "{key}: again");
    // a comment is no change
    s.files.host.push_str("# a comment\n");
    s.files.lineup.push_str("# a comment\n");
    let r = s.reload();
    assert_eq!(r.result, Outcome::Unchanged, "{key}: a comment: {r:?}");
    assert_eq!(s.generation(), generation + 1, "{key}: a comment");
    assert!(s.hub_sent().is_empty(), "{key}: a comment");
}

/// Each key the reload takes in place has a case.
#[test]
fn every_in_place_key_has_a_case() {
    let cases: Vec<&str> = cases().iter().map(|c| c.key).collect();
    let keys = in_place_keys();
    let missing: Vec<&String> = keys
        .iter()
        .filter(|k| !cases.contains(&k.as_str()))
        .collect();
    assert!(missing.is_empty(), "in place, with no case: {missing:#?}");
    let stale: Vec<&&str> = cases
        .iter()
        .filter(|c| !keys.iter().any(|k| k == *c))
        .collect();
    assert!(stale.is_empty(), "cases of no key in place: {stale:#?}");
}

/// Each key the reload takes in place is applied, reported and taken by its thread; the same
/// files again change nothing. Every case is run, and every failure named.
#[test]
fn every_in_place_key_is_carried() {
    let failed: Vec<String> = cases()
        .iter()
        .filter_map(|c| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| check(c)))
                .err()
                .map(|e| {
                    let why = e
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                        .unwrap_or_default();
                    format!("{}: {}", c.key, why.lines().next().unwrap_or(""))
                })
        })
        .collect();
    assert!(failed.is_empty(), "not carried:\n{}", failed.join("\n"));
}

/// A path the lineup names must be inside `[lineup] file_dirs` as the reload's own host file
/// gives them, and a port inside `[listen]`: the fence moves with the reload that moves it.
#[test]
fn the_fence_is_the_new_files() {
    let mut s = Server::new(2);
    let p = s.files.path("files2/c.srt").display().to_string();
    let a = s.files.path("files/a.srt").display().to_string();
    edit(&mut s.files.lineup, &a, &p);
    let r = s.reload();
    assert_eq!(r.result, Outcome::Invalid, "{r:?}");
    let to = format!("/files\", \"{}\"]", s.files.path("files2").display());
    edit(&mut s.files.host, "/files\"]", &to);
    let r = s.reload();
    assert_eq!(r.result, Outcome::Applied, "{r:?}");
    assert_eq!(
        s.running().carriers[0].programs[0].subtitle_files[0].path,
        Path::new(&p)
    );
}

/// A reload in steps (a carrier made anew, SPEC §13.4) loads each step with the keys the
/// server keeps for RTMP and SRT inputs (`crate::secrets`). A step's file is written from the
/// parsed tables, without the mark that names the lineup file, and until 2026-12-08 the store
/// was found by that mark only: every step lost the server's keys and was refused ("no stream
/// key"), for an input on another carrier, or on none.
#[test]
fn a_reload_in_steps_keeps_the_server_s_keys() {
    let mut files = Files::new(2);
    files.lineup += "[[input.rtmp]]\nid = \"cam\"\n";
    files.write();
    let mut s = Server::of(files);
    let store = s.files.path(crate::secrets::FILE_NAME);
    assert!(crate::secrets::read(&store).unwrap().contains_key("cam"));
    edit(
        &mut s.files.lineup,
        "id = 1\ndestination",
        "id = 1\ntsid = 0x0999\ndestination",
    );
    s.files.write();
    let r = s.r.dry_run(&s.files.host_path(), 1_800_000_000);
    // (this server makes no carrier, so it refuses the steps for that reason alone)
    assert!(r.error.is_none(), "{r:?}");
    assert!(!r.refused.is_empty(), "{r:?}");
    assert!(
        r.refused.iter().all(|x| x.contains("only at start")),
        "{:?}",
        r.refused
    );
}

/// A reload of the files keeps the tracks a program's input gave it (SPEC §8.3: its audio
/// follows its input, `Reloader::follow_audio`): the file says one track, the program runs
/// with its input's two, and the reload's new plan carries the two (with its carrier's
/// lineup), so the reload changes nothing; a program moved to another live input does not
/// carry them (its new input gives it its own).
#[test]
fn a_reload_keeps_the_tracks_a_program_s_input_gave_it() {
    let inputs = "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n\
                  [[input.udp]]\nid = \"in2\"\nbind = \"127.0.0.1:5002\"\n";
    let program = |live: &str| {
        crate::config::tests::plant(
            "",
            &[&format!(
                "live_input = \"{live}\"\nvideo = {{ format = \"480i\", max_kbps = 4000 }}"
            )],
            inputs,
        )
    };
    let mut running = crate::config::load(&program("in")).unwrap();
    {
        let c = &mut running.carriers[0];
        let q = &mut c.programs[0];
        let (plans, entries) =
            crate::config::follow_audio(q, &[Some(*b"eng"), Some(*b"spa")]).unwrap();
        q.audio = plans;
        q.psip.audio = entries;
        c.lineup = tb_psip::lineup::Carrier::new(
            c.lineup.tsid(),
            c.programs.iter().map(|p| p.psip.clone()).collect(),
        )
        .unwrap();
    }
    let mut new = crate::config::load(&program("in")).unwrap();
    assert_eq!(new.carriers[0].programs[0].audio.len(), 1);
    super::carry_follow(&running, &mut new);
    assert_eq!(new.carriers[0].programs[0], running.carriers[0].programs[0]);
    assert_eq!(new.carriers[0].lineup, running.carriers[0].lineup);
    let mut moved = crate::config::load(&program("in2")).unwrap();
    super::carry_follow(&running, &mut moved);
    assert_eq!(moved.carriers[0].programs[0].audio.len(), 1);
}

/// The plan that runs after a reload shares each kept program's rung with the one before
/// (SPEC §12.1: the video hub steps a program down and back on the cell its plan was given;
/// the live document, the alarms and the decoder threads read the plan that runs). A reload
/// of the files loads a new cell at the top rung. Until 2026-12-08 the plan that ran then had
/// it: after any reload the UI showed a stepped-down program at its configured format while
/// the wire stayed at 480i, a step down after it raised no alarm, and a reload said it
/// "stepped back up" (the third walkthrough).
#[test]
fn a_reload_keeps_each_program_s_rung() {
    let mut s = Server::new(2);
    let cell = s.running().carriers[0].programs[0].rung.clone();
    // (the hub steps the program down on the cell it was given)
    cell.set(1);
    edit(
        &mut s.files.lineup,
        "short_name = \"S\"",
        "short_name = \"S2\"",
    );
    let r = s.reload();
    assert_eq!(r.result, Outcome::Applied, "{r:?}");
    let now = s.running().carriers[0].programs[0].rung.clone();
    assert_eq!(
        now.get(),
        1,
        "the plan that runs reads the rung the hub has"
    );
    // (one cell: a step after the reload is seen too)
    cell.set(0);
    assert_eq!(now.get(), 0);
}

/// A program whose audio follows its input carries as many of the input's streams as its
/// carrier has room for, in the input's order, and says what it leaves out (SPEC §8.3; the
/// watcher raises it). Without the statmux the tracks beyond the one the loader counted take
/// what the carrier's budget has left. Until 2026-12-08 a third language that did not fit was
/// refused at debug level on every look, with no log line or alarm (the third walkthrough).
#[test]
fn a_following_program_carries_what_fits_and_says_what_it_leaves_out() {
    let mut s = Server::new(2);
    {
        let p = &mut s.r.plant.carriers[0].programs[0];
        p.live = Some("in".into());
        p.audio_follows = true;
    }
    s.r.plant.statmux = None;
    // (room for one track more: a 5.1 AC-3 track takes 423 kbit/s of packets)
    for l in &mut s.r.plant.carriers[0].budget {
        if l.what == "left" {
            l.bps = 500_000;
        }
    }
    let seen = |l: &[&[u8; 3]]| -> std::collections::HashMap<String, Vec<Option<[u8; 3]>>> {
        [("in".to_owned(), l.iter().map(|x| Some(**x)).collect())]
            .into_iter()
            .collect()
    };
    let three = seen(&[b"eng", b"spa", b"fra"]);
    s.r.follow_with(&three, 100);
    s.r.follow_with(&three, 100 + super::FOLLOW_SETTLE_S);
    let langs = |s: &Server| -> Vec<String> {
        s.running().carriers[0].programs[0]
            .audio
            .iter()
            .map(|a| String::from_utf8_lossy(&a.lang.bytes()).into_owned())
            .collect()
    };
    assert_eq!(langs(&s), ["eng", "spa"]);
    // what the modulator's supervisor expects of the slot on Stream Info follows: the video
    // and both tracks (until 2026-12-08 the plan as loaded, one track: "programs differ" for
    // good, the nixark walkthrough)
    let slot = tb_eqam::types::Slot::new(1).unwrap();
    let streams = |p: &crate::config::Plant| {
        p.device.as_ref().unwrap().desired.programs[&slot][0]
            .streams
            .len()
    };
    assert_eq!(streams(&s.r.plant), 3);
    assert_eq!(streams(&s.running()), 3);
    let note = s.status.lock().unwrap().audio_left_out.get("s").cloned();
    let note = note.expect("what it leaves out is said");
    assert!(
        note.contains("3 audio streams (eng, spa, fra); 2 carried (eng, spa)"),
        "{note}"
    );
    // the input gives two: nothing left out
    let two = seen(&[b"eng", b"spa"]);
    s.r.follow_with(&two, 200);
    s.r.follow_with(&two, 200 + super::FOLLOW_SETTLE_S);
    assert_eq!(langs(&s), ["eng", "spa"]);
    assert!(s.status.lock().unwrap().audio_left_out.is_empty());
}

/// A carrier that a reload takes off and makes again is off the air for a moment, and the
/// report's `changes` say so, whatever key made it so (owner's walkthrough, 2026-12-08: a
/// module's modulation changed, which changes the rate of its carriers, read "nothing on air"
/// while the reload took carrier 9 off and made it again). Module 1's modulation: carrier 1
/// (slot 1) is made anew in a later step.
#[test]
fn a_carrier_made_anew_is_said_on_the_air() {
    let mut s = Server::new(2);
    edit(
        &mut s.files.lineup,
        "first_rf_channel = 2\n",
        "first_rf_channel = 2\nmodulation = \"64b\"\n",
    );
    s.files.write();
    let r = s.r.dry_run(&s.files.host_path(), 1_800_000_000);
    assert!(r.error.is_none(), "{r:?}");
    let items = |r: &Report| -> Vec<serde_json::Value> {
        r.json()["changes"].as_array().cloned().unwrap_or_default()
    };
    let said: Vec<(String, String)> = items(&r)
        .iter()
        .map(|c| {
            (
                c["url"].as_str().unwrap_or("").to_owned(),
                c["impact"].as_str().unwrap_or("").to_owned(),
            )
        })
        .collect();
    assert!(
        said.iter()
            .any(|(at, what)| at == "carrier/1" && what.contains("off the air")),
        "{said:?}"
    );
    // the key itself says what the box does with it, not "nothing on air"
    assert!(
        said.iter().any(|(at, what)| {
            at == "modulator_plan/rf_module/1/modulation" && what.contains("drop for a moment")
        }),
        "{said:?}"
    );
    // with the carrier's own key changed as well, the carrier is said once
    edit(
        &mut s.files.lineup,
        "id = 1\ndestination",
        "id = 1\ntsid = 0x0999\ndestination",
    );
    s.files.write();
    let r = s.r.dry_run(&s.files.host_path(), 1_800_000_000);
    let carrier_1 = items(&r)
        .iter()
        .filter(|c| {
            c["url"]
                .as_str()
                .is_some_and(|u| u.starts_with("carrier/1"))
        })
        .filter(|c| c["class"] == "carrier")
        .count();
    assert_eq!(carrier_1, 1, "{:?}", items(&r));
}
