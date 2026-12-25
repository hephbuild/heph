//! The aws plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that hands back the plugin's
//! credential presenter (`aws`, the AWS credential-process contract and web
//! identity), its `s3://`/`s3a://` cache backend (`aws.s3`) and its credential
//! source (`aws.sso_account`) as ABI-stable handles, and its BUILD functions
//! (`heph.aws.sso_profile`, `heph.aws.sso_account`, `heph.aws.ecr_login`,
//! `heph.aws.process`, `heph.aws.web_identity`). No provider, no driver, no
//! hook. The host registers them exactly as a
//! builtin's, under the same declaration and render checks.
//!
//! None of them reads anything from [`CreateConfig`] but the plugin's name,
//! spawns anything or reads the environment at create, so this create cannot
//! fail on the host: the functions are pure, and the backend builds a cache's
//! client only when the host opens it, from the environment the host hands
//! it, and runs its requests on this cdylib's own runtime.

use plugin_sdk::stabby::abi::{DynFunctionRegistry, PluginComponents};
use plugin_sdk::stabby::{
    CreateConfig, create_entry, make_plugin_functions, named_cache_backends, named_presenters,
    named_sources,
};

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. The plugin's functions
/// call no other plugin's, so the engine's function registry goes unused.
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
        make_plugin_functions(&cfg.name, hplugin_aws::functions::functions(&cfg.name))?;
    Ok(PluginComponents {
        presenters: named_presenters(hplugin_aws::presenters()),
        functions,
        function_handle: function_handle.into(),
        cache_backends: named_cache_backends(hplugin_aws::cache_backends()),
        sources: named_sources(hplugin_aws::sources(&cfg.name)),
        ..PluginComponents::empty()
    })
}
