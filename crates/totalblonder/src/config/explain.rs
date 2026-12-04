//! The plan as people read it: `--check --explain` prints it as text, `GET /api/config` as
//! JSON; both are made from [`json`]. Every value the server derived is in it (PIDs, TSIDs,
//! rates and each carrier's budget line by line, ladders, the delays, pacing), then every
//! default taken and value derived, with why. Secrets are redacted by their types.

use serde_json::{Value, json};

use super::{CodecPlan, Destination, Pacing, Plant, ProgramPlan};

fn ms(ticks: u64) -> u64 {
    ticks / 27_000
}

fn program(p: &ProgramPlan, pcr_ms: u64) -> Value {
    let audio: Vec<Value> = p
        .audio
        .iter()
        .zip(&p.psip.audio)
        .map(|(a, ps)| {
            json!({
                "pid": format!("{:#06x}", ps.pid.pid().get()),
                "language": String::from_utf8_lossy(&a.lang.bytes()).into_owned(),
                "codec": a.codec_name(),
                "channels": a.channels,
                "auto": a.auto,
                "rate_kbps": a.kbps,
                "transport_bps": super::audio_ts_bps(a.kbps),
                "passthrough": a.passthrough.map(|x| format!("{:?}", x.dialnorm)),
            })
        })
        .collect();
    let codec = match p.codec {
        CodecPlan::Mpeg2 => json!({ "codec": "mpeg2" }),
        CodecPlan::H264 {
            preset,
            threads,
            latency_ms,
        } => json!({
            "codec": "h264",
            "preset": preset.name(),
            "threads": threads,
            "encoder_latency_ms": latency_ms,
        }),
    };
    json!({
        "number": p.psip.number.get(),
        "id": p.service,
        "virtual_channel": p.psip.channel.number.to_string(),
        "short_name": short_name(&p.psip.channel.short_name),
        "source_id": p.psip.channel.source_id.get(),
        "service_type": format!("{:?}", p.psip.channel.service_type),
        "pmt_pid": format!("{:#06x}", p.psip.pmt_pid.pid().get()),
        "video": {
            "pid": format!("{:#06x}", p.psip.video.pid.pid().get()),
            "format": p.format.name(),
            "ladder": p.ladder.iter().map(|f| f.name()).collect::<Vec<_>>(),
            "encoder": codec,
            "max_kbps": p.max_bps / 1000,
            "min_kbps": p.min_bps / 1000,
            "weight": p.weight,
            "vbv_bits": p.vbv_bits,
            "buffer_delay_ms": ms(p.buffer_delay()),
            "transport_at_max_bps": p.video_ts_bps(pcr_ms),
            "film": p.film,
            "raster": if p.raster_source { "input" } else { "format" },
            "aspect": p.aspect.name(),
            "passthrough": p.passthrough.map(|v| format!("{:?}", v.vbv_delay)),
        },
        "audio": audio,
        "captions": if p.subtitles.is_some() { "file" } else if p.source_captions { "input" } else { "off" },
        "caption_file": p.subtitles.as_ref().map(|s| s.display().to_string()),
        "live_input": p.live,
        "standby_input": p.standby,
        "importance": p.priority,
    })
}

