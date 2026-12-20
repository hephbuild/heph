use anyhow::Context;
use std::io::Write;

use crate::commands::GlobalOptions;
use crate::commands::bootstrap;
use crate::tui::LogSink;
use crate::tui::session::SessionSlot;
use std::sync::Arc;

#[derive(clap::Args, Clone)]
pub struct Args {
    /// Re-fetch every plugin asset this workspace resolves
    ///
    /// Removes those assets (and the `url:` manifests) from the plugin store
    /// first, and nothing else; an asset another process holds is skipped
    /// and named, with its holder.
    #[arg(long)]
    pub force: bool,
    #[command(flatten)]
    pub out: output::JsonArgs<Resolved>,
}

/// `heph tool resolve-plugins --json`: what the configured plugins
/// contributed, once every one of them loaded.
#[derive(Debug, serde::Serialize, output::Record)]
pub struct Resolved {
    /// Every registered provider, by full name, sorted.
    providers: Vec<String>,
    /// Every registered driver, by full name, sorted.
    drivers: Vec<String>,
    /// Under `--force`: each stored asset left in place because a process
    /// holds it, as `<key>: skipped, <holder>`.
    held_assets: Vec<String>,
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
    // Before the engine is built, so this process holds nothing yet: a
    // skipped asset is another process's.
    let forced = if args.force {
        let (root, plugins) = bootstrap::workspace_plugins()?;
        let removal = crate::engine::PluginLoad::user()?.force(&plugins, &root)?;
        crate::engine::remove_legacy_plugin_cache()?;
        Some(super::gc::PluginSweep::of(&removal))
    } else {
        None
    };

    // Building the engine resolves every `plugins:` entry end to end: built-ins
    // are instantiated, and each `path:`/`url:` plugin's manifest is read (a
    // `url:` one through the plugin store under ~/.heph/plugins/store), its
    // start-up assets fetched, and its hosts instantiate it (a native library
    // is load-checked over the stable ABI: `create` runs). Reaching `Ok`
    // here therefore means every configured plugin is present and loadable.
    let (engine, _shutdown) = bootstrap::new_engine(&global, session)?;

    let mut providers: Vec<String> = engine.providers_by_name.keys().cloned().collect();
    let mut drivers: Vec<String> = engine.drivers_by_name.keys().cloned().collect();
    providers.sort();
    drivers.sort();

    let forced = forced.unwrap_or_default();
    if args.out.enabled() {
        let resolved = Resolved {
            providers,
            drivers,
            held_assets: forced.skipped,
        };
        return args.out.record(&resolved, &output::never_cancelled);
    }
    let mut out = std::io::stdout().lock();
    forced
        .write("Removed", &mut out)
        .context("writing the removed plugin assets")?;
    writeln!(
        out,
        "plugins resolved \u{2713} ({} providers, {} drivers)\n  providers: {}\n  drivers:   {}",
        providers.len(),
        drivers.len(),
        providers.join(", "),
        drivers.join(", "),
    )
    .context("writing the resolved plugins")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_keys_subset_of_fields() -> anyhow::Result<()> {
        output::check_keys(&Resolved {
            providers: vec!["fs".to_string()],
            drivers: vec!["exec".to_string()],
            held_assets: vec![],
        })
    }
}
