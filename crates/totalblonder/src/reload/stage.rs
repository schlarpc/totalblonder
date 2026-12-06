//! The steps of a reload that cannot be made in one (SPEC §13.4): from the running file and
//! the new one to the configurations in between, each a whole file of the server's own
//! making.
//!
//! A change the plan cannot make at once is made as the sequence the operator would have
//! typed in two or three reloads: the part that must leave first is left out of the file (or
//! turned off in it), the server waits until that is on air, and the next file follows; the
//! last is the operator's file itself. Each file in between is loaded and planned as any
//! file is (`config::load_with`, [`super::plan::plan`]), so every check of a reload holds for
//! every step, the running plan after any step is a configuration, and the last step's plan
//! is compared with the operator's file as every reload's is. Nothing here applies anything:
//! it only writes files.
//!
//! There are at most two files in between. The first is the running file with something
//! turned off; the second is the new file with something held back:
//!
//! - **A carrier made anew** ([`Hold::Carrier`]): a running carrier whose `destination`,
//!   `tsid`, interface or rate changes, and every carrier when the PCR interval or the null
//!   floor changes (a carrier's socket, its mux's clock and its rate are made with it). It
//!   is left out of the second file: it is taken off, with its programs, and comes back as
//!   a carrier added once its old stream has ended. A carrier the new file adds with the
//!   tsid or the destination of one that goes or is made anew is held back with it.
//! - **A program in a place just vacated** ([`Hold::Program`]): a program added on a carrier
//!   at the number of a program the same reload takes off. It is left out of the second
//!   file, and joins once the old one's PIDs have rested (`reload::PID_GUARD_S`).
//! - **A service type with the tracks** ([`Hold::ServiceType`]): a program that stays whose
//!   `service_type` and audio tracks both change. The lineup's rules tie the two (an AC-3
//!   main track on an ordinary service, A/53-3 §5.1.3.1), and the tables and the tracks
//!   change at different instants. So the tracks change first, under the old service type,
//!   and the type follows; or, where the old type does not allow the new tracks, the type
//!   first. Where neither order is legal the program is held back whole (it leaves and
//!   comes back).
//! - **A change of a program that passes its input** ([`pass_off`]): its video's format,
//!   rate or codec, or its audio tracks (`plan::passing_change`). Its gates and queues are
//!   made for its format and its tracks, so the first file is the running one with the
//!   program's passthrough off, the second the new one with it off (the change itself, on
//!   a program that transcodes), and the last opts it in again. These are the three reloads
//!   an operator made before, and each is a change the server already makes.

use toml::{Table, Value};

use crate::config::{CarrierPlan, Plant, ProgramPlan};
use crate::ids::CarrierId;

/// A file between the running one and the new one.
#[derive(Debug, Clone, PartialEq)]
pub struct Stage {
    /// The file.
    pub text: String,
    /// What the step to it is for, for the report.
    pub why: String,
}

/// What a step holds back from the new file.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Hold {
    /// A carrier of the new file: left out.
    Carrier(CarrierId),
    /// A program of the new file, by carrier, service and number: left out.
    Program(CarrierId, String, u16),
    /// A program's `service_type`: kept as the running file has it.
    ServiceType(CarrierId, String, u16),
}

/// A program of a file, by its carrier, service and number.
type At<'a> = (CarrierId, &'a str, u16);

/// The carrier `id` of a file.
fn carrier_mut(t: &mut Table, id: CarrierId) -> Option<&mut Table> {
    t.get_mut("carrier")?
        .as_array_mut()?
        .iter_mut()
        .filter_map(Value::as_table_mut)
        .find(|c| c.get("id").and_then(Value::as_integer) == Some(i64::from(id.get())))
}

fn is_program(p: &Value, service: &str, number: u16) -> bool {
    let key = |k: &str| p.as_table().and_then(|p| p.get(k));
    key("id").and_then(Value::as_str) == Some(service)
        && key("number").and_then(Value::as_integer) == Some(i64::from(number))
}

/// A program's table in a file.
fn program_mut<'a>(t: &'a mut Table, (id, service, number): At<'_>) -> Option<&'a mut Table> {
    carrier_mut(t, id)?
        .get_mut("program")?
        .as_array_mut()?
        .iter_mut()
        .find(|p| is_program(p, service, number))?
        .as_table_mut()
}

