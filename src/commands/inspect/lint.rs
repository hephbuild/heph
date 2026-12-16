//! `inspect lint`: print the document a package's `lint-inspect` target
//! writes.
//!
//! The command knows no linter. A plugin that lints a package declares a
//! cacheable `lint-inspect` target there whose single output is a JSON
//! document with a `text` field: what it would say to a person. This prints
//! that `text`, or under `--json` the whole document as the plugin wrote it
//! (its shape and its `schema` version are the plugin's).

use crate::tui::session::SessionSlot;
use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::sync::Arc;

use anyhow::Context as _;
use clap_complete::engine::ArgValueCompleter;
use hcore::hartifactcontent::{Content, WalkEntryKind};

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::completion::complete_target_addr;
use crate::commands::progress_app::run_engine_command_out;
use crate::commands::utils::require_target;
use crate::engine::{OutputMatcher, ResultOptions};
use crate::htaddr::{self, Addr};
use crate::htmatcher::Matcher;
use crate::htpkg::{self, PkgBuf};
use crate::tui::LogSink;

/// The target a package argument names.
const LINT_INSPECT_TARGET: &str = "lint-inspect";

/// A document larger than this is not one a plugin meant to be printed.
const MAX_DOCUMENT_BYTES: u64 = 16 << 20;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// A package (`//pkg`, `./sub`) or a target address (`//pkg:name`);
    /// the current package when absent
    ///
    /// A package means its `lint-inspect` target.
    #[arg(add = ArgValueCompleter::new(complete_target_addr))]
    pub target: Option<String>,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    // The document is the plugin's, passed through as written: no field
    // table, like `inspect spec` (D11).
    #[command(flatten)]
    pub out: output::DocArgs,
}

/// The target `input` names: an address as given, a package's
/// `lint-inspect` target, or the current package's when there is no input.
fn resolve_target(input: Option<&str>, cwp: &PkgBuf) -> anyhow::Result<Addr> {
    let pkg = match input {
        None => cwp.clone(),
        Some(s) if s.contains(':') => {
            return htaddr::parse_addr_with_base(s, cwp).with_context(|| format!("parse {s}"));
        }
        Some(s) => match htpkg::parse(s, cwp).with_context(|| format!("parse {s}"))? {
            Matcher::Package(p) => p,
            _ => anyhow::bail!(
                "{s} names more than one package; name one package (`//pkg`) or one target \
                 (`//pkg:name`)"
            ),
        },
    };
    Ok(Addr::new(
        pkg,
        LINT_INSPECT_TARGET.to_string(),
        BTreeMap::new(),
    ))
}

/// The JSON document in `arts`, which must hold exactly one file.
fn read_document(addr: &Addr, arts: &[Arc<dyn Content>]) -> anyhow::Result<serde_json::Value> {
    let mut found: Option<Vec<u8>> = None;
    for art in arts {
        for entry in art
            .walk()
            .with_context(|| format!("listing {}'s output", addr.format()))?
        {
            let entry = entry.with_context(|| format!("listing {}'s output", addr.format()))?;
            let WalkEntryKind::File { data, .. } = entry.kind else {
                continue;
            };
            if found.is_some() {
                anyhow::bail!(
                    "{} produces more than one file, so there is no single document to print",
                    addr.format()
                );
            }
            let mut body = Vec::new();
            let read = std::io::Read::take(data, MAX_DOCUMENT_BYTES + 1)
                .read_to_end(&mut body)
                .with_context(|| format!("reading {}'s output", addr.format()))?;
            if read as u64 > MAX_DOCUMENT_BYTES {
                anyhow::bail!(
                    "{}'s output is larger than {MAX_DOCUMENT_BYTES} bytes",
                    addr.format()
                );
            }
            found = Some(body);
        }
    }
    let body = found.with_context(|| format!("{} produces no file to print", addr.format()))?;
    serde_json::from_slice(&body)
        .with_context(|| format!("{}'s output is not a JSON document", addr.format()))
}

