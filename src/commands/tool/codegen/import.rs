//! `heph tool codegen import`: record the files an older heph stamped with
//! its `user.heph.codegen` xattr. Nothing else runs the import. The command
//! goes away in v1.1.0, with the xattr.

use crate::tui::session::SessionSlot;
use std::sync::Arc;
use std::time::Duration;

use super::{Report, blocking, run_cli};
use crate::commands::GlobalOptions;
use crate::engine::Engine;
use crate::engine::event::BuildEventKind;
use crate::engine::request_state::RequestState;
use crate::tui::LogSink;
use hwalk::codegen_index::import::{ImportCounts, scan};

#[derive(clap::Args, Clone, Debug, Default)]
pub struct Args {
    #[command(flatten)]
    pub out: output::JsonArgs<ImportReport>,
    #[command(flatten)]
    pub dashboard: crate::commands::progress_app::DashboardArgs,
}

/// What `import` recorded; under `--json`, the record it prints.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, output::Record)]
pub struct ImportReport {
    /// Files recorded as `imported` rows by this run.
    pub recorded: usize,
    /// Files whose xattr is empty or not a target address.
    pub skipped: usize,
    /// Files already recorded.
    pub unchanged: usize,
    /// `false` when the filesystem has no xattrs: nothing was read.
    #[serde(skip)]
    pub supported: bool,
}

impl Report for ImportReport {
    fn text(&self) -> Vec<String> {
        if !self.supported {
            return vec![
                "this filesystem has no extended attributes; nothing to import".to_string(),
            ];
        }
        vec![format!(
            "recorded {} generated file{} from the previous heph's xattrs; {} skipped, {} unchanged",
            self.recorded,
            if self.recorded == 1 { "" } else { "s" },
            self.skipped,
            self.unchanged
        )]
    }

    fn exit_code(&self) -> u8 {
        0
    }
}

/// How long the import waits on another heph's import before saying so.
const WAIT_NOTICE_AFTER: Duration = Duration::from_secs(2);

/// Import, holding the import lock throughout. The wait for that lock has no
/// timeout, and is reported after [`WAIT_NOTICE_AFTER`]. The lock is taken on
/// the async side and moved into the blocking job that scans the tree. With no
/// db, that job creates it complete. With a db, the files are merged one target
/// at a time, each under its target lock.
pub async fn import(engine: &Arc<Engine>, rs: &Arc<RequestState>) -> anyhow::Result<ImportReport> {
    engine.open_codegen_index(rs).await?;
    let acquire = engine.codegen_locks().import(rs.ctoken());
    tokio::pin!(acquire);
    let guard = tokio::select! {
        g = &mut acquire => g?,
        () = tokio::time::sleep(WAIT_NOTICE_AFTER) => {
            tracing::warn!("waiting for another heph to import the codegen index");
            acquire.await?
        }
    };

    let index = Arc::clone(engine.codegen_index());
    let (dirs, globs) = (engine.skip_dirs(), engine.skip_globs());
    let probe = Arc::clone(engine.xattr_probe());
    let (guard, found, created) = blocking({
        let index = Arc::clone(&index);
        move || {
            let ignore = hwalk::Ignore::new(&dirs, &globs)?;
            let snap = index.snapshot()?;
            let found = scan(
                index.root(),
                &ignore,
                index.fs().as_ref(),
                probe.as_ref(),
                snap.section(),
            )?;
            let created = index.import_create(&guard, &found)?;
            Ok((guard, found, created))
        }
    })
    .await?;

    let (skipped, supported) = (found.skipped.len(), found.supported);
    let counts = match created {
        Some(c) => c,
        None => {
            let mut total = ImportCounts::default();
            for (addr, files) in found.by_addr {
                let lock = engine.codegen_locks().target(&addr, rs.ctoken()).await?;
                let index = Arc::clone(&index);
                total.add(blocking(move || index.import_merge(&lock, &files)).await?);
            }
            total
        }
    };
    drop(guard);
    finish(rs, counts, skipped, supported)
}

fn finish(
    rs: &Arc<RequestState>,
    counts: ImportCounts,
    skipped: usize,
    supported: bool,
) -> anyhow::Result<ImportReport> {
    if skipped > 0 {
        tracing::warn!(
            skipped,
            "{skipped} file{} carry an unreadable codegen xattr (empty, not UTF-8, or not a target); not recorded",
            if skipped == 1 { "" } else { "s" }
        );
    }
    rs.emit(BuildEventKind::CodegenImported {
        files: counts.recorded,
        skipped,
    });
    Ok(ImportReport {
        recorded: counts.recorded,
        skipped,
        unchanged: counts.unchanged,
        supported,
    })
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    run_cli(
        "Importing codegen xattrs",
        &args.out,
        args.dashboard.dashboard,
        sink,
        session,
        global,
        |engine, rs| async move { import(&engine, &rs).await },
    )
}
