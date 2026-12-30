//! `heph tool plugin add <manifest-url>`: fetches a published manifest (and
//! no asset), checks it against this heph, says what installing it means,
//! and pins it in `.hephconfig` with its checksum, in the place of a release
//! of the same plugin that this heph refuses, or of one with no checksum.

use std::collections::BTreeSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::Context as _;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::commands::tool::replace_file;
use crate::engine::config_yaml::{self, ConfigYaml, Options, PluginIdentifier, PluginSpec};
use crate::engine::plugin_host::{ComponentKind, MissingHost, provider_of};
use crate::engine::plugin_manifest::{Manifest, ManifestBase, skipped_entry_text};
use crate::engine::{Engine, MissingBackend, RefusedPlugin, plugin_pack, plugin_remote};
use crate::tui::LogSink;
use crate::tui::session::SessionSlot;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// The published manifest's url, `plugin-<plugin>.json`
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
    /// What it says it is, on one line.
    pub description: Option<String>,
    /// The plugins whose hosts run it, and those that these run on, each as
    /// `<name> <version> (<manifest>)`. They see all that it gets.
    pub run_by: Vec<String>,
    /// The `entries` keys this heph does not know and skips, sorted.
    pub skipped_entries: Vec<String>,
    /// The url as messages show it: no userinfo, no query.
    pub url: String,
    /// `sha256:<hex>` of the manifest's bytes.
    pub checksum: String,
    /// The config files the entry went into: one, or each that had the entry
    /// it replaced.
    pub configs: Vec<PathBuf>,
    /// Whether it took the place of the plugin's entry: a refused one, or one
    /// with no checksum.
    pub replaced: bool,
    /// The profiles not in use here whose files still have what it replaced.
    pub left: Vec<String>,
    /// The other plugins' entries that still have no checksum, in the order of
    /// the files.
    pub without_checksum: Vec<WithoutChecksum>,
}

/// A `url:` entry with no checksum.
#[derive(Debug, PartialEq, Eq)]
pub struct WithoutChecksum {
    /// As messages show it: no userinfo, no query.
    pub url: String,
    /// The profile whose file has it; `None` if that file is in use here.
    pub profile: Option<String>,
}

/// Installing a plugin trusts its author with code execution (I12).
pub const TRUST: &str = "installing a plugin trusts its author with code execution: \
                         the targets it declares run commands on this machine";

/// Fetches the manifest at `url`, checks it against `engine` (the
/// workspace's, with its plugins loaded), and appends a `url:` entry with
/// the manifest's checksum to the config file at `root`. Where `engine` left
/// out a refused plugin of that name, or one whose entry has no checksum, the
/// `url:` entry it has is replaced instead, in every config file in use.
/// Fetches no asset; writes nothing unless every check passes.
pub async fn add(engine: &Engine, root: &Path, url: &str) -> anyhow::Result<Added> {
    if !["https://", "http://"].iter().any(|s| url.starts_with(s)) {
        anyhow::bail!(no_url(root, url));
    }
    let fetched = plugin_remote::fetch_manifest(url).await?;
    let m = &fetched.manifest;
    let profiles = config_yaml::profiles_from_env();
    let mut old: Vec<String> = refused_urls(engine, &m.name)?;
    old.extend(urls_without_checksum(root, &profiles, url, &m.name).await);
    let old: Vec<&str> = old.iter().map(String::as_str).collect();
    // The old entry can be left in a profile's file alone, beside this very
    // release: it is replaced, and the two are one entry again.
    let is_other_half =
        !old.is_empty() && !config_yaml::files_with_plugin_url(root, &profiles, url).is_empty();
    if engine.plugins().iter().any(|p| p.name == m.name) && !is_other_half {
        anyhow::bail!(
            "plugin {} is already installed in this workspace; to pin another version, \
             remove its entry from `plugins:` first",
            m.name
        );
    }
    plugin_remote::check_installable(engine, m, &ManifestBase::Url(url.to_owned()))
        .map_err(|why| match why.downcast_ref::<MissingHost>() {
            Some(missing) => anyhow::anyhow!(missing.to_install()),
            None => why,
        })
        .with_context(|| format!("checking plugin {} {}", m.name, m.version))?;
    let files = config_yaml::layer_files(root, &profiles);
    let configs = if old.is_empty() {
        let config = root.join(config_yaml::config_file_name_at(root));
        pin(&config, url, &fetched.checksum)?;
        vec![config]
    } else {
        replace(root, &files, &old, url, &fetched.checksum)?
    };
    let (left, without_checksum) = still_to_do(root, &files, &old, &fetched.checksum);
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
        description: m.shown_description(),
        run_by: run_by(engine, m),
        skipped_entries: m.skipped_entries.clone(),
        url: hcore::redact::redact_url(url).into_owned(),
        checksum: fetched.checksum,
        configs,
        replaced: !old.is_empty(),
        left,
        without_checksum,
    })
}

