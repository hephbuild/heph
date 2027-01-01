//! Checks that the recordings are complete. They describe the interface, so
//! anything that no scenario covers must be known. Every table is checked in both
//! directions: something missing fails unless [`missing`] has it with a reason,
//! and an entry of [`missing`] that is recorded fails too.
//!
//! What a type can hold comes from the fixture's own conversions
//! (`plugin_test_fixture::shape`). Only [`places`] is written by hand. It says
//! which call has which types, because a request is recorded field by field.

mod missing;
mod places;

use crate::SCENARIOS;
use crate::recordings::{Recordings, UPDATE};
use anyhow::{Context as _, bail, ensure};
use plugin_test_fixture::errors;
use plugin_test_fixture::shape::{Fields, Shape};
use serde_json::{Value as Json, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// What was found, or what is possible: pairs of a place and what it has there.
type Found = BTreeSet<(String, String)>;

/// Each recording, by its scenario, at the newest protocol number.
fn recorded() -> anyhow::Result<BTreeMap<String, Json>> {
    let recordings = Recordings::here()?;
    let mut all = BTreeMap::new();
    for name in recordings.scenarios()? {
        let text = recordings.at(&name, recordings.newest)?;
        let text = text.with_context(|| format!("{name} has no recording"))?;
        all.insert(name, serde_json::from_str(&text)?);
    }
    Ok(all)
}

/// The lines of one side of every recording, with the scenario's name. There are
/// none while the recordings are being rewritten: the next run checks them.
fn lines(side: &str) -> anyhow::Result<Vec<(String, Json)>> {
    if std::env::var_os(UPDATE).is_some() {
        return Ok(vec![]);
    }
    let mut lines = Vec::new();
    for (name, mut recording) in recorded()? {
        let Some(Json::Array(side)) = recording.get_mut(side).map(Json::take) else {
            bail!("{name} has no {side:?}");
        };
        lines.extend(side.into_iter().map(|line| (name.clone(), line)));
    }
    // The tests pass when they get no line, because of the case above.
    ensure!(!lines.is_empty(), "no recording has a line of {side:?}");
    Ok(lines)
}

fn text<'a>(line: &'a Json, key: &str) -> Option<&'a str> {
    line.get(key).and_then(Json::as_str)
}

/// Whether `text` matches `pattern`, which may begin or end with `*`.
fn fits(pattern: &str, text: &str) -> bool {
    if let Some(start) = pattern.strip_suffix('*') {
        return text.starts_with(start);
    }
    match pattern.strip_prefix('*') {
        Some(end) => text.ends_with(end),
        None => text == pattern,
    }
}

/// Compares what is missing with the exceptions. Each exception is a place, what
/// it lacks, and why.
fn settle(all: &Found, seen: &Found, excepted: &[(&str, &str, &str)]) -> anyhow::Result<()> {
    if seen.is_empty() {
        return Ok(());
    }
    let mut wrong = Vec::new();
    for (place, what) in all.difference(seen) {
        if !excepted
            .iter()
            .any(|(p, w, _)| fits(p, place) && fits(w, what))
        {
            wrong.push(format!("not recorded: {place}: {what}"));
        }
    }
    for (place, what, why) in excepted {
        let of = all.iter().filter(|(p, w)| fits(place, p) && fits(what, w));
        let (seen, missing): (Vec<_>, Vec<_>) = of.partition(|found| seen.contains(*found));
        if missing.is_empty() {
            wrong.push(format!("an exception for nothing: {place}: {what} ({why})"));
        }
        for (p, w) in seen {
            wrong.push(format!("an exception that is recorded: {p}: {w} ({why})"));
        }
    }
    ensure!(wrong.is_empty(), "{}:\n{}", wrong.len(), wrong.join("\n"));
    Ok(())
}

/// Tests [`settle`] itself: something missing, something missing with a reason,
/// and a reason for something that is recorded or does not exist.
#[test]
fn an_exception_holds_only_while_something_is_missing() {
    let found = |whats: &[&str]| -> Found {
        let of = whats.iter().map(|w| ("p".to_owned(), (*w).to_owned()));
        of.collect()
    };
    let all = found(&["a", "b", "c"]);
    let says = |seen: &[&str], excepted: &[(&str, &str, &str)]| {
        let said = settle(&all, &found(seen), excepted);
        said.err().map(|e| e.to_string()).unwrap_or_default()
    };
    assert_eq!(says(&["a", "b", "c"], &[]), "");
    assert_eq!(says(&["a", "b"], &[]), "1:\nnot recorded: p: c");
    assert_eq!(says(&["a", "b"], &[("p", "c", "why")]), "");
    assert!(says(&["a", "b", "c"], &[("p", "b", "why")]).contains("is recorded: p: b (why)"));
    assert!(says(&["a", "b", "c"], &[("p", "d", "why")]).contains("for nothing: p: d (why)"));
}

