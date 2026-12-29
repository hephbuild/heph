//! `heph tool plugin add <manifest-url>`: fetches a published manifest (and
//! no asset), checks it against this heph, says what installing it means,
//! and pins it in `.hephconfig` with its checksum.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::config_yaml::{self, ConfigYaml, Options, PluginIdentifier, PluginSpec};
use crate::engine::plugin_manifest::{ManifestBase, skipped_entry_text};
use crate::engine::{Engine, plugin_remote};
use crate::tui::LogSink;
use crate::tui::session::SessionSlot;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The published manifest's url, `<plugin>-plugin.json`
    #[arg(value_name = "MANIFEST_URL")]
    pub url: String,
}

/// What `add` pinned.
#[derive(Debug)]
pub struct Added {
    pub name: String,
    pub version: String,
    /// Each host the plugin's entries run on, sorted by name, with the
    /// `entries` kinds it runs.
    pub hosts: Vec<(String, Vec<&'static str>)>,
    /// The `entries` keys this heph does not know and skips, sorted.
    pub skipped_entries: Vec<String>,
    /// The url as messages show it: no userinfo, no query.
    pub url: String,
    /// `sha256:<hex>` of the manifest's bytes.
    pub checksum: String,
    /// The config file the entry went into.
    pub config: PathBuf,
}

/// Installing a plugin trusts its author with code execution (I12).
pub const TRUST: &str = "installing a plugin trusts its author with code execution: \
                         the targets it declares run commands on this machine";

/// Fetches the manifest at `url`, checks it against `engine` (the
/// workspace's, with its plugins loaded), and appends a `url:` entry with
/// the manifest's checksum to the config file at `root`. Fetches no asset;
/// writes nothing unless every check passes.
pub async fn add(engine: &Engine, root: &Path, url: &str) -> anyhow::Result<Added> {
    let fetched = plugin_remote::fetch_manifest(url).await?;
    let m = &fetched.manifest;
    if engine.plugins().iter().any(|p| p.name == m.name) {
        anyhow::bail!(
            "plugin {} is already installed in this workspace; to pin another version, \
             remove its entry from `plugins:` first",
            m.name
        );
    }
    plugin_remote::check_installable(engine, m, &ManifestBase::Url(url.to_owned()))
        .with_context(|| format!("checking plugin {} {}", m.name, m.version))?;
    let config = root.join(config_yaml::config_file_name_at(root));
    pin(&config, url, &fetched.checksum)?;
    Ok(Added {
        name: m.name.clone(),
        version: m.version.clone(),
        hosts: m
            .hosts()
            .iter()
            .map(|h| {
                let mut kinds: Vec<&'static str> = h.entries.iter().map(|e| e.kind.key()).collect();
                kinds.sort_unstable();
                kinds.dedup();
                (h.host.name.clone(), kinds)
            })
            .collect(),
        skipped_entries: m.skipped_entries.clone(),
        url: hcore::redact::redact_url(url).into_owned(),
        checksum: fetched.checksum,
        config,
    })
}

/// The text `add` prints: the plugin, the hosts it runs on, the kinds this
/// heph skips, the trust statement, and the entry written.
pub fn render_text(a: &Added) -> Vec<String> {
    let mut lines = vec![format!("plugin {} {}", a.name, a.version)];
    for (host, kinds) in &a.hosts {
        lines.push(format!("  runs on  {host}  {}", kinds.join(", ")));
    }
    for key in &a.skipped_entries {
        lines.push(format!("  skipped  {}", skipped_entry_text(key)));
    }
    lines.push(TRUST.to_owned());
    lines.push(format!(
        "added to {}: url {}, checksum {}",
        a.config.display(),
        a.url,
        a.checksum
    ));
    lines
}

/// Appends the entry for `url` to `config`'s `plugins:` list, keeping the
/// rest of the file as written. The new text is parsed back: unless its
/// plugins are the old ones plus exactly this entry, nothing is written and
/// the error holds the entry to paste.
fn pin(config: &Path, url: &str, checksum: &str) -> anyhow::Result<()> {
    let shown = config.display();
    let text = match std::fs::read_to_string(config) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {shown}")),
    };
    let snippet = || {
        format!(
            "add this entry to `plugins:` in {shown} yourself:\n{}",
            entry_to_paste(url, checksum)
        )
    };
    let before = parse(&text).with_context(|| format!("parsing {shown}"))?;
    let Some(new_text) = insert_pin(&text, url, checksum) else {
        anyhow::bail!("cannot edit the `plugins:` value in {shown}; {}", snippet());
    };
    let mut want = before.plugins;
    want.push(PluginSpec {
        identifier: PluginIdentifier::Url(url.to_owned()),
        options: Options::new(),
        checksum: Some(checksum.to_owned()),
        remote_cache_writes: false,
    });
    match parse(&new_text) {
        Ok(after) if after.plugins == want => {}
        _ => anyhow::bail!("could not add the entry to {shown} safely; {}", snippet()),
    }
    std::fs::write(config, new_text).with_context(|| format!("writing {shown}"))
}

