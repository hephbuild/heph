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

/// `heph.auth.<name>(...)`, from a sealed registry holding `auth`'s functions
/// alone. The vendor plugins' functions and presets (`heph.<vendor>.*`,
/// a CI provider's `oidc("<vendor>.<ci>")`, …) keep their golden keys in
/// `crates/e2e/tests/e2e/credential_vendor_keys.rs`, beside the plugins.
fn call_fn(plugin: &str, name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> Value {
    let slot = hplugin::function::FunctionSlot::new();
    let mut registry = hplugin::function::FunctionRegistry::default();
    registry
        .insert(
            "auth",
            hbuiltins::plugincredential::functions::definitions(Arc::clone(&slot)),
        )
        .expect("auth functions");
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
            "cloud",
            "credentials",
            "export",
            "--format",
            "json",
        ])],
        &[],
    )
}

/// D8: every builtin source kind keeps its key bytes.
#[test]
fn auth_source_resolution_keys_are_unchanged() {
    let cases: Vec<(&str, Value)> = vec![
        ("env", call("env", vec![list(&["CI_TOKEN"])], &[])),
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
                vec![list(&["secrets", "read", "-format=json", "secret/cf"])],
                &[
                    (
                        "fields",
                        map(&[
                            ("key_id", s("data.KeyId")),
                            ("secret_key", s("data.SecretKey")),
                        ]),
                    ),
                    ("expires", s("data.Expiration")),
                    ("login", Value::List(vec![list(&["secrets", "login"])])),
                    ("runner", s("//tools/devenv:runner")),
                    ("credentials", s("//auth:secrets")),
                    ("timeout", s("30s")),
                    ("hint", s("run secrets login")),
                ],
            ),
        ),
        (
            "exec_env",
            call(
                "exec",
                vec![list(&["cloud", "whoami"])],
                &[(
                    "env",
                    map(&[("TOOL_CONFIG", s("${workspace}/tools/cloud/config"))]),
                )],
            ),
        ),
        (
            "passthrough",
            call(
                "passthrough",
                vec![],
                &[
                    ("paths", map(&[("config", s("~/.cluster/config"))])),
                    ("env", map(&[("CLUSTER_CONFIG", s("${file:config}"))])),
                ],
            ),
        ),
        (
            "oidc_generic",
            call("oidc", vec![s("auth.generic")], &[("audience", s("aud"))]),
        ),
        // A delegation: the bare declaration. A producer adds its definition
        // ([`golden_key_for_a_producer_source`]).
        ("target", s("//auth:minted")),
    ];
    check(cases, GOLDEN_SOURCES);
}