/// The `text` field of `doc`, as it is printed: ending with one newline.
fn document_text<'a>(addr: &Addr, doc: &'a serde_json::Value) -> anyhow::Result<&'a str> {
    doc.get("text")
        .and_then(serde_json::Value::as_str)
        .with_context(|| {
            format!(
                "{}'s document has no `text` string to print; --json prints the whole document",
                addr.format()
            )
        })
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
    let addr = resolve_target(args.target.as_deref(), &crate::engine::get_cwp()?)?;
    let no_scratch = global.no_scratch;
    let json = args.out.clone();
    run_engine_command_out(
        format!("Lint {}", addr.format()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            let cancelled = || rs.ctoken().is_cancelled();
            if let Err(missing) = require_target(&engine, &rs, &addr).await {
                if json.enabled() {
                    crate::tui::paused!(ctx, { json.print(&(), &cancelled) })?;
                }
                return Err(missing);
            }
            let res = Arc::clone(&engine)
                .result_addr(
                    rs.clone(),
                    &addr,
                    OutputMatcher::All,
                    &ResultOptions {
                        no_scratch,
                        ..Default::default()
                    },
                )
                .await;
            crate::commands::errors::finalize(&ctx, &rs, res, None, |result| {
                let doc = read_document(&addr, &result.artifacts)?;
                if json.enabled() {
                    return json.print(&doc, &cancelled);
                }
                let text = document_text(&addr, &doc)?;
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(text.as_bytes())
                    .and_then(|()| {
                        if text.ends_with('\n') {
                            Ok(())
                        } else {
                            stdout.write_all(b"\n")
                        }
                    })
                    .context("printing the lint document")
            })
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::FileContent;

    fn pkg(s: &str) -> PkgBuf {
        PkgBuf::from(s)
    }

    #[test]
    fn a_package_names_its_lint_inspect_target() {
        let cwp = pkg("svc/api");
        for (input, want) in [
            (None, "//svc/api:lint-inspect"),
            (Some("//lib/core"), "//lib/core:lint-inspect"),
            (Some("./sub"), "//svc/api/sub:lint-inspect"),
            (Some(".."), "//svc:lint-inspect"),
            // An address is taken as given: another plugin's target, or a
            // target with another name.
            (Some("//lib/core:explain"), "//lib/core:explain"),
            (Some("//lib/core:lint-inspect"), "//lib/core:lint-inspect"),
        ] {
            let got = resolve_target(input, &cwp).unwrap();
            assert_eq!(got.format(), want, "{input:?}");
        }
    }

    #[test]
    fn a_package_tree_or_a_bare_word_is_refused() {
        let cwp = pkg("svc");
        let err = resolve_target(Some("//lib/..."), &cwp).unwrap_err();
        assert!(
            format!("{err:#}").contains("more than one package"),
            "{err:#}"
        );
        // Not a package reference (no `//`, `./`, `../`) and no `:`.
        assert!(resolve_target(Some("lib"), &cwp).is_err());
    }

    fn file(dir: &std::path::Path, name: &str, body: &str) -> Arc<dyn Content> {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        Arc::new(FileContent::new(path))
    }

    #[test]
    fn reads_the_single_document_and_its_text() {
        let dir = tempfile::tempdir().unwrap();
        let addr = resolve_target(Some("//p"), &pkg("")).unwrap();
        let doc = read_document(
            &addr,
            &[file(
                dir.path(),
                "d.json",
                r#"{"schema":1,"text":"hello\n"}"#,
            )],
        )
        .unwrap();
        assert_eq!(doc["schema"], 1);
        assert_eq!(document_text(&addr, &doc).unwrap(), "hello\n");

        let err = document_text(&addr, &serde_json::json!({"schema": 1})).unwrap_err();
        assert!(format!("{err:#}").contains("no `text`"), "{err:#}");
    }

    #[test]
    fn refuses_anything_but_one_json_file() {
        let dir = tempfile::tempdir().unwrap();
        let addr = resolve_target(Some("//p"), &pkg("")).unwrap();

        let err = read_document(&addr, &[]).unwrap_err();
        assert!(format!("{err:#}").contains("no file"), "{err:#}");

        let two = [file(dir.path(), "a", "{}"), file(dir.path(), "b", "{}")];
        let err = read_document(&addr, &two).unwrap_err();
        assert!(format!("{err:#}").contains("more than one file"), "{err:#}");

        let err = read_document(&addr, &[file(dir.path(), "c", "not json")]).unwrap_err();
        assert!(
            format!("{err:#}").contains("not a JSON document"),
            "{err:#}"
        );
    }
}
