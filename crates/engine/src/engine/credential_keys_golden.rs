//! Golden resolution keys (D8, D21).
//!
//! Every builtin source kind and every `heph.auth.*` preset, written the way a
//! BUILD file writes it, through the functions a BUILD file calls, and keyed
//! the way the store keys it. The expected keys were captured from the code
//! **before** sources and presenters became plugin components and must never
//! change: a moved key is a forced re-acquire (and maybe a re-login) for every
//! user on upgrade. If one moves on purpose, it moves once, and the release
//! note says which credentials re-acquire. The helper presets moved once, when
//! a helper started naming its presenter component (see `GOLDEN_PRESETS`).
//!
//! The plumbing below may follow the code; the table may not.

use super::*;
use hcore::htvalue::Value;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome};

pub(super) fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

pub(super) fn list(vs: &[&str]) -> Value {
    Value::List(vs.iter().map(|v| s(v)).collect())
}

pub(super) fn map(pairs: &[(&str, Value)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// `heph.auth.<name>(...)`, as a BUILD file calls it.
pub(super) fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> Value {
    call_fn("auth", name, positional, named)
}

/// `heph.<plugin>.<name>(...)`, from a sealed registry holding `auth`'s
/// functions and `gh`'s: `heph.auth.oidc("github_actions")` calls
/// `heph.gh.actions_id_token` through it (D7).
pub(super) fn call_fn(
    plugin: &str,
    name: &str,
    positional: Vec<Value>,
    named: &[(&str, Value)],
) -> Value {
    let slot = hplugin::function::FunctionSlot::new();
    let mut registry = hplugin::function::FunctionRegistry::default();
    registry
        .insert(
            "auth",
            hbuiltins::plugincredential::functions::definitions(Arc::clone(&slot)),
        )
        .expect("auth functions");
    registry
        .insert("gh", hplugin_gh::credential::functions("gh"))
        .expect("gh functions");
    let registry = Arc::new(registry);
    slot.seal(&registry);
    let f = registry
        .get(plugin, name)
        .unwrap_or_else(|| panic!("no function heph.{plugin}.{name}"))
        .func
        .clone();
    let args = FnArgs {
        positional,
        named: named
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    };
    let out = futures::executor::block_on(async move {
        f.call(
            &FnCallContext {
                pkg: "auth",
                root: Path::new("/ws"),
            },
            args,
        )
        .await
        .and_then(FnOutcome::into_value_only)
    });
    drop(registry);
    out.unwrap_or_else(|e| panic!("heph.{plugin}.{name}: {e:#}"))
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
                vec![s("github_actions")],
                &[("audience", s("sts.amazonaws.com"))],
            ),
        ),
        (
            "oidc_generic",
            call("oidc", vec![s("generic")], &[("audience", s("aud"))]),
        ),
        // A delegation: the bare declaration. A producer adds its definition
        // ([`golden_key_for_a_producer_source`]).
        ("target", s("//auth:minted")),
    ];
    check(cases, GOLDEN_SOURCES);
}

