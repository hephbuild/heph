//! Golden resolution keys.
//!
//! They cover every builtin source kind and every `heph.auth.*` preset. Each is
//! written through the functions that a BUILD file calls, and keyed the way the
//! store keys it. The expected keys belong to the store's `KEY_FORMAT` 2 and
//! must never change. When a key moves, every user must acquire that credential
//! again on upgrade, and maybe log in again. If one moves on purpose, it moves
//! once, and the release note says which credentials are acquired again.
//!
//! The helper code below may follow the code it tests. The table may not.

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

/// A source that carries its own presentation. A preset reaches the key through
/// it.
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

/// Every builtin source kind keeps its key bytes.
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

/// A component source (a dotted kind) keys on its whole declaration. An
/// explicit walk sorts its config's maps, so the order in which they are
/// written does not change the key. A source with a sign-in also adds a
/// generation beside the parents. `generic_component_key_folds_the_generation`
/// in `crates/e2e/tests/e2e/credential_sign_in.rs` tests that.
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
            ("component_unsorted", "e4ba66a424ccaecd"),
            ("component_sorted", "e4ba66a424ccaecd"),
        ],
    );
}

/// A target source whose target is a producer `P` is keyed on the declaration
/// naming `P` plus `P`'s driver and definition hash. The bare declaration is
/// the `target` row of [`GOLDEN_SOURCES`].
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

const GOLDEN_PRODUCER: &str = "6f33d8bdbd55f7c9";

/// The dependency closure of a producer can use credentials. Then each one's key
/// comes after the chain's, as `producer-credential:<addr>:<key>:<digest>`, in
/// order of address. The digest covers its presentation and the targets that
/// use it. A producer whose closure uses no credential has only the chain's
/// keys, as in [`GOLDEN_PRODUCER`].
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

const GOLDEN_PRODUCER_CREDENTIAL_PARENT: &str =
    "producer-credential://auth:g:0123456789abcdef:d8dd9640e6a20648";
const GOLDEN_PRODUCER_WITH_CREDENTIAL: &str = "66f5141d4249c75b";

/// A closure credential's part of the key changes with each of its uses, but not
/// with the order in which the walk met them.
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

/// A producer with hashed inputs adds `producer-inputs:<digest>` last, after its
/// closure's credentials. The digest covers where each input is read and what
/// it holds. A producer with no hashed input has no such part and keeps the
/// shape of [`GOLDEN_PRODUCER_WITH_CREDENTIAL`].
///
/// The parts are fixed values here. The code that resolves them is tested end to
/// end (`crates/e2e/tests/credential.rs`, `editing_a_producers_source_file_…`,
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

const GOLDEN_PRODUCER_INPUTS_PART: &str = "producer-inputs:c5a937d42ad13669";
const GOLDEN_PRODUCER_WITH_INPUTS: &str = "7ccbc5b00e608a34";

/// Every `heph.auth.*` presentation preset, on a source, keeps its key bytes,
/// and so does every kind of literal presentation. The keys of the vendor
/// plugins' presets are pinned in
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

/// A declared `kind` and a source `ttl` are part of the key. Each is pinned
/// here, and each gives another key than the same source without it, which
/// [`auth_source_resolution_keys_are_unchanged`] pins.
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

/// A literal serializes with a tag, and a field path as a bare string, which
/// keeps the keys already in stores valid. So `username =
/// heph.auth.literal("USER")` and `username = "USER"` (a path into the source's
/// JSON) are two credentials.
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

/// Declarations that look alike and must not share a resolution key, and
/// spellings of one declaration that must.
///
/// Two cases are not covered here: one kind name under two plugins (`acme.token`
/// and `other.token`), and one kind name that starts with another (`keypair` and
/// `keypair2`). Both need the `(plugin, kind)` pair that only a plugin's source
/// adds to the key.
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

    // A quote, a control byte and a non-ASCII character are escaped. Each key is
    // stable and distinct.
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

    // One field map in two insertion orders gives one key.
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

    // The request kinds follow the same rules. Below is also what their key
    // leaves out.
    const URL: &str = "https://h/t?aud=$AUD";
    let http = |named: &[(&str, Value)]| call("http", vec![s(URL)], named);
    assert_ne!(
        key_of(&http(&[("fields", map(&[("token", literal("token"))]))])),
        key_of(&http(&[("fields", map(&[("token", s("token"))]))])),
        "http: a literal and a path with the same text"
    );
    // A header map in two orders gives one key, for both http and socket.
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
    // `probe` and `timeout` decide when and how long, not which material, so
    // neither changes the key.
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

// The vendor rows (a CI provider's OIDC source) are pinned in
// `crates/e2e/tests/e2e/credential_vendor_keys.rs`.
const GOLDEN_SOURCES: &[(&str, &str)] = &[
    ("env", "4937cc669b9693f8"),
    ("env_when", "a340d2f01c3f4bc4"),
    ("file", "b3676fe18e8ab4e7"),
    ("exec", "9efbd154e7297f8e"),
    ("exec_full", "8d3bcf09d69a6855"),
    ("exec_env", "a9600175aa1831cc"),
    ("passthrough", "3e36440b07da4745"),
    ("oidc_generic", "332e904fb4fa31d4"),
    ("target", "e6911e67a25153a2"),
];

// The vendor plugins' rows are pinned in
// `crates/e2e/tests/e2e/credential_vendor_keys.rs`.
const GOLDEN_PRESETS: &[(&str, &str)] = &[
    ("netrc", "b4032e725356f4bb"),
    ("helper_template", "9d73c2d5db609173"),
    ("template", "6009a50535fb2b37"),
];

// Sources that declare a `kind`, a `ttl`, or both.
const GOLDEN_DECLARED: &[(&str, &str)] = &[
    ("exec_bearer", "9df0483dd4d7c16c"),
    ("exec_ttl", "740f8b14b5b8b461"),
    ("exec_bearer_ttl", "c1bddf9207ff55ff"),
    ("env_bearer", "b133b50f2748d2dc"),
    ("file_id_token_ttl", "943413adea389298"),
];
