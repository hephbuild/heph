use crate::tui::session::SessionSlot;
use anyhow::Context;
use clap::Args as ClapArgs;
use std::io::Write;
use std::sync::Arc;

use crate::commands::{GlobalOptions, bootstrap};
use crate::pluginbuildfile::LspExplanation;
use crate::tui::LogSink;

/// Hidden developer command: run the BUILD-file language server over stdio.
///
/// Editors launch this directly (`heph tool build-lsp`). It
/// speaks LSP JSON-RPC on stdin/stdout and runs until the client disconnects.
#[derive(ClapArgs, Clone)]
// The output flags describe `--explain`'s answer; the server speaks JSON-RPC
// already, so without `--explain` they are refused.
#[command(mut_group("output", |g| g.requires("explain")))]
pub struct Args {
    /// Instead of serving, print how the server classifies one position of a BUILD file
    ///
    /// Line and column are 1-based, the column in characters; see docs/LSP.md.
    #[arg(long, value_name = "FILE:LINE:COL")]
    explain: Option<String>,

    #[command(flatten)]
    out: output::JsonArgs<ExplainView<'static>>,
}

/// `heph tool build-lsp --explain … --json`: the classification of one
/// position. Fields are declared in key order, which is the order the command
/// printed them in before it opted in.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct ExplainView<'a> {
    /// 1-based column, counted in characters.
    col: u32,
    /// What a present answer could not do in full.
    degraded: &'a [serde_json::Value],
    /// The BUILD file, as given.
    file: &'a str,
    /// 1-based line.
    line: u32,
    /// Why heph's answer there would be empty; `null` when heph answers.
    reason: &'a serde_json::Value,
    /// The site under the cursor: its `kind` and what the resolver read there.
    site: &'a serde_json::Value,
}

impl<'a> From<&'a LspExplanation> for ExplainView<'a> {
    fn from(e: &'a LspExplanation) -> Self {
        Self {
            col: e.col,
            degraded: &e.degraded,
            file: &e.file,
            line: e.line,
            reason: &e.reason,
            site: &e.site,
        }
    }
}

