//! A plugin for `protocol_library` whose library has both entries, today's and the new one.

mod entry;
mod every;

use every::{DRIVERS, Makes, NOTE, every};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::{Arc, Mutex, PoisonError};

plugin_sdk::export!(PluginDef::new(build).says(|hello| {
    let lacks = LACKS.lock().unwrap_or_else(PoisonError::into_inner);
    hello.provides.retain(|name| *name != *lacks);
}));

/// The feature that the plugin leaves out of its hello, as one does that was built without it. A test
/// has a copy of the library, and so a `LACKS`, of its own.
static LACKS: Mutex<String> = Mutex::new(String::new());

/// The plugins that heph starts from now on lack `feature`. Nothing: they have all.
///
/// # Safety
/// `feature` is `len` bytes of UTF-8.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn both_entries_lacks(feature: *const u8, len: usize) {
    // SAFETY: the caller's promise.
    let feature = unsafe { std::slice::from_raw_parts(feature, len) };
    let feature = String::from_utf8_lossy(feature).into_owned();
    *LACKS.lock().unwrap_or_else(PoisonError::into_inner) = feature;
}

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let note = futures::executor::block_on(cx.assets.asset(NOTE))?;
    let every = every(&cx.name, "new_entry", &cx.options, &note)?;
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
