#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use hplugin::credential::declare::testing::{assert_pure_across_environments, call, canonical};
use serde_json::json;
use std::collections::HashMap;

/// A function, its arguments, and what its refusal must say.
type Refusal<'a> = (&'a str, &'a [(&'a str, Value)], &'a str);

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn def(name: &str) -> PluginFnDef {
    functions("gcp")
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no function heph.gcp.{name}"))
}

fn expand(name: &str, named: &[(&str, Value)]) -> anyhow::Result<serde_json::Value> {
    call(&def(name), named).map(|v| canonical(&v))
}

/// D3: the expansion is the `heph.auth.exec(...)` docs/plugins/gcp.md writes
/// out: `config-helper`'s JSON, the token and its reported expiry, kind
/// `bearer`, and the `45m` ttl that bounds a token whose expiry is missing.
#[test]
fn gcp_access_token_yields_bearer_with_the_ttl() -> anyhow::Result<()> {
    let got = expand("access_token", &[("tool", s("//tools:gcloud"))])?;
    assert_eq!(
        got,
        json!({
            "kind": "exec",
            "run": ["gcloud", "config", "config-helper", "--format=json"],
            "fields": {"token": "credential.access_token"},
            "expires": "credential.token_expiry",
            "yields": "bearer",
            "ttl": ACCESS_TOKEN_TTL,
            "login": [["gcloud", "auth", "login"]],
            "tools": ["//tools:gcloud"],
        })
    );
    Ok(())
}

/// `bin`, `ttl` and the common fields reach the declaration as written.
#[test]
fn access_token_passes_bin_ttl_and_the_common_fields_through() -> anyhow::Result<()> {
    let present = Value::Map(HashMap::from([(
        "env".to_string(),
        Value::Map(HashMap::from([(
            "GOOGLE_OAUTH_ACCESS_TOKEN".to_string(),
            s("${token}"),
        )])),
    )]));
    let got = expand(
        "access_token",
        &[
            ("tool", s("//tools:gcloud|bin")),
            ("bin", s("gcloud-beta")),
            ("ttl", s("10m")),
            ("credentials", Value::List(vec![s("//auth:gcp")])),
            ("when", s("env:LAPTOP")),
            ("present", present),
        ],
    )?;
    assert_eq!(got["run"][0], "gcloud-beta");
    assert_eq!(got["login"], json!([["gcloud-beta", "auth", "login"]]));
    assert_eq!(got["tools"], json!(["//tools:gcloud|bin"]));
    assert_eq!(got["ttl"], "10m");
    assert_eq!(got["credentials"], json!(["//auth:gcp"]));
    assert_eq!(got["when"], "env:LAPTOP");
    assert_eq!(
        got["present"],
        json!({"env": {"GOOGLE_OAUTH_ACCESS_TOKEN": "${token}"}})
    );
    Ok(())
}

/// A bad argument fails at BUILD evaluation, naming the function and the
/// argument.
#[test]
fn bad_arguments_are_refused_naming_the_function() {
    let cases: &[Refusal<'_>] = &[
        ("access_token", &[], "tool"),
        (
            "access_token",
            &[("tool", s(""))],
            "heph.gcp.access_token: `tool` must not be empty",
        ),
        (
            "access_token",
            &[("tool", s("//tools:gcloud")), ("bin", s(""))],
            "heph.gcp.access_token: `bin` must not be empty",
        ),
        ("access_token", &[("tool", Value::Int(1))], "tool"),
        (
            "access_token",
            &[("tool", s("//tools:gcloud")), ("scopes", s("x"))],
            "scopes",
        ),
    ];
    for (name, args, want) in cases {
        let err = expand(name, args).expect_err(name);
        assert!(
            format!("{err:#}").contains(want),
            "{name} {args:?}: {err:#}"
        );
    }
}

#[test]
fn every_function_is_documented() {
    for d in functions("gcp") {
        assert!(!d.doc.is_empty(), "heph.gcp.{} has no doc", d.name);
    }
}