/// What to do with `given`, which is no url: most likely the path of a manifest
/// or of a plugin's directory.
fn no_url(root: &Path, given: &str) -> String {
    let path = given.strip_prefix("file://").unwrap_or(given);
    let found = plugin_pack::find_manifest(Path::new(path)).ok();
    let found = found.and_then(|manifest| manifest.canonicalize().ok());
    let entry = found.map_or_else(
        || "<the manifest's path>".to_owned(),
        |manifest| {
            // The entry's path is relative to the workspace.
            let root = root.canonicalize().unwrap_or_default();
            let manifest = manifest.strip_prefix(&root).unwrap_or(&manifest);
            yaml_text(&manifest.to_string_lossy())
        },
    );
    format!(
        "{:?} is not an http(s) url, and `heph tool plugin add` takes the url of a published \
         manifest. A manifest on this machine is a `path:` entry; add it to `plugins:` in {} \
         yourself:\n  - path: {entry}",
        hcore::redact::redact_url(path),
        config_yaml::config_file_name_at(root)
    )
}

/// [`Added::run_by`] of the plugin of `m`. A host of heph's own is not one.
fn run_by(engine: &Engine, m: &Manifest) -> Vec<String> {
    let hosts = m.hosts();
    let mut next: Vec<String> = (hosts.iter())
        .map(|h| provider_of(&h.host.name).to_owned())
        .collect();
    let (mut seen, mut shown) = (BTreeSet::new(), Vec::new());
    while let Some(plugin) = next.pop() {
        let Some(info) = engine.manifest_plugin_info(&plugin) else {
            continue;
        };
        if !seen.insert(plugin.clone()) {
            continue;
        }
        next.extend(info.hosts.into_iter().filter_map(|h| h.plugin));
        let version = info.version.escape_debug();
        shown.push(format!("{plugin} {version} ({})", info.manifest));
    }
    shown
}

/// The urls of the entries for the plugin `name`, released at `url`, that have
/// no checksum in the config files in use: `url` itself, or else each whose
/// manifest names the plugin, be it one that this heph refuses. An entry whose
/// manifest cannot be fetched is nobody's.
async fn urls_without_checksum(
    root: &Path,
    profiles: &[String],
    url: &str,
    name: &str,
) -> Vec<String> {
    let mut urls: Vec<String> = (config_yaml::layer_files(root, profiles).iter())
        .filter_map(|file| config_yaml::load_lenient(&root.join(file)).ok())
        .flat_map(|config| config.plugins)
        .filter_map(|p| p.url_without_checksum().map(str::to_owned))
        .collect();
    urls.sort_unstable();
    urls.dedup();
    if urls.iter().any(|u| u == url) {
        return vec![url.to_owned()];
    }
    let named = |url: String| async move {
        let plugin = match plugin_remote::fetch_manifest(&url).await {
            Ok(fetched) => fetched.manifest.name,
            Err(why) => {
                let base = ManifestBase::Url(url.clone());
                RefusedPlugin::of_manifest(why.downcast_ref()?, &base)?.name
            }
        };
        (plugin == name).then_some(url)
    };
    let found = futures::future::join_all(urls.into_iter().map(named)).await;
    found.into_iter().flatten().collect()
}