#[test]
fn every_recording_has_a_scenario_and_the_other_way_round() -> anyhow::Result<()> {
    let files: BTreeSet<String> = lines("sent")?.into_iter().map(|(name, _)| name).collect();
    if files.is_empty() {
        return Ok(());
    }
    let mut known = files.clone();
    known.extend(recorded()?.into_keys());
    let scenarios: BTreeSet<String> = SCENARIOS.iter().map(ToString::to_string).collect();
    ensure!(
        known == scenarios && SCENARIOS.len() == scenarios.len(),
        "the files are {known:?}, the scenarios {scenarios:?}"
    );
    Ok(())
}

/// How a field was seen. Absent, empty and full are different.
fn state(j: &Json) -> &'static str {
    match j {
        Json::Null => "null",
        Json::Bool(true) => "true",
        Json::Bool(false) => "false",
        Json::String(s) if s.is_empty() => "empty",
        Json::Array(a) if a.is_empty() => "empty",
        Json::Object(o) if o.is_empty() || *j == json!({"some": null}) => "empty",
        Json::Number(n) if n.as_f64() == Some(0.0) => "empty",
        _ => "full",
    }
}

/// Every state in which a field of this shape must have been seen.
fn states(shape: &Shape) -> Vec<&'static str> {
    match shape {
        Shape::Nothing => vec!["null"],
        Shape::Bool => vec!["true", "false"],
        Shape::Opt(of) => {
            let mut all = vec!["null"];
            all.extend(match &**of {
                Shape::Leaf | Shape::List(_) | Shape::Map(_) | Shape::Value => {
                    vec!["empty", "full"]
                }
                of => states(of),
            });
            all
        }
        _ => vec!["full"],
    }
}

fn dotted(owner: &str, name: &str, state: &str) -> String {
    format!("{owner}.{name} {state}")
}

/// Everything that a value of `shape` can hold. Each named type is visited once.
fn holds(shape: &Shape, owner: &str, types: &mut BTreeSet<&'static str>, all: &mut Vec<String>) {
    match shape {
        Shape::Nothing | Shape::Leaf | Shape::Solid | Shape::Bool => {}
        Shape::Value => all.extend(VALUES.iter().map(|v| format!("Value::{v}"))),
        Shape::Opt(of) | Shape::List(of) | Shape::Map(of) => holds(of, owner, types, all),
        Shape::Pair(of) => {
            holds(&of.0, owner, types, all);
            holds(&of.1, owner, types, all);
        }
        Shape::Fields(fields) => {
            for (name, of) in fields {
                all.extend(states(of).iter().map(|state| dotted(owner, name, state)));
                holds(of, owner, types, all);
            }
        }
        Shape::Sparse(fields) => {
            for (name, of) in fields {
                let states = match of {
                    Shape::Bool => states(of),
                    _ => vec!["full"],
                };
                all.extend(states.iter().map(|state| dotted(owner, name, state)));
                holds(of, owner, types, all);
            }
        }
        Shape::Arms(arms) => {
            for (name, of) in arms {
                let arm = format!("{owner}::{name}");
                if let Some(of) = of {
                    holds(of, &arm, types, all);
                }
                all.push(arm);
            }
        }
        Shape::Named(name, of, _) => {
            if types.insert(name) {
                holds(&of(), name, types, all);
            }
        }
    }
}

/// The kinds of `htvalue::Value`.
const VALUES: [&str; 8] = [
    "null", "bool", "text", "list", "map", "int", "uint", "float",
];

