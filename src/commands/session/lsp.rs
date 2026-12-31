//! The BUILD-file LSP's view of the sessions (`LspSessions`): what
//! `heph tool build-lsp` injects, over the same [`SessionSource`] and row
//! builder `heph session list` uses. It only reads: a stat of each session's
//! files, a probe of a lock the poller asks about, then `list` and `snapshot`
//! through the source. It never reads the event log and never writes
//! `inflight.request`.

use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::Context as _;

use super::{ViewOpts, Workspace, command_line, escape, list};
use crate::pluginbuildfile::{
    LspSession, LspSessionCounts, LspSessionStat, LspSessions, LspWorkspaceRoot, SessionFileStamp,
};
use crate::tui::session::format::files;
use crate::tui::session::{FileSource, SessionEntry, SessionId, SessionSource};

/// The widest progress title.
const TITLE_WIDTH: usize = 80;

/// The sessions under one directory, read for the editor.
#[derive(Debug)]
pub(crate) struct SessionsForLsp {
    source: FileSource,
    runtime: tokio::runtime::Handle,
    /// `ViewOpts::stall` for the rows' `state`.
    stall: Duration,
    /// Unix milliseconds now, for the rows' `state` and `now`.
    now_ms: fn() -> u64,
}

impl SessionsForLsp {
    pub(crate) fn new(root: &Path, runtime: tokio::runtime::Handle, stall: Duration) -> Self {
        Self::with_clock(root, runtime, stall, hcore::events::now_unix_ms)
    }

    pub(crate) fn with_clock(
        root: &Path,
        runtime: tokio::runtime::Handle,
        stall: Duration,
        now_ms: fn() -> u64,
    ) -> Self {
        Self {
            source: FileSource::new(root),
            runtime,
            stall,
            now_ms,
        }
    }

    fn opts(&self) -> ViewOpts {
        ViewOpts {
            now_ms: (self.now_ms)(),
            stall: self.stall,
            version: hcore::version::current(),
        }
    }
}

impl LspSessions for SessionsForLsp {
    fn list(&self, workspace: &LspWorkspaceRoot) -> anyhow::Result<Vec<serde_json::Value>> {
        let sources: [&dyn SessionSource; 1] = [&self.source];
        let rows = self.runtime.block_on(list::rows(
            &sources,
            self.opts(),
            Workspace::Editor(workspace),
        ))?;
        rows.iter()
            .map(|r| serde_json::to_value(r).context("encoding a session row"))
            .collect()
    }

    fn stat(&self) -> anyhow::Result<Vec<LspSessionStat>> {
        let root = self.source.root();
        let entries = match std::fs::read_dir(root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
        };
        let mut out = Vec::new();
        for entry in entries.filter_map(Result::ok) {
            // Not an id (a `.removing-…` tomb, anything else): not a session.
            let Some(id) = entry
                .file_name()
                .to_str()
                .filter(|s| SessionId::parse(s).is_ok())
                .map(str::to_owned)
            else {
                continue;
            };
            let dir = entry.path();
            out.push(LspSessionStat {
                id,
                meta: stamp(&dir.join(files::META)),
                status: stamp(&dir.join(files::STATUS)),
            });
        }
        Ok(out)
    }

    /// Uses the same probe as every viewer in this crate (docs/SESSIONS.md).
    /// A probe that fails reads as not held. The read it gates finds the
    /// session not live either way, and a later probe that succeeds reads it
    /// again.
    fn lock_held(&self, id: &str) -> bool {
        // An id the stat listed; anything else names no session directory.
        if SessionId::parse(id).is_err() {
            return false;
        }
        let path = self.source.root().join(id).join(files::LOCK);
        crate::hlock::FLock::is_path_held(&path).unwrap_or_else(|e| {
            tracing::debug!(error = %format!("{e:#}"), "probing a session's lock for the editor");
            false
        })
    }

    fn snapshot(&self, id: &str) -> anyhow::Result<Option<LspSession>> {
        let id = SessionId::parse(id).with_context(|| format!("session id {id}"))?;
        let entry = self.runtime.block_on(self.source.snapshot(id))?;
        Ok(entry.map(|e| view(&e)))
    }
}

/// A missing (or unstatable) file: `None`, which differs from any stamp.
fn stamp(path: &Path) -> Option<SessionFileStamp> {
    let md = std::fs::metadata(path).ok()?;
    Some(SessionFileStamp {
        modified: md.modified().ok(),
        len: md.len(),
    })
}

/// One session as the editor shows it. It is live only while the owner holds
/// the lock, has not written its end, and its `status.json` (when there is
/// one) can be read. So a crashed session or a torn snapshot ends its progress.
fn view(e: &SessionEntry) -> LspSession {
    let status = e.status.as_ref();
    let live = e.live && !e.status_unreadable && status.is_none_or(|s| s.end.is_none());
    let meta = e.known_meta();
    LspSession {
        id: e.id.encode(),
        workspace_root: meta.and_then(|m| m.workspace_root.clone()),
        live,
        title: meta.map_or_else(String::new, |m| command_line(&m.argv, TITLE_WIDTH)),
        counts: status.map(|s| {
            let c = &s.counts;
            LspSessionCounts {
                done: if c.matched.is_some() {
                    c.matched_done
                } else {
                    c.finished
                },
                total: c.matched,
                total_complete: c.matched_complete,
            }
        }),
        now: status
            .and_then(|s| s.running.first())
            .map(|r| escape(&r.addr).into_owned()),
    }
}