/// Same arguments, same declaration, with the environment (`CLOUDSDK_*`
/// included), `$HOME` and the cwd changed between the calls.
#[test]
fn convenience_functions_are_pure() {
    assert_pure_across_environments("functions::tests::convenience_functions_are_pure", || {
        let v = expand("access_token", &[("tool", s("//tools:gcloud"))])
            .unwrap_or_else(|e| panic!("access_token: {e:#}"));
        let p = expand("token_env", &[]).unwrap_or_else(|e| panic!("token_env: {e:#}"));
        let w = expand(
            "workload_identity",
            &[("audience", s("//a")), ("impersonate", s("sa@p.iam"))],
        )
        .unwrap_or_else(|e| panic!("workload_identity: {e:#}"));
        let every: Vec<String> = functions("gcp").into_iter().map(|d| d.name).collect();
        assert_eq!(
            every,
            ["access_token", "token_env", "workload_identity"],
            "every function is rendered"
        );
        json!({ "access_token": v, "token_env": p, "workload_identity": w })
    });
}

/// Moved here from `heph.auth.gcp` (G7), unchanged but for the name: the
/// token file, the `external_account` document over it, and both variables
/// naming the document.
#[test]
fn workload_identity_presents_the_token_and_the_external_account_document() -> anyhow::Result<()> {
    let got = expand(
        "workload_identity",
        &[("audience", s("//iam.googleapis.com/projects/1/x"))],
    )?;
    assert_eq!(
        got,
        json!({
            "files": {
                "token": "${id_token}",
                "adc": external_account("//iam.googleapis.com/projects/1/x", None),
            },
            "env": {
                "GOOGLE_APPLICATION_CREDENTIALS": "${file:adc}",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE": "${file:adc}",
            },
        })
    );
    let err = expand("workload_identity", &[]).expect_err("audience is required");
    assert!(format!("{err:#}").contains("audience"), "{err:#}");
    Ok(())
}

#[test]
fn the_document_is_the_file_sourced_external_account_form() {
    let doc: serde_json::Value =
        serde_json::from_str(&external_account("//iam.googleapis.com/x", None))
            .expect("valid json");
    assert_eq!(doc["type"], "external_account");
    assert_eq!(doc["audience"], "//iam.googleapis.com/x");
    assert_eq!(doc["token_url"], "https://sts.googleapis.com/v1/token");
    assert_eq!(doc["credential_source"]["file"], "${file:token}");
    // Absent without `impersonate`: adding it unconditionally would change
    // which identity the credential ends up being.
    assert!(doc.get("service_account_impersonation_url").is_none());

    let imp: serde_json::Value =
        serde_json::from_str(&external_account("//a", Some("sa@p.iam"))).expect("json");
    assert_eq!(
        imp["service_account_impersonation_url"],
        "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/sa@p.iam:generateAccessToken"
    );
}

/// D3: `token_env` is the template docs/plugins/gcp.md writes out: the token
/// in a file gcloud reads through `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, and in
/// `GOOGLE_OAUTH_ACCESS_TOKEN`. No helper: nothing calls back for a fresh
/// token, so it is a snapshot.
#[test]
fn token_env_presents_the_token_file_and_the_variable() -> anyhow::Result<()> {
    assert_eq!(
        expand("token_env", &[])?,
        json!({
            "files": {"access-token": "${token}"},
            "env": {
                "GOOGLE_OAUTH_ACCESS_TOKEN": "${token}",
                "CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}",
            },
        })
    );
    Ok(())
}

/// The presentation reads `token` and nothing else, so the kind check (I14)
/// accepts a bearer and refuses an `id_token` or an `aws` key pair.
#[test]
fn token_env_reads_only_the_bearer_token() -> anyhow::Result<()> {
    let got = expand("token_env", &[])?;
    let templates = ["files", "env"]
        .iter()
        .flat_map(|k| got[k].as_object().into_iter().flat_map(|m| m.values()))
        .filter_map(serde_json::Value::as_str);
    let needs: Vec<String> = hplugin::credential::kit::template_requires(templates)?
        .into_iter()
        .map(|f| f.name)
        .collect();
    // `token` is the auth plugin's `bearer` kind's one field, and no field
    // of `id_token` or `aws`.
    assert_eq!(needs, ["token"]);
    Ok(())
}

/// `token_env` takes no argument: one given is refused, naming it.
#[test]
fn token_env_refuses_an_argument() {
    let err = expand("token_env", &[("file", s("t"))]).expect_err("an argument");
    assert!(format!("{err:#}").contains("file"), "{err:#}");
}
