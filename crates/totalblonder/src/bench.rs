//! `totalblonder --bench`: what the encoders run on, and how many programs of each mix the
//! server's encode path keeps up with on this card.
//!
//! Each mix is a plant made here (no configuration file): its programs fed by synthetic inputs
//! (`live::run_synthetic`, a moving gradient of 720×480 scaled to the program's format), run
//! offline as fast as it goes (`runtime::Mode::Offline`): conversion, the encoders, audio, the
//! statmux, the muxes and the tables, into carrier files in a temporary directory that is
//! removed afterwards. Inputs are not decoded, so the decoder (NVDEC, VA-API or software) is not
//! measured: the line that names it says what the server would use for live inputs.
//!
//! A mix names a unit (`1080i`, `1x1080i,1x720p,4x480i`, `720p/h264`), and the bench adds
//! units until the card buckles: the count is doubled while the plant keeps up with real time,
//! then the step between the last that kept up and the first that did not is halved until it
//! is one unit. A run that fails (the card's memory, a worker that cannot start) is a buckle
//! too, and its reason is printed. Nothing is sized to a card: the same command finds the
//! limit of a small card and of a large one, which is what it is for (a new GPU).
//!
//! Each count runs twice, a short run and a long one, each in a process of its own, and the
//! speed is taken from the difference, so that the start (the card's context, the kernels, the
//! workers) is left out. `× realtime` is stream seconds made per wall second: at 1 or above,
//! the count keeps up. The gradient is easier to code than a real picture, and inputs are not
//! decoded, so the limit is an upper bound; the real-time scale gate (`tools/scale/gate.sh`)
//! measures one with real inputs.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail};

use crate::config::{self, DecodePlan, Format, VideoDevice};
use crate::runtime;

/// The units ramped when none is named: each format alone, bench.py's mixed unit, and H.264.
pub const DEFAULT_MIXES: &[&str] = &[
    "1080i",
    "720p",
    "480i",
    "1x1080i,1x720p,4x480i",
    "720p/h264",
];

/// The most programs a ramp goes to, the most a server takes: 16 carriers (the modulator's
/// input slots) of 6 programs (MPTS mode). A card that keeps up there is reported "at least".
pub const MAX_PROGRAMS: u32 = 96;

/// One term of a mix: `count` programs of `format` in `codec`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Term {
    /// Programs.
    pub count: u32,
    /// The format's name as the configuration writes it.
    pub format: &'static str,
    /// MPEG-2 (`false`) or H.264.
    pub h264: bool,
}

/// A mix as written on the command line: `[N x]FORMAT[/h264]`, separated by commas
/// (`1x1080i,4x480i,2x720p/h264`; `1080i` is `1x1080i`).
pub fn parse_mix(s: &str) -> anyhow::Result<Vec<Term>> {
    let mut terms = Vec::new();
    for t in s.split(',').map(str::trim).filter(|t| !t.is_empty()) {
        let (count, rest) = match t.split_once('x') {
            Some((n, rest)) => (
                n.trim()
                    .parse::<u32>()
                    .with_context(|| format!("{t:?}: [COUNTx]FORMAT[/h264], e.g. 4x1080i"))?,
                rest,
            ),
            None => (1, t),
        };
        if count == 0 || count > MAX_PROGRAMS {
            bail!("{t:?}: 1 to {MAX_PROGRAMS} programs");
        }
        let (fmt, codec) = match rest.split_once('/') {
            Some((f, c)) => (f.trim(), c.trim()),
            None => (rest.trim(), "mpeg2"),
        };
        let format = match fmt {
            "1080i" => "1080i",
            "1080p" => "1080p",
            "720p" => "720p",
            "480i" => "480i",
            _ => bail!("{t:?}: format one of 1080i, 1080p, 720p, 480i"),
        };
        let h264 = match codec {
            "mpeg2" => false,
            "h264" => true,
            _ => bail!("{t:?}: codec mpeg2 (the default) or h264"),
        };
        terms.push(Term {
            count,
            format,
            h264,
        });
    }
    if terms.is_empty() {
        bail!("{s:?}: an empty mix");
    }
    Ok(terms)
}

/// `n` units of `unit`, as a mix is written.
pub fn times(unit: &[Term], n: u32) -> String {
    unit.iter()
        .map(|t| {
            format!(
                "{}x{}{}",
                t.count * n,
                t.format,
                if t.h264 { "/h264" } else { "" }
            )
        })
        .collect::<Vec<_>>()
        .join(",")
}

/// The rates of a format's programs, kbit/s: (max, min).
fn rates(format: &str) -> (u32, u32) {
    match format {
        "1080i" | "1080p" => (12_000, 4_000),
        "720p" => (8_000, 3_000),
        _ => (4_000, 1_500),
    }
}

