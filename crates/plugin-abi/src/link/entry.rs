//! Which entry of a library the loader uses.
//!
//! The C layer is frozen. If it proves wrong, a second one is added beside it,
//! as an entry `heph_plugin_connect_2` with its own types and rules. heph then
//! supports both, forever.

/// An entry this heph knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Known {
    pub symbol: &'static str,
    /// The C layer behind it.
    pub layer: u32,
}

/// Every entry this heph knows, newest first.
pub const KNOWN: &[Known] = &[Known {
    symbol: "heph_plugin_connect",
    layer: 1,
}];

/// The library has no entry this heph can use. The loader writes the error
/// message, because only the loader can look at what else the library is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoEntry {
    /// It has only a later one.
    TooNew {
        /// The C layer it was made for.
        layer: u32,
    },
    /// It has none at all.
    NotFound,
}

/// The newest entry of `known` (which is newest first) that `find` finds in the
/// library.
pub fn pick<T>(
    known: &[Known],
    mut find: impl FnMut(&str) -> Option<T>,
) -> Result<(Known, T), NoEntry> {
    for entry in known {
        if let Some(found) = find(entry.symbol) {
            return Ok((*entry, found));
        }
    }
    // The names later entries will have.
    match (2..=9).find(|n| find(&format!("heph_plugin_connect_{n}")).is_some()) {
        Some(layer) => Err(NoEntry::TooNew { layer }),
        None => Err(NoEntry::NotFound),
    }
}