/// The urls that the plugins called `name` which `engine` left out are pinned
/// at. A `path:` entry is built here, so no release replaces it.
fn refused_urls(engine: &Engine, name: &str) -> anyhow::Result<Vec<String>> {
    (engine.refused_plugins().iter())
        .filter(|p| p.name == name)
        .map(|p| {
            p.url().map(str::to_owned).with_context(|| {
                format!(
                    "{} To use a release instead, remove its `path:` entry from `plugins:` first.",
                    p.message()
                )
            })
        })
        .collect()
}

/// What a further `add` is needed for once `checksum` is pinned in `files`, the
/// config files in use at `root`: the other profiles, sorted, that still have an
/// entry for one of the urls `old`, and the entries of other plugins that have no
/// checksum.
fn still_to_do(
    root: &Path,
    files: &[String],
    old: &[&str],
    checksum: &str,
) -> (Vec<String>, Vec<WithoutChecksum>) {
    let base = config_yaml::config_file_name_at(root);
    let mut others: Vec<String> = (std::fs::read_dir(root).into_iter().flatten().flatten())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|file| !files.contains(file) && file.ends_with(base))
        .collect();
    others.sort_unstable();
    let (mut left, mut without_checksum) = (Vec::new(), Vec::new());
    for file in files.iter().chain(&others) {
        let Ok(config) = config_yaml::load_lenient(&root.join(file)) else {
            continue;
        };
        let profile = (!files.contains(file))
            .then(|| file.strip_suffix(base).map(str::to_owned))
            .flatten();
        for plugin in &config.plugins {
            let is_old =
                matches!(&plugin.identifier, PluginIdentifier::Url(u) if old.contains(&&**u));
            if is_old {
                let pinned = plugin.checksum.as_deref() == Some(checksum);
                left.extend(profile.clone().filter(|p| !pinned && !left.contains(p)));
            } else if let Some(url) = plugin.url_without_checksum() {
                let entry = WithoutChecksum {
                    url: hcore::redact::redact_url(url).into_owned(),
                    profile: profile.clone(),
                };
                if !without_checksum.contains(&entry) {
                    without_checksum.push(entry);
                }
            }
        }
    }
    (left, without_checksum)
}

/// The text `add` prints: the plugin, the hosts it runs on, the kinds this
/// heph skips, the trust statement, and the entry written.
pub fn render_text(a: &Added) -> Vec<String> {
    let mut lines = vec![format!("plugin {} {}", a.name, a.version)];
    lines.extend(a.description.iter().map(|text| format!("  {text}")));
    for (host, kinds) in &a.hosts {
        lines.push(format!("  runs on  {host}  {}", kinds.join(", ")));
    }
    // Their names are its library's to say, which is not here yet.
    let hosts = ComponentKind::Hosts.key();
    if a.hosts.iter().any(|(_, kinds)| kinds.contains(&hosts)) {
        lines.push("  provides  hosts, which other plugins can run on".to_owned());
    }
    for plugin in &a.run_by {
        lines.push(format!(
            "plugin {plugin} runs it and sees its options and credentials"
        ));
    }
    for key in &a.skipped_entries {
        lines.push(format!("  skipped  {}", skipped_entry_text(key)));
    }
    lines.push(TRUST.to_owned());
    let configs: Vec<String> = (a.configs.iter())
        .map(|config| config.display().to_string())
        .collect();
    lines.push(format!(
        "{} {}: url {}, checksum {}",
        if a.replaced {
            "replaced in"
        } else {
            "added to"
        },
        configs.join(" and "),
        a.url,
        a.checksum
    ));
    for profile in &a.left {
        lines.push(format!(
            "the profile {profile:?} still has the old entry; run this again with \
             {}={profile}",
            config_yaml::PROFILES_ENV
        ));
    }
    for WithoutChecksum { url, profile } in &a.without_checksum {
        let (of, under) = match profile {
            Some(p) => (
                format!(" of the profile {p:?}"),
                format!("{}={p} ", config_yaml::PROFILES_ENV),
            ),
            None => Default::default(),
        };
        lines.push(format!(
            "plugins entry {url}{of} still has no checksum; run {under}heph tool plugin add \
             {url}, or remove the entry"
        ));
    }
    lines
}

