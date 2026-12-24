use crate::tui::session::SessionSlot;
use std::sync::Arc;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;
use std::io::Write as _;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::{parse_addr_arg, require_target};
use crate::engine::key_record::{KEY_FORMAT_NAME, KeyRecord, KeyReport};
use crate::htaddr::Addr;
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Target address (e.g. //pkg:name)
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub addr: String,
    /// Also list each hashed input's key record: what it keys, what it skips, and why.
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
    /// With --inputs: the key's format (`k2`); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    key_format: Option<&'a str>,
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
            // Either may run provider targets, recording rich failures in `rs`;
            // `finalize` prefers those over the returned error and prints on success.
            let res = if with_inputs {
                Arc::clone(&engine).key_report(rs.clone(), &addr).await
            } else {
                Arc::clone(&engine)
                    .current_meta(rs.clone(), &addr)
                    .await
                    .map(|meta| KeyReport {
                        hashin: meta.hashin,
                        inputs: Vec::new(),
                    })
            };
            crate::commands::errors::finalize(&ctx, &rs, res, None, |report| {
                if json.enabled() {
                    return json.record(&record(&addr, &report, with_inputs), &cancelled);
                }
                let mut stdout = std::io::stdout().lock();
                writeln!(stdout, "{}", report.hashin).context("printing the hashin")?;
                if with_inputs {
                    write_inputs(&mut stdout, &report.inputs).context("printing the inputs")?;
                }
                Ok(())
            })
            .await
        },
    )
    .await
}

/// The JSON record: `{addr, hashin}`, plus `key_format` and `inputs` with
/// `--inputs`.
fn record<'a>(addr: &'a Addr, report: &'a KeyReport, with_inputs: bool) -> HashinRecord<'a> {
    HashinRecord {
        addr,
        hashin: &report.hashin,
        key_format: with_inputs.then_some(KEY_FORMAT_NAME),
        inputs: with_inputs.then_some(report.inputs.as_slice()),
    }
}

/// The text listing of `--inputs`: per input, `addr (via //p:G|name)` and
/// its selection, then one indented line per keyed entry and skipped group.
fn write_inputs(w: &mut impl std::io::Write, inputs: &[KeyRecord]) -> std::io::Result<()> {
    for input in inputs {
        write!(w, "{}", input.addr.format())?;
        if let Some(via) = &input.via {
            write!(w, " (via {})", via.display())?;
        }
        write!(w, " selection={}", input.selection)?;
        if !input.filters.is_empty() {
            write!(
                w,
                " filters=[{}] (filters_ignored_by_content)",
                input.filters.join(",")
            )?;
        }
        let from = input.hashes_from.map_or("", |from| from.text());
        writeln!(w, "{}{from}", input.keyed_on.text())?;
        for e in &input.keyed {
            writeln!(
                w,
                "  {} {}|{} {}",
                e.hashout,
                e.kind.name(),
                e.group,
                e.reason.name()
            )?;
        }
        for s in &input.skipped {
            writeln!(w, "  skipped {} not_selected", s.group)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report() -> KeyReport {
        KeyReport {
            hashin: "h".to_owned(),
            inputs: Vec::new(),
        }
    }

    #[test]
    fn record_keys_subset_of_fields() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        let report = report();
        output::check_keys(&record(&addr, &report, false)).unwrap();
        output::check_keys(&record(&addr, &report, true)).unwrap();
    }

    /// D8: without `--inputs` the record is the one `bin-e2e` parses,
    /// `{addr, hashin}` and nothing else.
    #[test]
    fn without_inputs_the_record_is_unchanged() {
        let addr = crate::htaddr::parse_addr("//a:b").unwrap();
        let report = report();
        assert_eq!(
            serde_json::to_value(record(&addr, &report, false)).unwrap(),
            serde_json::json!({"addr": "//a:b", "hashin": "h"})
        );
        assert_eq!(
            serde_json::to_value(record(&addr, &report, true)).unwrap(),
            serde_json::json!({"addr": "//a:b", "hashin": "h", "key_format": "k2", "inputs": []})
        );
    }

    /// The text says a dep is keyed on its `hashin`, or where the hashes of a
    /// `"hashout"` one came from, and leaves the line of any other as it was.
    #[test]
    fn the_text_says_what_is_unusual_about_a_dep() {
        use crate::engine::key_record::{HashesFrom, KeyMode, KeyedOn};
        let record = |addr: &str, keyed_on, hashes_from| KeyRecord {
            addr: crate::htaddr::parse_addr(addr).unwrap(),
            mode: KeyMode::Standard,
            via: None,
            selection: "all".to_owned(),
            filters: Vec::new(),
            filters_ignored_by_content: false,
            keyed_on,
            hashes_from,
            keyed: Vec::new(),
            skipped: Vec::new(),
        };
        let mut out = Vec::new();
        write_inputs(
            &mut out,
            &[
                record("//a:x", KeyedOn::Hashin, None),
                record("//a:y", KeyedOn::Hashout, None),
                record("//a:z", KeyedOn::Hashout, Some(HashesFrom::Published)),
            ],
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "//a:x selection=all keyed_on=hashin\n//a:y selection=all\n\
             //a:z selection=all hashes_from=published\n"
        );
    }
}
