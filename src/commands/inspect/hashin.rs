use crate::tui::session::SessionSlot;
use std::sync::Arc;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::key_record::{
    KEY_FORMAT_NAME, KeyOutput, KeyPath, KeyRecord, KeyReference, KeyReport,
};
use crate::htaddr::Addr;
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    /// Also list all that the key holds: the definition's parts, and each hashed
    /// input's record: what it keys, what it skips, and why.
    #[arg(long)]
    pub inputs: bool,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<HashinRecord<'static>>,
}

/// `heph inspect hashin --json`.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct HashinRecord<'a> {
    /// The target's address.
    addr: &'a Addr,
    /// The target's input hash: the key of its cache entry.
    hashin: &'a str,
    /// With --inputs: the key's format (`k4`); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    key_format: Option<&'a str>,
    /// With --inputs: the driver's name; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    driver: Option<&'a str>,
    /// With --inputs: the driver's hash of the target's definition, in hex;
    /// absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    def_hash: Option<&'a str>,
    /// With --inputs: each kind of reference (`${…}`) in the target's
    /// options, once; absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    references: Option<&'a [KeyReference]>,
    /// With --inputs: the paths of each output group the target declares;
    /// absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    outputs: Option<&'a [KeyOutput]>,
    /// With --inputs: the support files the target declares; absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    support_files: Option<&'a [KeyPath]>,
    /// With --inputs: the record of each hashed input, in input order;
    /// absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    inputs: Option<&'a [KeyRecord]>,
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let addr = parse_addr_arg(&args.addr)?;
    let json = args.out.clone();
    let with_inputs = args.inputs;
    run_engine_command_out(
        format!("Hashin {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    crate::tui::paused!(ctx, { json.null(&cancelled) })?;
                }
                return Err(missing);
            }
            // `meta` may run provider targets, recording rich failures in `rs`;
            // `finalize` prefers those over the returned error and prints on success.
            let res = if with_inputs {
                Arc::clone(&engine)
                    .key_report(rs.clone(), &addr)
                    .await
                    .map(Key::Whole)
            } else {
                Arc::clone(&engine)
                    .meta(rs.clone(), &addr)
                    .await
                    .map(|meta| Key::Hashin(meta.hashin))
            };
            crate::commands::errors::finalize(&ctx, &rs, res, None, |key| {
                if json.enabled() {
                    return json.record(&record(&addr, &key), &cancelled);
                }
                write_key(&mut std::io::stdout().lock(), &key).context("printing the key")
            })
            .await
        },
    )
    .await
}

/// What is printed of a key: with `--inputs` all that it holds.
enum Key {
    Hashin(String),
    Whole(KeyReport),
}

/// The JSON record: `{addr, hashin}`, plus the rest with `--inputs`.
fn record<'a>(addr: &'a Addr, key: &'a Key) -> HashinRecord<'a> {
    match key {
        Key::Hashin(hashin) => HashinRecord {
            addr,
            hashin,
            key_format: None,
            driver: None,
            def_hash: None,
            references: None,
            outputs: None,
            support_files: None,
            inputs: None,
        },
        Key::Whole(report) => {
            // Destructured, here and for the text, so that what is new in
            // keys is in both.
            let KeyReport {
                hashin,
                driver,
                def_hash,
                references,
                outputs,
                support_files,
                inputs,
            } = report;
            HashinRecord {
                addr,
                hashin,
                key_format: Some(KEY_FORMAT_NAME),
                driver: Some(driver),
                def_hash: Some(def_hash),
                references: Some(references),
                outputs: Some(outputs),
                support_files: Some(support_files),
                inputs: Some(inputs),
            }
        }
    }
}

