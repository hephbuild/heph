#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use crate::Kubernetes;
use hplugin::credential::declare::testing::{assert_pure_across_environments, call, canonical};
use hplugin::credential::kit::testing::{check, material, present_req};
use hplugin::credential::{CredentialPresenter, HelperCall, MergePart, MergeRequest};
use serde_json::json;
use std::path::PathBuf;

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn def() -> PluginFnDef {
    functions("k8s")
        .into_iter()
        .find(|d| d.name == "exec_credential")
        .unwrap_or_else(|| panic!("no function heph.k8s.exec_credential"))
}

fn expand(named: &[(&str, Value)]) -> anyhow::Result<serde_json::Value> {
    call(&def(), named).map(|v| canonical(&v))
}

/// The helper's config as the host hands it to the presenter: the dict minus
/// its `presenter`.
fn presenter_config(got: &serde_json::Value) -> serde_json::Value {
    let mut cfg = got["helper"].clone();
    if let Some(m) = cfg.as_object_mut() {
        m.remove("presenter");
    }
    cfg
}

/// The presentation: the `k8s.kubernetes` helper naming the user, and
/// nothing else — the presenter writes the kubeconfig and sets `KUBECONFIG`.
#[test]
fn exec_credential_presents_the_user_through_the_helper() -> anyhow::Result<()> {
    let got = expand(&[("user", s("oidc"))])?;
    assert_eq!(
        got,
        json!({"helper": {"presenter": "k8s.kubernetes", "user": "oidc"}})
    );
    // The presenter accepts it, and claims the user.
    let claims = check(&Kubernetes, presenter_config(&got), &[], &[])?;
    assert_eq!(
        claims.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(),
        ["oidc"]
    );
    Ok(())
}

/// Presented and merged by the host's argv, the file is the kubeconfig
/// kubectl reads: a `users` list only, whose `exec` runs the helper
/// non-interactively with the argv as a sequence.
#[test]
fn exec_credential_renders_a_kubeconfig_kubectl_reads() -> anyhow::Result<()> {
    let got = expand(&[("user", s("oidc"))])?;
    let mut req = present_req(
        "//auth:k8s",
        presenter_config(&got),
        &material(&[("token", "t")], None),
    );
    req.helper = Some(HelperCall {
        command: PathBuf::from("/opt/heph/bin/heph"),
        args: vec![
            "__auth-helper".to_string(),
            "kubernetes".to_string(),
            "//auth:k8s".to_string(),
        ],
    });
    let rendered = Kubernetes.present(&req)?;
    let merged = Kubernetes.merge(&MergeRequest {
        dir: "/s/kubernetes".into(),
        parts: vec![MergePart {
            credential: "//auth:k8s".to_string(),
            sections: rendered.sections,
        }],
    })?;
    assert_eq!(merged.env["KUBECONFIG"], "/s/kubernetes/kubeconfig");
    let doc: serde_yaml::Value = serde_yaml::from_slice(&merged.files[crate::KUBECONFIG_FILE])?;
    let want: serde_yaml::Value = serde_yaml::from_str(
        r#"
apiVersion: v1
kind: Config
users:
- name: oidc
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: /opt/heph/bin/heph
      args: ["__auth-helper", "kubernetes", "//auth:k8s"]
      interactiveMode: Never
"#,
    )?;
    assert_eq!(doc, want);
    Ok(())
}

/// A bad argument fails at BUILD evaluation, naming the function and the
/// argument.
#[test]
fn bad_arguments_are_refused_naming_the_function() {
    let cases: &[(&[(&str, Value)], &str)] = &[
        (&[], "user"),
        (
            &[("user", s(""))],
            "heph.k8s.exec_credential: `user` must not be empty",
        ),
        (&[("user", s("u")), ("env", s("KUBECONFIG"))], "env"),
        (&[("user", s("u")), ("cluster", s("c"))], "cluster"),
    ];
    for (args, want) in cases {
        let err = expand(args).expect_err(want);
        assert!(format!("{err:#}").contains(want), "{args:?}: {err:#}");
    }
}

#[test]
fn every_function_is_documented() {
    for d in functions("k8s") {
        assert!(!d.doc.is_empty(), "heph.k8s.{} has no doc", d.name);
    }
}

/// Same arguments, same presentation, with the environment (`KUBECONFIG`
/// included), `$HOME` and the cwd changed between the calls.
#[test]
fn convenience_functions_are_pure() {
    const BAIT: &[(&str, &str)] = &[("KUBECONFIG", "/nonexistent/heph-purity-kubeconfig")];
    assert_pure_across_environments(
        "functions::tests::convenience_functions_are_pure",
        BAIT,
        || {
            let v =
                expand(&[("user", s("oidc"))]).unwrap_or_else(|e| panic!("exec_credential: {e:#}"));
            let every: Vec<String> = functions("k8s").into_iter().map(|d| d.name).collect();
            assert_eq!(every, ["exec_credential"], "every function is rendered");
            json!({ "exec_credential": v })
        },
    );
}
