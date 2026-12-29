//! A plugin that is linked in, moved behind the plugin interface.

use crate::{Load, Plugin, load, parts_with};
use anyhow::{Context as _, ensure};
use hengine::engine::{PluginDriver, PluginInit, PluginParts};
use std::sync::Arc;

/// The plugin of `parts` as heph has it once it is loaded: whatever heph and the plugin say to each
/// other from here on is encoded, checked and decoded, as it is for a library. So a test that is
/// green with `parts` themselves and red with this shows a value that the interface refuses or
/// changes.
///
/// Fails for a plugin with a component that no library has: a plain driver, or a host.
pub fn over(init: &PluginInit, parts: PluginParts) -> anyhow::Result<PluginParts> {
    // Every field by its name, so that a new kind is not lost here.
    let PluginParts {
        provider,
        drivers,
        functions,
        hooks,
        runners,
        presenters,
        credential_decl,
        sources,
        cache_backends,
        hosts,
        holds,
        left_out,
        connections,
    } = parts;
    ensure!(hosts.is_empty(), "a host does not cross");
    ensure!(
        left_out.is_empty() && connections.is_empty(),
        "the plugin is loaded already"
    );
    let drivers = drivers
        .into_iter()
        .map(|driver| match driver {
            PluginDriver::Managed(driver) => Ok(driver),
            PluginDriver::Plain(_) => anyhow::bail!("a plain driver does not cross"),
        })
        .collect::<anyhow::Result<Vec<_>>>()?;

    let load = Load {
        skip_dirs: init.skip_dirs.clone(),
        skip_globs: init.skip_globs.clone(),
        functions: Arc::clone(&init.functions),
        ..load(&init.name, &init.root, &init.home)
    };
    let mut over = parts_with(load, move |_| {
        let plugin = Plugin::new().credentials(credential_decl);
        let plugin = provider
            .into_iter()
            .fold(plugin, |plugin, p| plugin.provider(Arc::from(p)));
        let plugin = drivers
            .into_iter()
            .fold(plugin, |plugin, d| plugin.driver(Arc::from(d)));
        let plugin = functions.into_iter().fold(plugin, Plugin::function);
        let plugin = hooks.into_iter().fold(plugin, Plugin::hook);
        let plugin = runners.into_iter().fold(plugin, Plugin::runner);
        let plugin = presenters.into_iter().fold(plugin, Plugin::presenter);
        let plugin = sources.into_iter().fold(plugin, Plugin::source);
        Ok(cache_backends
            .into_iter()
            .fold(plugin, Plugin::cache_backend))
    })
    .with_context(|| format!("move {:?} behind the plugin interface", init.name))?;
    over.holds.extend(holds);
    Ok(over)
}