/// Puts `url` and `checksum` in the place of the entry for one of the urls
/// `old`, in each of `files` at `root` that has one, and keeps every other
/// character. An entry with no checksum gets one. Nothing is written unless
/// that works in all of them.
fn replace(
    root: &Path,
    files: &[String],
    old: &[&str],
    url: &str,
    checksum: &str,
) -> anyhow::Result<Vec<PathBuf>> {
    let mut edits = Vec::new();
    for file in files {
        let config = root.join(file);
        let shown = config.display();
        let text = std::fs::read_to_string(&config).with_context(|| format!("reading {shown}"))?;
        let edited = replace_entry(&text, old, url, checksum).with_context(|| {
            format!(
                "cannot replace the plugin's entry in {shown}; give it this url and checksum \
                 yourself:\n{}",
                entry_to_paste(url, checksum)
            )
        })?;
        if let Some(edited) = edited {
            edits.push((config, edited));
        }
    }
    for (config, text) in &edits {
        replace_file(config, text.as_bytes())?;
    }
    Ok(edits.into_iter().map(|(config, _)| config).collect())
}

/// `text` with the entry for one of the urls `old` changed to `url` and
/// `checksum`; `None` if it has none. The new text is parsed back: it holds
/// what `text` does but for these two values.
fn replace_entry(
    text: &str,
    old: &[&str],
    url: &str,
    checksum: &str,
) -> anyhow::Result<Option<String>> {
    use serde_yaml::Value;

    let mut want: Value = serde_yaml::from_str(text).context("parsing it")?;
    let entries = want.get_mut("plugins").and_then(Value::as_sequence_mut);
    let (mut edited, mut of_plugin) = (None, 0);
    for entry in entries.into_iter().flatten() {
        let value = |key: &str| entry.get(key).and_then(Value::as_str).map(str::to_owned);
        let Some(old_url) = value("url") else {
            continue;
        };
        let old_checksum = value("checksum");
        let is_old = old.contains(&old_url.as_str());
        of_plugin += usize::from(is_old || old_url == url);
        if let (true, Some(entry)) = (is_old, entry.as_mapping_mut()) {
            entry.insert("url".into(), url.into());
            entry.insert("checksum".into(), checksum.into());
            let text = edited.as_deref().unwrap_or(text);
            edited = Some(match old_checksum {
                Some(old_checksum) => swap(&swap(text, &old_url, url), &old_checksum, checksum),
                None => swap_with(text, &old_url, |before, after| {
                    with_checksum(before, url, after, checksum)
                }),
            });
        }
    }
    let Some(edited) = edited else {
        return Ok(None);
    };
    anyhow::ensure!(
        of_plugin == 1,
        "the file has {of_plugin} entries for the plugin"
    );
    let after: Option<Value> = serde_yaml::from_str(&edited).ok();
    anyhow::ensure!(
        after.is_some_and(|after| after == want),
        "its url and checksum are not written there as plain values, or not only there"
    );
    Ok(Some(edited))
}

/// `text` with the value `from` changed to `to`, once a line. A comment is
/// kept, and so is a longer value that has `from` in it.
fn swap(text: &str, from: &str, to: &str) -> String {
    swap_with(text, from, |before, after| format!("{before}{to}{after}"))
}

