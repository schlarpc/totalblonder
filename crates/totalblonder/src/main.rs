//! `totalblonder --config FILE [--experiment FILE] [--offline SECONDS --out DIR [--reload-at
//! SECONDS FILE]…] [--duration SECONDS] [--check [--env] [--device] [--explain]] [--reload]
//! [--calibrate [--if-missing]]`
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
                     [--duration SECONDS] [--reload [--dry-run]] \
                     [--calibrate [--if-missing]]";

/// `--reload`: asks the server running this configuration to reload it (`POST /api/reload` on
/// its control address, `[control] bind`), prints the report, and fails unless it was applied
/// or nothing changed. The control address is read from the file as TOML, so a file that does
/// not load still reaches the server, which reports why.
fn ask_reload(text: &str, dry: bool) -> anyhow::Result<()> {
    use std::io::{Read, Write};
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
        bail!("[control] is off: send the server SIGHUP to reload instead");
    }
    let bind = control
        .and_then(|c| c.get("bind"))
        .and_then(toml::Value::as_str)
        .unwrap_or("127.0.0.1:8090");
    let mut s =
        std::net::TcpStream::connect(bind).with_context(|| format!("control API {bind}"))?;
    s.set_read_timeout(Some(Duration::from_secs(90)))?;
    write!(
        s,
        "POST /api/reload{} HTTP/1.1\r\nHost: {bind}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        if dry { "?dry_run=1" } else { "" }
    )?;
    let mut out = String::new();
    s.read_to_string(&mut out)?;
    let status = out.split_whitespace().nth(1).unwrap_or("");
    let body = out.split("\r\n\r\n").nth(1).unwrap_or("").trim();
    let report: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let result = report["result"].as_str().unwrap_or("?");
    println!("reload {result} (generation {})", report["generation"]);
    let done = if dry { "would apply" } else { "applied" };
    for (what, key) in [(done, "actions"), ("needs a restart", "refused")] {
        for a in report[key].as_array().into_iter().flatten() {
            println!("  {what}: {}", a.as_str().unwrap_or(""));
        }
    }
    if let Some(e) = report["error"].as_str() {
        println!("  {e}");
    }
    if status != "200" {
        bail!("the server did not apply the reload ({status} {result})");
    }
    Ok(())
}

fn main() -> ExitCode {
    // First of all: SIGHUP asks for a reload, and must never end the process (its default),
    // even in the first milliseconds (SPEC §13.4); and the start's time line begins.
    runtime::mark_process_start();
    let _ = runtime::sighup();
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
    let mut dry_run = false;
    let mut calibrate = false;
    let mut if_missing = false;
    let mut reload_at: Vec<(Duration, PathBuf)> = Vec::new();
    let mut experiment: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        let mut val = || args.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--config" => cfg = Some(PathBuf::from(val()?)),
            "--offline" => offline = Some(val()?.parse().context("--offline SECONDS")?),
            "--out" => out = Some(PathBuf::from(val()?)),
            "--experiment" => experiment = Some(PathBuf::from(val()?)),
            "--duration" => duration = Some(val()?.parse().context("--duration SECONDS")?),
            "--check" => check = true,
            "--device" => device = true,
            "--env" => env = true,
            "--explain" => explain = true,
            "--reload-classes-md" => {
                // what a reload does with each key (SPEC §13.4 carries this table)
                print!("{}", totalblonder::reload::keys::table_md());
                return Ok(());
            }
            "--reload" => reload = true,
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
    let path = cfg.with_context(|| format!("no configuration\n{USAGE}"))?;
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    if reload {
        return ask_reload(&text, dry_run);
    }
    if !reload_at.is_empty() && offline.is_none() {
        bail!("--reload-at goes with --offline (in real time: SIGHUP, or --reload)\n{USAGE}");
    }
    let mut plant = config::load_with(&text, &config::Host::from_env())
        .with_context(|| path.display().to_string())?;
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
        println!("transform kernel thread blocks: {line}");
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
            let (creds, _) = runtime::read_credentials(&d.credentials_file, true)?;
            print!(
                "{}",
                totalblonder::device::dry_run(d, creds, Duration::from_secs(120))?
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
        carriers = plant.carriers.len(),
        programs = plant
            .carriers
            .iter()
            .map(|c| c.programs.len())
            .sum::<usize>(),
        inputs = plant.inputs.len(),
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
        experiment,
    };
    let r = runtime::run_with(plant, mode, reloads, &tel);
    if let Err(e) = &r {
        run.error(format!("{e:#}"));
    }
    r
}