/// Notes in `seen` what `j` holds. Fails where `j` is not of `shape`, so that no
/// table is older than the recordings.
fn walk(j: &Json, shape: &Shape, owner: &str, seen: &mut Vec<String>) -> anyhow::Result<()> {
    let array = || j.as_array().with_context(|| format!("not a list: {j}"));
    match shape {
        Shape::Nothing => ensure!(j.is_null(), "{owner}: something: {j}"),
        Shape::Leaf => {}
        Shape::Solid => ensure!(!j.is_null(), "{owner}: null"),
        Shape::Bool => ensure!(j.is_boolean(), "{owner}: not true or false: {j}"),
        Shape::Opt(_) if j.is_null() => {}
        Shape::Opt(of) if *j == json!({"some": null}) => walk(&Json::Null, of, owner, seen)?,
        Shape::Opt(of) => walk(j, of, owner, seen)?,
        // Of a long list, only the first and the last item are recorded.
        Shape::List(of) if j.get("count").is_some() => {
            for end in ["first", "last"] {
                walk(j.get(end).context("an end")?, of, owner, seen)?;
            }
        }
        Shape::List(of) => array()?.iter().try_for_each(|j| walk(j, of, owner, seen))?,
        Shape::Map(of) => {
            let map = j.as_object().with_context(|| format!("not a map: {j}"))?;
            map.values().try_for_each(|j| walk(j, of, owner, seen))?;
        }
        Shape::Pair(of) => {
            let [a, b] = array()?.as_slice() else {
                bail!("not a pair: {j}")
            };
            walk(a, &of.0, owner, seen)?;
            walk(b, &of.1, owner, seen)?;
        }
        Shape::Value => value(j, seen)?,
        Shape::Fields(fields) => {
            let has = j
                .as_object()
                .with_context(|| format!("{owner}: no fields: {j}"))?;
            ensure!(has.len() == fields.len(), "{owner}: not its fields: {j}");
            walk_fields(j, fields, owner, seen)?;
        }
        Shape::Sparse(fields) => {
            let has = j
                .as_object()
                .with_context(|| format!("{owner}: no fields: {j}"))?;
            let known = |k: &String| fields.iter().any(|(name, _)| name == k);
            ensure!(has.keys().all(known), "{owner}: unknown fields: {j}");
            walk_fields(j, fields, owner, seen)?;
        }
        Shape::Arms(arms) => {
            let (name, body) = plugin_test_fixture::plain::arm(j)?;
            let of = arms.iter().find(|(arm, _)| *arm == name);
            let (_, of) = of.with_context(|| format!("{owner} has no arm {name}"))?;
            let arm = format!("{owner}::{name}");
            if let Some(of) = of {
                walk(body, of, &arm, seen)?;
            }
            seen.push(arm);
        }
        Shape::Named(name, of, again) => {
            walk(j, &of(), name, seen)?;
            // A checksum replaces a long text, so the type cannot be read back
            // from it. A script never writes one.
            let summed = j.to_string().contains("\"sum\":\"");
            if let Some(again) = again.filter(|_| !summed) {
                let read = again(j).with_context(|| format!("reading {name} again"))?;
                ensure!(read == *j, "{name}: {j} was read as {read}");
            }
        }
    }
    Ok(())
}

fn walk_fields(j: &Json, of: &Fields, owner: &str, seen: &mut Vec<String>) -> anyhow::Result<()> {
    for (name, of) in of {
        match j.get(*name) {
            Some(j) => {
                let how = match of {
                    Shape::Solid if !j.is_null() => "full",
                    _ => state(j),
                };
                seen.push(dotted(owner, name, how));
                walk(j, of, owner, seen).with_context(|| format!("{owner}.{name}"))?;
            }
            None => ensure!(!matches!(of, Shape::Fields(_)), "{owner} without {name}"),
        }
    }
    Ok(())
}

fn value(j: &Json, seen: &mut Vec<String>) -> anyhow::Result<()> {
    let kind = match j {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::String(_) => "text",
        Json::Array(list) => {
            list.iter().try_for_each(|j| value(j, seen))?;
            "list"
        }
        Json::Object(o) if o.contains_key("sum") => "text",
        Json::Object(_) => {
            let (kind, body) = plugin_test_fixture::plain::arm(j)?;
            if let Some(map) = body.as_object() {
                map.values().try_for_each(|j| value(j, seen))?;
            }
            kind
        }
        Json::Number(_) => bail!("a number without its type: {j}"),
    };
    ensure!(VALUES.contains(&kind), "no value of kind {kind}");
    seen.push(format!("Value::{kind}"));
    Ok(())
}

