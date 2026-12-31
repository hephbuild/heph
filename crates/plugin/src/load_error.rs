//! Typed places of a plugin load failure, for code that shows the error in
//! place (an editor integration). [`PluginFileError`] has the file and the range
//! in it, when the host knows them. [`PluginsNotLoaded`] has the config entry of
//! every plugin that failed.
//!
//! Both are attached to an error as a context with no text of its own: the
//! error's message is the same with and without them.

use hcore::hmemoizer;
use std::path::PathBuf;

/// The error is in one of the plugin's own files. The host that reads the
/// file marks its error with it ([`Self::mark`]).
///
/// `file` is a path on this machine, only for an editor to open: it is in no
/// message and no hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFileError {
    pub plugin: String,
    pub file: PathBuf,
    /// The first position, line and column 0-based, the column in characters.
    pub begin: (usize, usize),
    /// The position after the last one.
    pub end: (usize, usize),
    /// What is wrong there, without the place.
    pub message: String,
}

impl PluginFileError {
    /// Attaches this to `e`. The message of `e` stays the same, and
    /// [`Self::all`] finds this in it by type.
    pub fn mark(self, e: anyhow::Error) -> anyhow::Error {
        hmemoizer::nest(e.context(self))
    }

    /// Every one that `e` carries: one per plugin whose failure has a known
    /// place.
    pub fn all(e: &anyhow::Error) -> Vec<&PluginFileError> {
        let mut found = Vec::new();
        let _end = hmemoizer::walk::<std::convert::Infallible>(e, &mut |f| {
            found.extend(f.downcast_ref::<PluginFileError>());
            std::ops::ControlFlow::Continue(())
        });
        found
    }
}

impl std::fmt::Display for PluginFileError {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for PluginFileError {}

/// One `plugins:` entry whose plugin did not load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotLoadedEntry {
    /// The entry, as the config writes it.
    pub entry: hconfig::PluginIdentifier,
    /// Why it did not load, complete without other text. It names the plugin,
    /// or its manifest when the manifest was not read.
    pub message: String,
    /// Whether the error has a place in one of the plugin's files, and so
    /// carries a [`PluginFileError`] too.
    pub in_a_file: bool,
}

/// The plugins of a config did not all load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginsNotLoaded {
    pub entries: Vec<NotLoadedEntry>,
    /// The files and directories whose change can fix the load. An engine that
    /// did load reports the same as
    /// [`local_plugin_paths`](crate::lsp::LspEngine::local_plugin_paths).
    pub local_paths: Vec<PathBuf>,
}

impl PluginsNotLoaded {
    /// Attaches this to `e`. The message of `e` stays the same, and
    /// [`Self::of`] finds this in it by type.
    pub fn mark(self, e: anyhow::Error) -> anyhow::Error {
        hmemoizer::nest(e.context(self))
    }

    /// The one `e` carries, if it does.
    pub fn of(e: &anyhow::Error) -> Option<&PluginsNotLoaded> {
        hmemoizer::find::<PluginsNotLoaded>(e)
    }
}

impl std::fmt::Display for PluginsNotLoaded {
    fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for PluginsNotLoaded {}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(plugin: &str) -> PluginFileError {
        PluginFileError {
            plugin: plugin.to_owned(),
            file: PathBuf::from("/x/a.star"),
            begin: (1, 2),
            end: (1, 5),
            message: "wrong".to_owned(),
        }
    }

    /// A mark does not change the error's message, and each plugin's place is
    /// found under the contexts and aggregates that a load adds.
    #[test]
    fn marks_add_no_text_and_are_all_found() {
        let one = |p: &str| {
            at(p)
                .mark(anyhow::anyhow!("@{p}/a.star:2: wrong"))
                .context(format!("instantiating plugin {p:?}"))
        };
        assert_eq!(
            format!("{:#}", one("a")),
            "instantiating plugin \"a\": @a/a.star:2: wrong"
        );
        let both =
            PluginsNotLoaded::default().mark(anyhow::Error::new(hmemoizer::MultiError(vec![
                one("a"),
                one("b"),
            ])));
        assert!(PluginsNotLoaded::of(&both).is_some());
        assert_eq!(PluginFileError::all(&both), vec![&at("a"), &at("b")]);
    }
}
