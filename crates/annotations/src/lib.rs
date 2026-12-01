//! Target annotations: the `heph.source` schema and everything the file
//! resolver does with an entry once it has one.
//!
//! One crate for both sides of the check, because plugin-go's entries never
//! pass through BUILD evaluation: BUILD evaluation checks `target()`'s and a
//! plugin function's annotations with [`check_annotations`] in
//! [`Mode::Eval`] (an unknown `heph.*` key or field warns), and `heph
//! validate`, the LSP and the resolver re-check with [`Mode::Strict`] (it is
//! refused). Every other key is opaque: never read here.
//!
//! - [`schema`]: [`SourceEntry`], parsed and checked from an annotation value.
//! - [`template`]: the `{placeholder}` strings in `args`, `symbols.args`,
//!   `env` and `debug.path_map`, and their substitution.
//! - [`scan`]: line splitting (BOM, `\r\n`, lone `\r`), the symbol scan, the
//!   bounded compiled-regex cache and the capped read of a file on disk.
//! - [`command`]: a row's `command` argv, `port_slots` and `command_text`.
//! - [`actions`]: one file's rows and skipped candidates, from its package's
//!   entries, and their text output.
//!
//! Nothing here reaches a hash: annotations are carried beside the spec
//! (`EngineTargetSpec.annotations`), never in it.

pub mod actions;
pub mod command;
pub mod scan;
pub mod schema;
pub mod template;

pub use command::{Command, shell_quote};
pub use scan::{
    FileText, MAX_LINE_BYTES, MAX_SCAN_FILE_BYTES, MAX_SYMBOLS, Scan, Symbol, compile_pattern,
    lines, read_file_capped, scan,
};
pub use schema::{
    Action, Debug, Mode, PathMap, Protocol, Scope, SourceEntry, Symbols, Transport, Warning,
    check_annotations, parse_source, parse_source_entries,
};
pub use template::{
    FILE_SYMBOLS_RE_CAP, FileSymbolsRe, Placeholder, Rendered, Template, Vars, escape_symbol_re,
    file_symbols_re,
};

/// The annotation key heph defines: which files a target acts on, and how.
pub const SOURCE_KEY: &str = "heph.source";

/// Keys in this namespace are heph's: checked, never opaque.
pub const HEPH_PREFIX: &str = "heph.";
