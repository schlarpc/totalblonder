//! The steps of a reload that cannot be made in one (SPEC §13.4): from the running file and
//! the new one to the configurations in between, each a whole file of the server's own
//! making.
//!
//! A change the plan cannot make at once is made as a sequence the operator would have typed
//! in two or three reloads: the part that must leave first is left out of the file (or turned
//! off in it), the server waits until that is on air, and the next file follows; the last is
//! the operator's file itself. Each file in between is loaded and planned as any file is
//! (`config::load_with`, [`super::plan::plan`]), so every check of a reload holds for every
//! step, the running plan after any step is a configuration, and the last step's plan is
//! compared with the operator's file as every reload's is. Nothing here applies anything: it
//! only writes files.
//!
//! The rules, each with what is held back:
//!
//! - **A program in a place just vacated** ([`Hold::Program`]): a program added on a carrier
//!   at the number of a program the same reload takes off. The new one is left out of the
//!   first file; it joins once the old one's PIDs have rested (`reload::PID_GUARD_S`).

use toml::{Table, Value};

use crate::config::Plant;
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
    /// A program of the new file, by carrier, service and number: left out.
    Program(CarrierId, String, u16),
}

/// The carrier `id` of a file.
fn carrier_mut(t: &mut Table, id: CarrierId) -> Option<&mut Table> {
    t.get_mut("carrier")?
        .as_array_mut()?
        .iter_mut()
        .filter_map(Value::as_table_mut)
        .find(|c| c.get("id").and_then(Value::as_integer) == Some(i64::from(id.get())))
}

/// Takes program `service` at `number` out of carrier `id`; whether it was there.
fn remove_program(t: &mut Table, id: CarrierId, service: &str, number: u16) -> bool {
    let Some(list) = carrier_mut(t, id)
        .and_then(|c| c.get_mut("program"))
        .and_then(Value::as_array_mut)
    else {
        return false;
    };
    let before = list.len();
    list.retain(|p| {
        let p = p.as_table();
        let is = |k: &str| p.and_then(|p| p.get(k));
        !(is("id").and_then(Value::as_str) == Some(service)
            && is("number").and_then(Value::as_integer) == Some(i64::from(number)))
    });
    list.len() != before
}

/// The programs `new` adds at a number of their carrier that `old` has another program at
/// (their PIDs follow the number, SPEC §7.1): each is held back until the old one's PIDs
/// have rested. `new`'s ids are carried from `old` (`ids::carry`).
fn vacated(old: &Plant, new: &Plant) -> Vec<Hold> {
    let mut v = Vec::new();
    for nc in &new.carriers {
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

/// The files between the running plan `old` and the new file `new_t` (which loads to `new`,
/// its ids carried from `old`), in order; none when the change is one step. An error when a
/// file in between cannot be written.
pub fn stages(old: &Plant, new_t: &Table, new: &Plant) -> Result<Vec<Stage>, String> {
    let mut out = Vec::new();
    let holds = vacated(old, new);
    if !holds.is_empty() {
        let mut t = new_t.clone();
        let mut what = Vec::new();
        for h in &holds {
            match h {
                Hold::Program(c, service, number) => {
                    if !remove_program(&mut t, *c, service, *number) {
                        return Err(format!(
                            "service {service:?} (program {number} on carrier {c}) is not in \
                             the file's tables"
                        ));
                    }
                    what.push(format!(
                        "service {service:?} joins carrier {c} at program {number} in a later \
                         step, once the program taken off there has ended and its PIDs have \
                         rested"
                    ));
                }
            }
        }
        out.push(Stage {
            text: toml::to_string(&t).map_err(|e| format!("a step's file: {e}"))?,
            why: what.join("; "),
        });
    }
    Ok(out)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]
mod tests {
    use super::*;
    use crate::config::tests::plant as text;

    fn load(old: &str, new: &str) -> (Plant, Table, Plant) {
        let a = crate::config::load(old).unwrap();
        let mut b = crate::config::load(new).unwrap();
        crate::ids::carry(&a, &mut b, &mut crate::ids::IdAlloc::after(&a));
        (a, toml::from_str(new).unwrap(), b)
    }

    const V: &str = "video = { format = \"480i\", max_kbps = 4000 }";

    /// A program replaced at its number: the first file has neither, the second is the
    /// operator's. A file that changes nothing of the kind has no step in between.
    #[test]
    fn a_program_in_a_vacated_place_is_held_back() {
        let old = text("", &[V, V], "");
        let (a, t, b) = load(&old, &old.replace("short_name = \"P2\"", "short_name = \"X\""));
        assert_eq!(stages(&a, &t, &b).unwrap(), Vec::new());
        let new = old.replace("id = \"t\"", "id = \"other\"");
        assert_ne!(new, old);
        let (a, t, b) = load(&old, &new);
        let s = stages(&a, &t, &b).unwrap();
        assert_eq!(s.len(), 1, "{s:?}");
        let mid = crate::config::load(&s[0].text).unwrap();
        let services: Vec<&str> = mid.carriers[0]
            .programs
            .iter()
            .map(|p| p.service.as_str())
            .collect();
        assert_eq!(services, [a.carriers[0].programs[0].service.as_str()]);
    }
}
