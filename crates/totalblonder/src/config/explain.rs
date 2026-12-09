//! The plan as people read it: `--check --explain` prints it as text, `GET /api/config` as
//! JSON; both are made from [`json`]. Every value the server derived is in it (PIDs, TSIDs,
//! rates and each carrier's budget line by line, ladders, the delays, pacing), then every
//! default taken and value derived, with why. Secrets are redacted by their types.

use serde_json::{Value, json};

use super::{CodecPlan, DecodePlan, Destination, InputPlan, Plant, ProgramPlan, VideoDevice};

fn ms(ticks: u64) -> u64 {
    ticks / 27_000
}

/// 27 MHz ticks in seconds.
fn secs(ticks: u64) -> f64 {
    ticks as f64 / 27_000_000.0
}

/// A Rust name in the file's spelling: `DigitalTv` is `digital_tv`.
fn snake(name: &str) -> String {
    let mut out = String::new();
    for (i, c) in name.chars().enumerate() {
        if c.is_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.extend(c.to_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// An input as the file has it (its secret never).
fn input(i: &InputPlan) -> Value {
    match i {
        InputPlan::Rtmp { id, bind, app, .. } => {
            json!({ "id": id, "kind": "rtmp", "bind": bind.to_string(), "app": app })
        }
        InputPlan::TsUdp { id, bind, source } => json!({
            "id": id, "kind": "udp", "bind": bind.to_string(),
            "sender": source.map(|s| s.to_string()),
        }),
        InputPlan::Srt {
            id,
            bind,
            passphrase,
            latency,
        } => json!({
            "id": id, "kind": "srt", "bind": bind.to_string(),
            "buffer_ms": latency.as_millis() as u64,
            "passphrase": passphrase.is_some(),
        }),
        InputPlan::Hls {
            id,
            url,
            max_bandwidth,
            speed,
        } => json!({
            "id": id, "kind": "hls", "url": url.as_str(),
            "max_variant_kbps": max_bandwidth.map(|b| b / 1000),
            "speed": speed.map(crate::speed::Speed::name),
        }),
        InputPlan::File {
            id,
            path,
            subtitles,
            speed,
        } => {
            let subs: Vec<Value> = subtitles
                .iter()
                .map(|s| {
                    json!({
                        "path": s.path.display().to_string(),
                        "language": s.language.map(|l| String::from_utf8_lossy(&l).into_owned()),
                    })
                })
                .collect();
            json!({
                "id": id, "kind": "file", "path": path.display().to_string(),
                "subtitles": subs,
                "speed": speed.map(crate::speed::Speed::name),
            })
        }
    }
}

/// What a passed track's dialnorm must be.
fn dialnorm(d: &tb_passthrough::DialnormPolicy) -> Value {
    match d {
        tb_passthrough::DialnormPolicy::Exactly(v) => json!({ "dialnorm": [v, v] }),
        tb_passthrough::DialnormPolicy::Range(a, b) => json!({ "dialnorm": [a, b] }),
        tb_passthrough::DialnormPolicy::Measured(_) => json!({ "dialnorm": "measured" }),
    }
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
                "passthrough": a.passthrough.map(|x| dialnorm(&x.dialnorm)),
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
        "service_type": snake(&format!("{:?}", p.psip.channel.service_type)),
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
            "passthrough": p.passthrough.map(|v| json!({
                "vbv_delay": snake(&format!("{:?}", v.vbv_delay)),
            })),
        },
        "audio": audio,
        "captions": p.captions_from.name(),
        // (the services the program may announce, each as it sends it: `crate::captions`)
        "caption_language": p
            .psip
            .video
            .captions
            .first()
            .map(|c| String::from_utf8_lossy(&c.lang.bytes()).into_owned()),
        "caption_services": p.caption_services.iter().map(|s| json!({
            "language": String::from_utf8_lossy(&s.language).into_owned(),
            "input_track": s.input_track,
        })).collect::<Vec<_>>(),
        "caption_tracks": (!p.caption_services.is_empty()).then(|| json!({
            "files": p.subtitle_files.iter().map(|s| s.path.display().to_string()).collect::<Vec<_>>(),
            "reads": "the live input's subtitle files, then its text subtitle tracks: SubRip, \
                      WebVTT, ASS/SSA, mov_text (MP4 tx3g); SCC and MCC files as caption bytes",
            "not_read": "bitmap subtitles (PGS, VobSub, DVB): the program then has no captions",
        })),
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
            let pacing = match &c.destination {
                Destination::File(_) => "a file: no pacing",
                _ => "the kernel where the interface has fq, else the pacer thread",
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
                "budget": c.budget.iter().map(|l| json!({ "bps": l.bps, "what": l.what })).collect::<Vec<_>>(),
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
            "interfaces": o.interfaces.iter().map(|i| json!({"address": i.address.to_string(), "multicast_ttl": i.ttl, "modulator_port": i.modulator_port})).collect::<Vec<_>>(),
        },
        "carriers": carriers,
        "inputs": plant.inputs.iter().map(input).collect::<Vec<_>>(),
        "gpu": match plant.video {
            VideoDevice::Cuda(i) => json!({ "device": "cuda", "index": i }),
            VideoDevice::Hip(i) => json!({ "device": "hip", "index": i }),
            VideoDevice::Ref => json!({ "device": "ref", "index": null }),
        },
        "decode": {
            "where": match &plant.decode {
                DecodePlan::Host => "cpu",
                DecodePlan::Device { .. } => "gpu",
            },
            "hardware": match &plant.decode {
                DecodePlan::Host => None,
                DecodePlan::Device { hw } => Some(snake(&format!("{hw:?}"))),
            },
            // (a reload changes it in place, SPEC §13.4)
            "ready_workers": plant.ready_workers,
            "spare_cpu_cores": plant.spare_cpu_cores,
        },
        "statmux": plant.statmux.map(|s| json!({
            "alpha": s.alpha,
            "max_step_share": s.max_step,
            "min_change_share": s.hysteresis,
        })),
        "overload": {
            "enabled": plant.overload.enabled,
            "window_s": secs(plant.overload.window),
            "threshold_share": plant.overload.threshold,
            "recover_s": secs(plant.overload.recover),
            "headroom_share": plant.overload.headroom,
        },
        "passthrough_hold_ms": ms(pass.gate.latency.0.max(0) as u64),
        "guide": {
            "windows": plant.guide.windows,
            "length_h": u32::from(plant.guide.windows) * 3,
            "ett_unique_extension": plant.guide.ett_unique_extension,
            "placeholders": plant.guide.placeholders,
            "service_location": plant.guide.service_location,
        },
        // (the source ids given out, by the state file: never given to another service, so a
        // client that makes a program picks one that is not among them)
        "source_ids_given": plant.state.as_ref().map(|p| {
            crate::tables::StateFile::new(p.clone()).source_ids()
        }),
        "lineup": {
            "file": plant.lineup.file.as_ref().map(|p| p.display().to_string()),
            "seed": plant.lineup.seed.as_ref().map(|p| p.display().to_string()),
            "file_dirs": plant.lineup.file_dirs.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        },
        "listen": {
            "rtmp": plant.lineup.rtmp.to_string(),
            "srt": plant.lineup.srt.to_string(),
            "udp_ports": plant.lineup.udp_ports,
        },
        "state_file": plant.state.as_ref().map(|s| s.display().to_string()),
        "control": plant.control.map(|a| a.to_string()),
        "token_file": plant.token_file.as_ref().map(|p| p.display().to_string()),
        "ui_dir": plant.ui_dir.as_ref().map(|d| d.display().to_string()),
        "tuner": json!({
            "max_viewers": plant.tuner.max_viewers,
            "ring_packets": plant.tuner.ring_packets,
            "player_dir": plant.tuner.player_dir.as_ref().map(|d| d.display().to_string()),
        }),
        "modulator_waiting": plant.device_waiting,
        "modulator": plant.device.as_ref().map(|d| json!({
            "url": d.base_url,
            "slots": d.desired.streams.slots().map(|(s, c)| json!({
                "slot": s.get(),
                "stream": match c {
                    tb_eqam::plan::SlotConfig::Assigned { url } => Some(url.to_string()),
                    tb_eqam::plan::SlotConfig::Empty => None,
                },
            })).collect::<Vec<_>>(),
            "rf_plan": {
                "level_dbmv": d.desired.rf.level().get(),
                "modules": d.desired.rf.modules().iter().map(|m| json!({
                    "first_rf_channel": m.channels()[0].get(),
                    "modulation": format!("{:?}", m.qam).trim_start_matches("Qam").to_lowercase(),
                    "channel_plan": format!("{:?}", m.map).to_lowercase(),
                    "carriers_on": m.carriers_on,
                })).collect::<Vec<_>>(),
            },
            // (the file's keys and units; a reload changes them in place, SPEC §13.4)
            "program_table": {
                "patch": d.table_patch.enabled,
                "check_interval_min": d.table_patch.check_interval.as_secs() / 60,
                "alarm_after_h": d.supervisor.table_uncleared_limit.map_or(0, |t| t.as_secs() / 3600),
            },
        })),
        "telemetry": {
            "logs": plant.telemetry.exporter().logs,
            "metrics": plant.telemetry.exporter().metrics,
            "headers": plant.telemetry.headers.iter().map(|(k, v)| format!("{k}: {v}")).collect::<Vec<_>>(),
        },
        "warnings": plant.warnings,
        "defaults_and_derived": plant.notes.iter().map(|n| json!({
            "key": n.key,
            "value": n.value,
            "why": n.why,
        })).collect::<Vec<_>>(),
    })
}

/// The plan as text: [`json`], indented; a carrier's budget and the defaults and derived
/// values one line each.
pub fn text(plant: &Plant) -> String {
    let mut j = json(plant);
    if let Some(cs) = j["carriers"].as_array_mut() {
        for c in cs {
            let lines: Vec<Value> = c["budget"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|l| {
                    Value::String(format!(
                        "{:>12} bit/s  {}",
                        l["bps"],
                        l["what"].as_str().unwrap_or("")
                    ))
                })
                .collect();
            c["budget"] = Value::Array(lines);
        }
    }
    let lines: Vec<Value> = j["defaults_and_derived"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|n| {
            Value::String(format!(
                "{} = {} ({})",
                n["key"].as_str().unwrap_or(""),
                n["value"].as_str().unwrap_or(""),
                n["why"].as_str().unwrap_or("")
            ))
        })
        .collect();
    j["defaults_and_derived"] = Value::Array(lines);
    let mut out = String::new();
    render(&j, 0, &mut out);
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