/// The line of an entry's `url` in `before` and `after`, with a `checksum` of
/// its own: on the next line, or beside it in an entry written on one line.
fn with_checksum(before: &str, url: &str, after: &str, checksum: &str) -> String {
    let key = before.trim_start_matches([' ', '-']);
    if before.contains('{') {
        let quote = after.chars().next().filter(|c| "\"'".contains(*c));
        let quote = quote.map(String::from).unwrap_or_default();
        let after = after.strip_prefix(&quote).unwrap_or(after);
        return format!("{before}{url}{quote}, checksum: {checksum}{after}");
    }
    let indent = " ".repeat(before.len() - key.len());
    let line = after.trim_end_matches(['\r', '\n']);
    let end = after.strip_prefix(line).filter(|end| !end.is_empty());
    let last = end.unwrap_or_default();
    let end = end.unwrap_or("\n");
    format!("{before}{url}{line}{end}{indent}checksum: {checksum}{last}")
}

/// [`swap`] with `to` making the line of what is before and after the value.
fn swap_with(text: &str, from: &str, to: impl Fn(&str, &str) -> String) -> String {
    let ends = |c: char| c.is_whitespace() || "\"'{}[],".contains(c);
    text.split_inclusive('\n')
        .map(|line| {
            let swapped = line.match_indices(from).find_map(|(at, _)| {
                let (before, rest) = line.split_at(at);
                let after = rest.strip_prefix(from)?;
                let in_comment = before.trim_start().starts_with('#')
                    || before.contains(" #")
                    || before.contains("\t#");
                let whole = before.chars().next_back().is_none_or(ends)
                    && after.chars().next().is_none_or(ends);
                (whole && !in_comment).then(|| to(before, after))
            });
            swapped.unwrap_or_else(|| line.to_owned())
        })
        .collect()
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
    replace_file(config, new_text.as_bytes())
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
    [
        format!("{indent}- url: {}", yaml_text(url)),
        format!("{indent}  checksum: {checksum}"),
    ]
}

/// A url or a path as a YAML value, in quotes if it needs them.
fn yaml_text(text: &str) -> String {
    let plain = text
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || ":/._~%?&=+@,-".contains(c));
    match plain {
        true => text.to_owned(),
        false => serde_json::Value::String(text.to_owned()).to_string(),
    }
}