/// A target source whose target is a producer `P` is keyed on the declaration
/// naming `P` plus `P`'s driver and definition hash. It moved once, on
/// purpose, from the bare declaration (the `target` row of
/// [`GOLDEN_SOURCES`]), when `P`'s definition joined the key.
#[test]
fn golden_key_for_a_producer_source() {
    let key_with = |driver: &str, hash: &[u8]| {
        crate::engine::credential_store::resolution_key(
            "//auth:cred",
            &producer_config_key(config_of(&s("//auth:minted")), driver, hash),
            &[],
        )
    };
    let key = key_with("bash", &[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(key, GOLDEN_PRODUCER, "a producer's resolution key moved");
    assert_ne!(key, key_of(&s("//auth:minted")), "the definition is keyed");
    assert_ne!(
        key,
        key_with("bash", &[0xde, 0xad, 0xbe, 0xee]),
        "another definition"
    );
    assert_ne!(
        key,
        key_with("exec", &[0xde, 0xad, 0xbe, 0xef]),
        "another driver"
    );
}

// Captured when the producer's definition joined its key.
const GOLDEN_PRODUCER: &str = "637d8e2f1fb54ced";

/// D7, D3: `heph.auth.oidc("github_actions", audience = a)` is
/// `heph.gh.actions_id_token(audience = a)`, and both are the `heph.auth.http`
/// source a BUILD file could write by hand: one declaration, one key.
#[test]
fn oidc_github_actions_maps_to_the_gh_http_source() {
    let aud = s("api://a b/$x");
    let legacy = call(
        "oidc",
        vec![s("github_actions")],
        &[("audience", aud.clone())],
    );
    let default = call("oidc", vec![], &[("audience", aud.clone())]);
    let gh = call_fn("gh", "actions_id_token", vec![], &[("audience", aud)]);
    let by_hand = call(
        "http",
        vec![s(
            "$ACTIONS_ID_TOKEN_REQUEST_URL&audience=api%3A%2F%2Fa%20b%2F%24x",
        )],
        &[
            (
                "headers",
                map(&[("Authorization", s("Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"))]),
            ),
            ("fields", map(&[("id_token", s("value"))])),
            ("expires", map(&[("jwt_exp", s("value"))])),
            ("kind", s("id_token")),
            ("when", s("env:GITHUB_ACTIONS")),
            (
                "hint",
                s("add `permissions: { id-token: write }` to the job"),
            ),
        ],
    );
    assert_eq!(legacy, gh);
    assert_eq!(default, gh);
    assert_eq!(key_of(&legacy), key_of(&by_hand));
    assert_eq!(key_of(&gh), key_of(&by_hand));
}

/// Q1 (b): `heph.gh.present()` is `heph.auth.github()`, so a credential
/// that switches spelling keeps its key.
#[test]
fn gh_present_keys_like_auth_github() {
    let gh = call_fn("gh", "present", vec![], &[]);
    let auth = call("github", vec![], &[]);
    assert_eq!(gh, auth);
    assert_eq!(
        key_of(&with_present(exec_source(), gh)),
        key_of(&with_present(exec_source(), auth))
    );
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
                ("helper", s("k8s.kubernetes")),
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

/// D4, D8: a declared `kind` and a source `ttl` are part of the key, each
/// pinned here, and each moves the key from the same source without it
/// (whose own bytes [`auth_source_resolution_keys_are_unchanged`] pins).
#[test]
fn golden_keys_for_declared_kinds_and_source_ttls() {
    let gh = || list(&["gh", "auth", "token"]);
    let cases: Vec<(&str, Value)> = vec![
        (
            "exec_bearer",
            call("exec", vec![gh()], &[("kind", s("bearer"))]),
        ),
        ("exec_ttl", call("exec", vec![gh()], &[("ttl", s("45m"))])),
        (
            "exec_bearer_ttl",
            call(
                "exec",
                vec![gh()],
                &[("kind", s("bearer")), ("ttl", s("45m"))],
            ),
        ),
        (
            "env_bearer",
            call(
                "env",
                vec![list(&["GITHUB_TOKEN"])],
                &[("kind", s("bearer"))],
            ),
        ),
        (
            "file_id_token_ttl",
            call(
                "file",
                vec![s("~/.svc/token")],
                &[("kind", s("id_token")), ("ttl", s("10m"))],
            ),
        ),
    ];
    let bare = [
        key_of(&call("exec", vec![gh()], &[])),
        key_of(&call("env", vec![list(&["GITHUB_TOKEN"])], &[])),
        key_of(&call("file", vec![s("~/.svc/token")], &[])),
    ];
    for (name, source) in &cases {
        assert!(!bare.contains(&key_of(source)), "{name} keys as undeclared");
    }
    check(cases, GOLDEN_DECLARED);
}

/// `heph.auth.exec(["sh"], fields = fields)`.
fn exec_with(fields: Value) -> Value {
    call("exec", vec![list(&["sh"])], &[("fields", fields)])
}

/// `heph.auth.literal(v)`.
fn literal(v: &str) -> Value {
    call("literal", vec![s(v)], &[])
}

/// The source's key config, as the store serializes it before hashing.
fn config_of(source: &Value) -> String {
    let decl = SourceDecl::parse(source).unwrap_or_else(|e| panic!("parse {source:?}: {e:#}"));
    source_config_key(&decl, Path::new("/ws")).expect("source config key")
}

/// D21: a literal serializes tagged, a field path as the bare string it
/// always was, so `username = heph.auth.literal("AWS")` and `username =
/// "AWS"` (a path into the source's JSON) are two credentials.
#[test]
fn a_literal_and_a_path_key_differently() {
    let lit = exec_with(map(&[("username", literal("AWS"))]));
    let path = exec_with(map(&[("username", s("AWS"))]));
    assert_ne!(key_of(&lit), key_of(&path));
    assert!(
        config_of(&lit).contains(r#""username":{"literal":"AWS"}"#),
        "{}",
        config_of(&lit)
    );
    assert!(
        config_of(&path).contains(r#""username":"AWS""#),
        "{}",
        config_of(&path)
    );
}

/// T-L: literals in the resolution key. Two rows wait for a plugin source
/// kind, which no plugin ships yet: "one kind name under two plugins
/// (acme.token, other.token)" and "kinds aws and aws2" — both are a
/// `(plugin, kind)` pair in the key, and only a non-builtin source adds one.
/// The last row, every builtin kind and preset keeping its bytes, is
/// [`auth_source_resolution_keys_are_unchanged`] and
/// [`golden_keys_for_every_preset_and_kind`].
#[test]
fn resolution_key_adversarial() {
    // The literal "token" against the field path `token`.
    assert_ne!(
        key_of(&exec_with(map(&[("token", literal("token"))]))),
        key_of(&exec_with(map(&[("token", s("token"))]))),
        "a literal and a path with the same text"
    );

    // A path spelled like the tag cannot pass for it: it stays one string.
    let spelled = exec_with(map(&[("token", s(r#"{"literal":"x"}"#))]));
    let tagged = exec_with(map(&[("token", literal("x"))]));
    assert_ne!(
        key_of(&spelled),
        key_of(&tagged),
        "a path spelled as the tag"
    );

    // Quote, control byte, non-ASCII: escaped, stable, each distinct.
    let odd = ["a\"b", "a\u{1}b", "a\u{e9}b", "a\\b", "ab"];
    let keys: Vec<String> = odd
        .iter()
        .map(|v| {
            let source = exec_with(map(&[("username", literal(v)), ("token", s("t"))]));
            let key = key_of(&source);
            assert_eq!(key, key_of(&source), "{v:?}: the same bytes on every run");
            key
        })
        .collect();
    let distinct: std::collections::BTreeSet<&String> = keys.iter().collect();
    assert_eq!(
        distinct.len(),
        odd.len(),
        "each literal keys apart: {keys:?}"
    );
    for v in ["a\"b", "a\u{1}b"] {
        let config = config_of(&exec_with(map(&[("username", literal(v))])));
        assert!(!config.contains(v), "{v:?} is escaped: {config}");
    }

    // An empty literal is not the field being absent.
    assert_ne!(
        key_of(&exec_with(map(&[
            ("username", literal("")),
            ("token", s("t"))
        ]))),
        key_of(&exec_with(map(&[("token", s("t"))]))),
        "an empty literal"
    );

    // One field map in two insertion orders: one key.
    let fields: Vec<(String, Value)> = (0..16)
        .map(|i| {
            let v = if i % 2 == 0 {
                literal(&format!("v{i}"))
            } else {
                s(&format!("p{i}"))
            };
            (format!("f{i}"), v)
        })
        .collect();
    let forward = Value::Map(fields.iter().cloned().collect());
    let backward = Value::Map(fields.into_iter().rev().collect());
    assert_eq!(
        key_of(&exec_with(forward)),
        key_of(&exec_with(backward)),
        "fields serialize sorted"
    );

    // The request kinds: the same rules, and what the key leaves out.
    const URL: &str = "https://h/t?aud=$AUD";
    let http = |named: &[(&str, Value)]| call("http", vec![s(URL)], named);
    assert_ne!(
        key_of(&http(&[("fields", map(&[("token", literal("token"))]))])),
        key_of(&http(&[("fields", map(&[("token", s("token"))]))])),
        "http: a literal and a path with the same text"
    );
    // A header map in two orders: one key, for http and socket alike.
    let headers: Vec<(String, Value)> = (0..16)
        .map(|i| (format!("X-H{i}"), s(&format!("v{i} $V{i}"))))
        .collect();
    let forward = Value::Map(headers.iter().cloned().collect());
    let backward = Value::Map(headers.iter().rev().cloned().collect());
    assert_eq!(
        key_of(&http(&[("headers", forward.clone())])),
        key_of(&http(&[("headers", backward.clone())])),
        "http headers serialize sorted"
    );
    let socket = |named: &[(&str, Value)]| call("socket", vec![s("/run/s.sock")], named);
    let request = |headers: Value| {
        map(&[
            ("method", s("POST")),
            ("path", s("/t")),
            ("headers", headers),
            ("body", s("{}")),
        ])
    };
    assert_eq!(
        key_of(&socket(&[("request", request(forward))])),
        key_of(&socket(&[("request", request(backward))])),
        "socket headers serialize sorted"
    );
    // `probe` and `timeout` decide when and how long, not which material:
    // neither moves the key.
    let plain = key_of(&http(&[]));
    assert_eq!(plain, key_of(&http(&[("probe", s("connect"))])), "probe");
    assert_eq!(plain, key_of(&http(&[("timeout", s("5s"))])), "timeout");
    assert_eq!(
        key_of(&socket(&[])),
        key_of(&socket(&[("timeout", s("5s"))])),
        "socket timeout"
    );
    // The template is keyed unexpanded: a `$NAME` is not its value, and
    // `$$` is not `$`.
    for other in ["https://h/t?aud=/home/u", "https://h/t?aud=$$AUD"] {
        assert_ne!(plain, key_of(&call("http", vec![s(other)], &[])), "{other}");
    }
}

/// `heph.<plugin>.<name>(...)` of a vendor plugin, as a BUILD file calls it:
/// the arguments checked against its signature, defaults filled in.
pub(super) fn vendor_call(
    defs: Vec<hplugin::function::PluginFnDef>,
    name: &str,
    named: &[(&str, Value)],
) -> Value {
    let d = defs
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no vendor function {name}"));
    let (positional, named) = d
        .signature
        .validate_args(
            name,
            vec![],
            named
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
        .unwrap_or_else(|e| panic!("{name}: {e:#}"));
    futures::executor::block_on(d.func.call(
        &FnCallContext {
            pkg: "auth",
            root: Path::new("/ws"),
        },
        FnArgs { positional, named },
    ))
    .and_then(FnOutcome::into_value_only)
    .unwrap_or_else(|e| panic!("{name}: {e:#}"))
}

/// D3: a vendor function expands to the `heph.auth.exec(...)` an author
/// would write by hand (docs/CREDENTIALS.md writes each one out), "and so does
/// its key": the dicts are equal and the resolution keys are the same bytes.
#[test]
fn vendor_functions_key_as_the_hand_written_exec() {
    let aws = || hplugin_aws::functions::functions("aws");
    let cases: Vec<(&str, Value, Value)> = vec![
        (
            "aws.sso_profile",
            vendor_call(
                aws(),
                "sso_profile",
                &[("profile", s("main")), ("tool", s("//tools:aws"))],
            ),
            call(
                "exec",
                vec![list(&[
                    "aws",
                    "configure",
                    "export-credentials",
                    "--profile",
                    "main",
                    "--format",
                    "process",
                ])],
                &[
                    (
                        "fields",
                        map(&[
                            ("access_key_id", s("AccessKeyId")),
                            ("secret_access_key", s("SecretAccessKey")),
                            ("session_token", s("SessionToken")),
                        ]),
                    ),
                    ("expires", s("Expiration")),
                    ("kind", s("aws")),
                    (
                        "login",
                        Value::List(vec![list(&["aws", "sso", "login", "--profile", "main"])]),
                    ),
                    ("tools", list(&["//tools:aws"])),
                    (
                        "present",
                        call("aws_process", vec![], &[("profile", s("main"))]),
                    ),
                ],
            ),
        ),
        (
            "aws.ecr_login",
            vendor_call(
                aws(),
                "ecr_login",
                &[
                    ("tool", s("//tools:aws")),
                    (
                        "registry",
                        s("111111111111.dkr.ecr.eu-west-1.amazonaws.com"),
                    ),
                ],
            ),
            call(
                "exec",
                vec![list(&[
                    "aws",
                    "ecr",
                    "get-login-password",
                    "--region",
                    "eu-west-1",
                ])],
                &[
                    ("fields", map(&[("username", literal("AWS"))])),
                    ("kind", s("basic")),
                    ("ttl", s("11h")),
                    ("tools", list(&["//tools:aws"])),
                ],
            ),
        ),
        (
            "gcp.access_token",
            vendor_call(
                hplugin_gcp::functions::functions("gcp"),
                "access_token",
                &[("tool", s("//tools:gcloud"))],
            ),
            call(
                "exec",
                vec![list(&[
                    "gcloud",
                    "config",
                    "config-helper",
                    "--format=json",
                ])],
                &[
                    ("fields", map(&[("token", s("credential.access_token"))])),
                    ("expires", s("credential.token_expiry")),
                    ("kind", s("bearer")),
                    ("ttl", s("45m")),
                    (
                        "login",
                        Value::List(vec![list(&["gcloud", "auth", "login"])]),
                    ),
                    ("tools", list(&["//tools:gcloud"])),
                ],
            ),
        ),
    ];
    for (name, vendor, by_hand) in cases {
        assert_eq!(vendor, by_hand, "{name}: the expansion");
        assert_eq!(key_of(&vendor), key_of(&by_hand), "{name}: the key");
    }
}

/// D3: `heph.gcp.token_env()` is the template presentation
/// docs/CREDENTIALS.md writes out, and a source presenting it keys as one
/// presenting the template by hand. The key is pinned: moving it re-acquires
/// every credential that presents it.
#[test]
fn gcp_token_env_keys_as_the_hand_written_template() {
    let vendor = vendor_call(hplugin_gcp::functions::functions("gcp"), "token_env", &[]);
    let by_hand = map(&[
        ("files", map(&[("access-token", s("${token}"))])),
        (
            "env",
            map(&[
                ("GOOGLE_OAUTH_ACCESS_TOKEN", s("${token}")),
                ("CLOUDSDK_AUTH_ACCESS_TOKEN_FILE", s("${file:access-token}")),
            ]),
        ),
    ]);
    assert_eq!(vendor, by_hand, "the expansion");
    let access_token = || {
        vendor_call(
            hplugin_gcp::functions::functions("gcp"),
            "access_token",
            &[("tool", s("//tools:gcloud"))],
        )
    };
    check(
        vec![
            ("gcp_token_env", with_present(access_token(), vendor)),
            (
                "gcp_token_env_by_hand",
                with_present(access_token(), by_hand),
            ),
        ],
        GOLDEN_VENDOR_PRESENTATIONS,
    );
}

// Captured when `heph.gcp.token_env` was added (stage 4, U6).
const GOLDEN_VENDOR_PRESENTATIONS: &[(&str, &str)] = &[
    ("gcp_token_env", "383780d271338e6a"),
    ("gcp_token_env_by_hand", "383780d271338e6a"),
];

// Captured at 432ef87b4, before the presenter seam.
const GOLDEN_SOURCES: &[(&str, &str)] = &[
    ("env", "14b1c4850f85ad6a"),
    ("env_when", "d07e80eb2d21bebb"),
    ("file", "d1e750c95fe109db"),
    ("exec", "f7bfe7c1ce4a23ec"),
    ("exec_full", "5f861db876f3ad0c"),
    ("exec_env", "810b9ced79eca5ec"),
    ("passthrough", "00ab9c5bb809bf9d"),
    // Moved once in stage 4 (D7, D21, Q7): `oidc("github_actions")` is now
    // `heph.gh.actions_id_token`'s `http` source, so its declaration (and so
    // its key) is the request itself. Was 6f2347c38ce69880. The material is
    // minted from the job's environment and never stored (D22), so the move
    // costs nothing beyond the mint every run does anyway.
    //
    // Moved again by refresh-ahead R-D11: the source now declares
    // `expires = {"jwt_exp": "value"}`, which is part of the declaration and
    // so of the key. Was e9e00ce01d424d15. Never stored (D22), so again
    // nobody re-acquires anything they had.
    ("oidc_github_actions", "bf4e48fc4f76803f"),
    // Before stage 4 this row passed `provider` by name, which the function
    // ignores, so it keyed `github_actions` with audience `aud`
    // (5714be054c837ca6). It now passes it positionally and keys `generic`.
    ("oidc_generic", "8af5a27e27625a2f"),
    ("target", "f263b37676e3ca98"),
];

// Captured at 432ef87b4, before the presenter seam. The six presets that
// present through a helper moved once, on purpose, when a helper started
// naming its presenter component instead of a dialect (G1): `aws_process`,
// `aws_process_profile`, `github`, `docker`, `git`, `kubernetes_template`.
const GOLDEN_PRESETS: &[(&str, &str)] = &[
    ("aws_process", "8ac381c2e2b60abb"),
    ("aws_process_profile", "4729cb7cf79493d5"),
    ("aws_web_identity", "124dff42b3fee873"),
    ("gcp", "c813711f2b2d7d12"),
    ("azure_workload", "3a2adb4a93104190"),
    ("github", "ca541aedc018f6d4"),
    ("docker", "2b5d7cd738bd5958"),
    ("git", "c2ac6cd2a87ba66a"),
    ("netrc", "f1105a47eb7da1ec"),
    ("kubernetes_template", "b914030c56d3d630"),
    ("template", "7a170d1f65a9017b"),
];

// Captured when `kind` and the source `ttl` were added (stage 4, U1).
const GOLDEN_DECLARED: &[(&str, &str)] = &[
    ("exec_bearer", "2dfba2051ea7e82b"),
    ("exec_ttl", "7dcf7e91f58a0faa"),
    ("exec_bearer_ttl", "b2757d7b1b37b8e0"),
    ("env_bearer", "0415e1e20cc03e80"),
    ("file_id_token_ttl", "d00c55c92e44284c"),
];
