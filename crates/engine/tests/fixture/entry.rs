//! Today's entry for the components of `every`. The library adds the rest of today's interface with
//! `export_host_entries!`, unless `export!` is there, which has a `heph_plugin_abi_semver` of its own.

use crate::every::{DRIVERS, Makes, NOTE, every};
use hexecrunner::registry::ExecRunner;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::CredentialPresenter;
use hplugin::credential::source::CredentialSource;
use plugin_sdk::stabby::abi::{DynFunctionRegistry, NamedHook, NamedRunner, PluginComponents};
use plugin_sdk::stabby::{
    PluginCtx, create_entry, encode_credential_decl, make_dyn_hook, make_dyn_plugin_provider,
    make_dyn_runner, make_plugin_functions, named_boxed_managed_driver, named_cache_backends,
    named_presenters, named_sources,
};
use std::sync::Arc;

#[stabby::export]
pub extern "C" fn heph_plugin_create(
    cfg: stabby::vec::Vec<u8>,
    functions: DynFunctionRegistry,
) -> PluginComponents {
    create_entry(&cfg, |cfg| {
        let ctx = PluginCtx::new(functions);
        let note = futures::executor::block_on(ctx.asset(NOTE))?;
        let every = every(&cfg.name, "todays_entry", &cfg.options, &note)?;
        let mut components = PluginComponents {
            credential_decl: encode_credential_decl(&every.credentials)?,
            ..PluginComponents::empty()
        };
        let it = every.it.clone();
        if every.has("providers") {
            let provider = make_dyn_plugin_provider(&cfg.name, it.clone());
            components.provider = stabby::option::Option::Some(provider);
        }
        if every.has("drivers") {
            for driver in DRIVERS {
                let driver = Box::new(Makes(driver, it.clone()));
                let driver = named_boxed_managed_driver(&cfg.name, driver)?;
                components.drivers.push(driver);
            }
        }
        if every.has("hooks") {
            components.hooks.push(NamedHook {
                name: "it".into(),
                hook: make_dyn_hook(it.clone()),
            });
        }
        if every.has("runners") {
            components.runners.push(NamedRunner {
                name: ExecRunner::name(&*it).into(),
                runner: make_dyn_runner(it.clone()),
            });
        }
        if every.has("presenters") {
            components.presenters = named_presenters([it.clone() as Arc<dyn CredentialPresenter>]);
        }
        if every.has("sources") {
            components.sources = named_sources([it.clone() as Arc<dyn CredentialSource>]);
        }
        if every.has("cache_backends") {
            components.cache_backends = named_cache_backends([it as Arc<dyn CacheBackendFactory>]);
        }
        if every.has("functions") {
            let function = make_plugin_functions(&cfg.name, vec![every.function])?;
            (components.functions, components.function_handle) = (function.0, function.1.into());
        }
        Ok(components)
    })
}
