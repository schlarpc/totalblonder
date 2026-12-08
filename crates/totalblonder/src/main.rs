//! `totalblonder --config FILE [--experiment FILE] [--offline SECONDS --out DIR [--reload-at
//! SECONDS FILE]…] [--duration SECONDS] [--check [--env] [--device] [--explain]] [--reload]
//! [--lineup] [--calibrate [--if-missing]]`, or `totalblonder --bench [--mix MIX]... [--gpu KIND]
//! [--seconds S]`
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "a command-line program"
)]

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, bail};
use totalblonder::{config, runtime};

const USAGE: &str = "totalblonder --config FILE [--experiment FILE] \
                     [--check [--env] [--device] [--explain]] \
                     [--offline SECONDS --out DIR [--reload-at SECONDS FILE]...] \
                     [--duration SECONDS] [--reload [--dry-run]] [--lineup] \
                     [--calibrate [--if-missing]]\n\
                     totalblonder --bench [--mix [COUNTx]FORMAT[/h264],...]... \
                     [--gpu auto|cuda|hip|ref] [--seconds S]";

/// The control API a configuration file names: its address, and the API's token when this
/// user can read the file it is in.
struct ControlAt {
    bind: String,
    token: Option<String>,
}

/// One request to the control API at `to`, with its token when there is one: the status code
/// and the body.
fn control_request(to: &ControlAt, request: &str) -> anyhow::Result<(String, String)> {
    use std::io::{Read, Write};
    let bind = &to.bind;
    let mut s =
        std::net::TcpStream::connect(bind).with_context(|| format!("control API {bind}"))?;
    s.set_read_timeout(Some(Duration::from_secs(90)))?;
    let auth = to
        .token
        .as_ref()
        .map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    write!(
        s,
        "{request} HTTP/1.1\r\nHost: {bind}\r\nContent-Length: 0\r\n{auth}Connection: close\r\n\r\n"
    )?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let status = out.split_whitespace().nth(1).unwrap_or("").to_owned();
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("").trim().to_owned();
    Ok((status, body))
}

/// Prints a reload's report, leaving out the first `seen` lines of what was applied (printed
/// before); the number of applied lines it has.
fn print_report(report: &serde_json::Value, dry: bool, seen: usize) -> usize {
    let lines = |key: &str| -> Vec<String> {
        report[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a.as_str().map(str::to_owned))
            .collect()
    };
    let done = if dry { "would apply" } else { "applied" };
    let applied = lines("actions");
    for a in applied.iter().skip(seen) {
        println!("  {done}: {a}");
    }
    for (what, key) in [
        ("to do", "pending"),
        ("waits", "waiting"),
        ("note", "notes"),
        ("needs a restart", "refused"),
    ] {
        for a in lines(key) {
            println!("  {what}: {a}");
        }
    }
    if let Some(e) = report["error"].as_str() {
        println!("  {e}");
    }
    applied.len()
}

/// How `--reload` reaches the server that runs the file.
enum Way {
    /// Its reload socket, found by the file's path (`control::ReloadSocket`): what the file
    /// says of `[control]` does not matter, so a reload that moves the control API, or
    /// turns it on or off, is asked, followed and answered like any other.
    Socket(PathBuf),
    /// The control address the file names (`[control] bind`): where no server answers on
    /// the socket at all (it was started with another path to the file). Not after a
    /// refusal: a server that refuses this user on its socket would refuse it on the API
    /// too (the user cannot read its token file).
    Control(ControlAt),
}

impl Way {
    /// One request, `reload`, `dry-run` or `config` (the plan and the reload's status):
    /// the status code and the body.
    fn ask(&self, word: &str) -> anyhow::Result<(String, String)> {
        match self {
            Way::Socket(path) => {
                use totalblonder::control::Asked;
                match totalblonder::control::ReloadSocket::ask(path, word) {
                    Asked::Answer(status, body) => {
                        let code = status.split_whitespace().next().unwrap_or("").to_owned();
                        Ok((code, body.trim().to_owned()))
                    }
                    Asked::Refused(why) => bail!("{}", refused(&why)),
                    Asked::NoServer => bail!("the server's reload socket no longer answers"),
                }
            }
            Way::Control(bind) => control_request(
                bind,
                match word {
                    "reload" => "POST /api/reload",
                    "dry-run" => "POST /api/reload?dry_run=1",
                    _ => "GET /api/config",
                },
            ),
        }
    }
}