/// The text: the hashin's line, and with `--inputs` a line for the driver, the
/// def hash, each kind of reference, each output group with its paths and the
/// support files, those indented, then the inputs. All but the inputs' lines
/// begin with a word, those with an address.
fn write_key(w: &mut impl std::io::Write, key: &Key) -> std::io::Result<()> {
    let report = match key {
        Key::Hashin(hashin) => return writeln!(w, "{hashin}"),
        Key::Whole(report) => report,
    };
    let KeyReport {
        hashin,
        driver,
        def_hash,
        references,
        outputs,
        support_files,
        inputs,
    } = report;
    writeln!(w, "{hashin}")?;
    writeln!(w, "driver {driver}")?;
    writeln!(w, "def_hash {def_hash}")?;
    for KeyReference { kind, text } in references {
        write!(w, "reference {}", kind.name())?;
        if let Some(text) = text {
            write!(w, " {text}")?;
        }
        writeln!(w)?;
    }
    for KeyOutput { group, paths } in outputs {
        writeln!(w, "output|{group}")?;
        write_paths(w, paths)?;
    }
    if !support_files.is_empty() {
        writeln!(w, "support_files")?;
        write_paths(w, support_files)?;
    }
    write_inputs(w, inputs)
}

fn write_paths(w: &mut impl std::io::Write, paths: &[KeyPath]) -> std::io::Result<()> {
    for KeyPath {
        kind,
        path,
        collect,
    } in paths
    {
        let collect = if *collect { "" } else { " not_collected" };
        writeln!(w, "  {} {path}{collect}", kind.name())?;
    }
    Ok(())
}

