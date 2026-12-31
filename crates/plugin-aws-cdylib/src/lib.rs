//! The aws plugin as a loadable library.
//!
//! It has a credential presenter (`aws`, the AWS credential-process contract
//! and web identity), an `s3://`/`s3a://` cache backend (`aws.s3`), a
//! credential source (`aws.sso_account`) and BUILD functions
//! (`heph.aws.sso_profile`, `heph.aws.sso_account`, `heph.aws.ecr_login`,
//! `heph.aws.process`, `heph.aws.web_identity`). No provider, no driver, no
//! hook. The host registers them exactly as a builtin's, under the same
//! declaration and render checks.
//!
//! At create, none of them spawns anything, reads the environment, or reads
//! anything of the configuration but the plugin's name. So this create cannot
//! fail on the host. The functions are pure. The backend builds a cache's
//! client only when the host opens the cache, from the environment that the
//! host hands it. Its requests run on this library's own runtime.

use plugin_sdk::{CreateCx, Plugin, PluginDef};

plugin_sdk::export!(PluginDef::new(build));

/// All that the plugin has, under the name it is configured as.
fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let functions = hplugin_aws::functions::functions(&cx.name).into_iter();
    let plugin = functions.fold(Plugin::new(), Plugin::function);
    let presenters = hplugin_aws::presenters().into_iter();
    let plugin = presenters.fold(plugin, Plugin::presenter);
    let sources = hplugin_aws::sources(&cx.name).into_iter();
    let plugin = sources.fold(plugin, Plugin::source);
    let backends = hplugin_aws::cache_backends().into_iter();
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
        let names = plugin_testkit::names("aws", super::build).expect("load");
        assert_eq!(
            names,
            [
                "function sso_profile",
                "function sso_account",
                "function ecr_login",
                "function process",
                "function web_identity",
                "presenter aws",
                "source sso_account",
                "backend s3",
            ]
        );
    }
}