/// The format of the configuration's name.
fn format(name: &str) -> Format {
    match name {
        "1080i" => Format::F1080i,
        "1080p" => Format::F1080p,
        "720p" => Format::F720p,
        _ => Format::F480i,
    }
}

/// The plant of a mix as configuration text: the statmux on, the programs packed onto
/// carriers by their least rates (at most 30 Mbit/s of them and 6 programs a carrier, the
/// most a carrier takes), each into a file in `dir`, each fed by its own synthetic input.
pub fn plant_text(terms: &[Term], gpu: &str, dir: &Path) -> String {
    const AUDIO_KBPS: u32 = 192;
    let mut s = format!(
        "[defaults]\naudio = [{{ language = \"eng\", layout = \"stereo\", rate_kbps = \
         {AUDIO_KBPS} }}]\n[statmux]\nenabled = true\n[control]\nenabled = false\n\
         [tuning.gpu]\nkind = \"{gpu}\"\n"
    );
    let mut inputs = String::new();
    let (mut carrier, mut on_carrier, mut load, mut n) = (0u32, 0u32, u32::MAX, 0u32);
    for t in terms {
        let (max, min) = rates(t.format);
        let codec = if t.h264 { ", codec = \"h264\"" } else { "" };
        for _ in 0..t.count {
            if on_carrier == 6 || load.saturating_add(min + AUDIO_KBPS) > 30_000 {
                carrier += 1;
                on_carrier = 0;
                load = 0;
                s += &format!(
                    "[[carrier]]\nid = {carrier}\ndestination = \"file:{}/c{carrier}.ts\"\n",
                    dir.display()
                );
            }
            on_carrier += 1;
            load += min + AUDIO_KBPS;
            n += 1;
            s += &format!(
                "[[carrier.program]]\nnumber = {on_carrier}\nid = \"p{n}\"\nshort_name = \"P{n}\"\n\
                 virtual_channel = \"{carrier}.{on_carrier}\"\nsource_id = {n}\nlive_input = \"in{n}\"\n\
                 video = {{ format = \"{}\", max_kbps = {max}, min_kbps = {min}{codec} }}\n",
                t.format
            );
            inputs += &format!("[[input.file]]\nid = \"in{n}\"\npath = \"/dev/null\"\n");
        }
    }
    s + &inputs
}

/// What one mix did.
struct Measured {
    /// Stream seconds per wall second.
    speed: f64,
    /// Coded pictures per wall second, every program.
    pictures: f64,
    /// Macroblocks per wall second, every program.
    macroblocks: f64,
}

/// `totalblonder --bench-run SECONDS --mix MIX --gpu KIND`: one offline run of the mix, in a
/// process of its own. Each run is one: a server does not give back all its memory when a run
/// ends (one run is all a server makes), and runs in one process grew to 12 GB by the sixth.
pub fn run_one(mix: &str, gpu: &str, seconds: f64) -> anyhow::Result<()> {
    let terms = parse_mix(mix)?;
    let dir = scratch()?;
    let text = plant_text(&terms, gpu, &dir);
    let r = config::load_with(&text, &config::Host::from_env())
        .map_err(anyhow::Error::from)
        .and_then(|plant| {
            let tel = tb_telemetry::init(&tb_telemetry::Config::default())?;
            runtime::run(
                plant,
                runtime::Mode::Offline {
                    duration: Duration::from_secs_f64(seconds),
                    dir: dir.clone(),
                    unix0: None,
                    synthetic_inputs: true,
                },
                &tel,
            )
        });
    let _ = std::fs::remove_dir_all(&dir);
    r
}

/// The wall time of [`run_one`] in a child process; its log is kept from the terminal, and the
/// error it ended with is this one's.
fn timed(mix: &str, gpu: &str, seconds: f64) -> anyhow::Result<Duration> {
    let me = std::env::current_exe()?;
    let t0 = Instant::now();
    let status = std::process::Command::new(me)
        .args([
            "--bench-run",
            &seconds.to_string(),
            "--mix",
            mix,
            "--gpu",
            gpu,
        ])
        .stdin(std::process::Stdio::null())
        .output()
        .context("starting the run")?;
    let wall = t0.elapsed();
    if !status.status.success() {
        let log = String::from_utf8_lossy(&status.stderr);
        let why = log
            .lines()
            .rev()
            .find(|l| l.starts_with("totalblonder:"))
            .or_else(|| log.lines().rev().find(|l| l.contains("ERROR")))
            .unwrap_or("no error printed")
            .trim_start_matches("totalblonder: ");
        bail!("{} ({})", why, status.status);
    }
    Ok(wall)
}

