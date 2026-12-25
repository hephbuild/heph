//! The azure plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's remote
//! cache backend (`az://`, `adl://`, `azure://`, `abfs://`, `abfss://`) as an
//! ABI-stable handle, and its BUILD function (`heph.azure.workload`). No
//! provider, no driver, no presenter. The host registers them exactly as a
//! builtin's, under the same scheme and declaration checks.
//!
//! Creating it reads nothing from [`CreateConfig`] but the plugin's name, and
//! opens nothing: the function is pure, and a cache is opened when the host
//! first uses it, with the environment the host hands it, so this create
//! cannot fail on the host.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{CreateConfig, create_entry, make_plugin_functions, named_cache_backends};

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. The plugin's function
/// calls no other plugin's, so the engine's function registry goes unused.
#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    _functions: DynFunctionRegistry,
) -> PluginComponents {
    create_entry(&cfg, build)
}

// The log sink carries the backend's diagnostics; the rest of the host
// entries cost nothing to a plugin that uses none of them.
plugin_sdk::export_host_entries!();

hallocator::install!();

fn build(cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    let (functions, function_handle) =
        make_plugin_functions(&cfg.name, hplugin_azure::functions::functions(&cfg.name))?;
    Ok(PluginComponents {
        functions,
        function_handle: function_handle.into(),
        cache_backends: named_cache_backends(hplugin_azure::cache_backends()),
        ..PluginComponents::empty()
    })
}