/// What crossed the interface, and at which place:
///
/// - a request at the plugin: `driver.run`
/// - heph's answer at the plugin: `driver.run stdout`
/// - the plugin's answer at heph: `heph driver.run`
/// - what a callback asks: `heph asked note_dep`
/// - the errors at each side
fn crossed() -> anyhow::Result<Vec<(String, Json, String)>> {
    let mut all = Vec::new();
    for (name, line) in lines("sent")? {
        let from = format!("{name}: {line:.300}");
        let at = text(&line, "at").context("a line without a call")?;
        let call = at.split(' ').next().unwrap_or(at);
        for (what, body) in line.as_object().into_iter().flatten() {
            match (what.as_str(), body.get("ok"), body.get("err")) {
                ("at", ..) => {}
                ("req", ..) => {
                    let mut body = body.clone();
                    // Only a credential that answers has one, so the table of its type has none.
                    let mounts = body.get_mut("credentials").and_then(Json::as_array_mut);
                    let mounts = mounts.into_iter().flatten();
                    for helper in mounts.filter_map(|m| m.as_object_mut()?.remove("helper")) {
                        all.push((format!("{call} helper"), helper, from.clone()));
                    }
                    all.push((call.to_owned(), body, from.clone()));
                }
                (_, Some(ok), _) => all.push((format!("{call} {what}"), ok.clone(), from.clone())),
                (_, _, Some(e)) => {
                    all.push(("an error at the plugin".into(), e.clone(), from.clone()))
                }
                // What the journal says of the script itself.
                _ => {}
            }
        }
    }
    for (name, line) in lines("got")? {
        let from = format!("{name}: {line:.300}");
        if let Some(e) = line.get("err").filter(|e| e.is_object()) {
            all.push(("an error at heph".into(), e.clone(), from));
        } else if let Some(op) = text(&line, "asked") {
            let op = if name.starts_with("function_calls") {
                "function"
            } else {
                op
            };
            let of = line.get("of").cloned().unwrap_or_default();
            all.push((format!("heph asked {op}"), of, from));
        } else if let Some(items) = line.get("ok").filter(|_| name == "lists") {
            // Each item is a target, a package, or the error that the list yields.
            let ends = || {
                Some(vec![
                    items.get("first")?.clone(),
                    items.get("last")?.clone(),
                ])
            };
            let items = items.as_array().cloned().or_else(ends);
            for item in items.context("a list that is none")? {
                let (place, item) = match (item.get("err"), item.is_string()) {
                    (Some(e), _) => ("an error at heph", e.clone()),
                    (_, true) => ("heph provider.list_packages", item),
                    _ => ("heph provider.list", item),
                };
                all.push((place.to_owned(), item, from.clone()));
            }
        } else if let Some(ok) = line.get("ok") {
            let of = text(&line, "of").unwrap_or_default();
            let place = places::ANSWERS
                .iter()
                .find(|(scenario, label, _)| fits(scenario, &name) && fits(label, of))
                .map_or(Some("?"), |(_, _, place)| *place);
            if let Some(place) = place.filter(|_| ok != "not found") {
                all.push((format!("heph {place}"), ok.clone(), from));
            }
        }
    }
    Ok(all)
}

/// Every type is recorded whole at every place where it crosses: each arm of each
/// enum, and each field absent, empty and full where those differ. What was
/// recorded reads back as itself, so a script can write everything that is
/// recorded.
#[test]
fn every_field_is_recorded() -> anyhow::Result<()> {
    let mut places = places::places();
    places.insert("an error at the plugin", errors::shape());
    places.insert("an error at heph", errors::shape());
    let (mut seen, mut wrong) = (Found::new(), Vec::new());
    for (place, body, from) in crossed()? {
        let mut found = Vec::new();
        let known = places.get(place.as_str()).context("a place no table has");
        if let Err(e) = known.and_then(|shape| walk(&body, shape, "", &mut found)) {
            wrong.push(format!("{place}: {e:#}: {from}"));
        }
        seen.extend(found.into_iter().map(|what| (place.clone(), what)));
    }
    ensure!(
        wrong.is_empty(),
        "not as the tables say:\n{}",
        wrong.join("\n")
    );
    let mut all = Found::new();
    for (place, shape) in &places {
        let mut found = Vec::new();
        holds(shape, "", &mut BTreeSet::new(), &mut found);
        all.extend(found.into_iter().map(|what| ((*place).to_owned(), what)));
    }
    settle(&all, &seen, &missing::fields())
}

