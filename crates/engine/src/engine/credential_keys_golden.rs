//! Golden resolution keys (D8, D21).
//!
//! Every builtin source kind and every `heph.auth.*` preset, written the way a
//! BUILD file writes it, through the functions a BUILD file calls, and keyed
//! the way the store keys it. The expected keys were captured from the code
//! **before** sources and presenters became plugin components and must never
//! change: a moved key is a forced re-acquire (and maybe a re-login) for every
//! user on upgrade. If one moves on purpose, it moves once, and the release
//! note says which credentials re-acquire.
//!
//! The plumbing below may follow the code; the table may not.

use super::*;
use hcore::htvalue::Value;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome};

fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

fn list(vs: &[&str]) -> Value {
    Value::List(vs.iter().map(|v| s(v)).collect())
}

fn map(pairs: &[(&str, Value)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// `heph.auth.<name>(...)`, as a BUILD file calls it.
fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> Value {
    let defs = hbuiltins::plugincredential::functions::definitions();
    let d = defs
        .iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no function heph.auth.{name}"));
    let args = FnArgs {
        positional,
        named: named
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    };
    let f = d.func.clone();
    futures::executor::block_on(async move {
        f.call(
            &FnCallContext {
                pkg: "auth",
                root: Path::new("/ws"),
            },
            args,
        )
        .await
        .and_then(FnOutcome::into_value_only)
    })
    .unwrap_or_else(|e| panic!("heph.auth.{name}: {e:#}"))
}

/// The key the store files a source's material under, for `//auth:cred` in
/// the workspace `/ws` with no parent credentials.
fn key_of(source: &Value) -> String {
    let decl = SourceDecl::parse(source).unwrap_or_else(|e| panic!("parse {source:?}: {e:#}"));
    let config = source_config_key(&decl, Path::new("/ws")).expect("source config key");
    crate::engine::credential_store::resolution_key("//auth:cred", &config, &[])
}

/// A source carrying a per-source presentation: what a preset reaches the key
/// through.
fn with_present(mut source: Value, present: Value) -> Value {
    if let Value::Map(m) = &mut source {
        m.insert("present".to_string(), present);
    }
    source
}

fn check(cases: Vec<(&'static str, Value)>, golden: &[(&str, &str)]) {
    let got: Vec<(&str, String)> = cases.iter().map(|(n, v)| (*n, key_of(v))).collect();
    let mismatched: Vec<String> = got
        .iter()
        .zip(golden.iter().map(Some).chain(std::iter::repeat(None)))
        .filter(|((n, k), want)| *want != Some(&(*n, k.as_str())))
        .map(|((n, k), _)| format!("(\"{n}\", \"{k}\"),"))
        .collect();
    assert!(
        mismatched.is_empty() && got.len() == golden.len(),
        "resolution keys moved; a moved key forces every user to re-acquire. Actual:\n{}",
        got.iter()
            .map(|(n, k)| format!("(\"{n}\", \"{k}\"),"))
            .collect::<Vec<_>>()
            .join("\n")
    );
}

fn exec_source() -> Value {
    call(
        "exec",
        vec![list(&[
            "aws",
            "configure",
            "export-credentials",
            "--format",
            "process",
        ])],
        &[],
    )
}

/// D8: every builtin source kind keeps its key bytes.
#[test]
fn auth_source_resolution_keys_are_unchanged() {
    let cases: Vec<(&str, Value)> = vec![
        ("env", call("env", vec![list(&["GITHUB_TOKEN"])], &[])),
        (
            "env_when",
            call("env", vec![list(&["A", "B"])], &[("when", s("ci"))]),
        ),
        (
            "file",
            call(
                "file",
                vec![s("~/.config/svc/creds.json")],
                &[
                    ("fields", map(&[("token", s("access_token"))])),
                    ("expires", s("expires_at")),
                ],
            ),
        ),
        ("exec", exec_source()),
        (
            "exec_full",
            call(
                "exec",
                vec![list(&["vault", "read", "-format=json", "secret/cf"])],
                &[
                    (
                        "fields",
                        map(&[
                            ("access_key_id", s("data.AccessKeyId")),
                            ("secret_access_key", s("data.SecretAccessKey")),
                        ]),
                    ),
                    ("expires", s("data.Expiration")),
                    ("login", Value::List(vec![list(&["vault", "login"])])),
                    ("runner", s("//tools/devenv:runner")),
                    ("credentials", s("//auth:vault")),
                    ("timeout", s("30s")),
                    ("hint", s("run vault login")),
                ],
            ),
        ),
        (
            "exec_env",
            call(
                "exec",
                vec![list(&["aws", "sts", "get-caller-identity"])],
                &[(
                    "env",
                    map(&[("AWS_CONFIG_FILE", s("${workspace}/tools/aws/config"))]),
                )],
            ),
        ),
        (
            "passthrough",
            call(
                "passthrough",
                vec![],
                &[
                    ("paths", map(&[("kubeconfig", s("~/.kube/config"))])),
                    ("env", map(&[("KUBECONFIG", s("${file:kubeconfig}"))])),
                ],
            ),
        ),
        (
            "oidc_github_actions",
            call(
                "oidc",
                vec![],
                &[
                    ("provider", s("github_actions")),
                    ("audience", s("sts.amazonaws.com")),
                ],
            ),
        ),
        (
            "oidc_generic",
            call(
                "oidc",
                vec![],
                &[("provider", s("generic")), ("audience", s("aud"))],
            ),
        ),
        // No provider-less case: `heph.auth.oidc` detects the CI it runs
        // under at call time, so its key depends on the host by design.
        ("target", s("//auth:minted")),
    ];
    check(cases, GOLDEN_SOURCES);
}

/// D21: every `heph.auth.*` presentation preset, on a source, keeps its key
/// bytes, and so does every kind of literal presentation.
#[test]
fn golden_keys_for_every_preset_and_kind() {
    let presets: Vec<(&str, Value)> = vec![
        ("aws_process", call("aws_process", vec![], &[])),
        (
            "aws_process_profile",
            call(
                "aws_process",
                vec![],
                &[("profile", s("ecr")), ("default", Value::Bool(true))],
            ),
        ),
        (
            "aws_web_identity",
            call(
                "aws_web_identity",
                vec![],
                &[("role", s("arn:aws:iam::1:role/deployer"))],
            ),
        ),
        (
            "gcp",
            call(
                "gcp",
                vec![],
                &[
                    ("audience", s("//iam.googleapis.com/projects/1/pool")),
                    ("impersonate", s("sa@p.iam.gserviceaccount.com")),
                ],
            ),
        ),
        (
            "azure_workload",
            call(
                "azure_workload",
                vec![],
                &[("client_id", s("cid")), ("tenant_id", s("tid"))],
            ),
        ),
        ("github", call("github", vec![], &[])),
        ("docker", call("docker", vec![list(&["ghcr.io"])], &[])),
        ("git", call("git", vec![list(&["github.com"])], &[])),
        ("netrc", call("netrc", vec![list(&["example.com"])], &[])),
        (
            "kubernetes_template",
            map(&[
                ("helper", map(&[("dialect", s("kubernetes"))])),
                (
                    "files",
                    map(&[("kubeconfig", s("command: ${helper:command}"))]),
                ),
                ("env", map(&[("KUBECONFIG", s("${file:kubeconfig}"))])),
            ]),
        ),
        (
            "template",
            map(&[
                ("env", map(&[("TOKEN", s("${token}"))])),
                ("files", map(&[("t", s("${token}"))])),
            ]),
        ),
    ];
    let cases = presets
        .into_iter()
        .map(|(n, p)| (n, with_present(exec_source(), p)))
        .collect();
    check(cases, GOLDEN_PRESETS);
}

// Captured at 432ef87b4, before the presenter seam.
const GOLDEN_SOURCES: &[(&str, &str)] = &[
    ("env", "14b1c4850f85ad6a"),
    ("env_when", "d07e80eb2d21bebb"),
    ("file", "d1e750c95fe109db"),
    ("exec", "f7bfe7c1ce4a23ec"),
    ("exec_full", "5f861db876f3ad0c"),
    ("exec_env", "810b9ced79eca5ec"),
    ("passthrough", "00ab9c5bb809bf9d"),
    ("oidc_github_actions", "6f2347c38ce69880"),
    ("oidc_generic", "5714be054c837ca6"),
    ("target", "f263b37676e3ca98"),
];

// Captured at 432ef87b4, before the presenter seam.
const GOLDEN_PRESETS: &[(&str, &str)] = &[
    ("aws_process", "137a8a09b33b1e8c"),
    ("aws_process_profile", "a042e7ad5d053ce2"),
    ("aws_web_identity", "124dff42b3fee873"),
    ("gcp", "c813711f2b2d7d12"),
    ("azure_workload", "3a2adb4a93104190"),
    ("github", "b94020ed5c79e879"),
    ("docker", "5ff683b95a65f5cd"),
    ("git", "f15ad0ba35dedd77"),
    ("netrc", "f1105a47eb7da1ec"),
    ("kubernetes_template", "b37986b4ce8985ca"),
    ("template", "7a170d1f65a9017b"),
];
