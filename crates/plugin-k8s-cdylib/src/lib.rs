//! The k8s plugin as a loadable library.
//!
//! It has a credential presenter (`k8s.kubernetes`, the client-go
//! `ExecCredential` a kubeconfig `user.exec` reads) and a BUILD function
//! (`heph.k8s.exec_credential`). No provider, no driver, no hook. The host
//! registers them exactly as a builtin's, under the same declaration and
//! render checks.
//!
//! The presenter and the function are pure: they read nothing of the
//! configuration but the plugin's name, spawn nothing and read no
//! environment.

use plugin_sdk::{CreateCx, Plugin, PluginDef};

plugin_sdk::export!(PluginDef::new(build));

/// All that the plugin has, under the name it is configured as.
fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let functions = hplugin_k8s::functions::functions(&cx.name).into_iter();
    let plugin = functions.fold(Plugin::new(), Plugin::function);
    let presenters = hplugin_k8s::presenters().into_iter();
    Ok(presenters.fold(plugin, Plugin::presenter))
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
        let names = plugin_testkit::names("k8s", super::build).expect("load");
        assert_eq!(names, ["function exec_credential", "presenter kubernetes"]);
    }
}
