//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::PLUGIN;
use hcore::htvalue::Value;
use hplugin::cache_backend::CacheBackendFactory;
use plugin_testkit::same::{self, Args};
use plugin_testkit::{Components, Loaded};
use std::sync::Arc;

/// The plugin with its function and `backends`, in the runtime that the test
/// runs in.
fn linked(backends: Vec<Arc<dyn CacheBackendFactory>>) -> Loaded {
    let all = Components {
        functions: crate::functions::functions(PLUGIN),
        cache_backends: backends,
        ..Components::default()
    };
    all.loaded(PLUGIN).expect("load")
}

/// `backend` as heph has it.
pub(crate) fn linked_backend(
    backend: Arc<dyn CacheBackendFactory>,
) -> Arc<dyn CacheBackendFactory> {
    let mut backends = linked(vec![backend]).cache_backends;
    backends.pop().expect("the plugin's one backend")
}

#[tokio::test(flavor = "multi_thread")]
async fn the_function_is_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let calls: [Args<'_>; 4] = [
        &[("client_id", s("c")), ("tenant_id", s("t"))],
        &[("client_id", s("c"))],
        &[("client_id", s("")), ("tenant_id", s("t"))],
        &[("client_id", Value::Int(1)), ("tenant_id", s("t"))],
    ];
    let calls = calls.map(|args| ("workload", args));
    let here = crate::functions::functions(PLUGIN);
    same::functions(&here, &linked(crate::cache_backends()), &calls);
}