/// Takes a program out of its carrier; whether it was there.
fn remove_program(t: &mut Table, (id, service, number): At<'_>) -> bool {
    let Some(list) = carrier_mut(t, id)
        .and_then(|c| c.get_mut("program"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let before = list.len();
    list.retain(|p| !is_program(p, service, number));
    list.len() != before
}

/// Takes carrier `id` out of a file; whether it was there.
fn remove_carrier(t: &mut Table, id: CarrierId) -> bool {
    let Some(list) = t.get_mut("carrier").and_then(Value::as_array_mut) else {
        return false;
    };
    let before = list.len();
    list.retain(|c| {
        c.as_table()
            .and_then(|c| c.get("id"))
            .and_then(Value::as_integer)
            != Some(i64::from(id.get()))
    });
    let (now, empty) = (list.len(), list.is_empty());
    if empty {
        t.remove("carrier");
    }
    now != before
}

/// Sets key `k` of `[tuning.output]` in `t` as `from` has it (or takes it out).
fn copy_output_tuning(t: &mut Table, from: &Table, k: &str) {
    let of = |x: &Table| {
        x.get("tuning")
            .and_then(|t| t.get("output"))
            .and_then(|o| o.get(k))
            .cloned()
    };
    match of(from) {
        Some(v) => {
            let tuning = t
                .entry("tuning")
                .or_insert_with(|| Value::Table(Table::new()));
            if let Some(o) = tuning.as_table_mut().map(|x| {
                x.entry("output")
                    .or_insert_with(|| Value::Table(Table::new()))
            }) && let Some(o) = o.as_table_mut()
            {
                o.insert(k.to_owned(), v);
            }
        }
        None => {
            if let Some(o) = t
                .get_mut("tuning")
                .and_then(|t| t.get_mut("output"))
                .and_then(Value::as_table_mut)
            {
                o.remove(k);
            }
        }
    }
}

/// Whether what a carrier is made with differs: its socket (destination, interface), its
/// transport stream id, its rate.
fn made_anew(o: &CarrierPlan, n: &CarrierPlan) -> bool {
    o.destination != n.destination
        || o.interface != n.interface
        || o.rate != n.rate
        || o.lineup.tsid() != n.lineup.tsid()
}

/// Whether what every carrier's mux is made with differs: the PCR interval, the null floor.
fn output_differs(old: &Plant, new: &Plant) -> bool {
    old.output.pcr_interval_ms != new.output.pcr_interval_ms
        || old.output.null_floor.to_bits() != new.output.null_floor.to_bits()
}

/// The carriers of `new` that must come after a carrier of `old` has ended.
fn carriers_held(old: &Plant, new: &Plant) -> Vec<Hold> {
    let all = output_differs(old, new);
    // (a running carrier that stays as it is)
    let stays = |o: &CarrierPlan| {
        !all && new
            .carriers
            .iter()
            .any(|n| n.id == o.id && !made_anew(o, n))
    };
    new.carriers
        .iter()
        .filter(|n| {
            old.carriers.iter().any(|o| {
                !stays(o)
                    && (o.id == n.id
                        || o.lineup.tsid() == n.lineup.tsid()
                        || o.destination == n.destination)
            }) || (all && !old.carriers.is_empty())
        })
        .map(|n| Hold::Carrier(n.id))
        .collect()
}

/// The programs `new` adds at a number of their carrier that `old` has another program at
/// (their PIDs follow the number, SPEC §7.1): each is held back until the old one's PIDs
/// have rested. `new`'s ids are carried from `old` (`ids::carry`).
fn vacated(old: &Plant, new: &Plant, held: &[Hold]) -> Vec<Hold> {
    let mut v = Vec::new();
    for nc in &new.carriers {
        if held.contains(&Hold::Carrier(nc.id)) {
            continue;
        }
        let Some(oc) = old.carriers.iter().find(|c| c.id == nc.id) else {
            continue;
        };
        for np in &nc.programs {
            let stays = oc.programs.iter().any(|op| op.id == np.id);
            let taken = oc.programs.iter().any(|op| {
                op.psip.number == np.psip.number && !nc.programs.iter().any(|x| x.id == op.id)
            });
            if !stays && taken {
                v.push(Hold::Program(
                    nc.id,
                    np.service.clone(),
                    np.psip.number.get(),
                ));
            }
        }
    }
    v
}

/// The programs that stay (on carriers not held back), as `old` and `new` have them.
fn staying<'a>(
    old: &'a Plant,
    new: &'a Plant,
    held: &[Hold],
) -> Vec<(CarrierId, &'a ProgramPlan, &'a ProgramPlan)> {
    let mut v = Vec::new();
    for nc in &new.carriers {
        if held.contains(&Hold::Carrier(nc.id)) {
            continue;
        }
        let Some(oc) = old.carriers.iter().find(|c| c.id == nc.id) else {
            continue;
        };
        for np in &nc.programs {
            if let Some(op) = oc.programs.iter().find(|op| op.id == np.id) {
                v.push((nc.id, op, np));
            }
        }
    }
    v
}

fn key_of(p: &ProgramPlan) -> (String, u16) {
    (p.service.clone(), p.psip.number.get())
}

/// Sets `service_type` of a program in `t` as `from` has it (or takes it out).
fn copy_service_type(t: &mut Table, from: &Table, at: At<'_>) -> bool {
    let mut from = from.clone();
    let v = program_mut(&mut from, at).and_then(|p| p.get("service_type").cloned());
    let Some(p) = program_mut(t, at) else {
        return false;
    };
    match v {
        Some(v) => {
            p.insert("service_type".into(), v);
        }
        None => {
            p.remove("service_type");
        }
    }
    true
}

/// Turns the passthrough of a program off in `t`: of the program, of its video, and of each
/// of its tracks (the list it inherits written out for it, since a list is inherited
/// whole). Whether the program was there.
fn pass_off(t: &mut Table, at: At<'_>) -> bool {
    let audio_above = carrier_mut(t, at.0)
        .and_then(|c| c.get("audio").cloned())
        .or_else(|| t.get("defaults").and_then(|d| d.get("audio")).cloned());
    let Some(p) = program_mut(t, at) else {
        return false;
    };
    p.insert("passthrough".into(), Value::Boolean(false));
    if let Some(v) = p
        .entry("video")
        .or_insert_with(|| Value::Table(Table::new()))
        .as_table_mut()
    {
        v.insert("passthrough".into(), Value::Boolean(false));
    }
    if let Some(Value::Array(mut list)) = p.get("audio").cloned().or(audio_above) {
        for a in list.iter_mut().filter_map(Value::as_table_mut) {
            a.insert("passthrough".into(), Value::Boolean(false));
            // (a setting of a track that passes)
            a.remove("trusted_dialnorm");
        }
        p.insert("audio".into(), Value::Array(list));
    }
    true
}

/// Whether program `at` of the file `t` opts anything into passthrough (an error: the file
/// does not load, or has no such program).
fn opts_in(
    t: &Table,
    (c, service, number): At<'_>,
    load: &dyn Fn(&str) -> Result<Plant, String>,
) -> Result<bool, String> {
    let plant = load(&text(t)?)?;
    plant
        .carriers
        .iter()
        .filter(|x| x.id == c)
        .flat_map(|x| &x.programs)
        .find(|p| p.service == service && p.psip.number.get() == number)
        .map(ProgramPlan::opted_in)
        .ok_or_else(|| format!("service {service:?} is not in the step's file"))
}

/// The sections of what a reload replaces at its first step, beside the signal path
/// (`reload::beside`): telemetry's, the control API's, the state file's.
const BESIDE: [&str; 3] = ["telemetry", "control", "state"];

/// Sets what is beside the signal path in `t` as `from` has it: `[telemetry]`, `[control]`,
/// `[state]` and `[tuning.telemetry]`.
///
/// Every file of a reload must say the same of these, and say what the new file says. They
/// are replaced once, at the first step, where a part that cannot be made (an address that
/// cannot be bound, a state file that cannot be written) fails the reload with nothing
/// applied. A file in between that kept the running file's would put the change at a later
/// step, after steps that stay applied. None of these sections bears on any other part of
/// the plan, so a file is as legal with the new ones as with the old. `[modulator]` (and
/// `[modulator_plan]`) is not
/// among them: it bears on the carriers (their rates, their slots), so each file keeps its
/// own, and the reload starts the supervisor of its last step once, at that step
/// (`Reloader::advance`).
fn beside_as(t: &mut Table, from: &Table) {
    for k in BESIDE {
        match from.get(k) {
            Some(v) => {
                t.insert(k.to_owned(), v.clone());
            }
            None => {
                t.remove(k);
            }
        }
    }
    let of = |x: &Table| x.get("tuning").and_then(|t| t.get("telemetry")).cloned();
    match of(from) {
        Some(v) => {
            if let Some(tuning) = t
                .entry("tuning")
                .or_insert_with(|| Value::Table(Table::new()))
                .as_table_mut()
            {
                tuning.insert("telemetry".to_owned(), v);
            }
        }
        None => {
            if let Some(tuning) = t.get_mut("tuning").and_then(Value::as_table_mut) {
                tuning.remove("telemetry");
            }
        }
    }
}

fn text(t: &Table) -> Result<String, String> {
    toml::to_string(t).map_err(|e| format!("a step's file: {e}"))
}

/// The files between the running file `old_t` (its plan `old`) and the new file `new_t`
/// (which loads to `new`, its ids carried from `old`), in order; none when the change is one
/// step. `load` loads a file as a reload does (for the choices that depend on whether a
/// file is legal). An error when a file in between cannot be written.
pub fn stages(
    (old_t, old): (&Table, &Plant),
    (new_t, new): (&Table, &Plant),
    load: &dyn Fn(&str) -> Result<Plant, String>,
) -> Result<Vec<Stage>, String> {
    // what the first file turns off in the running one, what the second holds back of the
    // new one
    let mut first = old_t.clone();
    let mut first_why: Vec<String> = Vec::new();
    let mut second = new_t.clone();
    let mut why: Vec<String> = Vec::new();
    let mut holds = carriers_held(old, new);
    if !holds.is_empty() {
        for h in &holds {
            if let Hold::Carrier(c) = h {
                if !remove_carrier(&mut second, *c) {
                    return Err(format!("carrier {c} is not in the file's tables"));
                }
                why.push(format!(
                    "carrier {c} is made anew: it comes back in a later step, once the \
                     carrier taken off has ended"
                ));
            }
        }
        // (the muxes' own settings change when no carrier runs: until then, the old ones)
        if output_differs(old, new) {
            for k in ["pcr_interval_ms", "null_floor_share"] {
                copy_output_tuning(&mut second, old_t, k);
            }
        }
    }
    let vac = vacated(old, new, &holds);
    for h in &vac {
        if let Hold::Program(c, service, number) = h {
            if !remove_program(&mut second, (*c, service, *number)) {
                return Err(format!(
                    "service {service:?} (program {number} on carrier {c}) is not in the \
                     file's tables"
                ));
            }
            why.push(format!(
                "service {service:?} joins carrier {c} at program {number} in a later step, \
                 once the program taken off there has ended and its PIDs have rested"
            ));
        }
    }
    holds.extend(vac);
    // a service type with the tracks: the tracks first, else the type first, else the
    // program leaves and comes back
    for (c, op, np) in staying(old, new, &holds) {
        if op.psip.channel.service_type == np.psip.channel.service_type
            || !super::plan::tracks_differ(op, np)
        {
            continue;
        }
        let (service, number) = key_of(np);
        let at: At<'_> = (c, &service, number);
        let mut tracks_first = second.clone();
        let mut type_first = first.clone();
        let type_of_new = {
            let mut t = new_t.clone();
            program_mut(&mut t, at).and_then(|p| p.get("service_type").cloned())
        };
        if copy_service_type(&mut tracks_first, old_t, at) && load(&text(&tracks_first)?).is_ok() {
            second = tracks_first;
            why.push(format!(
                "service {service:?}: its tracks change under its old service type; the \
                 type follows in a later step, once they are on air"
            ));
            holds.push(Hold::ServiceType(c, service.clone(), number));
        } else if let Some(p) = program_mut(&mut type_first, at)
            && {
                match &type_of_new {
                    Some(v) => {
                        p.insert("service_type".into(), v.clone());
                    }
                    None => {
                        p.remove("service_type");
                    }
                }
                load(&text(&type_first)?).is_ok()
            }
        {
            first = type_first;
            first_why.push(format!(
                "service {service:?}: its service type changes first; its tracks follow in \
                 a later step"
            ));
        } else {
            if !remove_program(&mut second, at) {
                return Err(format!("service {service:?} is not in the file's tables"));
            }
            why.push(format!(
                "service {service:?}: its service type and its tracks cannot change one \
                 after the other (neither order is a legal lineup): it is taken off and \
                 joins again in a later step"
            ));
            holds.push(Hold::Program(c, service.clone(), number));
        }
    }
    // a change of a program that passes its input: its passthrough off, the change, then on
    for (c, op, np) in staying(old, new, &holds) {
        let (service, number) = key_of(np);
        if holds.contains(&Hold::Program(c, service.clone(), number))
            || !super::plan::passing_change(op, np)
        {
            continue;
        }
        let at: At<'_> = (c, &service, number);
        for (opted, file, notes, what) in [
            (
                op.opted_in(),
                &mut first,
                &mut first_why,
                "its passthrough is turned off first (it goes down its fallback chain and \
                 comes back transcoded); its video and tracks change in the next step",
            ),
            (
                np.opted_in(),
                &mut second,
                &mut why,
                "its video and tracks change with its passthrough off; it opts in again in \
                 the last step (down its fallback chain and back once more)",
            ),
        ] {
            if !opted {
                continue;
            }
            if !pass_off(file, at) || opts_in(file, at, load)? {
                return Err(format!(
                    "service {service:?}: its passthrough could not be turned off in a \
                     step's file"
                ));
            }
            notes.push(format!("service {service:?}: {what}"));
        }
    }
    let mut out = Vec::new();
    if first != *old_t {
        // (the first file is the running one with something turned off; what is beside the
        // signal path is in it as the new file has it, so every step's file agrees on it)
        beside_as(&mut first, new_t);
        out.push(Stage {
            text: text(&first)?,
            why: first_why.join("; "),
        });
    }
    if second != *new_t {
        out.push(Stage {
            text: text(&second)?,
            why: why.join("; "),
        });
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use crate::config::tests::plant as text;

    fn steps(old: &str, new: &str) -> Vec<Stage> {
        let a = crate::config::load(old).unwrap();
        let mut b = crate::config::load(new).unwrap();
        crate::ids::carry(&a, &mut b, &mut crate::ids::IdAlloc::after(&a));
        let (ot, nt): (Table, Table) = (toml::from_str(old).unwrap(), toml::from_str(new).unwrap());
        stages((&ot, &a), (&nt, &b), &|t| {
            crate::config::load(t).map_err(|e| e.to_string())
        })
        .unwrap()
    }

    /// The services of each carrier of a file.
    fn services(t: &str) -> Vec<(u8, Vec<String>)> {
        crate::config::load(t)
            .unwrap()
            .carriers
            .iter()
            .map(|c| {
                (
                    c.id.get(),
                    c.programs.iter().map(|p| p.service.clone()).collect(),
                )
            })
            .collect()
    }

    const V: &str = "video = { format = \"480i\", max_kbps = 4000 }";

    /// A program replaced at its number: the file in between has neither, the last is the
    /// operator's. A file that changes nothing of the kind has no step in between.
    #[test]
    fn a_program_in_a_vacated_place_is_held_back() {
        let old = text("", &[V, V], "");
        assert_eq!(
            steps(
                &old,
                &old.replace("short_name = \"P2\"", "short_name = \"X\"")
            ),
            Vec::new()
        );
        let new = old.replace("id = \"t\"", "id = \"other\"");
        assert_ne!(new, old);
        let s = steps(&old, &new);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(services(&s[0].text), [(1, vec!["s".to_owned()])]);
    }

    /// SPEC §13.4 ("Beside the signal path", in several steps): every file of a reload says
    /// of telemetry, the control API and the state file what the new file says, so they
    /// change at the first step and at no other; and such a change makes no step of its
    /// own. `[modulator]` is each file's own.
    #[test]
    fn every_step_s_file_carries_what_is_beside_as_the_new_file_has_it() {
        let beside = "[control]\nbind = \"127.0.0.1:9000\"\n[state]\nfile = \"/s/new.json\"\n\
                      [telemetry]\nenabled = true\nlogs_url = \"http://127.0.0.1:1/v1/logs\"\n\
                      [tuning.telemetry]\nsummary_interval_s = 3\n";
        let of = |t: &str| {
            let p = crate::config::load(t).unwrap();
            (p.control, p.state.clone(), p.telemetry.clone())
        };
        // a first file (the running one with the service type changed first)
        let ordinary = text(
            "",
            &[&format!("{V}\naudio = [ {{ rate_kbps = 192 }} ]")],
            "",
        );
        let parameterized = text(
            beside,
            &[&format!(
                "{V}\nservice_type = \"parameterized\"\n\
                 audio = [ {{ codec = \"eac3\", rate_kbps = 192 }} ]"
            )],
            "",
        );
        let s = steps(&ordinary, &parameterized);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(of(&s[0].text), of(&parameterized));
        assert_ne!(of(&s[0].text), of(&ordinary));
        // and back: what the new file no longer names is not in the first file either
        let s = steps(&parameterized, &ordinary);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(of(&s[0].text), of(&ordinary));
        // a second file (the new one with a program held back): it is the new file's
        let old = text("", &[V, V], "");
        let new = text(beside, &[V, V], "").replace("id = \"t\"", "id = \"other\"");
        let s = steps(&old, &new);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(of(&s[0].text), of(&new));
        // alone, it is one step
        assert_eq!(steps(&old, &text(beside, &[V, V], "")), Vec::new());
    }

    /// A service type that changes with the tracks: the order in which every state on air
    /// is a legal lineup. To a parameterized service with E-AC-3 alone, the type first (an
    /// ordinary service needs its AC-3 track); back, the tracks first.
    #[test]
    fn a_service_type_and_the_tracks_change_in_a_legal_order() {
        let ordinary = text(
            "",
            &[&format!("{V}\naudio = [ {{ rate_kbps = 192 }} ]")],
            "",
        );
        let parameterized = text(
            "",
            &[&format!(
                "{V}\nservice_type = \"parameterized\"\n\
                 audio = [ {{ codec = \"eac3\", rate_kbps = 192 }} ]"
            )],
            "",
        );
        let st = |t: &str| {
            let p = crate::config::load(t).unwrap();
            let p = &p.carriers[0].programs[0];
            (
                p.psip.channel.service_type.code(),
                p.psip.audio[0].codec.eac3().is_some(),
            )
        };
        let s = steps(&ordinary, &parameterized);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(st(&s[0].text), (0x07, false), "{}", s[0].why);
        let s = steps(&parameterized, &ordinary);
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(st(&s[0].text), (0x07, false), "{}", s[0].why);
        // the type alone, or the tracks alone: one step
        let typed = ordinary.replace(
            "source_id = 1\n",
            "source_id = 1\nservice_type = \"parameterized\"\n",
        );
        assert_eq!(steps(&ordinary, &typed), Vec::new());
    }

    /// A passing program's video and tracks: passthrough off in the running file, then the
    /// new file with it off, then the new file. One that only opts in or out has no step in
    /// between; one that opts out while it changes has one.
    #[test]
    fn a_passing_program_changes_with_its_passthrough_off() {
        let inputs = "[[input.udp]]\nid = \"in\"\nbind = \"127.0.0.1:5000\"\n";
        let p = |video: &str, audio: &str, pass: &str| {
            text(
                "[defaults]\naudio = [ { rate_kbps = 192, trusted_dialnorm = [27, 27] } ]\n",
                &[&format!(
                    "live_input = \"in\"\n{pass}video = {{ format = \"480i\", {video} }}{audio}"
                )],
                inputs,
            )
        };
        let of = |t: &str| {
            let p = crate::config::load(t).unwrap();
            let p = &p.carriers[0].programs[0];
            (p.opted_in(), p.max_bps, p.audio.len())
        };
        let on = "passthrough = true\n";
        let old = p("max_kbps = 4000", "", on);
        assert_eq!(of(&old), (true, 4_000_000, 1));
        let two = "\naudio = [ { rate_kbps = 192 }, { language = \"spa\", rate_kbps = 192 } ]";
        let new = p("max_kbps = 3000", two, on);
        let s = steps(&old, &new);
        assert_eq!(s.len(), 2, "{s:?}");
        assert_eq!(of(&s[0].text), (false, 4_000_000, 1), "{}", s[0].why);
        assert_eq!(of(&s[1].text), (false, 3_000_000, 2), "{}", s[1].why);
        // opting out with the change: off first, then the change
        let s = steps(&old, &p("max_kbps = 3000", two, "passthrough = false\n"));
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(of(&s[0].text), (false, 4_000_000, 1));
        // opting in with the change: the change first, then on
        let off = p("max_kbps = 4000", two, "passthrough = false\n");
        let s = steps(&off, &p("max_kbps = 3000", two, on));
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(of(&s[0].text), (false, 3_000_000, 2));
        // opting in or out alone, or a name: one step
        let out = p(
            "max_kbps = 4000",
            "\naudio = [ { rate_kbps = 192 } ]",
            "passthrough = false\n",
        );
        assert_eq!(of(&out), (false, 4_000_000, 1));
        assert_eq!(steps(&old, &out), Vec::new());
        assert_eq!(
            steps(
                &old,
                &old.replace("short_name = \"P1\"", "short_name = \"X\"")
            ),
            Vec::new()
        );
    }

    /// A carrier made anew is left out of the file in between, and comes back in the last:
    /// one whose destination or tsid changes; every carrier when the PCR interval changes
    /// (the file in between keeps the old interval: no carrier runs when it changes); a
    /// carrier added on the destination of one that goes.
    #[test]
    fn a_carrier_made_anew_is_held_back() {
        let c2 = |id: u8, dest: &str| {
            format!(
                "[[carrier]]\nid = {id}\ndestination = \"udp://{dest}\"\n\
                 [[carrier.program]]\nnumber = 1\nid = \"y\"\nshort_name = \"Y\"\n\
                 virtual_channel = \"20.9\"\nsource_id = 9\n{V}\n"
            )
        };
        let one = text("", &[V], "");
        let old = format!("{one}{}", c2(2, "239.1.1.2:5000"));
        let only = |c: u8, s: &str| vec![(c, vec![s.to_owned()])];
        // its destination
        let s = steps(&old, &format!("{one}{}", c2(2, "239.1.1.9:5000")));
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(services(&s[0].text), only(1, "s"));
        // the other one's tsid
        let s = steps(
            &old,
            &old.replace("id = 1\ndestination", "id = 1\ntsid = 0x0999\ndestination"),
        );
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(services(&s[0].text), only(2, "y"));
        // the PCR interval: every carrier, and the old interval until none runs
        let s = steps(
            &old,
            &format!("[tuning.output]\npcr_interval_ms = 25\n{old}"),
        );
        assert_eq!(s.len(), 1, "{s:?}");
        let mid = crate::config::load(&s[0].text).unwrap();
        assert!(mid.carriers.is_empty(), "{}", s[0].text);
        assert_eq!(mid.output.pcr_interval_ms, 30);
        // a carrier added on the destination of one that goes
        let s = steps(&old, &format!("{one}{}", c2(3, "239.1.1.2:5000")));
        assert_eq!(s.len(), 1, "{s:?}");
        assert_eq!(services(&s[0].text), only(1, "s"));
        // one added elsewhere, one taken off: one step
        assert_eq!(steps(&old, &one), Vec::new());
        assert_eq!(steps(&one, &old), Vec::new());
        assert_eq!(
            steps(
                &old,
                &format!(
                    "{old}{}",
                    c2(3, "239.1.1.3:5000")
                        .replace("\"y\"", "\"z\"")
                        .replace("20.9", "20.8")
                        .replace("source_id = 9", "source_id = 8")
                )
            ),
            Vec::new()
        );
    }
}
