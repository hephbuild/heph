//! The `gh` (GitHub) plugin as a loadable cdylib behind the stable ABI.
//!
//! Exports a single stabby `create` entry that wires the parts of
//! `plugin-gh` into ABI-stable handles: the GitHub Actions reporting
//! [`GhaHook`] (when the options say `hook: {enable: true}`; an inert
//! [`OffHook`] otherwise, since a plugin's kinds must not depend on its
//! options), the
//! `release_asset` function and the `asset_url` driver. No provider. The
//! extract `release_asset` declares is the host's builtin `archive.extract`,
//! named rather than called: `plugin-gh` does not request `archive`'s codec
//! feature (cargo may unify it on in a build alongside `heph`), and the linker
//! drops the codecs from this cdylib since nothing in it calls them.
//!
//! A bad `options:` entry does not abort the host: the log sink is not
//! installed at creation, so an abort would be a bare `SIGABRT` with no
//! message. An option that does not decode is logged by a [`ConfigErrorHook`]
//! once the sink is up. `release_asset` reads no option, so it is exported
//! either way; a bad `server_url` or `api_url` argument fails that call.

use std::sync::Arc;

use hplugin::hook::Hook;
use hplugin_gh::{ConfigErrorHook, GhOptions, GhaHook, OffHook, credential, release};
use plugin_sdk::stabby::abi::{DynFunctionRegistry, NamedHook, PluginComponents};
use plugin_sdk::stabby::{
    CreateConfig, create_entry, encode_credential_decl, make_dyn_hook, make_plugin_functions,
    named_boxed_managed_driver, named_presenters, named_sources,
};

plugin_sdk::export_host_entries!();

/// Stable ABI create entry. `#[stabby::export]` emits the type-report symbols the
/// host's `get_stabbied` checks for ABI compatibility. `cfg` is the encoded
/// create config. The plugin's function calls no other plugin's, so the
/// engine's function registry goes unused.
#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    _functions: DynFunctionRegistry,
) -> PluginComponents {
    // Only an undecodable create config or an ABI wrapping failure fails the
    // load — a host/plugin mismatch, not a user's option.
    create_entry(&cfg, build)
}

fn build(cfg: CreateConfig) -> anyhow::Result<PluginComponents> {
    // Always a hook, whatever the options: the manifest's `entries` list the
    // kinds this library creates and the engine holds the plugin to exactly
    // those, so the kinds must not depend on the options.
    let hook: Arc<dyn Hook> = match GhOptions::decode(&cfg.options) {
        Ok(opts) if opts.hook.enable => Arc::new(GhaHook::new(opts.hook)),
        Ok(_) => Arc::new(OffHook),
        Err(e) => Arc::new(ConfigErrorHook::new(&e)),
    };

    let mut hooks = stabby::vec::Vec::new();
    hooks.push(NamedHook {
        name: "gha".into(),
        hook: make_dyn_hook(hook),
    });

    // `heph.<name>.release_asset`, declaring drivers under this plugin's
    // manifest name.
    let mut defs = release::functions(&cfg.name);
    // `heph.<name>.cli_token`, `job_token`, `app_token`, `present`, ….
    defs.extend(credential::functions(&cfg.name));
    let (functions, function_handle) = make_plugin_functions(&cfg.name, defs)?;

    let mut drivers = stabby::vec::Vec::new();
    for driver in hplugin_gh::managed_drivers() {
        drivers.push(named_boxed_managed_driver(&cfg.name, driver)?);
    }

    Ok(PluginComponents {
        hooks,
        drivers,
        functions,
        function_handle: function_handle.into(),
        // `gh.git`: a credential through the git credential-helper protocol.
        presenters: named_presenters(credential::presenters()),
        // `gh.actions`, both a CI detector (`ci:gh.actions`) and an
        // identity-token provider.
        credential_decl: encode_credential_decl(&credential::credential_decl())?,
        // `gh.app_token`: a GitHub App's installation token.
        sources: named_sources(credential::sources()),
        ..PluginComponents::empty()
    })
}
