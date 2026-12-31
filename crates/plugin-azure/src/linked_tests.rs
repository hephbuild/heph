//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::PLUGIN;
use hcore::htvalue::Value;
use hplugin::cache_backend::CacheBackendFactory;
use hplugin::credential::declare::testing::call_with;
use plugin_testkit::same::{self, Args};
use plugin_testkit::{Components, Loaded};
use std::sync::Arc;

/// The plugin with its functions and `backends`, in the runtime that the test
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
async fn the_functions_are_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let calls: [(&str, Args<'_>); 6] = [
        ("workload", &[("client_id", s("c")), ("tenant_id", s("t"))]),
        ("workload", &[("client_id", s("c"))]),
        ("workload", &[("client_id", s("")), ("tenant_id", s("t"))]),
        (
            "workload",
            &[("client_id", Value::Int(1)), ("tenant_id", s("t"))],
        ),
        (
            "blob",
            &[
                ("name", s("tool")),
                (
                    "uri",
                    s("az://releases@acmetools.blob.core.windows.net/tool.zip"),
                ),
                ("version_id", s("2024-05-01T10:20:30.1234567Z")),
                ("extract", Value::Bool(true)),
            ],
        ),
        ("blob", &[("name", s("tool")), ("uri", s("az://releases"))]),
    ];
    let mut here = crate::functions::functions(PLUGIN);
    let mut there = linked(crate::cache_backends());
    // `blob_auth` takes its account by position.
    let [auth_here, auth_there] = [&mut here, &mut there.functions].map(|all| {
        let at = all.iter().position(|f| f.name == "blob_auth");
        all.remove(at.expect("blob_auth"))
    });
    same::functions(&here, &there, &calls);
    assert_eq!(auth_there.doc, auth_here.doc, "as declared");
    for (account, endpoint, taken) in [
        (vec![s("acmetools")], None, true),
        (
            vec![s("acmetools")],
            Some("https://blobs.acme.dev:8443"),
            true,
        ),
        (vec![s("acmetools")], Some("http://blobs.acme.dev"), false),
        (vec![], None, false),
        (vec![Value::Int(1)], None, false),
    ] {
        let named: Vec<_> = endpoint.map(|e| ("endpoint", s(e))).into_iter().collect();
        let answer = call_with(&auth_here, account.clone(), &named);
        assert_eq!(answer.is_ok(), taken, "{answer:?}");
        same::result(answer, call_with(&auth_there, account, &named));
    }
}
