//! The plugin over the plugin interface: what heph has of it once it is loaded.

use crate::{Kubernetes, PLUGIN};
use hcore::htvalue::Value;
use hplugin::credential::kit::testing::material;
use plugin_testkit::same;
use plugin_testkit::{Components, Loaded};
use serde_json::json;

/// The plugin with everything it has, in the runtime that the test runs in.
fn linked() -> Loaded {
    let all = Components {
        functions: crate::functions::functions(PLUGIN),
        presenters: crate::presenters(),
        ..Components::default()
    };
    all.loaded(PLUGIN).expect("load")
}

/// A presentation, the one kubeconfig of two credentials and the answer of the
/// helper are what they are in the plugin itself, and so is what each says
/// when it fails.
#[tokio::test(flavor = "multi_thread")]
async fn the_presenter_answers_as_it_does_unloaded() {
    let loaded = linked();
    let [there] = loaded.presenters.as_slice() else {
        panic!("{loaded:?}");
    };
    let placed = "command: ${helper:command}\nargs: ${helper:args}";
    let configs = [
        json!({"user": "dev"}),
        // It writes nothing: the author's own file calls heph.
        json!({}),
        json!(null),
        // Refused, each at another place.
        json!({"user": ""}),
        json!({"user": "${read://infra:user}"}),
    ];
    same::presenter(&Kubernetes, &**there, &[("kubeconfig", placed)], &configs).await;
    // Without the callback in a file, one with no user is refused.
    same::presenter(&Kubernetes, &**there, &[], &configs[..2]).await;

    let users = [json!({"user": "dev"}), json!({"user": "a: \"b\"\n- c"})];
    same::merge(&Kubernetes, &**there, users).await;

    let token = [("token", "SECRET-token")];
    for expires in [Some(1_893_456_000), None] {
        same::respond(&Kubernetes, &**there, material(&token, expires)).await;
    }
    let other = [("access_key_id", "SECRET-key")];
    same::respond(&Kubernetes, &**there, material(&other, None)).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_function_is_the_plugins() {
    let s = |v: &str| Value::String(v.to_owned());
    let calls: [same::Args<'_>; 5] = [
        &[("user", s("dev"))],
        &[("user", s(""))],
        &[("user", Value::Int(1))],
        &[("user", s("dev")), ("nope", s("x"))],
        &[],
    ];
    let calls = calls.map(|args| ("exec_credential", args));
    same::functions(&crate::functions::functions(PLUGIN), &linked(), &calls);
}