/// The plan as JSON.
pub fn json(plant: &Plant) -> Value {
    let o = &plant.output;
    let carriers: Vec<Value> = plant
        .carriers
        .iter()
        .map(|c| {
            let pacing = match (&c.destination, o.pacing) {
                (Destination::File(_), _) => "a file: no pacing",
                (_, Pacing::Thread) => "the pacer thread",
                (_, Pacing::Kernel) => "the kernel (SO_TXTIME, fq), or no start",
                (_, Pacing::Auto) => "the kernel where the interface has fq, else the pacer thread",
            };
            json!({
                "id": c.id,
                "tsid": format!("{:#06x}", c.lineup.tsid()),
                "destination": match &c.destination {
                    Destination::Udp(a) => format!("udp://{a}"),
                    Destination::Rtp(a) => format!("rtp://{a}"),
                    Destination::File(p) => format!("file:{}", p.display()),
                },
                "interface": c.interface.and_then(|i| o.interfaces.get(i)).map(|i| i.address.to_string()),
                "pacing": pacing,
                "rate_bps": c.rate.bps(),
                "video_pool_bps": c.video_pool_ts,
                "budget": c.budget.iter().map(|l| format!("{:>12} bit/s  {}", l.bps, l.what)).collect::<Vec<_>>(),
                "programs": c.programs.iter().map(|p| program(p, o.pcr_interval_ms)).collect::<Vec<_>>(),
            })
        })
        .collect();
    let pass = &plant.passthrough;
    json!({
        "output": {
            "delay_ms": o.delay_ms,
            "packets_per_datagram": o.per.get(),
            "pcr_interval_ms": o.pcr_interval_ms,
            "mux_lead_ms": o.lead_ms,
            "start_preamble_ms": o.preamble_ms,
            "null_floor_share": o.null_floor,
            "self_check": o.self_check,
            "pacing": format!("{:?}", o.pacing),
            "interfaces": o.interfaces.iter().map(|i| json!({"address": i.address.to_string(), "multicast_ttl": i.ttl})).collect::<Vec<_>>(),
        },
        "carriers": carriers,
        "inputs": plant.inputs.iter().map(|i| format!("{i:?}")).collect::<Vec<_>>(),
        "gpu": format!("{:?}", plant.video),
        "decode": format!("{:?}", plant.decode),
        "statmux": plant.statmux.map(|s| format!("{s:?}")),
        "overload": format!("{:?}", plant.overload),
        "passthrough_hold_ms": ms(pass.gate.latency.0.max(0) as u64),
        "guide": format!("{:?}", plant.guide),
        "state_file": plant.state.as_ref().map(|s| s.display().to_string()),
        "control": plant.control.map(|a| a.to_string()),
        "guide_api": plant.guide_api.map(|a| a.to_string()),
        "modulator": plant.device.as_ref().map(|d| json!({
            "url": d.base_url,
            "mode": format!("{:?}", d.supervisor.mode),
            "owner": d.desired.streams.owner().to_string(),
            "managed_slots": d.desired.streams.managed().map(|(s, c)| format!("{s}: {c:?}")).collect::<Vec<_>>(),
            "write_rf_plan": d.supervisor.write_rf_plan,
            "rf_plan": format!("{:?}", d.desired.rf),
        })),
        "telemetry": {
            "logs": plant.telemetry.exporter().logs,
            "metrics": plant.telemetry.exporter().metrics,
            "headers": plant.telemetry.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>(),
        },
        "warnings": plant.warnings,
        "defaults_and_derived": plant.notes.iter().map(|n| format!("{} = {} ({})", n.key, n.value, n.why)).collect::<Vec<_>>(),
    })
}

/// The plan as text: [`json`], indented.
pub fn text(plant: &Plant) -> String {
    let mut out = String::new();
    render(&json(plant), 0, &mut out);
    out
}

fn render(v: &Value, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    match v {
        Value::Object(m) => {
            for (k, v) in m {
                match v {
                    Value::Object(_) | Value::Array(_) if !is_empty(v) => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        render(v, depth + 1, out);
                    }
                    _ => out.push_str(&format!("{pad}{k}: {}\n", scalar(v))),
                }
            }
        }
        Value::Array(a) => {
            for v in a {
                match v {
                    Value::Object(_) => {
                        out.push_str(&format!("{pad}-\n"));
                        render(v, depth + 1, out);
                    }
                    _ => out.push_str(&format!("{pad}- {}\n", scalar(v))),
                }
            }
        }
        _ => out.push_str(&format!("{pad}{}\n", scalar(v))),
    }
}

fn is_empty(v: &Value) -> bool {
    match v {
        Value::Object(m) => m.is_empty(),
        Value::Array(a) => a.is_empty(),
        _ => false,
    }
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "none".into(),
        Value::Array(_) | Value::Object(_) => "none".into(),
        v => v.to_string(),
    }
}

/// A short name as text (its field is seven UTF-16 code units, A/65 §6.3.2).
fn short_name(n: &tb_psip::text::ShortName) -> String {
    let units: Vec<u16> = n
        .field()
        .chunks(2)
        .map(|c| u16::from_be_bytes([c[0], c.get(1).copied().unwrap_or(0)]))
        .take_while(|u| *u != 0)
        .collect();
    String::from_utf16_lossy(&units)
}
