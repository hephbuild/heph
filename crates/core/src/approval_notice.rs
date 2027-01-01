//! Approval notices, read from the artifact store.
//!
//! When a target waits for approval, the engine records where the text of its
//! notice is: one [`NoticeSource`] per artifact of the input groups that the
//! notice names. If an artifact is only in the memory of the run (an uncached
//! input), the engine first moves it into heph's local cache.
//!
//! The front end reads the text from those sources once, to save it in the
//! run's session (`docs/SESSIONS.md`). A reader without that copy renders the
//! text from the same sources. Both go through a [`ReadNotice`]. The engine
//! supplies that function, because this crate cannot call the engine. It writes
//! nothing and stops at [`NOTICE_READ_CAP`] bytes. For a source that it cannot
//! read, the reader shows [`NOTICE_UNAVAILABLE`].
//!
//! **Diagnostics only.** A notice is for the person who decides an approval.
//! Nothing here reaches a cache key, a def hash, a sandbox, or a target's env,
//! argv or files.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// What a reader shows for a notice that it cannot render. Either an artifact is
/// not in the local store (its revision was removed by gc, or is only in a
/// remote cache), or a source file changed or was deleted, or the record names
/// no source.
pub const NOTICE_UNAVAILABLE: &str = "notice unavailable";

/// A reader renders at most this many bytes of a notice, so it never loads a
/// large artifact whole. A longer text ends with a line that says how long it is
/// and where to read all of it.
pub const NOTICE_READ_CAP: usize = 4 << 20;

/// One artifact of a notice: the input target it comes from, as the target that
/// needs approval declares it, and where its bytes are kept. The text of a
/// notice is the files of its sources, joined in order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticeSource {
    /// The input target. The last line of a cut text names it, as the target to
    /// inspect for the full text.
    pub addr: String,
    pub origin: NoticeOrigin,
}

/// Where a [`NoticeSource`]'s bytes are kept.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeOrigin {
    /// The entry with hashout `hashout` in revision `revision` of target `addr`
    /// in the local cache. `revision` is the hashin. For an uncached input it is
    /// a `{hashin}_{nanos}` key. No later run looks that key up, so it is never
    /// a cache hit.
    Cache {
        addr: String,
        revision: String,
        hashout: String,
    },
    /// A source file of the user, read in place and never copied into a cache.
    /// `path` is relative to the workspace root. The file is the single entry
    /// `out_path`, and it is only read while its hash is still `hashout`.
    File {
        path: String,
        out_path: String,
        x: bool,
        hashout: String,
    },
    /// The files of `source` at other paths (the artifact of a `relocate`
    /// target). `paths` has the `(source path, path)` pairs that it keeps, in
    /// source order.
    View {
        source: Box<NoticeOrigin>,
        paths: Vec<(String, String)>,
    },
}

/// Where a reader finds a notice's sources: heph's `home` (its local cache)
/// and the workspace `root` (source files read in place).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoticeRoots {
    pub home: PathBuf,
    pub root: PathBuf,
}

/// Render a notice from its sources, at most [`NOTICE_READ_CAP`] bytes. It only
/// reads: it does not build, fetch or write.
///
/// `None` when `sources` is empty or one of them cannot be read. The caller then
/// shows [`NOTICE_UNAVAILABLE`]. The function blocks, so do not call it on the
/// render task.
pub type ReadNotice = fn(roots: &NoticeRoots, sources: &[NoticeSource]) -> Option<String>;