/// What `--reload` says when the server that runs the file refused this user.
fn refused(why: &str) -> String {
    format!(
        "the server that runs this file refused this user on its reload socket: {why} \
         (nothing was asked elsewhere, and nothing was applied by this request)"
    )
}

/// The control address the file names, for a server that does not answer on its reload
/// socket, and the API's token from the token file it names (`[control] token_file`, else
/// the default in this user's configuration directory) when this user can read it. The
/// address is read from the file as TOML, so a file that does not load still reaches the
/// server, which reports why.
fn control_of(text: &str) -> anyhow::Result<ControlAt> {
    // (a file that is not TOML still reaches the server, at the default address: the server
    // reports it invalid, and /healthz says so)
    let t: toml::Table = toml::from_str(text).unwrap_or_else(|e| {
        eprintln!("totalblonder: the file is not TOML ({e}); asking 127.0.0.1:8090");
        toml::Table::new()
    });
    let control = t.get("control").and_then(toml::Value::as_table);
    if control
        .and_then(|c| c.get("enabled"))
        .and_then(toml::Value::as_bool)
        == Some(false)
    {
        bail!(
            "no server answers on this file's reload socket, and [control] is off in the \
             file: send the server SIGHUP to reload instead"
        );
    }
    let bind = control
        .and_then(|c| c.get("bind"))
        .and_then(toml::Value::as_str)
        .unwrap_or("0.0.0.0:8090");
    let token_file = match control
        .and_then(|c| c.get("token_file"))
        .and_then(toml::Value::as_str)
    {
        Some(f) => Some(PathBuf::from(f)),
        None => config::Host::from_env()
            .config_home
            .map(|c| totalblonder::token::default_file(&c)),
    };
    let token = token_file.and_then(|f| {
        let bytes = std::fs::read(&f)
            .map_err(|e| {
                eprintln!(
                    "totalblonder: the control API's token file {}: {e}; asking without the \
                     token (the server will refuse: run this as the server's user, or with sudo)",
                    f.display()
                );
            })
            .ok()?;
        totalblonder::token::Token::of_file(&bytes)
            .ok()
            .map(|t| t.secret().to_owned())
    });
    // (a listener of every address is asked on loopback)
    let bind = match bind.parse::<std::net::SocketAddr>() {
        Ok(mut a) if a.ip().is_unspecified() => {
            a.set_ip(if a.is_ipv4() {
                std::net::Ipv4Addr::LOCALHOST.into()
            } else {
                std::net::Ipv6Addr::LOCALHOST.into()
            });
            a.to_string()
        }
        _ => bind.to_owned(),
    };
    Ok(ControlAt { bind, token })
}

