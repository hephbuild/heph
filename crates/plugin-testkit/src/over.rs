//! Moves a plugin that is linked in behind the plugin interface.

use crate::{Load, Plugin, load, parts_with};
use anyhow::{Context as _, ensure};
use hengine::engine::{PluginDriver, PluginInit, PluginParts};
use std::sync::Arc;

/// Returns the plugin of `parts` as if heph had loaded it from a library. Each message between heph and
/// the plugin is then encoded, checked and decoded. If a test passes with `parts` itself and fails with
/// the result of this function, the interface refuses or changes a value.
///
/// Fails for a plugin that has a plain driver or a host.
pub fn over(init: &PluginInit, parts: PluginParts) -> anyhow::Result<PluginParts> {
    // This names every field, so that a new kind of component is a compile error and not lost.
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
