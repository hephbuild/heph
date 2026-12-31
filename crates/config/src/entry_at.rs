//! Where the `plugins:` entries are in a config file's text. Adding an entry to
//! a file, or showing an error in it, needs the line, and the YAML parser keeps
//! no position.

use crate::{PluginIdentifier, PluginSpec};

/// A file's top-level `plugins:` block, by 0-based line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginsBlock<'t> {
    /// The line of `plugins:`.
    pub header: usize,
    /// The block's last item or indented line; `header` when it has none.
    pub last: usize,
    /// The indent of the block's items, once it has one.
    pub indent: Option<&'t str>,
}

/// The `plugins:` block of a file's `lines`; `None` when there is none, or
/// when it holds a flow value (`plugins: []`).
pub fn plugins_block<'t>(lines: &[&'t str]) -> Option<PluginsBlock<'t>> {
    let header = lines.iter().position(|l| {
        l.strip_prefix("plugins:")
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    })?;
    // The block goes on over every line that is blank, indented, a comment or a
    // `-` item. It ends after its last item or indented line.
    let mut last = header;
    let mut indent: Option<&str> = None;
    for (i, l) in lines.iter().enumerate().skip(header + 1) {
        let content = l.trim_start();
        let is_item = content.starts_with('-');
        let indented = l.starts_with([' ', '\t']);
        if content.is_empty() || content.starts_with('#') && !indented {
            continue;
        }
        if !(indented || is_item) {
            break;
        }
        if is_item && indent.is_none() {
            indent = l.get(..l.len() - content.len());
        }
        last = i;
    }
    Some(PluginsBlock {
        header,
        last,
        indent,
    })
}

/// A piece of one line. The line and the columns are 0-based, the columns count
/// characters, and the end is one past the last character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinePart {
    pub line: usize,
    pub begin: usize,
    pub end: usize,
}

/// Where `text`'s `plugins:` list names `entry`: the `path:`, `url:` or
/// `builtin:` of the first item that matches. Each item is parsed as the config
/// parses it, so quotes and comments make no difference. `None` when no block
/// item matches.
pub fn plugin_entry_at(text: &str, entry: &PluginIdentifier) -> Option<LinePart> {
    let lines: Vec<&str> = text.lines().collect();
    let block = plugins_block(&lines)?;
    let indent = block.indent?;
    let is_item = |l: &str| l.strip_prefix(indent).is_some_and(|c| c.starts_with('-'));
    let items: Vec<usize> = (block.header + 1..=block.last)
        .filter(|i| lines.get(*i).is_some_and(|l| is_item(l)))
        .collect();
    let key = match entry {
        PluginIdentifier::Builtin(_) => "builtin:",
        PluginIdentifier::Path(_) => "path:",
        PluginIdentifier::Url(_) => "url:",
    };
    for (n, start) in items.iter().enumerate() {
        let end = items.get(n + 1).copied().unwrap_or(block.last + 1);
        let item = lines.get(*start..end)?;
        // An item that the config refuses is not an entry.
        let Ok(specs) = serde_yaml::from_str::<Vec<PluginSpec>>(&item.join("\n")) else {
            continue;
        };
        if !specs.iter().any(|s| s.identifier == *entry) {
            continue;
        }
        let own = |l: &str| l.trim_start_matches([' ', '\t', '-']).starts_with(key);
        let at = item.iter().position(|l| own(l)).unwrap_or(0);
        let line = item.get(at)?;
        let trimmed = line.trim_start_matches([' ', '\t', '-']);
        let begin = line.chars().count() - trimmed.chars().count();
        return Some(LinePart {
            line: start + at,
            begin,
            end: line.trim_end().chars().count(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONFIG: &str = "version: v1\nplugins:\n  # path: ./commented.json\n  - builtin: buildfile\n    options:\n      path: ./a.json\n\n  - options: {}\n    path: \"./a.json\"  # ours\n  - url: https://h/n.json\n    checksum: sha256:aa\n  - path: ./é.json\ncaches: {}\n";

    fn part(entry: &PluginIdentifier) -> Option<(usize, String)> {
        let at = plugin_entry_at(CONFIG, entry)?;
        let line: Vec<char> = CONFIG.lines().nth(at.line)?.chars().collect();
        Some((at.line, line.get(at.begin..at.end)?.iter().collect()))
    }

    /// Each entry is found at its own key, quoted or not, whatever key comes
    /// first. A comment or another entry's options never match.
    #[test]
    fn entries_are_found_at_their_key() {
        let path = |p: &str| part(&PluginIdentifier::Path(p.to_owned()));
        assert_eq!(
            path("./a.json"),
            Some((8, "path: \"./a.json\"  # ours".to_owned()))
        );
        assert_eq!(path("./é.json"), Some((11, "path: ./é.json".to_owned())));
        assert_eq!(path("./commented.json"), None);
        assert_eq!(path("./a"), None);
        assert_eq!(
            part(&PluginIdentifier::Url("https://h/n.json".to_owned())),
            Some((9, "url: https://h/n.json".to_owned()))
        );
        assert_eq!(
            part(&PluginIdentifier::Builtin("buildfile".to_owned())),
            Some((3, "builtin: buildfile".to_owned()))
        );
        for text in ["", "plugins: []\n", "plugins: [{path: x}]\n", "plugins:\n"] {
            assert_eq!(
                plugin_entry_at(text, &PluginIdentifier::Path("x".to_owned())),
                None,
                "{text:?}"
            );
        }
    }
}
