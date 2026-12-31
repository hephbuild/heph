//! The `gh` (GitHub) plugin as a loadable library.
//!
//! It has:
//!
//! - a hook: the GitHub Actions reporting [`GhaHook`] when the options say
//!   `hook: {enable: true}`, else an [`OffHook`] that does nothing. A plugin's
//!   kinds must not depend on its options;
//! - the `release_asset` function and the `asset_url` driver;
//! - what `gh` has for credentials.
//!
//! It has no provider. `release_asset` declares its extract by naming the
//! host's builtin `archive.extract`, and does not call it. So `plugin-gh` does
//! not request `archive`'s codec feature. Cargo may still turn the feature on in
//! a build alongside `heph`, but the linker drops the codecs from this cdylib,
//! because nothing in it calls them.
//!
//! A bad `options:` entry does not fail the load: a [`ConfigErrorHook`] logs an
//! option that does not decode. `release_asset` reads no option, so it is
//! exported either way. A bad `server_url` or `api_url` argument fails that call.

use hplugin::hook::Hook;
use hplugin_gh::{ConfigErrorHook, GhOptions, GhaHook, OffHook, credential, release};
use plugin_sdk::{CreateCx, Plugin, PluginDef};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    // Always a hook, whatever the options. The manifest's `entries` list the
    // kinds this library creates, and the engine requires exactly those, so the
    // kinds must not depend on the options.
    let hook: Arc<dyn Hook> = match GhOptions::decode(&cx.options) {
        Ok(opts) if opts.hook.enable => Arc::new(GhaHook::new(opts.hook)),
        Ok(_) => Arc::new(OffHook),
        Err(e) => Arc::new(ConfigErrorHook::new(&e)),
    };
    let mut plugin = Plugin::new()
        .hook(hook)
        // `gh.actions`, both a CI detector (`ci:gh.actions`) and an
        // identity-token provider.
        .credentials(credential::credential_decl());
    for driver in hplugin_gh::managed_drivers() {
        plugin = plugin.driver(driver.into());
    }
    // `heph.<name>.release_asset`, declaring drivers under this plugin's
    // manifest name.
    let functions = release::functions(&cx.name).into_iter();
    // `heph.<name>.cli_token`, `job_token`, `app_token`, `present`, ….
    let functions = functions.chain(credential::functions(&cx.name));
    let plugin = functions.fold(plugin, Plugin::function);
    // `gh.git`: a credential through the git credential-helper protocol.
    let presenters = credential::presenters().into_iter();
    let plugin = presenters.fold(plugin, Plugin::presenter);
    // `gh.app_token`: a GitHub App's installation token.
    let sources = credential::sources().into_iter();
    Ok(sources.fold(plugin, Plugin::source))
}

#[cfg(test)]
mod tests {
    use super::*;
    use plugin_testkit::{Load, load, loaded_with};

    #[tokio::test]
    async fn its_release_manifest_is_true() {
        plugin_testkit::release_manifest::<HephPlugin>(env!("CARGO_MANIFEST_DIR"), &[])
            .expect("true");
    }

    /// Every component is there under its name, whatever the hook's options say.
    #[tokio::test]
    async fn every_component_is_there() {
        for hook in ["{}", "{enable: true}", "{enable: maybe}"] {
            let home = tempfile::tempdir().expect("tempdir");
            let mut load = Load {
                ..load("github", home.path(), home.path())
            };
            let hook = serde_yaml::from_str(hook).expect("yaml");
            load.options.insert("hook".to_owned(), hook);
            let loaded = loaded_with(load, build).expect("load");
            assert!(loaded.off.is_empty(), "{loaded:?}");
            let hooks: Vec<_> = loaded.hooks.iter().map(|(name, _)| &**name).collect();
            let drivers: Vec<_> = loaded.drivers.iter().map(|(name, _)| &**name).collect();
            let functions: Vec<_> = loaded.functions.iter().map(|f| &*f.name).collect();
            let presenters: Vec<_> = loaded.presenters.iter().map(|p| p.name()).collect();
            let sources: Vec<_> = loaded.sources.iter().map(|s| s.name()).collect();
            assert_eq!(hooks, ["gha"]);
            assert_eq!(drivers, ["asset_url"]);
            assert_eq!(
                functions,
                [
                    "release_asset",
                    "cli_token",
                    "job_token",
                    "actions_id_token",
                    "app_token",
                    "present",
                    "git",
                    "netrc"
                ]
            );
            assert_eq!(presenters, ["git"]);
            assert_eq!(sources, ["app_token"]);
            assert_eq!(loaded.credentials, credential::credential_decl());
        }
    }
}
