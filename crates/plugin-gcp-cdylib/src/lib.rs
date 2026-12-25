//! The gcp plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's
//! credential presenters (`gcp`, executable-sourced external-account
//! credentials; `gcp.adc`, an access token handed to Application Default
//! Credentials through the host's listener) and its `gs://` remote cache backend
//! (`gcs`) as ABI-stable handles, and its BUILD functions
//! (`heph.gcp.access_token`, `heph.gcp.token_env`,
//! `heph.gcp.workload_identity`). No provider, no
//! driver, no hook. The host registers them exactly as a builtin's, under the
//! same declaration and render checks.
//!
//! None of them reads [`CreateConfig`] but the plugin's name, or the
//! environment at create: the presenter and the functions are pure, and the
//! backend reads the environment the host hands each cache's open. So this
//! create cannot fail on the host.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{
    CreateConfig, create_entry, make_plugin_functions, named_cache_backends, named_presenters,
};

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

// The log sink carries the presenter's diagnostics; the rest of the host
// entries cost nothing to a plugin that uses none of them.
plugin_sdk::export_host_entries!();

hallocator::install!();

fn build(cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    let (functions, function_handle) =
        make_plugin_functions(&cfg.name, hplugin_gcp::functions::functions(&cfg.name))?;
    Ok(PluginComponents {
        presenters: named_presenters(hplugin_gcp::presenters()),
        functions,
        function_handle: function_handle.into(),
        cache_backends: named_cache_backends(hplugin_gcp::cache_backends()),
        ..PluginComponents::empty()
    })
}