/// The names in the body of `pub trait` or `pub struct` `name`, read from its
/// source. This relies on the format that rustfmt gives the source.
fn members(source: &str, what: &str, name: &str) -> anyhow::Result<Vec<String>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(source);
    let text = std::fs::read_to_string(&path).with_context(|| path.display().to_string())?;
    let head = format!("pub {what} {name}");
    let inside = text
        .lines()
        .skip_while(|l| {
            let rest = l.strip_prefix(&head);
            !rest.is_some_and(|r| r.starts_with([' ', ':', '<']))
        })
        .skip(1)
        .take_while(|l| !l.starts_with('}'));
    let members: Vec<String> = inside
        .filter_map(|l| {
            let l = l.strip_prefix("    ")?;
            let l = if what == "trait" {
                l.strip_prefix("async ").unwrap_or(l).strip_prefix("fn ")?
            } else {
                l.strip_prefix("pub ")?
            };
            l.split(['(', '<', ':']).next().map(str::to_owned)
        })
        .collect();
    ensure!(!members.is_empty(), "no {what} {name} in {source}");
    Ok(members)
}

/// Every method of every component, and of every trait that calls back into heph,
/// has a line in the recordings. Some structs can get a new field and this crate
/// still compiles. Every field of those is recorded too.
#[test]
fn every_call_is_recorded() -> anyhow::Result<()> {
    let mut seen_at: BTreeSet<String> = crossed()?.into_iter().map(|(at, ..)| at).collect();
    if seen_at.is_empty() {
        return Ok(());
    }
    // A callback that never succeeds still crosses the interface.
    for (_, line) in lines("sent")? {
        let call = text(&line, "at").and_then(|at| at.split(' ').next());
        let steps = line.as_object().into_iter().flatten().map(|(k, _)| k);
        seen_at.extend(steps.map(|step| format!("{} {step}", call.unwrap_or_default())));
    }
    let (mut all, mut seen) = (Found::new(), Found::new());
    for (source, what, name, known) in places::MEMBERS {
        for member in members(source, what, name)? {
            let of = ((*name).to_owned(), member);
            if let Some((_, at)) = known.iter().find(|(m, _)| *m == of.1) {
                ensure!(
                    seen_at.iter().any(|s| fits(at, s)),
                    "{name}::{} is not recorded at {at:?}",
                    of.1
                );
                seen.insert(of.clone());
            }
            all.insert(of);
        }
        for (member, _) in *known {
            let of = ((*name).to_owned(), (*member).to_owned());
            ensure!(all.contains(&of), "{name} has no {member}");
        }
    }
    settle(&all, &seen, missing::MEMBERS)
}

/// Every call that can fail has failed in every way. At the plugin, the script
/// makes it fail. At heph, the test's side of a callback does.
#[test]
fn every_call_fails_in_every_way() -> anyhow::Result<()> {
    let mut seen = Found::new();
    for (side, prefix) in [("sent", ""), ("got", "heph's ")] {
        for (_, line) in lines(side)? {
            let Some(fails) = line.get("fails") else {
                continue;
            };
            let at = text(&line, "at").and_then(|at| at.split(' ').next());
            let place = format!("{prefix}{}", at.unwrap_or_default());
            let mut facts: Vec<&str> = match fails {
                Json::Array(facts) => facts.iter().filter_map(Json::as_str).collect(),
                other => other.as_str().into_iter().collect(),
            };
            if facts.is_empty() {
                facts.push("text alone");
            }
            seen.extend(facts.into_iter().map(|f| (place.clone(), f.to_owned())));
        }
    }
    let panics = places::PANICS
        .iter()
        .map(|p| ((*p).to_owned(), "panic".to_owned()));
    let stops = places::STOPS
        .iter()
        .map(|p| ((*p).to_owned(), "cancelled".to_owned()));
    let all: Found = places::FAILS
        .iter()
        .flat_map(|(place, more)| {
            let ways = places::WAYS.iter().chain(*more);
            ways.map(|way| ((*place).to_owned(), (*way).to_owned()))
        })
        .chain(panics)
        .chain(stops)
        .collect();
    let unknown: Vec<_> = seen.difference(&all).collect();
    ensure!(unknown.is_empty(), "failures no table has: {unknown:?}");
    settle(&all, &seen, missing::FAILURES)
}
