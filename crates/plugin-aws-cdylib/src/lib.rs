//! The aws plugin as a loadable library.
//!
//! It has:
//!
//! - two credential presenters: `aws` (the AWS credential-process contract and
//!   web identity) and `aws.s3`, which signs S3 downloads
//! - a cache backend for `s3://` and `s3a://`: `aws.s3`
//! - a credential source: `aws.sso_account`
//! - the BUILD functions `heph.aws.*`. Only `heph.aws.s3_object` declares
//!   targets.
//!
//! The host registers them as it does a builtin's, with the same checks of what
//! they declare and render.
//!
//! Creating the plugin cannot fail on the host. It reads only the plugin's name
//! from the configuration, spawns nothing and does not read the environment.
//! The backend builds the client of a cache only when the host opens that
//! cache, from the environment that the host gives it. The requests run on this
//! library's own runtime.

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
                "function s3_auth",
                "function s3_object",
                "presenter aws",
                "presenter s3",
                "source sso_account",
                "backend s3",
            ]
        );
    }
}