/// Per input, `addr (via //p:G|name)`, where it is read and its selection,
/// then one indented line per keyed entry and skipped group, with the addr
/// again: a `diff` shows that line alone.
fn write_inputs(w: &mut impl std::io::Write, inputs: &[KeyRecord]) -> std::io::Result<()> {
    for input in inputs {
        let addr = input.addr.format();
        write!(w, "{addr}")?;
        if let Some(via) = &input.via {
            write!(w, " (via {})", via.display())?;
        }
        write!(w, " {} {}", input.place(), input.selection_text())?;
        if !input.filters.is_empty() {
            write!(
                w,
                " filters=[{}] (filters_ignored_by_content)",
                input.filters.join(",")
            )?;
        }
        writeln!(w, "{}", input.keyed_on.text())?;
        for e in &input.keyed {
            writeln!(
                w,
                "  {addr} {} {}|{} {}",
                e.hashout,
                e.kind.name(),
                e.group,
                e.reason.name()
            )?;
        }
        for s in &input.skipped {
            writeln!(w, "  {addr} skipped {} not_selected", s.group)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::engine::key_record::{KeyPathKind, KeyReferenceKind};

    /// A key with something in each part but the inputs.
    fn whole() -> Key {
        let path = |kind, path: &str, collect| KeyPath {
            kind,
            path: path.to_owned(),
            collect,
        };
        let output = |group: &str, paths| KeyOutput {
            group: group.to_owned(),
            paths,
        };
        Key::Whole(KeyReport {
            hashin: "h".to_owned(),
            driver: "exec".to_owned(),
            def_hash: "01ff".to_owned(),
            references: vec![
                KeyReference {
                    kind: KeyReferenceKind::Read,
                    text: None,
                },
                KeyReference {
                    kind: KeyReferenceKind::Resource,
                    text: Some("${resource:cpu}".to_owned()),
                },
            ],
            outputs: vec![
                output("", vec![]),
                output(
                    "bin",
                    vec![
                        path(KeyPathKind::File, "a/b", true),
                        path(KeyPathKind::Glob, "a/*.txt", false),
                    ],
                ),
            ],
            support_files: vec![path(KeyPathKind::Dir, "a/lib", true)],
            inputs: Vec::new(),
        })
    }

    #[test]
    fn record_keys_subset_of_fields() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        output::check_keys(&record(&addr, &Key::Hashin("h".to_owned()))).unwrap();
        output::check_keys(&record(&addr, &whole())).unwrap();
    }

    /// D8: without `--inputs` the record is the one `bin-e2e` parses,
    /// `{addr, hashin}` and nothing else.
    #[test]
    fn without_inputs_the_record_is_unchanged() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        let key = Key::Hashin("h".to_owned());
        assert_eq!(
            serde_json::to_value(record(&addr, &key)).unwrap(),
            serde_json::json!({"addr": "//a:b", "hashin": "h"})
        );
        let mut out = Vec::new();
        write_key(&mut out, &key).unwrap();
        assert_eq!(out, b"h\n");
    }

    /// Every part of the key is in the JSON and in the text. The engine's
    /// `meta/tests/k4.rs` holds that the report itself has every part.
    #[test]
    fn with_inputs_every_part_is_shown() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        assert_eq!(
            serde_json::to_value(record(&addr, &whole())).unwrap(),
            serde_json::json!({
                "addr": "//a:b",
                "hashin": "h",
                "key_format": KEY_FORMAT_NAME,
                "driver": "exec",
                "def_hash": "01ff",
                "references": [
                    {"kind": "read", "text": null},
                    {"kind": "resource", "text": "${resource:cpu}"},
                ],
                "outputs": [
                    {"group": "", "paths": []},
                    {"group": "bin", "paths": [
                        {"kind": "file", "path": "a/b", "collect": true},
                        {"kind": "glob", "path": "a/*.txt", "collect": false},
                    ]},
                ],
                "support_files": [{"kind": "dir", "path": "a/lib", "collect": true}],
                "inputs": [],
            })
        );
        let mut out = Vec::new();
        write_key(&mut out, &whole()).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "h\ndriver exec\ndef_hash 01ff\nreference read\nreference resource ${resource:cpu}\n\
             output|\noutput|bin\n  file a/b\n  glob a/*.txt not_collected\n\
             support_files\n  dir a/lib\n"
        );
    }

    /// The text says a dep is keyed on its inputs, and nothing for any other.
    /// Each line below a dep's names it again, so one line of a `diff` says
    /// whose hash or group changed.
    #[test]
    fn the_text_of_an_input() {
        use crate::engine::key_record::{
            KeyKind, KeyMode, KeyRole, KeySkipReason, KeyStaging, KeyedEntry, KeyedOn, KeyedReason,
            SkippedGroup,
        };
        let entry = |kind, group: &str, hashout: &str, reason| KeyedEntry {
            group: group.to_owned(),
            kind,
            hashout: hashout.to_owned(),
            reason,
        };
        let record = |addr: &str, keyed_on, keyed, skipped| KeyRecord {
            addr: crate::htaddr::parse_addr(addr).unwrap(),
            address_keyed: false,
            mode: KeyMode::Standard,
            via: None,
            origin_id: "dep|".to_owned(),
            staged: true,
            staging: KeyStaging::Copied,
            unpack_root: None,
            role: KeyRole::Dep,
            annotations: Default::default(),
            selection: "all".to_owned(),
            selected_group: None,
            filters: Vec::new(),
            filters_ignored_by_content: false,
            keyed_on,
            keyed,
            skipped,
        };
        let selected = entry(KeyKind::Output, "bin", "01", KeyedReason::SelectedGroup);
        let support = entry(KeyKind::Support, "", "02", KeyedReason::SupportAlwaysKeyed);
        let docs = SkippedGroup {
            group: "docs".to_owned(),
            reason: KeySkipReason::NotSelected,
        };
        let mut out = Vec::new();
        write_inputs(
            &mut out,
            &[
                record("//a:x", KeyedOn::Inputs, Vec::new(), Vec::new()),
                record(
                    "//a:y@k=v",
                    KeyedOn::Output,
                    vec![selected, support],
                    vec![docs],
                ),
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "//a:x id=dep| selection=all keyed_on=inputs\n\
             //a:y@k=v id=dep| selection=all\n\
             \x20 //a:y@k=v 01 output|bin selected_group\n\
             \x20 //a:y@k=v 02 support| support_always_keyed\n\
             \x20 //a:y@k=v skipped docs not_selected\n"
        );
    }
}
