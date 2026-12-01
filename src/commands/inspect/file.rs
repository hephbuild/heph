use crate::tui::session::SessionSlot;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Context;
use hannotations::actions::{FileActions, Row, Skipped};
use serde::Serialize;
use std::io::Write as _;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::progress_app::run_engine_command_out;
use crate::tui::LogSink;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The file, relative to the working directory or absolute
    #[arg(value_hint = clap::ValueHint::FilePath)]
    pub path: PathBuf,
    /// Also print each candidate target that made no row, and why
    #[arg(long)]
    pub explain: bool,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
    #[command(flatten)]
    pub out: output::JsonArgs<FileView<'static>>,
}

/// `heph inspect file --json`: one object, never truncated (D23, D25).
#[derive(Debug, Serialize, output::Record)]
pub struct FileView<'a> {
    /// One element per (target, `heph.source` entry) that applies to the
    /// file, in the order an editor shows them.
    rows: &'a [Row],
    /// Each candidate that made no row, with its `reason`.
    skipped: &'a [Skipped],
}

impl<'a> FileView<'a> {
    fn new(actions: &'a FileActions) -> Self {
        Self {
            rows: &actions.rows,
            skipped: &actions.skipped,
        }
    }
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
    let cwd = crate::engine::get_cwd().context("resolving the working directory")?;
    let json = args.out.clone();
    let path = args.path;
    let explain = args.explain;
    run_engine_command_out(
        format!("File {}", path.display()),
        sink,
        session,
        &global,
        &args.out,
        args.dashboard.dashboard,
        move |engine, rs, ctx| async move {
            // No buffer: the CLI reads the file on disk, so a missing one is
            // an error naming it.
            let res = Arc::clone(&engine)
                .file_actions(rs.clone(), &cwd, &path, None)
                .await;
            let cancelled = || rs.ctoken().is_cancelled();
            crate::commands::errors::finalize(&ctx, &rs, res, None, |actions| {
                if json.enabled() {
                    return json.record(&FileView::new(&actions), &cancelled);
                }
                let shown = path.to_string_lossy();
                let mut stdout = std::io::stdout().lock();
                write!(stdout, "{}", actions.text(&shown, explain))
                    .context("printing the file's actions")?;
                Ok(())
            })
            .await
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_subset_of_fields() {
        let actions = FileActions {
            rows: Vec::new(),
            skipped: vec![Skipped::NoPackage {
                path: "a/b.go".to_string(),
            }],
        };
        output::check_keys(&FileView::new(&actions)).unwrap();
    }
}