fn parse(text: &str) -> anyhow::Result<ConfigYaml> {
    if text.trim().is_empty() {
        return Ok(ConfigYaml::default());
    }
    Ok(serde_yaml::from_str(text)?)
}

/// The entry as a message shows it, to be pasted. A url with userinfo or a
/// query, which may be secret, is left for the reader to fill in.
fn entry_to_paste(url: &str, checksum: &str) -> String {
    let shown = hcore::redact::redact_url(url);
    if shown == url {
        return entry_lines(url, checksum, "  ").join("\n");
    }
    format!("  - url: <the url you gave> # of {shown}\n    checksum: {checksum}")
}

/// The entry's lines, each item line under `indent`.
fn entry_lines(url: &str, checksum: &str, indent: &str) -> [String; 2] {
    let plain = url
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || ":/._~%?&=+@,-".contains(c));
    let url = if plain {
        url.to_owned()
    } else {
        serde_json::Value::String(url.to_owned()).to_string()
    };
    [
        format!("{indent}- url: {url}"),
        format!("{indent}  checksum: {checksum}"),
    ]
}

/// `text` with the entry appended at the end of its top-level `plugins:`
/// block (with that block's item indent), or a new block at the end of the
/// file when there is none. `None` when `plugins:` holds a flow value
/// (`plugins: []`) this edit cannot extend.
fn insert_pin(text: &str, url: &str, checksum: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let header = lines.iter().position(|l| {
        l.strip_prefix("plugins:")
            .is_some_and(|rest| rest.trim().is_empty() || rest.trim_start().starts_with('#'))
    });
    let Some(header) = header else {
        if lines.iter().any(|l| l.starts_with("plugins:")) {
            return None;
        }
        let mut out = text.to_owned();
        if !out.is_empty() && !out.ends_with('\n') {
            out.push('\n');
        }
        out.push_str("plugins:\n");
        for l in entry_lines(url, checksum, "  ") {
            out.push_str(&l);
            out.push('\n');
        }
        return Some(out);
    };
    // The block: every following line that is blank, indented, a comment or
    // a `-` item; it ends after its last item or indented line.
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
    let entry = entry_lines(url, checksum, indent.unwrap_or("  "));
    let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 2);
    out.extend(lines.iter().take(last + 1));
    out.extend(entry.iter().map(String::as_str));
    out.extend(lines.iter().skip(last + 1));
    let mut joined = out.join("\n");
    joined.push('\n');
    Some(joined)
}

pub fn execute(
    args: &Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), session, global.clone()))?
}