pub fn execute(
    args: &Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    if let Some(target) = &args.explain {
        let explained = crate::pluginbuildfile::lsp_explain(target)?;
        if args.out.enabled() {
            return args
                .out
                .record(&ExplainView::from(&explained), &output::never_cancelled);
        }
        return writeln!(std::io::stdout(), "{}", explained.text())
            .context("writing the classification");
    }
    // Engine construction spawns background tasks (signal/shutdown handlers), so
    // it must run inside a runtime context. The LSP itself is a blocking stdio
    // loop that owns its own lifecycle via the LSP shutdown/exit handshake, so we
    // run it on this thread rather than through the TUI/engine shutdown path.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("building tokio runtime for build-lsp")?;
    let _guard = runtime.enter();
    // The server builds a new engine when a local plugin or the config file
    // changes. Each is built unwired, and Ctrl-C is wired once, to whichever
    // engine serves at the time: wiring each one would leave a SIGINT task,
    // a shutdown task and the hooks of every engine replaced behind.
    let current: Arc<std::sync::Mutex<std::sync::Weak<crate::engine::Engine>>> = Arc::default();
    let _shutdown = bootstrap::cancel_on_ctrl_c({
        let current = Arc::clone(&current);
        move || current.lock().ok()?.upgrade()
    });
    // No workspace is the command's error; an engine that does not build in
    // one is shown in the editor.
    let root = bootstrap::workspace_root()?;
    let engines = crate::pluginbuildfile::LspEngineFactory::new(root, {
        let (global, session) = (global.clone(), Arc::clone(session));
        move || {
            // An editor's server: a missing cache backend leaves that cache
            // out with a warning rather than leaving the editor with no
            // server (D23).
            let engine = bootstrap::new_rebuildable_engine(&global, &session)?;
            if let Ok(mut current) = current.lock() {
                *current = Arc::downgrade(&engine);
            }
            Ok(Arc::new(crate::engine::EngineLsp::new(engine)) as Arc<dyn hplugin::lsp::LspEngine>)
        }
    });
    // This workspace's sessions, as editor progress and `heph/sessions`. The
    // LSP's own engine work records none (it does not run under `run_app`).
    let sessions: Option<Arc<dyn crate::pluginbuildfile::LspSessions>> =
        match crate::commands::session::sessions_root() {
            Ok(root) => Some(Arc::new(
                crate::commands::session::lsp::SessionsForLsp::new(
                    &root,
                    runtime.handle().clone(),
                    crate::commands::session::stall_threshold(global.stall_notice),
                ),
            )),
            Err(e) => {
                tracing::warn!(error = %format!("{e:#}"), "no sessions in the editor");
                None
            }
        };
    crate::pluginbuildfile::serve_stdio(engines, sessions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Subcommand as _;

    fn parse(argv: &[&str]) -> Result<clap::ArgMatches, clap::Error> {
        crate::commands::Commands::augment_subcommands(clap::Command::new("heph"))
            .try_get_matches_from(argv)
    }

    fn explanation() -> LspExplanation {
        LspExplanation {
            file: "BUILD".to_string(),
            line: 3,
            col: 7,
            site: serde_json::json!({"kind": "target_key", "call": "target"}),
            reason: serde_json::Value::Null,
            degraded: vec![serde_json::json!({"degraded": "ast_absent"})],
        }
    }

    #[test]
    fn output_flags_need_explain() {
        for flag in [&["--json"][..], &["--jq", "."], &["--fields", "site"]] {
            let argv = [&["heph", "tool", "build-lsp"][..], flag].concat();
            let err = parse(&argv).expect_err("server mode has no JSON form");
            assert_eq!(
                err.kind(),
                clap::error::ErrorKind::MissingRequiredArgument,
                "{argv:?}"
            );
        }
        parse(&[
            "heph",
            "tool",
            "build-lsp",
            "--explain",
            "BUILD:1:1",
            "--json",
        ])
        .expect("--json with --explain");
    }

    /// The keys, their order and their values are what `--explain --json`
    /// printed before the command opted in: `file`, `line` and `col` merged
    /// with the resolver's `site`, `reason` and `degraded`.
    #[test]
    fn explain_json_keeps_its_shape() {
        let e = explanation();
        let mut out = Vec::new();
        output::JsonArgs::<ExplainView<'static>>::try_parse_from(["--json"])
            .expect("--json parses")
            .printer_to(&mut out, output::Style::Compact)
            .record(&ExplainView::from(&e), &output::never_cancelled)
            .expect("print");
        assert_eq!(
            String::from_utf8(out).expect("utf-8"),
            "{\"col\":7,\"degraded\":[{\"degraded\":\"ast_absent\"}],\"file\":\"BUILD\",\
             \"line\":3,\"reason\":null,\"site\":{\"call\":\"target\",\"kind\":\"target_key\"}}\n"
        );
    }

    #[test]
    fn explain_text_names_the_site() {
        assert_eq!(
            explanation().text(),
            "BUILD:3:7\n  site: target_key\n  call: \"target\"\n  \
             reason: none (heph answers here)\n  degraded: {\"degraded\":\"ast_absent\"}"
        );
    }

    #[test]
    fn explain_text_names_the_call_argument() {
        let mut e = explanation();
        e.site = serde_json::json!({
            "kind": "address",
            "call_arg": {"callee": "heph.node.app", "index": 1, "keyword": "port"},
        });
        assert_eq!(
            e.text(),
            "BUILD:3:7\n  site: address\n  argument 1 of: heph.node.app (keyword port)\n  \
             reason: none (heph answers here)\n  degraded: {\"degraded\":\"ast_absent\"}"
        );
    }

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        output::check_keys(&ExplainView::from(&explanation()))
    }
}
