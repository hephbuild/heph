//! The azure plugin as a loadable library.
//!
//! It has a remote cache backend (`az://`, `adl://`, `azure://`, `abfs://`,
//! `abfss://`) and BUILD functions (`heph.azure.workload`,
//! `heph.azure.blob_auth`, and `heph.azure.blob`, which declares targets). No
//! provider, no driver, no presenter. The host registers them exactly as a
//! builtin's, under the same scheme and declaration checks.
//!
//! Creating it reads nothing of the configuration but the plugin's name, and
//! opens nothing, so this create cannot fail on the host. The functions are
//! pure. A cache is opened when the host first uses it, with the environment
//! that the host hands it.

use plugin_sdk::{CreateCx, Plugin, PluginDef};

plugin_sdk::export!(PluginDef::new(build));

/// All that the plugin has, under the name it is configured as.
fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let functions = hplugin_azure::functions::functions(&cx.name).into_iter();
    let plugin = functions.fold(Plugin::new(), Plugin::function);
    let backends = hplugin_azure::cache_backends().into_iter();
    Ok(backends.fold(plugin, Plugin::cache_backend))
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn its_release_manifest_is_true() {
        plugin_testkit::release_manifest::<super::HephPlugin>(env!("CARGO_MANIFEST_DIR"), &[])
            .expect("true");
    }

    #[tokio::test]
    async fn the_new_interface_has_every_component() {
        let names = plugin_testkit::names("azure", super::build).expect("load");
        // The backend is reached as the plugin.
        assert_eq!(
            names,
            [
                "function workload",
                "function blob_auth",
                "function blob",
                "backend "
            ]
        );
    }
}
