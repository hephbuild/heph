//! The gcp plugin as a loadable library.
//!
//! It has two credential presenters (`gcp`, executable-sourced
//! external-account credentials; `gcp.adc`, an access token handed to
//! Application Default Credentials through the host's listener), a `gs://`
//! remote cache backend (`gcp.gcs`) and BUILD functions
//! (`heph.gcp.access_token`, `heph.gcp.token_env`,
//! `heph.gcp.workload_identity`, `heph.gcp.gcs_auth`, and
//! `heph.gcp.gcs_object`, which declares targets). No provider, no driver, no
//! hook. The host registers them exactly as a builtin's, under the same
//! declaration and render checks.
//!
//! None of them reads anything of the configuration but the plugin's name, or
//! the environment at create: the presenters and the functions are pure, and
//! the backend reads the environment the host hands each cache's open. So
//! this create cannot fail on the host.

use plugin_sdk::{CreateCx, Plugin, PluginDef};

plugin_sdk::export!(PluginDef::new(build));

/// All that the plugin has, under the name it is configured as.
fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let functions = hplugin_gcp::functions::functions(&cx.name).into_iter();
    let plugin = functions.fold(Plugin::new(), Plugin::function);
    let presenters = hplugin_gcp::presenters().into_iter();
    let plugin = presenters.fold(plugin, Plugin::presenter);
    let backends = hplugin_gcp::cache_backends().into_iter();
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
        let names = plugin_testkit::names("gcp", super::build).expect("load");
        assert_eq!(
            names,
            [
                "function access_token",
                "function token_env",
                "function workload_identity",
                "function gcs_auth",
                "function gcs_object",
                "presenter gcp",
                "presenter adc",
                "backend gcs",
            ]
        );
    }
}
