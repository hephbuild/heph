//! Where a plugin that does not load is broken, typed for whoever shows it in
//! place (an editor integration): the file and the range in it when the host
//! knows them ([`PluginFileError`]), and the config entry of every plugin that
//! failed ([`PluginsNotLoaded`]).
//!
//! Both ride an error as a context with no text of its own: what the error
//! says is the same with and without them.

use hcore::hmemoizer;
use std::path::PathBuf;

/// The error is in one of the plugin's own files. The host that reads the
/// file marks its error with it ([`Self::mark`]).
///
/// `file` is a path on this machine, for an editor to open and nothing else:
/// it is in no message and no hash.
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
    /// `e`, which reads as before and is found to be this one by type.
    pub fn mark(self, e: anyhow::Error) -> anyhow::Error {
        hmemoizer::nest(e.context(self))
    }

    /// Every one that `e` carries, one per plugin that failed with a place.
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
    /// Why, on its own; it names the plugin, or its manifest when that was
    /// not read.
    pub message: String,
    /// Whether the error has a place in one of the plugin's files, and so
    /// carries a [`PluginFileError`] too.
    pub in_a_file: bool,
}

/// The plugins of a config did not all load.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginsNotLoaded {
    pub entries: Vec<NotLoadedEntry>,
    /// The files and directories whose change can mend the load: what an
    /// engine that did load names as
    /// [`local_plugin_paths`](crate::lsp::LspEngine::local_plugin_paths).
    pub local_paths: Vec<PathBuf>,
}

impl PluginsNotLoaded {
    /// `e`, which reads as before and is found to be this one by type.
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

    /// A marked error reads as it did, and each plugin's place is found under
    /// the contexts and aggregates a load puts over it.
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
