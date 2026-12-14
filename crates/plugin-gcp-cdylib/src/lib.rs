//! The gcp plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's
//! credential presenter (`gcp`, executable-sourced external-account
//! credentials) as an ABI-stable handle, and its BUILD functions
//! (`heph.gcp.access_token`, `heph.gcp.token_env`,
//! `heph.gcp.workload_identity`). No provider, no driver, no hook. The host
//! registers the presenter exactly as a builtin's, under the same declaration
//! and render checks.
//!
//! The presenter and the function are pure: they read nothing from
//! [`CreateConfig`] but the plugin's name, spawn nothing and read no
//! environment.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{CreateConfig, create_entry, make_plugin_functions, named_presenters};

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

fn build(cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    let (functions, function_handle) =
        make_plugin_functions(&cfg.name, hplugin_gcp::functions::functions(&cfg.name))?;
    Ok(PluginComponents {
        presenters: named_presenters(hplugin_gcp::presenters()),
        functions,
        function_handle: function_handle.into(),
        ..PluginComponents::empty()
    })
}