/// §1: a component source (a dotted kind) keys on its whole declaration,
/// its config's maps sorted by an explicit walk: written in any order, the
/// key is this one. The generation a signing-in source adds beside the
/// parents is `generic_component_key_folds_the_generation` in
/// `crates/e2e/tests/e2e/credential_sign_in.rs`.
#[test]
fn generic_component_resolution_key() {
    let unsorted = map(&[
        ("kind", s("vendor.account")),
        (
            "config",
            map(&[
                ("start", s("https://x/start")),
                ("account", s("111")),
                ("nested", map(&[("z", s("1")), ("a", s("2"))])),
            ]),
        ),
        ("tools", list(&["//tools:cli"])),
    ]);
    let sorted = map(&[
        ("kind", s("vendor.account")),
        (
            "config",
            map(&[
                ("account", s("111")),
                ("nested", map(&[("a", s("2")), ("z", s("1"))])),
                ("start", s("https://x/start")),
            ]),
        ),
        ("tools", list(&["//tools:cli"])),
    ]);
    check(
        vec![
            ("component_unsorted", unsorted),
            ("component_sorted", sorted),
        ],
        &[
            ("component_unsorted", "f87488480740d647"),
            ("component_sorted", "f87488480740d647"),
        ],
    );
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

/// A producer whose dependency closure uses credentials folds each one's key
/// after the chain's, as `producer-credential:<addr>:<key>:<digest>` by
/// address, the digest over its presentation and the targets that use it. It
/// moved once, on purpose, from [`GOLDEN_PRODUCER`]'s shape (the chain's keys
/// alone), when those credentials joined the key (D22), and again, on
/// purpose, when that digest did. A producer whose closure uses none keeps
/// [`GOLDEN_PRODUCER`].
#[test]
fn golden_key_for_a_producer_whose_closure_uses_credentials() {
    let config = producer_config_key(config_of(&s("//auth:minted")), "bash", &[0xde, 0xad]);
    let cred = hmodel::htaddr::parse_addr("//auth:g").expect("addr");
    let key_under = |g_key: &str| {
        crate::engine::credential_store::resolution_key(
            "//auth:cred",
            &config,
            &[super::producer_credential_parent(
                &cred,
                g_key,
                PRESENT,
                &[used_by("//auth:mint", 0)],
            )],
        )
    };
    let key = key_under("0123456789abcdef");
    assert_eq!(
        super::producer_credential_parent(
            &cred,
            "0123456789abcdef",
            PRESENT,
            &[used_by("//auth:mint", 0)]
        ),
        GOLDEN_PRODUCER_CREDENTIAL_PARENT
    );
    assert_eq!(
        key, GOLDEN_PRODUCER_WITH_CREDENTIAL,
        "a producer's resolution key moved"
    );
    assert_ne!(
        key,
        crate::engine::credential_store::resolution_key("//auth:cred", &config, &[]),
        "the closure's credentials are keyed"
    );
    assert_ne!(key, key_under("fedcba9876543210"), "another identity there");
}

/// How `//auth:g` is presented in these rows.
const PRESENT: &str = r#"{"env":{"G":"${token}"},"files":{},"helper":null}"#;

fn used_by(consumer: &str, position: usize) -> super::CredentialUse {
    super::CredentialUse {
        consumer: consumer.to_string(),
        position,
        origin_id: format!("credential|{position}"),
    }
}

// Captured when what uses each of a producer's closure credentials joined its
// key.
const GOLDEN_PRODUCER_CREDENTIAL_PARENT: &str =
    "producer-credential://auth:g:0123456789abcdef:d8dd9640e6a20648";
const GOLDEN_PRODUCER_WITH_CREDENTIAL: &str = "34b4ad652978f955";

/// What a closure credential's part of the key tells apart, and what it does
/// not: the order the walk met its uses in.
#[test]
fn a_closure_credentials_part_binds_each_use_and_no_order() {
    let cred = hmodel::htaddr::parse_addr("//auth:g").expect("addr");
    let part = |present: &str, uses: &[super::CredentialUse]| {
        super::producer_credential_parent(&cred, "0123456789abcdef", present, uses)
    };
    let (mint, dep) = (used_by("//auth:mint", 0), used_by("//auth:dep", 0));
    let both = part(PRESENT, &[mint.clone(), dep.clone()]);
    assert_eq!(
        both,
        part(PRESENT, &[dep.clone(), mint.clone()]),
        "the order the uses were met in is not keyed"
    );
    let named = super::CredentialUse {
        origin_id: "push_credential|0".to_string(),
        ..mint.clone()
    };
    // Bytes moved from one field to the next.
    let shifted = super::CredentialUse {
        consumer: "//auth:min".to_string(),
        origin_id: "tcredential|0".to_string(),
        ..mint.clone()
    };
    let parts = [
        both,
        part(PRESENT, &[]),
        part(PRESENT, std::slice::from_ref(&mint)),
        part(PRESENT, std::slice::from_ref(&dep)),
        part(PRESENT, &[used_by("//auth:mint", 1)]),
        part(PRESENT, &[named]),
        part(PRESENT, &[shifted]),
        part("null", &[mint]),
    ];
    let distinct: std::collections::BTreeSet<&String> = parts.iter().collect();
    assert_eq!(distinct.len(), parts.len(), "each keys apart: {parts:#?}");
}

/// A producer with hashed inputs folds `producer-inputs:<digest>` of what
/// they hold last, after its closure's credentials. It moved once, on
/// purpose, from [`GOLDEN_PRODUCER_WITH_CREDENTIAL`]'s shape, when the
/// inputs joined the key; a producer with no hashed input keeps that shape.
/// It moved again, on purpose, when each input started being keyed by where
/// it is read as well as by what it holds, and once more with
/// [`GOLDEN_PRODUCER_WITH_CREDENTIAL`]: one whose closure uses no credential
/// did not move then.
/// The parts are fixed values here; what resolves them is tested end to end
/// (`crates/e2e/tests/credential.rs`, `editing_a_producers_source_file_…`,
/// and `crates/e2e/tests/e2e/credential_producer_key.rs`).
#[test]
fn golden_key_for_a_producer_with_hashed_inputs() {
    let config = producer_config_key(config_of(&s("//auth:minted")), "bash", &[0xde, 0xad]);
    let cred = hmodel::htaddr::parse_addr("//auth:g").expect("addr");
    let input = |dep: &str, record: &[u8], from| ProducerInputKey {
        consumer: "//auth:mint".to_string(),
        record: record.to_vec(),
        dep: dep.to_string(),
        from,
    };
    let inputs = vec![
        input(
            "//auth:_file_cluster.txt",
            b"deps|role|0011223344556677",
            ProducerInputFrom::Record,
        ),
        input(
            "//auth:nonce",
            b"deps|nonce",
            ProducerInputFrom::Def {
                driver: "bash".to_string(),
                hash: vec![0xca, 0xfe],
            },
        ),
    ];
    assert_eq!(
        producer_inputs_part(Vec::new()),
        None,
        "a producer with no hashed input keys without the part"
    );
    assert_eq!(
        producer_inputs_part(inputs.iter().rev().cloned().collect()),
        producer_inputs_part(inputs.clone()),
        "the order the inputs were met in is not keyed"
    );
    let part = producer_inputs_part(inputs).expect("hashed inputs give a part");
    assert_eq!(part, GOLDEN_PRODUCER_INPUTS_PART, "the inputs digest moved");
    let credential = super::producer_credential_parent(
        &cred,
        "0123456789abcdef",
        PRESENT,
        &[used_by("//auth:mint", 0)],
    );
    let key = crate::engine::credential_store::resolution_key(
        "//auth:cred",
        &config,
        &[credential.clone(), part],
    );
    assert_eq!(
        key, GOLDEN_PRODUCER_WITH_INPUTS,
        "a producer's resolution key moved"
    );
    assert_ne!(
        key,
        crate::engine::credential_store::resolution_key("//auth:cred", &config, &[credential]),
        "the inputs are keyed"
    );
}

// Captured when a producer's inputs started being keyed by where each is read.
const GOLDEN_PRODUCER_INPUTS_PART: &str = "producer-inputs:c5a937d42ad13669";
// Captured when what uses each of its closure's credentials joined its key.
const GOLDEN_PRODUCER_WITH_INPUTS: &str = "d95acee826fe0586";

/// D21: every `heph.auth.*` presentation preset, on a source, keeps its key
/// bytes, and so does every kind of literal presentation. The vendor
/// plugins' presets are pinned beside them, in
/// `crates/e2e/tests/e2e/credential_vendor_keys.rs`.
#[test]
fn golden_keys_for_every_preset_and_kind() {
    let presets: Vec<(&str, Value)> = vec![
        ("netrc", call("netrc", vec![list(&["example.com"])], &[])),
        (
            "helper_template",
            map(&[
                ("helper", s("fixture.helper")),
                ("files", map(&[("config", s("command: ${helper:command}"))])),
                ("env", map(&[("CLUSTER_CONFIG", s("${file:config}"))])),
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
    let forge = || list(&["forge", "auth", "token"]);
    let cases: Vec<(&str, Value)> = vec![
        (
            "exec_bearer",
            call("exec", vec![forge()], &[("kind", s("bearer"))]),
        ),
        (
            "exec_ttl",
            call("exec", vec![forge()], &[("ttl", s("45m"))]),
        ),
        (
            "exec_bearer_ttl",
            call(
                "exec",
                vec![forge()],
                &[("kind", s("bearer")), ("ttl", s("45m"))],
            ),
        ),
        (
            "env_bearer",
            call("env", vec![list(&["CI_TOKEN"])], &[("kind", s("bearer"))]),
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
        key_of(&call("exec", vec![forge()], &[])),
        key_of(&call("env", vec![list(&["CI_TOKEN"])], &[])),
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
/// always was, so `username = heph.auth.literal("USER")` and `username =
/// "USER"` (a path into the source's JSON) are two credentials.
#[test]
fn a_literal_and_a_path_key_differently() {
    let lit = exec_with(map(&[("username", literal("USER"))]));
    let path = exec_with(map(&[("username", s("USER"))]));
    assert_ne!(key_of(&lit), key_of(&path));
    assert!(
        config_of(&lit).contains(r#""username":{"literal":"USER"}"#),
        "{}",
        config_of(&lit)
    );
    assert!(
        config_of(&path).contains(r#""username":"USER""#),
        "{}",
        config_of(&path)
    );
}

/// T-L: literals in the resolution key. Two rows wait for a plugin source
/// kind, which no plugin ships yet: "one kind name under two plugins
/// (acme.token, other.token)" and "kinds keypair and keypair2" — both are a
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

// Captured at 432ef87b4, before the presenter seam. The rows whose fixture
// named a vendor (`env`, `exec`, `exec_full`, `exec_env`, `passthrough`) were
// recaptured once when their fixtures became vendor-neutral: the declaration
// changed, not how it is keyed. The vendor rows (a CI provider's OIDC
// source) are pinned in `crates/e2e/tests/e2e/credential_vendor_keys.rs`.
const GOLDEN_SOURCES: &[(&str, &str)] = &[
    ("env", "4b8ea2abe9a4fab9"),
    ("env_when", "d07e80eb2d21bebb"),
    ("file", "d1e750c95fe109db"),
    ("exec", "2de710cb387ab682"),
    ("exec_full", "bb49b0483fff907d"),
    ("exec_env", "289bf343f527c42d"),
    ("passthrough", "ce032af19babef32"),
    // Before stage 4 this row passed `provider` by name, which the function
    // ignores, so it keyed a CI provider's source with audience `aud`
    // (5714be054c837ca6). It now passes it positionally and keys `generic`;
    // the reference became `auth.generic` without moving the key, since the
    // declaration still named the builtin `generic` (8af5a27e27625a2f). It
    // moved once more when an `oidc` source lost `provider`, which selected
    // nothing: the material is derived from the job's environment and never
    // persisted (D22), so no stored entry is orphaned and nothing
    // re-acquires that would not have anyway.
    ("oidc_generic", "9e421288a406be85"),
    ("target", "f263b37676e3ca98"),
];

// Captured at 432ef87b4, before the presenter seam. The six presets that
// present through a helper (all but one now a vendor plugin's) moved once,
// on purpose, when a helper started naming its presenter component instead
// of a dialect (G1). Every row was recaptured once more when the source
// fixture they share and the helper template's fixture became
// vendor-neutral: the declaration changed, not how it is keyed. The vendor
// plugins' rows are pinned in `crates/e2e/tests/e2e/credential_vendor_keys.rs`.
const GOLDEN_PRESETS: &[(&str, &str)] = &[
    ("netrc", "ef127f5233287254"),
    ("helper_template", "2beee64059e768b0"),
    ("template", "1f8387b9cdf1e61d"),
];

// Captured when `kind` and the source `ttl` were added (stage 4, U1). The
// rows over an `exec` or `env` source were recaptured once when that fixture
// became vendor-neutral.
const GOLDEN_DECLARED: &[(&str, &str)] = &[
    ("exec_bearer", "b9bee4f3ebd720a3"),
    ("exec_ttl", "3cc83c01cbfeb66c"),
    ("exec_bearer_ttl", "dcdfe5e0bf13866c"),
    ("env_bearer", "8f05cf4c1b46eb01"),
    ("file_id_token_ttl", "d00c55c92e44284c"),
];
