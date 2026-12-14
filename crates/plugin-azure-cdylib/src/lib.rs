//! The azure plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's remote
//! cache backend (`az://`, `adl://`, `azure://`, `abfs://`, `abfss://`) as an
//! ABI-stable handle. No provider, no driver, no presenter: the backend is the
//! whole plugin. The host registers it exactly as a builtin's, under the same
//! scheme checks.
//!
//! Creating it reads nothing from [`CreateConfig`] and opens nothing: a cache
//! is opened when the host first uses it, with the environment the host hands
//! it, so this create cannot fail on the host.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{CreateConfig, create_entry, named_cache_backends};

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. The plugin exports no
/// functions, so the engine's function registry goes unused.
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

fn build(_cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    Ok(PluginComponents {
        cache_backends: named_cache_backends(hplugin_azure::cache_backends()),
        ..PluginComponents::empty()
    })
}
