//! A plugin library for `protocol_library`, with a component of every kind.

mod every;
mod lacks;

use every::{DRIVERS, Makes, NOTE, every};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build).says(|hello| lacks::left_out_of(&mut hello.provides)));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let note = futures::executor::block_on(cx.assets.asset(NOTE))?;
    let every = every(&cx.name, &cx.options, &note)?;
    if cx.options.contains_key("process") {
        // A hook would keep the process alive by itself.
        return Ok(Plugin::new().function(every.function));
    }
    let it = &every.it;
    let mut plugin = Plugin::new().credentials(every.credentials.clone());
    if every.has("providers") {
        plugin = plugin.provider(it.clone());
    }
    if cx.options.contains_key("twice") {
        plugin = plugin.provider(it.clone());
    }
    if every.has("hooks") {
        plugin = plugin.hook(it.clone());
    }
    if every.has("runners") {
        plugin = plugin.runner(it.clone());
    }
    if every.has("presenters") {
        plugin = plugin.presenter(it.clone());
    }
    if every.has("sources") {
        plugin = plugin.source(it.clone());
    }
    if every.has("cache_backends") {
        plugin = plugin.cache_backend(it.clone());
    }
    if every.has("drivers") {
        for name in DRIVERS {
            plugin = plugin.driver(Arc::new(Makes(name, it.clone())));
        }
    }
    if every.has("functions") {
        plugin = plugin.function(every.function);
    }
    Ok(plugin)
}