/// `--reload`: asks the server running this configuration to reload it, prints the report,
/// and fails unless it was applied or nothing changed. A reload the server makes in several
/// steps, or one that must wait (`started`, SPEC §13.4), is followed to its end: each step
/// is printed as it is applied, and the command ends when the reload has, with its result.
///
/// The server is reached through its reload socket ([`Way::Socket`]), and followed there
/// too: a reload in steps that moves the control API is followed across the move. Where no
/// server answers on the socket, the request and the following go to the control address
/// the file names ([`Way::Control`]).
fn ask_reload(path: &std::path::Path, text: &str, dry: bool) -> anyhow::Result<()> {
    let word = if dry { "dry-run" } else { "reload" };
    // A server that runs this file and refuses this user is not "no server": nothing is
    // asked anywhere else then (the address the file names may not be the server's, and
    // the server has said no). Only where no server answers on the socket at all (it was
    // started with another path to the file) is the control address of the file asked.
    use totalblonder::control::Asked;
    let (way, (status, body)) = match totalblonder::control::ReloadSocket::ask(path, word) {
        Asked::Answer(status, body) => {
            let code = status.split_whitespace().next().unwrap_or("").to_owned();
            (Way::Socket(path.to_owned()), (code, body.trim().to_owned()))
        }
        Asked::Refused(why) => bail!("{}", refused(&why)),
        Asked::NoServer => {
            let way = Way::Control(control_of(text)?);
            let answer = way.ask(word)?;
            (way, answer)
        }
    };
    let mut report: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let mut result = report["result"].as_str().unwrap_or("?").to_owned();
    println!("reload {result} (generation {})", report["generation"]);
    let mut seen = print_report(&report, dry, 0);
    if status == "202" {
        // the server makes the steps, waiting where it must: followed to the end
        let started = report["at_unix"].clone();
        loop {
            std::thread::sleep(Duration::from_millis(500));
            let (_, body) = way.ask("config")?;
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
            let now = &doc["reload"];
            let ours = now["last"]["at_unix"] == started;
            if ours && now["in_flight"] == true && now["last"]["result"] == "started" {
                let applied = now["last"]["actions"].as_array();
                for a in applied.into_iter().flatten().skip(seen) {
                    println!("  applied: {}", a.as_str().unwrap_or(""));
                }
                seen = seen.max(applied.map_or(0, Vec::len));
                continue;
            }
            if !ours {
                println!("  another reload took this one's place; its report:");
                seen = 0;
            }
            report = now["last"].clone();
            result = report["result"].as_str().unwrap_or("?").to_owned();
            print_report(&report, dry, seen);
            println!("reload {result} (generation {})", report["generation"]);
            break;
        }
        if result != "applied" {
            bail!("the server did not apply the reload ({result})");
        }
        return Ok(());
    }
    if status != "200" {
        bail!("the server did not apply the reload ({status} {result})");
    }
    Ok(())
}

/// `--lineup`: prints the lineup the server that runs this file runs (SPEC §13.5.4), as its
/// TOML file: asked through the reload socket, so it works with the control API off, and
/// else of the control API the file names.
fn print_lineup(path: &std::path::Path, text: &str) -> anyhow::Result<()> {
    use totalblonder::control::Asked;
    let (status, body) = match totalblonder::control::ReloadSocket::ask(path, "lineup") {
        Asked::Answer(status, body) => (status, body),
        Asked::Refused(why) => bail!("{}", refused(&why)),
        Asked::NoServer => {
            let (status, body) = control_request(&control_of(text)?, "GET /api/lineup.toml")?;
            (status, format!("{body}\n"))
        }
    };
    if !status.starts_with("200") {
        bail!(
            "the server did not give its lineup: {status} {}",
            body.trim()
        );
    }
    print!("{body}");
    Ok(())
}

