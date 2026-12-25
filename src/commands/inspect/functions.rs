use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::engine::Engine;
use crate::engine::plugin_listing::ManifestPluginInfo;
use crate::tui::LogSink;
use crate::tui::session::SessionSlot;
use anyhow::Context as _;
use std::collections::BTreeMap;
use std::io::Write as _;
use std::sync::Arc;

#[derive(clap::Args, Clone)]
pub struct Args {
    #[command(flatten)]
    pub out: output::JsonArgs<FunctionRow>,
}

/// `heph inspect functions --json`: one element per plugin function, sorted
/// by plugin, then function.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct FunctionRow {
    /// The plugin that registers it: the function is `heph.<plugin>.<name>`.
    plugin: String,
    /// The function's name.
    name: String,
    /// Its signature, as the text output prints it after `<plugin>.`.
    signature: String,
    /// Its plugin's version, from the manifest; `null` for a builtin.
    version: Option<String>,
    /// The host that runs its plugin's `functions` entry,
    /// `buildfile.starlark`; `null` for a builtin.
    host: Option<String>,
    /// Where a Starlark function is defined, `@node/src/functions.star:12`;
    /// `null` for any other.
    source: Option<String>,
    /// Whether its plugin's assets are `local`: used in place and live.
    local: bool,
}

/// One row per function `engine` registered, sorted by plugin, then
/// function. No row holds a path on disk.
pub fn rows(engine: &Engine) -> Vec<FunctionRow> {
    let registry = engine.function_registry();
    let mut manifests: BTreeMap<&str, Option<ManifestPluginInfo>> = BTreeMap::new();
    registry
        .iter()
        .map(|(plugin, name, rf)| {
            let manifest = manifests
                .entry(plugin)
                .or_insert_with(|| engine.manifest_plugin_info(plugin))
                .as_ref();
            FunctionRow {
                plugin: plugin.to_owned(),
                name: name.to_owned(),
                signature: rf.signature.render(name),
                version: manifest.map(|m| m.version.clone()),
                host: manifest.and_then(|m| {
                    m.hosts
                        .iter()
                        .find(|h| h.provides.contains(&"functions"))
                        .map(|h| h.name.clone())
                }),
                source: crate::pluginbuildfile::scripted::function_source(rf, name),
                local: manifest.is_some_and(|m| m.local),
            }
        })
        .collect()
}

pub fn execute(
    args: &Args,
    sink: LogSink,
    session: &Arc<SessionSlot>,
    global: &GlobalOptions,
) -> anyhow::Result<()> {
    bootstrap::block_on(execute_async(args.clone(), sink, session, global.clone()))?
}

async fn execute_async(
    args: Args,
    _sink: LogSink,
    session: &Arc<SessionSlot>,
    global: GlobalOptions,
) -> anyhow::Result<()> {
    let (engine, _shutdown) = bootstrap::new_engine(&global, session)?;
    let rows = rows(&engine);
    if args.out.enabled() {
        // No request: SIGINT ends the process as is.
        return args.out.list_iter(rows, &output::never_cancelled);
    }
    // `<plugin>.<signature>`, sorted by plugin, then function.
    let mut stdout = std::io::stdout().lock();
    for row in rows {
        writeln!(stdout, "{}.{}", row.plugin, row.signature).context("printing the functions")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_subset_of_fields() {
        output::check_keys(&FunctionRow {
            plugin: "go".to_owned(),
            name: "lib".to_owned(),
            signature: "lib(name: str)".to_owned(),
            version: Some("1.0.0".to_owned()),
            host: Some("buildfile.starlark".to_owned()),
            source: Some("@go/src/functions.star:1".to_owned()),
            local: false,
        })
        .unwrap();
    }
}