async fn execute_async(
    args: Args,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let (root, _) = bootstrap::workspace_plugins()?;
    // Reads and writes no remote cache, and may be adding the very plugin
    // that serves a configured cache's scheme: a missing backend must not
    // stop it (D23).
    let (engine, _shutdown) = bootstrap::new_lenient_engine(&global, session)?;
    let added = add(&engine, &root, &args.url).await?;
    let mut out = std::io::stdout().lock();
    for line in render_text(&added) {
        writeln!(out, "{line}").context("writing what add pinned")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "https://h/node-plugin.json";
    const SUM: &str = "sha256:ab";

    #[test]
    fn appends_to_a_block_at_the_end() {
        let text = "telemetry:\n  enabled: false\nplugins:\n  - builtin: buildfile\n";
        assert_eq!(
            insert_pin(text, URL, SUM).as_deref(),
            Some(
                "telemetry:\n  enabled: false\nplugins:\n  - builtin: buildfile\n  \
                 - url: https://h/node-plugin.json\n    checksum: sha256:ab\n"
            )
        );
    }

    #[test]
    fn appends_to_a_block_in_the_middle() {
        let text = "plugins: # mine\n  - builtin: buildfile\n    options: {}\n\n# next\n\
                    telemetry:\n  enabled: false\n";
        assert_eq!(
            insert_pin(text, URL, SUM).as_deref(),
            Some(
                "plugins: # mine\n  - builtin: buildfile\n    options: {}\n  \
                 - url: https://h/node-plugin.json\n    checksum: sha256:ab\n\n# next\n\
                 telemetry:\n  enabled: false\n"
            )
        );
    }

    #[test]
    fn keeps_items_at_column_zero() {
        let text = "plugins:\n- builtin: buildfile\nhomeDir: .h";
        assert_eq!(
            insert_pin(text, URL, SUM).as_deref(),
            Some(
                "plugins:\n- builtin: buildfile\n- url: https://h/node-plugin.json\n  \
                 checksum: sha256:ab\nhomeDir: .h\n"
            )
        );
    }

    #[test]
    fn adds_a_block() {
        assert_eq!(
            insert_pin("homeDir: .h", URL, SUM).as_deref(),
            Some(
                "homeDir: .h\nplugins:\n  - url: https://h/node-plugin.json\n    checksum: sha256:ab\n"
            )
        );
        assert_eq!(
            insert_pin("plugins:\nhomeDir: .h\n", URL, SUM).as_deref(),
            Some(
                "plugins:\n  - url: https://h/node-plugin.json\n    checksum: sha256:ab\nhomeDir: .h\n"
            )
        );
    }

    #[test]
    fn quotes_an_unusual_url() {
        let [line, _] = entry_lines("https://h/a b#c", SUM, "  ");
        assert_eq!(line, r#"  - url: "https://h/a b#c""#);
    }

    #[test]
    fn refuses_a_flow_value_with_the_entry_to_paste() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join(".hephconfig");
        let text = "plugins: []\n";
        std::fs::write(&config, text).expect("write");
        let err = pin(&config, URL, SUM).expect_err("refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("  - url: https://h/node-plugin.json\n    checksum: sha256:ab"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&config).expect("read"), text);
    }

    /// It has a password and a token.
    const SECRET_URL: &str = "https://me:hunter2@h/node-plugin.json?token=s3cret";

    fn asks_for_the_url(msg: &str) {
        let entry = "  - url: <the url you gave> # of https://h/node-plugin.json\n    \
                     checksum: sha256:ab";
        assert!(msg.contains(entry), "{msg}");
        for secret in ["me:", "hunter2", "token", "s3cret"] {
            assert!(!msg.contains(secret), "{secret}: {msg}");
        }
    }

    #[test]
    fn an_entry_to_paste_has_no_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join(".hephconfig");
        std::fs::write(&config, "plugins: []\n").expect("write");
        let err = pin(&config, SECRET_URL, SUM).expect_err("refused");
        asks_for_the_url(&format!("{err:#}"));
    }

    #[test]
    fn pins_into_a_file_that_parses_back() {
        let dir = tempfile::tempdir().expect("tempdir");
        let config = dir.path().join(".hephconfig");
        std::fs::write(&config, "plugins:\n  - builtin: buildfile\n").expect("write");
        let url = "https://h/x y.json";
        pin(&config, url, SUM).expect("pins");
        let after = parse(&std::fs::read_to_string(&config).expect("read")).expect("parses");
        assert_eq!(
            after.plugins.last().map(|p| (&p.identifier, &p.checksum)),
            Some((
                &PluginIdentifier::Url(url.to_owned()),
                &Some(SUM.to_owned())
            ))
        );
    }
}