fn main() -> ExitCode {
    // First of all: SIGHUP asks for a reload, and must never end the process (its default),
    // even in the first milliseconds (SPEC §13.4); and the start's time line begins.
    runtime::mark_process_start();
    let _ = runtime::sighup();
    // Off NixOS: the GPU driver's libraries through links on LD_LIBRARY_PATH (a new start of
    // this program; tb_driver_path)
    let _ = tb_driver_path::reexec_with_links();
    match real_main() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("totalblonder: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn real_main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut cfg: Option<PathBuf> = std::env::var_os("TOTALBLONDER_CONFIG").map(PathBuf::from);
    let mut offline: Option<f64> = None;
    let mut out: Option<PathBuf> = None;
    let mut duration: Option<f64> = None;
    let mut check = false;
    let mut device = false;
    let mut env = false;
    let mut explain = false;
    let mut reload = false;
    let mut lineup = false;
    let mut dry_run = false;
    let mut calibrate = false;
    let mut if_missing = false;
    let mut reload_at: Vec<(Duration, PathBuf)> = Vec::new();
    let mut experiment: Option<PathBuf> = None;
    let mut bench = false;
    let mut mixes: Vec<String> = Vec::new();
    let mut bench_gpu: Option<String> = None;
    let mut bench_seconds: Option<f64> = None;
    let mut bench_run: Option<f64> = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--config" => cfg = Some(PathBuf::from(val()?)),
            "--offline" => offline = Some(val()?.parse().context("--offline SECONDS")?),
            "--out" => out = Some(PathBuf::from(val()?)),
            "--experiment" => experiment = Some(PathBuf::from(val()?)),
            "--duration" => duration = Some(val()?.parse().context("--duration SECONDS")?),
            "--check" => check = true,
            "--bench" => bench = true,
            "--mix" => mixes.push(val()?),
            // (one run of `--bench`, in its child process)
            "--bench-run" => bench_run = Some(val()?.parse().context("--bench-run SECONDS")?),
            "--gpu" => bench_gpu = Some(val()?),
            "--seconds" => bench_seconds = Some(val()?.parse().context("--seconds S")?),
            "--device" => device = true,
            "--env" => env = true,
            "--explain" => explain = true,
            "--reload-classes-md" => {
                // what a reload does with each key (SPEC §13.4 carries this table)
                print!("{}", totalblonder::reload::keys::table_md());
                return Ok(());
            }
            "--reload" => reload = true,
            "--lineup" => lineup = true,
            "--dry-run" => dry_run = true,
            "--calibrate" => calibrate = true,
            "--if-missing" => if_missing = true,
            "--reload-at" => {
                let at: f64 = val()?.parse().context("--reload-at SECONDS FILE")?;
                reload_at.push((Duration::from_secs_f64(at), PathBuf::from(val()?)));
            }
            "--help" | "-h" => {
                println!("{USAGE}");
                return Ok(());
            }
            x => bail!("unknown option {x}\n{USAGE}"),
        }
    }
    if let Some(s) = bench_run {
        let [mix] = mixes.as_slice() else {
            bail!("--bench-run takes one --mix");
        };
        return totalblonder::bench::run_one(mix, bench_gpu.as_deref().unwrap_or("auto"), s);
    }
    if bench {
        // (no configuration: each mix is a plant of its own, `bench::plant_text`)
        return totalblonder::bench::run(
            &mixes,
            bench_gpu.as_deref().unwrap_or("auto"),
            bench_seconds.unwrap_or(10.0),
        );
    }
    if !mixes.is_empty() || bench_gpu.is_some() || bench_seconds.is_some() {
        bail!("--mix, --gpu and --seconds go with --bench\n{USAGE}");
    }
    let path = cfg.with_context(|| format!("no configuration\n{USAGE}"))?;
    let host_text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    if reload {
        return ask_reload(&path, &host_text, dry_run);
    }
    if lineup {
        return print_lineup(&path, &host_text);
    }
    // The host file and, when it names one, its lineup file (SPEC §13.5.1). A start makes a
    // missing lineup file from the seed once the plan loads; a check only reads the seed.
    let read = config::source::read_host(host_text).with_context(|| path.display().to_string())?;
    let text = read.text.clone();
    if !reload_at.is_empty() && offline.is_none() {
        bail!("--reload-at goes with --offline (in real time: SIGHUP, or --reload)\n{USAGE}");
    }
    // (the keys the server keeps for RTMP and SRT inputs, made for those that have none; a
    // check makes none)
    let make = if check {
        totalblonder::secrets::Make::StandIn
    } else {
        totalblonder::secrets::Make::Keep
    };
    let host = config::Host {
        made_secrets: totalblonder::secrets::fill(&text, make)
            .map_err(anyhow::Error::msg)
            .with_context(|| format!("{}: the inputs' keys", path.display()))?,
        ..config::Host::from_env()
    };
    let mut plant = config::load_with(&text, &host).with_context(|| path.display().to_string())?;
    for n in &read.notes {
        plant.warnings.push(n.clone());
    }
    if let Some(st) = read
        .lineup
        .as_ref()
        .and_then(|l| l.seed_state.as_ref())
        .filter(|s| s.differs)
    {
        plant.warnings.push(st.note.clone());
    }
    if !check
        && let Some(n) = config::source::make_seeded(&read)
            .map_err(anyhow::Error::msg)
            .with_context(|| path.display().to_string())?
    {
        plant.warnings.push(n);
    }
    // (a start runs whatever the count: a reload that would pass the limit is refused, SPEC
    // §13.5.4)
    let tasks = totalblonder::check::tasks_here(&plant);
    if !tasks.ok {
        plant.warnings.push(tasks.what);
    }
    // An experiment (GUIDE §13; never for production) is a file of its own, read again at
    // each reload: the configuration cannot carry one.
    if let Some(e) = &experiment {
        let t = std::fs::read_to_string(e).with_context(|| e.display().to_string())?;
        plant.experiment = config::load_experiment(&t, &plant)
            .with_context(|| format!("{} (--experiment)", e.display()))?;
    }
    if if_missing && !calibrate {
        bail!("--if-missing goes with --calibrate\n{USAGE}");
    }
    // The transform kernel's sizes timed off the air, before the server starts (SPEC §5.6):
    // the card set up as the server would, the choice kept in the state file.
    if calibrate {
        let mode = if if_missing {
            totalblonder::calibration::Offline::IfMissing
        } else {
            totalblonder::calibration::Offline::Always
        };
        let line = totalblonder::calibration::offline(&plant, mode)
            .map_err(|e| anyhow::anyhow!("--calibrate: {e}"))?;
        println!("GPU kernels: {line}");
        return Ok(());
    }
    if (device || env || explain) && !check {
        bail!("--device, --env and --explain go with --check\n{USAGE}");
    }
    if check {
        if explain {
            print!("{}", config::explain::text(&plant));
        }
        for w in &plant.warnings {
            println!("warning: {w}");
        }
        println!(
            "{}: valid ({} carriers)",
            path.display(),
            plant.carriers.len()
        );
        if let Some(e) = &plant.experiment {
            println!(
                "experiment for {}: valid (GUIDE §13; not for production)",
                e.services.join(", ")
            );
        }
        // What the plan needs of this host.
        if env {
            let found = totalblonder::check::environment(&plant);
            for f in &found {
                println!("{} {}", if f.ok { "ok  " } else { "FAIL" }, f.what);
            }
            let failed = found.iter().filter(|f| !f.ok).count();
            if failed > 0 {
                bail!("{failed} of {} host checks failed", found.len());
            }
        }
        // The modulator: what apply would write there now (read-only; nothing is written).
        if device {
            let d = plant
                .device
                .as_ref()
                .context("--device: the modulator is off ([modulator] enabled = false)")?;
            let logins = runtime::read_credentials(&d.credentials_file, true)?;
            print!(
                "{}",
                totalblonder::device::dry_run(d, logins, None, Duration::from_secs(120))?
            );
        }
        return Ok(());
    }
    // Telemetry starts once the configuration says where it goes; nothing logs before.
    let tel = tb_telemetry::init(&plant.telemetry.exporter())?;
    let run = tb_telemetry::wide!(
        "server.run",
        config = path.as_path(),
        mode = if offline.is_some() {
            "offline"
        } else {
            "realtime"
        },
        // (the plan at the start: every event of the run carries these, a reload's too, so
        // they are named as the start's, not as what runs)
        "start.carriers" = plant.carriers.len(),
        "start.programs" = plant
            .carriers
            .iter()
            .map(|c| c.programs.len())
            .sum::<usize>(),
        "start.inputs" = plant.inputs.len(),
        "video.device" = format!("{:?}", plant.video),
        statmux = plant.statmux.is_some(),
        device = plant.device.is_some(),
    );
    let _run = run.enter();
    tb_telemetry::wide!("server.start").emit();
    let mode = match offline {
        Some(s) => runtime::Mode::Offline {
            duration: Duration::from_secs_f64(s),
            dir: out.context("--offline needs --out DIR")?,
            unix0: None,
            synthetic_inputs: false,
        },
        None => runtime::Mode::Realtime {
            duration: duration.map(Duration::from_secs_f64),
        },
    };
    let reloads = runtime::Reloads {
        path: Some(path.clone()),
        text,
        at: reload_at,
        host: None,
        reports: None,
        dry_first: false,
        experiment,
    };
    let r = runtime::run_with(plant, mode, reloads, &tel);
    if let Err(e) = &r {
        run.error(format!("{e:#}"));
    }
    r
}