/// `text` with the entry appended at the end of its top-level `plugins:`
/// block (with that block's item indent), or a new block at the end of the
/// file when there is none. `None` when `plugins:` holds a flow value
/// (`plugins: []`) this edit cannot extend.
fn insert_pin(text: &str, url: &str, checksum: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some(block) = config_yaml::plugins_block(&lines) else {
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
    let entry = entry_lines(url, checksum, block.indent.unwrap_or("  "));
    let mut out: Vec<&str> = Vec::with_capacity(lines.len() + 2);
    out.extend(lines.iter().take(block.last + 1));
    out.extend(entry.iter().map(String::as_str));
    out.extend(lines.iter().skip(block.last + 1));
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
    let root = bootstrap::workspace_root()?;
    // Reads and writes no remote cache, and may be adding the very plugin
    // that serves a configured cache's scheme: a missing backend must not
    // stop it (D23). Nor may a refused plugin, this one or another.
    let (engine, _shutdown) =
        bootstrap::new_engine_without_refused(&global, session, MissingBackend::Skip)?;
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

    const URL: &str = "https://h/plugin-node.json";
    const SUM: &str = "sha256:ab";

    #[test]
    fn appends_to_a_block_at_the_end() {
        let text = "telemetry:\n  enabled: false\nplugins:\n  - builtin: buildfile\n";
        assert_eq!(
            insert_pin(text, URL, SUM).as_deref(),
            Some(
                "telemetry:\n  enabled: false\nplugins:\n  - builtin: buildfile\n  \
                 - url: https://h/plugin-node.json\n    checksum: sha256:ab\n"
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
                 - url: https://h/plugin-node.json\n    checksum: sha256:ab\n\n# next\n\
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
                "plugins:\n- builtin: buildfile\n- url: https://h/plugin-node.json\n  \
                 checksum: sha256:ab\nhomeDir: .h\n"
            )
        );
    }

    #[test]
    fn adds_a_block() {
        assert_eq!(
            insert_pin("homeDir: .h", URL, SUM).as_deref(),
            Some(
                "homeDir: .h\nplugins:\n  - url: https://h/plugin-node.json\n    checksum: sha256:ab\n"
            )
        );
        assert_eq!(
            insert_pin("plugins:\nhomeDir: .h\n", URL, SUM).as_deref(),
            Some(
                "plugins:\n  - url: https://h/plugin-node.json\n    checksum: sha256:ab\nhomeDir: .h\n"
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
            msg.contains("  - url: https://h/plugin-node.json\n    checksum: sha256:ab"),
            "{msg}"
        );
        assert_eq!(std::fs::read_to_string(&config).expect("read"), text);
    }

    /// It has a password and a token.
    const SECRET_URL: &str = "https://me:hunter2@h/plugin-node.json?token=s3cret";

    fn asks_for_the_url(msg: &str) {
        let entry = "  - url: <the url you gave> # of https://h/plugin-node.json\n    \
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

    const OLD: &str = "https://h/v1/plugin-node.json";
    const OLD_SUM: &str = "sha256:00";

    fn replaced(text: &str) -> anyhow::Result<Option<String>> {
        replace_entry(text, &[OLD], URL, SUM)
    }

    /// Whatever the entry's form, only its two values change.
    #[test]
    fn replaces_the_values_of_the_entry_alone() {
        let form = |url: &str, sum: &str| {
            [
                format!("plugins:\n  - url: {url}\n    checksum: {sum}\n    options: {{a: 1}}\n"),
                format!("plugins:\r\n- checksum: '{sum}' # {OLD_SUM}\r\n  url: \"{url}\"\r\n"),
                format!("plugins: [{{url: \"{url}\", checksum: {sum}}}]"),
                format!(
                    "# url: {OLD}\nplugins:\n  - url: {url} # {OLD}\n    #checksum: {OLD_SUM}\n    \
                     checksum: {sum}\n  - url: {OLD}?x\n    checksum: {OLD_SUM}1\n"
                ),
                format!(
                    "plugins:\n  - remote_cache_writes: true\n    url:   {url}\n    checksum: {sum}\nfs: {{}}\n"
                ),
            ]
        };
        for (before, after) in form(OLD, OLD_SUM).iter().zip(form(URL, SUM)) {
            assert_eq!(replaced(before).expect(before), Some(after));
        }
        assert_eq!(replaced("").expect("empty"), None);
        let other = format!("plugins:\n  - url: {OLD}?x\n    checksum: {OLD_SUM}\n");
        assert_eq!(replaced(&other).expect("another plugin"), None);
    }

    /// An entry with no checksum gets one, whatever its form; the rest of the
    /// file stays.
    #[test]
    fn inserts_the_checksum_that_an_entry_lacks() {
        for (before, after) in [
            (
                format!("plugins:\n  - url: {OLD} # mine\n    options: {{a: 1}}\n# end"),
                format!(
                    "plugins:\n  - url: {URL} # mine\n    checksum: {SUM}\n    \
                     options: {{a: 1}}\n# end"
                ),
            ),
            (
                format!("plugins:\r\n- options: {{a: 1}}\r\n  \"url\": '{OLD}'\r\nfs: {{}}\r\n"),
                format!(
                    "plugins:\r\n- options: {{a: 1}}\r\n  \"url\": '{URL}'\r\n  \
                     checksum: {SUM}\r\nfs: {{}}\r\n"
                ),
            ),
            (
                format!("plugins:\n  - builtin: exec\n  - url: {OLD}"),
                format!("plugins:\n  - builtin: exec\n  - url: {URL}\n    checksum: {SUM}"),
            ),
            (
                format!("plugins: [{{url: \"{OLD}\", options: {{a: 1}}}}, {{builtin: exec}}]\n"),
                format!(
                    "plugins: [{{url: \"{URL}\", checksum: {SUM}, options: {{a: 1}}}}, \
                     {{builtin: exec}}]\n"
                ),
            ),
            (
                format!("plugins:\n- {{url: {OLD}}}\n"),
                format!("plugins:\n- {{url: {URL}, checksum: {SUM}}}\n"),
            ),
        ] {
            assert_eq!(replaced(&before).expect(&before), Some(after));
        }
        for text in [
            // Its url is on a line of its own, or elsewhere too.
            format!("plugins:\n  - url:\n      {OLD}\n"),
            format!("plugins:\n  - url: {OLD}\n    options:\n      from: {OLD}\n"),
            // The plugin has two entries.
            format!("plugins:\n  - url: {OLD}\n  - url: {URL}\n    checksum: {SUM}\n"),
        ] {
            assert!(replaced(&text).is_err(), "{text}");
        }
    }

    /// A new release at the same url: only the checksum changes.
    #[test]
    fn replaces_the_checksum_at_the_same_url() {
        let text = |sum| format!("plugins:\n  - url: {OLD}\n    checksum: {sum}\n");
        let edited = replace_entry(&text(OLD_SUM), &[OLD], OLD, SUM).expect("replaces");
        assert_eq!(edited, Some(text(SUM)));
    }

    #[test]
    fn replaces_nothing_it_cannot_be_sure_of() {
        let entry = |url: &str| format!("  - url: {url}\n    checksum: {OLD_SUM}\n");
        for text in [
            // The value is written in another way, or elsewhere too.
            format!(
                "plugins:\n  - url: \"https:\\/\\/h/v1/plugin-node.json\"\n    checksum: {OLD_SUM}\n"
            ),
            format!("plugins:\n{}    options:\n      from: {OLD}\n", entry(OLD)),
            format!("plugins:\n{}{}", entry(OLD), entry("https://h/mirror.json")),
            // The plugin has two entries.
            format!("plugins:\n{}{}", entry(OLD), entry(URL)),
            format!("plugins:\n{0}{0}", entry(OLD)),
        ] {
            assert!(replaced(&text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_replacement_to_paste_has_no_secret() {
        let dir = tempfile::tempdir().expect("tempdir");
        let text = format!(
            "plugins:\n  - url: {OLD}\n    checksum: {OLD_SUM}\n    options: {{from: {OLD}}}\n"
        );
        std::fs::write(dir.path().join(".hephconfig"), text).expect("write");
        let files = [".hephconfig".to_owned()];
        let err = replace(dir.path(), &files, &[OLD], SECRET_URL, SUM).expect_err("refused");
        asks_for_the_url(&format!("{err:#}"));
    }

    /// One file that cannot be edited keeps the others from being written.
    #[test]
    fn replaces_in_all_files_or_in_none() {
        let dir = tempfile::tempdir().expect("tempdir");
        let good = format!("plugins:\n  - url: {OLD}\n    checksum: {OLD_SUM}\n");
        let bad = format!("{good}    options: {{from: {OLD}}}\n");
        let files = [".hephconfig".to_owned(), "ci.hephconfig".to_owned()];
        for (file, text) in files.iter().zip([&good, &bad]) {
            std::fs::write(dir.path().join(file), text).expect("write");
        }
        let err = replace(dir.path(), &files, &[OLD], URL, SUM).expect_err("refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("ci.hephconfig; give it this url and checksum yourself:\n  - url: https"),
            "{msg}"
        );
        for (file, text) in files.iter().zip([&good, &bad]) {
            let left = std::fs::read_to_string(dir.path().join(file)).expect("read");
            assert_eq!(&left, text);
        }
        let names = std::fs::read_dir(dir.path()).expect("read_dir").count();
        assert_eq!(names, 2, "no temp file is left");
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
