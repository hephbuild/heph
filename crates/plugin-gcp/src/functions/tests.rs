#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use super::*;
use anyhow::Context as _;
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
/// out: `config-helper`'s JSON, asked for a token with at least 15 minutes
/// left, the token and its reported expiry, kind `bearer`, and the `45m` ttl
/// that bounds a token whose expiry is missing.
#[test]
fn gcp_access_token_yields_bearer_with_the_ttl() -> anyhow::Result<()> {
    let got = expand("access_token", &[("tools", s("//tools:gcloud"))])?;
    assert_eq!(
        got,
        json!({
            "kind": "exec",
            "run": ["gcloud", "config", "config-helper", "--format=json", "--min-expiry=15m"],
            "fields": {"token": "credential.access_token"},
            "expires": "credential.token_expiry",
            "yields": "bearer",
            "ttl": ACCESS_TOKEN_TTL,
            "login": [["gcloud", "auth", "login"]],
            "tools": ["//tools:gcloud"],
            "pass_env": [
                "CLOUDSDK_ACTIVE_CONFIG_NAME",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE",
                "CLOUDSDK_CONFIG",
                "CLOUDSDK_CORE_ACCOUNT",
            ],
        })
    );
    Ok(())
}

/// `pass_env` defaults to the variables that choose gcloud's configuration,
/// account and credentials file, so the login the shell selects (or the
/// file `google-github-actions/auth` names) is the one read, and no
/// variable holding or naming a token. A list replaces the default rather
/// than adding to it, sorted as `heph.auth.exec` sorts it; `[]` passes none
/// and writes nothing, so the declaration is the one before `pass_env`
/// existed; a name that is not a variable, `PATH` or a duplicate is refused,
/// naming the function.
#[test]
fn access_token_pass_env_defaults_to_the_config_selecting_variables() -> anyhow::Result<()> {
    let tools = ("tools", s("//tools:gcloud"));
    let with = |pass: Value| expand("access_token", &[tools.clone(), ("pass_env", pass)]);
    assert_eq!(
        expand("access_token", std::slice::from_ref(&tools))?["pass_env"],
        json!(PASS_ENV)
    );
    assert_eq!(
        with(Value::List(vec![
            s("CLOUDSDK_CORE_PROJECT"),
            s("CLOUDSDK_CONFIG")
        ]))?["pass_env"],
        json!(["CLOUDSDK_CONFIG", "CLOUDSDK_CORE_PROJECT"]),
        "an explicit list replaces the default"
    );
    assert_eq!(
        with(s("CLOUDSDK_CONFIG"))?["pass_env"],
        json!(["CLOUDSDK_CONFIG"])
    );
    let none = with(Value::List(vec![]))?;
    assert!(none.get("pass_env").is_none(), "{none}");
    let mut before = expand("access_token", std::slice::from_ref(&tools))?;
    before
        .as_object_mut()
        .and_then(|m| m.remove("pass_env"))
        .context("the default writes pass_env")?;
    assert_eq!(none, before, "`[]` is the declaration without pass_env");
    for (bad, says) in [
        ("CLOUDSDK_*", "not a variable name"),
        ("1X", "not a variable name"),
        ("PATH", "may not pass `PATH`"),
    ] {
        let err = with(Value::List(vec![s(bad)])).expect_err(bad);
        let msg = format!("{err:#}");
        assert!(
            msg.contains("heph.gcp.access_token") && msg.contains(says),
            "{bad}: {msg}"
        );
    }
    let twice = with(Value::List(vec![
        s("CLOUDSDK_CONFIG"),
        s("CLOUDSDK_CONFIG"),
    ]))
    .expect_err("a duplicate");
    assert!(format!("{twice:#}").contains("twice"), "{twice:#}");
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
            ("tools", s("//tools:gcloud|bin")),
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

/// `login` and `env` are written only when set: a call without them gives
/// the declaration, byte for byte, that it gave before they existed, and so
/// every existing credential's resolution key stays put. One `tools` string
/// and a list of that one target are the same declaration. (The argv moved
/// once, on purpose, when it gained `--min-expiry=15m`, and the declaration
/// once more when the default `pass_env` was added, and again when that
/// default gained `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`.)
#[test]
fn access_token_without_login_env_is_byte_identical() -> anyhow::Result<()> {
    const PINNED: &str = concat!(
        r#"{"expires":"credential.token_expiry","fields":{"token":"credential.access_token"},"#,
        r#""kind":"exec","login":[["gcloud","auth","login"]],"#,
        r#""pass_env":["CLOUDSDK_ACTIVE_CONFIG_NAME","CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE","#,
        r#""CLOUDSDK_CONFIG","CLOUDSDK_CORE_ACCOUNT"],"#,
        r#""run":["gcloud","config","config-helper","--format=json","--min-expiry=15m"],"#,
        r#""tools":["//tools:gcloud"],"ttl":"45m","yields":"bearer"}"#,
    );
    let got = expand("access_token", &[("tools", s("//tools:gcloud"))])?;
    assert_eq!(serde_json::to_string(&got)?, PINNED);
    let listed = expand(
        "access_token",
        &[("tools", Value::List(vec![s("//tools:gcloud")]))],
    )?;
    assert_eq!(serde_json::to_string(&listed)?, PINNED);
    Ok(())
}

/// `config_helper = False` declares gcloud's documented `auth
/// print-access-token` instead of the hidden `config-helper`: stdout is the
/// bare token (no field map, no expiry), taken to live 5 minutes unless
/// `ttl` says otherwise. `config_helper = True` is the default, byte for
/// byte.
#[test]
fn access_token_config_helper_false_runs_print_access_token() -> anyhow::Result<()> {
    const PINNED: &str = concat!(
        r#"{"kind":"exec","login":[["gcloud","auth","login"]],"#,
        r#""pass_env":["CLOUDSDK_ACTIVE_CONFIG_NAME","CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE","#,
        r#""CLOUDSDK_CONFIG","CLOUDSDK_CORE_ACCOUNT"],"#,
        r#""run":["gcloud","auth","print-access-token"],"#,
        r#""tools":["//tools:gcloud"],"ttl":"5m","yields":"bearer"}"#,
    );
    let tools = ("tools", s("//tools:gcloud"));
    let got = expand(
        "access_token",
        &[tools.clone(), ("config_helper", Value::Bool(false))],
    )?;
    assert_eq!(serde_json::to_string(&got)?, PINNED);
    assert_eq!(got["ttl"], PRINT_ACCESS_TOKEN_TTL);

    let own_ttl = expand(
        "access_token",
        &[
            tools.clone(),
            ("config_helper", Value::Bool(false)),
            ("ttl", s("2m")),
        ],
    )?;
    assert_eq!(own_ttl["ttl"], "2m", "an explicit ttl wins");

    let explicit = expand(
        "access_token",
        &[tools.clone(), ("config_helper", Value::Bool(true))],
    )?;
    assert_eq!(explicit, expand("access_token", &[tools])?);
    Ok(())
}

/// `login` replaces the default sign-in (a workforce identity pool's
/// `--login-config`, here), `env` reaches the exec as written, and `tools`
/// reach it in the order given.
#[test]
fn access_token_forwards_login_env_and_tools() -> anyhow::Result<()> {
    let got = expand(
        "access_token",
        &[
            (
                "tools",
                Value::List(vec![s("//tools:gcloud"), s("//tools:python")]),
            ),
            (
                "login",
                Value::List(vec![Value::List(vec![
                    s("gcloud"),
                    s("auth"),
                    s("login"),
                    s("--login-config=/etc/gcloud/workforce-login.json"),
                    s("--no-browser"),
                ])]),
            ),
            (
                "env",
                Value::Map(HashMap::from([
                    ("CLOUDSDK_CONFIG".to_string(), s("${workspace}/.gcloud")),
                    ("CLOUDSDK_CORE_ACCOUNT".to_string(), s("me@example.com")),
                ])),
            ),
        ],
    )?;
    assert_eq!(
        got["login"],
        json!([[
            "gcloud",
            "auth",
            "login",
            "--login-config=/etc/gcloud/workforce-login.json",
            "--no-browser"
        ]])
    );
    assert_eq!(got["tools"], json!(["//tools:gcloud", "//tools:python"]));
    assert_eq!(
        got["env"],
        json!({
            "CLOUDSDK_CONFIG": "${workspace}/.gcloud",
            "CLOUDSDK_CORE_ACCOUNT": "me@example.com",
        })
    );
    // The rest of the declaration is the default one's.
    assert_eq!(
        got["run"],
        json!([
            "gcloud",
            "config",
            "config-helper",
            "--format=json",
            "--min-expiry=15m"
        ])
    );
    assert_eq!(got["yields"], "bearer");
    assert_eq!(got["ttl"], ACCESS_TOKEN_TTL);
    Ok(())
}

/// `login` takes `heph.auth.exec`'s two shapes: a flat argv is one login, and
/// a bare string inside a list is a one-word argv. `[]` declares no login.
#[test]
fn access_token_reads_login_as_exec_does() -> anyhow::Result<()> {
    let with = |login: Value| {
        expand(
            "access_token",
            &[("tools", s("//tools:gcloud")), ("login", login)],
        )
    };
    let flat = with(Value::List(vec![s("gcloud"), s("auth"), s("login")]))?;
    assert_eq!(flat["login"], json!([["gcloud", "auth", "login"]]));
    let mixed = with(Value::List(vec![
        s("relogin"),
        Value::List(vec![s("gcloud"), s("auth")]),
    ]))?;
    assert_eq!(mixed["login"], json!([["relogin"], ["gcloud", "auth"]]));
    let none = with(Value::List(vec![]))?;
    assert!(none.get("login").is_none(), "{none}");
    Ok(())
}

/// A bad argument fails at BUILD evaluation, naming the function and the
/// argument.
#[test]
fn bad_arguments_are_refused_naming_the_function() {
    let cases: &[Refusal<'_>] = &[
        ("access_token", &[], "tools"),
        (
            "access_token",
            &[("tools", s(""))],
            "heph.gcp.access_token: `tools` holds an empty string",
        ),
        (
            "access_token",
            &[("tools", Value::List(vec![]))],
            "heph.gcp.access_token: `tools` must not be empty",
        ),
        (
            "access_token",
            &[("tools", s("//tools:gcloud")), ("bin", s(""))],
            "heph.gcp.access_token: `bin` must not be empty",
        ),
        ("access_token", &[("tools", Value::Int(1))], "tools"),
        (
            "access_token",
            &[("tools", s("//tools:gcloud")), ("scopes", s("x"))],
            "scopes",
        ),
        (
            "access_token",
            &[
                ("tools", s("//tools:gcloud")),
                ("login", s("gcloud auth login")),
            ],
            "login",
        ),
        (
            "access_token",
            &[
                ("tools", s("//tools:gcloud")),
                ("login", Value::List(vec![Value::List(vec![Value::Int(1)])])),
            ],
            "login",
        ),
        (
            "access_token",
            &[
                ("tools", s("//tools:gcloud")),
                (
                    "login",
                    Value::List(vec![Value::List(vec![]), Value::List(vec![s("gcloud")])]),
                ),
            ],
            "heph.gcp.access_token: `login` holds an empty argv",
        ),
        (
            "access_token",
            &[
                ("tools", s("//tools:gcloud")),
                (
                    "env",
                    Value::Map(HashMap::from([(
                        "CLOUDSDK_CONFIG".to_string(),
                        Value::Int(1),
                    )])),
                ),
            ],
            "env",
        ),
        (
            "access_token",
            &[
                ("tools", s("//tools:gcloud")),
                ("env", Value::List(vec![s("CLOUDSDK_CONFIG")])),
            ],
            "env",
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
    const BAIT: &[(&str, &str)] = &[
        ("CLOUDSDK_CORE_PROJECT", "heph-purity"),
        ("CLOUDSDK_CONFIG", "/nonexistent/heph-purity-gcloud"),
    ];
    assert_pure_across_environments(
        "functions::tests::convenience_functions_are_pure",
        BAIT,
        || {
            // With `login` and `env` too: `${workspace}` stays as written, for
            // the host to substitute at the run, not from this process's
            // environment.
            let v = expand(
                "access_token",
                &[
                    ("tools", s("//tools:gcloud")),
                    (
                        "login",
                        Value::List(vec![s("gcloud"), s("auth"), s("login"), s("--no-browser")]),
                    ),
                    (
                        "env",
                        Value::Map(HashMap::from([(
                            "CLOUDSDK_CONFIG".to_string(),
                            s("${workspace}/.gcloud"),
                        )])),
                    ),
                ],
            )
            .unwrap_or_else(|e| panic!("access_token: {e:#}"));
            let p = expand("token_env", &[]).unwrap_or_else(|e| panic!("token_env: {e:#}"));
            let w = expand(
                "workload_identity",
                &[("audience", s("//a")), ("impersonate", s("sa@p.iam"))],
            )
            .unwrap_or_else(|e| panic!("workload_identity: {e:#}"));
            let a = expand("token_env", &[("adc", Value::Bool(false))])
                .unwrap_or_else(|e| panic!("token_env(adc = False): {e:#}"));
            let every: Vec<String> = functions("gcp").into_iter().map(|d| d.name).collect();
            assert_eq!(
                every,
                ["access_token", "token_env", "workload_identity"],
                "every function is rendered"
            );
            json!({
                "access_token": v,
                "token_env": p,
                "token_env_no_adc": a,
                "workload_identity": w,
            })
        },
    );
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

/// D3: `token_env(adc = False)` is the template docs/plugins/gcp.md writes
/// out: the token in a file gcloud reads through
/// `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, and in `GOOGLE_OAUTH_ACCESS_TOKEN`. No
/// helper: nothing calls back for a fresh token, so it is a snapshot.
#[test]
fn token_env_without_adc_presents_the_token_file_and_the_variable() -> anyhow::Result<()> {
    assert_eq!(
        expand("token_env", &[("adc", Value::Bool(false))])?,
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

/// The default, ADC: the token file for gcloud, the `gcp.adc` helper for
/// ADC, and no `GOOGLE_OAUTH_ACCESS_TOKEN`, which Terraform would prefer
/// over ADC and which never renews. Written or not, `adc = True` is one
/// presentation, so one resolution key.
#[test]
fn token_env_defaults_to_adc_and_drops_the_snapshot_variable() -> anyhow::Result<()> {
    assert_eq!(
        expand("token_env", &[])?,
        json!({
            "files": {"access-token": "${token}"},
            "env": {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}"},
            "helper": {"presenter": "gcp.adc"},
        })
    );
    assert_eq!(
        expand("token_env", &[("adc", Value::Bool(true))])?,
        expand("token_env", &[])?
    );
    // Under another configured name, the presenter is that plugin's.
    let other = functions("google")
        .into_iter()
        .find(|d| d.name == "token_env")
        .expect("token_env");
    let got = canonical(&call(&other, &[])?);
    assert_eq!(got["helper"], json!({"presenter": "google.adc"}));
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

/// `token_env` takes no argument but `adc`: another is refused, naming it.
#[test]
fn token_env_refuses_an_argument() {
    let err = expand("token_env", &[("file", s("t"))]).expect_err("an argument");
    assert!(format!("{err:#}").contains("file"), "{err:#}");
}