/// The mix run for `short` and `seconds` of stream.
fn measure(
    mix: &str,
    terms: &[Term],
    gpu: &str,
    seconds: f64,
    short: f64,
) -> anyhow::Result<Measured> {
    let a = timed(mix, gpu, short)?;
    let b = timed(mix, gpu, seconds)?;
    // (a long run no slower than the short one: the start dominated; the long run alone)
    let span = (b.saturating_sub(a)).as_secs_f64();
    let speed = if span > 0.0 {
        (seconds - short) / span
    } else {
        seconds / b.as_secs_f64()
    };
    let (mut pictures, mut macroblocks) = (0.0, 0.0);
    for t in terms {
        let f = format(t.format);
        let (w, h) = f.size();
        let (n, d) = f.fps();
        let fps = f64::from(n) / f64::from(d);
        pictures += f64::from(t.count) * fps;
        macroblocks += f64::from(t.count) * fps * f64::from(w.div_ceil(16) * h.div_ceil(16));
    }
    Ok(Measured {
        speed,
        pictures: pictures * speed,
        macroblocks: macroblocks * speed,
    })
}

/// A new empty directory for a run's carriers.
fn scratch() -> anyhow::Result<PathBuf> {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let d = std::env::temp_dir().join(format!(
        "totalblonder-bench-{}-{}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&d).with_context(|| d.display().to_string())?;
    Ok(d)
}

/// The lines that say what the encoders and the decoder run on, for a plant of `gpu`.
fn offload_lines(gpu: &str, any_h264: bool) -> anyhow::Result<Vec<String>> {
    let dir = std::env::temp_dir();
    let text = plant_text(
        &[Term {
            count: 1,
            format: "480i",
            h264: false,
        }],
        gpu,
        &dir,
    );
    let plant = config::load_with(&text, &config::Host::from_env())?;
    let cfgs = crate::calibration::formats(&plant);
    let card = match crate::calibration::key_of(plant.video, &cfgs) {
        Ok(k) => format!("{} (driver {}, {})", k.card, k.driver, k.pci_bus_id),
        Err(e) if plant.video == VideoDevice::Ref => e,
        Err(e) => format!("not usable: {e}"),
    };
    let video = match plant.video {
        VideoDevice::Cuda(i) => format!("CUDA, card {i}"),
        VideoDevice::Hip(i) => format!("HIP, card {i}"),
        VideoDevice::Ref => "reference kernels on the CPU (slow)".to_owned(),
    };
    let decode = match plant.decode {
        DecodePlan::Host => "software (libavcodec, in the sandboxed worker)".to_owned(),
        DecodePlan::Device { hw } => {
            format!("{hw:?} on the card, software for what it has no room for")
        }
    };
    let h264 = match runtime::encworker_path() {
        Ok(p) => format!("x264 on the CPU, in the sandboxed worker ({})", p.display()),
        Err(e) if any_h264 => format!("{e}: the H.264 mixes will fail"),
        Err(_) => "x264 on the CPU (no worker found)".to_owned(),
    };
    let libs = match tb_driver_path::setup() {
        Some(Ok(s)) => s.to_string(),
        Some(Err(e)) => format!("without links: {e}"),
        None => "not looked for".to_owned(),
    };
    Ok(vec![
        format!("driver:        {libs}"),
        format!("MPEG-2 encode: {video}: {card}"),
        format!("H.264 encode:  {h264}"),
        format!("decode:        {decode} (live inputs; not measured here)"),
    ])
}

/// One count of a ramp: its programs and what it did.
struct Probe {
    n: u32,
    result: anyhow::Result<Measured>,
}

impl Probe {
    fn kept_up(&self) -> bool {
        self.result.as_ref().is_ok_and(|m| m.speed >= 1.0)
    }
}

/// `totalblonder --bench`.
#[allow(clippy::print_stdout, reason = "a command's report")]
pub fn run(mixes: &[String], gpu: &str, seconds: f64) -> anyhow::Result<()> {
    use std::io::Write;
    let names: Vec<String> = if mixes.is_empty() {
        DEFAULT_MIXES.iter().map(|m| (*m).to_owned()).collect()
    } else {
        mixes.to_vec()
    };
    let parsed: Vec<(String, Vec<Term>)> = names
        .into_iter()
        .map(|m| {
            let t = parse_mix(&m)?;
            Ok((m, t))
        })
        .collect::<anyhow::Result<_>>()?;
    if !(2.0..=3600.0).contains(&seconds) {
        bail!("--seconds: 2 to 3600");
    }
    let short = (seconds / 4.0).clamp(1.0, 5.0);
    let any_h264 = parsed.iter().any(|(_, t)| t.iter().any(|t| t.h264));
    for l in offload_lines(gpu, any_h264)? {
        println!("{l}");
    }
    println!(
        "\nunits are added until the plant no longer keeps up with real time; {seconds} s of \
         stream a count\n"
    );
    let mut summary = Vec::new();
    for (name, unit) in &parsed {
        let per: u32 = unit.iter().map(|t| t.count).sum();
        let cap = (MAX_PROGRAMS / per).max(1);
        let probe = |n: u32| {
            let mix = times(unit, n);
            print!("  {name}: {n:>3} × ({mix}) ");
            let _ = std::io::stdout().flush();
            let result = measure(&mix, &times_terms(unit, n), gpu, seconds, short);
            match &result {
                Ok(m) => println!("{:.2}× realtime", m.speed),
                Err(e) => println!("failed: {e:#}"),
            }
            Probe { n, result }
        };
        // doubling until it buckles, then halving the step between
        let mut good: Option<Probe> = None;
        let mut bad: Option<Probe> = None;
        let mut n = 1;
        loop {
            let p = probe(n);
            if p.kept_up() {
                good = Some(p);
                if n == cap {
                    break;
                }
                n = (n * 2).min(cap);
            } else {
                bad = Some(p);
                break;
            }
        }
        while let (Some(g), Some(b)) = (&good, &bad)
            && b.n - g.n > 1
        {
            let p = probe(g.n + (b.n - g.n) / 2);
            if p.kept_up() {
                good = Some(p);
            } else {
                bad = Some(p);
            }
        }
        summary.push((name.clone(), per, good, bad));
    }
    println!(
        "\n{:<24} {:>6} {:>9} {:>10} {:>11} {:>12}  next unit",
        "unit", "units", "programs", "× realtime", "pictures/s", "Mmacroblk/s"
    );
    for (name, per, good, bad) in &summary {
        let next = match bad {
            Some(Probe { result: Ok(m), .. }) => format!("{:.2}× realtime", m.speed),
            Some(Probe { result: Err(e), .. }) => format!("failed: {e:#}"),
            None => format!("not tried: {MAX_PROGRAMS} programs is the most a server takes"),
        };
        match good {
            Some(Probe { n, result: Ok(m) }) => println!(
                "{name:<24} {:>6} {:>9} {:>10.2} {:>11.0} {:>12.2}  {next}",
                if bad.is_none() {
                    format!("≥{n}")
                } else {
                    n.to_string()
                },
                n * per,
                m.speed,
                m.pictures,
                m.macroblocks / 1e6,
            ),
            _ => println!("{name:<24} {:>6} {:>9} {:>10}  {next}", 0, 0, "-"),
        }
    }
    println!(
        "\nunits: the most that kept up (× realtime ≥ 1), on synthetic pictures without decoding: \
         an upper bound."
    );
    Ok(())
}

/// The terms of `n` units of `unit`.
fn times_terms(unit: &[Term], n: u32) -> Vec<Term> {
    unit.iter()
        .map(|t| Term {
            count: t.count * n,
            ..t.clone()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixes_parse_both_ways() {
        assert_eq!(
            parse_mix("1x1080i, 4x480i,2x720p/h264").unwrap(),
            vec![
                Term {
                    count: 1,
                    format: "1080i",
                    h264: false
                },
                Term {
                    count: 4,
                    format: "480i",
                    h264: false
                },
                Term {
                    count: 2,
                    format: "720p",
                    h264: true
                },
            ]
        );
        assert_eq!(
            parse_mix("720p/h264").unwrap(),
            parse_mix("1x720p/h264").unwrap()
        );
        assert_eq!(
            times(&parse_mix("1x1080i,4x480i/h264").unwrap(), 3),
            "3x1080i,12x480i/h264"
        );
        for bad in [
            "",
            "4",
            "0x480i",
            "4x576i",
            "4x480i/hevc",
            "x480i",
            "301x480i",
        ] {
            assert!(parse_mix(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_default_mix_is_a_valid_plant() {
        let dir = std::env::temp_dir();
        for unit in DEFAULT_MIXES {
            let u = parse_mix(unit).unwrap();
            let per: u32 = u.iter().map(|t| t.count).sum();
            // the largest count a ramp makes, too
            for m in [times(&u, 1), times(&u, MAX_PROGRAMS / per)] {
                let m = &m;
                let text = plant_text(&parse_mix(m).unwrap(), "ref", &dir);
                let plant = config::load(&text).unwrap_or_else(|e| panic!("{m}: {e}\n{text}"));
                let programs: usize = plant.carriers.iter().map(|c| c.programs.len()).sum();
                let want: u32 = parse_mix(m).unwrap().iter().map(|t| t.count).sum();
                assert_eq!(programs, want as usize, "{m}");
                assert!(plant.carriers.iter().all(|c| c.programs.len() <= 6), "{m}");
            }
        }
    }
}
