//! Proof of concept, may change or go: a host for plugins that are WebAssembly modules.

pub mod module;
pub mod plugin;

plugin_sdk::export!(plugin::DEF);

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn its_release_manifest_is_true() {
        plugin_testkit::release_manifest::<super::HephPlugin>(env!("CARGO_MANIFEST_DIR"), &[])
            .expect("true");
    }
}
