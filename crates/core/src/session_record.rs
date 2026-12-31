//! Session records that the engine produces. They are in this crate so that the
//! engine can use them without a dependency on the TUI crate, which records
//! sessions.
//!
//! [`RunLogRecord`] says where a running target's live log is. The engine
//! announces it through a [`RunLogAnnouncer`] when the run's first byte
//! creates the file. The session recorder writes it to `events.ndjson` as a
//! session record. It is not a build event, so no plugin hook gets it.
//!
//! **Diagnostics only.** A record names a file under the workspace's home.
//! Nothing about it reaches a cache key, a def hash, a sandbox, or a target's
//! env, argv or files. It has no session ID.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// The directory under the heph home that holds every engine's live run logs
/// (`<home>/runs/<engine-id>/<n>.log`).
pub const RUNS_DIR: &str = "runs";

/// The live log of a run was created: `addr` is running at `hashin`, and its
/// output is appended to `file`.
///
/// `file` is relative to the heph home that the session's `meta.json` names
/// (`runs/<engine-id>/<n>.log`), never absolute. A reader must get it through
/// [`relative_file`](Self::relative_file), which checks it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunLogRecord {
    #[serde(default)]
    pub addr: String,
    /// The run's input hash. When the run ends, the `Log` of the cache entry or
    /// the failure slot replaces the live file, and a reader finds it by this
    /// hash.
    #[serde(default)]
    pub hashin: String,
    #[serde(default)]
    pub file: String,
}

impl RunLogRecord {
    /// `file` as a path relative to the home, when it has the only shape that
    /// the engine writes: `runs/<dir>/<name>`, three plain components. Anything
    /// else (absolute, `..`, `.`, an empty or extra component, a NUL) is
    /// `None`, and a reader treats the record as absent.
    ///
    /// This checks only the text. A reader must also refuse a symlink at
    /// `runs/`, `runs/<dir>/` or the file itself.
    pub fn relative_file(&self) -> Option<&Path> {
        let mut parts = self.file.split('/');
        let plain = |p: &str| !p.is_empty() && p != "." && p != ".." && !p.contains('\0');
        let ok = parts.next() == Some(RUNS_DIR)
            && parts.next().is_some_and(plain)
            && parts.next().is_some_and(plain)
            && parts.next().is_none();
        ok.then(|| Path::new(&self.file))
    }
}

/// Where the engine announces each run log it creates. The session slot
/// implements it. An engine without one announces nothing.
///
/// The code that writes the log calls it once per run that writes anything,
/// while it holds the lock of the live log. So an implementation must not
/// block, must not fail the run, and must not call the engine. It may do one
/// channel send and no more.
pub trait RunLogAnnouncer: Send + Sync + std::fmt::Debug {
    fn run_log_created(&self, record: RunLogRecord);
}

/// The answer of a [`LiveRunLogLocator`]: what the live sessions of this
/// workspace say about the newest run log of an address.
#[derive(Debug)]
pub enum LocatedRunLog {
    /// The run is not finished. `file` is its live log, already open. It is a
    /// regular file and was not opened through a symlink. Read it to EOF, and
    /// continue to follow it until the run ends.
    Live {
        record: RunLogRecord,
        /// When the record was written, in milliseconds since the epoch.
        at_unix_ms: u64,
        /// The session that recorded it, for a human to read.
        session: String,
        file: std::fs::File,
    },
    /// The run ended: its end was recorded, or its live file is gone. Use
    /// `record.hashin` to find what replaced the file.
    Ended {
        record: RunLogRecord,
        at_unix_ms: u64,
        session: String,
    },
    /// The addr is running in `session`, which records run logs, but it has
    /// written nothing yet, so there is no live file and no record. When it
    /// writes its first byte, the answer becomes [`Self::Live`].
    Started {
        /// When its `ExecuteStart` was recorded, in milliseconds since the
        /// epoch.
        at_unix_ms: u64,
        session: String,
    },
    /// `session`, a live session of this workspace, is running the addr
    /// (started at `at_unix_ms`), and no byte of its log has arrived. The
    /// driver does not stream its log, but returns it when the run ends. The UI
    /// says "this target's driver does not stream its log".
    ///
    /// Such a run also matches [`Self::Started`], but this answer takes
    /// priority. "No output yet" would be wrong, because the output comes only
    /// at the end.
    NotStreamed { session: String, at_unix_ms: u64 },
}

impl LocatedRunLog {
    /// The record found; `None` for [`Self::Started`] and
    /// [`Self::NotStreamed`].
    pub fn record(&self) -> Option<&RunLogRecord> {
        match self {
            Self::Live { record, .. } | Self::Ended { record, .. } => Some(record),
            Self::Started { .. } | Self::NotStreamed { .. } => None,
        }
    }
}

/// Finds a running target's live log through the sessions that recorded it,
/// in this process or in another heph on the same workspace. The session reader
/// implements it. The engine's log API takes one, so that the engine does not
/// depend on the crate that records sessions.
///
/// It blocks, because an implementation reads session files. The implementation
/// must use only live sessions of `home`, and only a `file` under
/// `<home>/runs/`. So `None` means that there is no trusted record of `addr`.
pub trait LiveRunLogLocator: Send + Sync + std::fmt::Debug {
    fn locate(&self, home: &Path, addr: &str) -> anyhow::Result<Option<LocatedRunLog>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_file_accepts_only_runs_dir_name() {
        let rec = |file: &str| RunLogRecord {
            file: file.to_owned(),
            ..RunLogRecord::default()
        };
        assert_eq!(
            rec("runs/02kf5/17.log").relative_file(),
            Some(Path::new("runs/02kf5/17.log"))
        );
        for bad in [
            "",
            "runs",
            "runs/x",
            "/runs/x/1.log",
            "/etc/passwd",
            "runs/../1.log",
            "runs/x/..",
            "runs/../../etc/passwd",
            "runs/./1.log",
            "runs/x/./1.log",
            "runs//1.log",
            "runs/x/1.log/",
            "runs/x/y/1.log",
            "cache/x/1.log",
            "runs/x/1\0.log",
        ] {
            assert_eq!(rec(bad).relative_file(), None, "{bad:?}");
        }
    }
}
