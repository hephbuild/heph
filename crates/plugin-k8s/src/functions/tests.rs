#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use hmodel::htpkg::PkgBuf;
use hplugin::credential::declare::testing::{assert_pure_across_environments, call, canonical};
use hplugin::credential::kit::{RenderCtx, render};
use hplugin::credential::{HelperCall, Material};
use serde_json::json;
use std::collections::BTreeMap;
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

/// The presented kubeconfig, rendered as the host renders it for a helper
/// whose argv is `command` + `args`.
fn rendered(user: &str, command: &str, args: &[&str]) -> anyhow::Result<serde_yaml::Value> {
    let got = expand(&[("user", s(user))])?;
    let tmpl = got["files"][KUBECONFIG_FILE]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no kubeconfig template in {got}"))?;
    let helper = HelperCall {
        command: PathBuf::from(command),
        args: args.iter().map(|a| (*a).to_string()).collect(),
    };
    let ctx = RenderCtx {
        material: &Material::default(),
        helper: Some(&helper),
        deferred: &BTreeMap::new(),
        pkg: &PkgBuf::from("auth"),
    };
    let text = render(tmpl, &ctx, &BTreeMap::new())?;
    Ok(serde_yaml::from_str(&text)?)
}

/// The presentation: the `k8s.kubernetes` helper, one users-only kubeconfig,
/// and its path in `KUBECONFIG`.
#[test]
fn exec_credential_presents_a_users_only_kubeconfig() -> anyhow::Result<()> {
    let got = expand(&[("user", s("oidc"))])?;
    assert_eq!(got["helper"], "k8s.kubernetes");
    assert_eq!(got["env"], json!({"KUBECONFIG": "${file:kubeconfig}"}));
    let custom = expand(&[("user", s("oidc")), ("env", s("KUBECONFIG_USERS"))])?;
    assert_eq!(
        custom["env"],
        json!({"KUBECONFIG_USERS": "${file:kubeconfig}"})
    );
    Ok(())
}

/// Rendered with a helper argv, the file is the kubeconfig kubectl reads: a
/// `users` list only, whose `exec` runs the helper non-interactively with the
/// argv as a YAML sequence.
#[test]
fn exec_credential_renders_a_kubeconfig_kubectl_reads() -> anyhow::Result<()> {
    let doc = rendered(
        "oidc",
        "/opt/heph/bin/heph",
        &["__auth-helper", "kubernetes", "//auth:k8s"],
    )?;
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

/// The user's name is the author's text, not YAML or template syntax: each
/// near miss comes back as written.
#[test]
fn exec_credential_quotes_the_user_name() -> anyhow::Result<()> {
    for user in [
        "a: b",
        "- x",
        "#c",
        "\"quoted\"",
        "it's",
        "${token}",
        "$$",
        "multi\nline",
        "tab\there",
        "ünïcode",
        "null",
        "123",
    ] {
        let doc = rendered(user, "/heph", &[])?;
        assert_eq!(
            doc["users"][0]["name"],
            serde_yaml::Value::String(user.to_string()),
            "{user:?}"
        );
    }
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
        (
            &[("user", s("u")), ("env", s("KUBE CONFIG"))],
            "heph.k8s.exec_credential: `env` must be an environment variable name",
        ),
        (
            &[("user", s("u")), ("env", s("1KUBE"))],
            "`env` must be an environment variable name",
        ),
        (&[("user", s("u")), ("env", s("KUBE=X"))], "`env`"),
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
    assert_pure_across_environments("functions::tests::convenience_functions_are_pure", || {
        let v = expand(&[("user", s("oidc"))]).unwrap_or_else(|e| panic!("exec_credential: {e:#}"));
        let every: Vec<String> = functions("k8s").into_iter().map(|d| d.name).collect();
        assert_eq!(every, ["exec_credential"], "every function is rendered");
        json!({ "exec_credential": v })
    });
}
