//! Golden resolution keys of the vendor plugins' functions and presets. They
//! are not in the engine's unit tests, because the generic engine must not
//! depend on the vendor plugins. The keys are the engine's own
//! (`source_config_key`, then `resolution_key`), for `//auth:cred` in the
//! workspace `/ws` with no parent credentials.
//!
//! The tables below hold the keys of the credential store's `KEY_FORMAT` 2.
//! When a key moves, every user must acquire again on upgrade, and maybe log in
//! again. So the helper code below may follow the code it calls, but the tables
//! must not change.
#![expect(
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use hcore::htvalue::Value;
use hplugin::function::{FnArgs, FnCallContext, FnOutcome};
use std::path::Path;
use std::sync::Arc;

pub(crate) fn s(v: &str) -> Value {
    Value::String(v.to_string())
}

pub(crate) fn list(vs: &[&str]) -> Value {
    Value::List(vs.iter().map(|v| s(v)).collect())
}

pub(crate) fn map(pairs: &[(&str, Value)]) -> Value {
    Value::Map(
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect(),
    )
}

/// `heph.auth.<name>(...)`, as a BUILD file calls it.
pub(crate) fn call(name: &str, positional: Vec<Value>, named: &[(&str, Value)]) -> Value {
    call_fn("auth", name, positional, named)
}

/// `heph.<plugin>.<name>(...)`, from a sealed registry that holds the functions
/// of `auth` and of the vendor plugins (`gh`, `aws`, `gcp`, `oci`, `azure`). As
/// in the engine, the registry also holds the identity-token providers that
/// `gh`'s presenter declares: `heph.auth.oidc("gh.actions")` calls
/// `heph.gh.actions_id_token` through it.
pub(crate) fn call_fn(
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
    let gh_providers = hplugin_gh::credential::credential_decl().id_token_providers;
    registry
        .insert_with("gh", hplugin_gh::credential::functions("gh"), &gh_providers)
        .expect("gh functions");
    registry
        .insert("aws", hplugin_aws::functions::functions("aws"))
        .expect("aws functions");
    registry
        .insert("gcp", hplugin_gcp::functions::functions("gcp"))
        .expect("gcp functions");
    registry
        .insert("oci", hplugin_oci::pluginoci::credential::functions("oci"))
        .expect("oci functions");
    registry
        .insert("azure", hplugin_azure::functions::functions("azure"))
        .expect("azure functions");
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
    let decl = hbuiltins::plugincredential::SourceDecl::parse(source)
        .unwrap_or_else(|e| panic!("parse {source:?}: {e:#}"));
    let config = hengine::engine::credential::source_config_key_for_tests(&decl, Path::new("/ws"))
        .expect("source config key");
    hengine::engine::credential_store::resolution_key("//auth:cred", &config, &[])
}

/// `source` with its own presentation, which is how a preset reaches the key.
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

/// `heph.auth.exec(["aws", "configure", "export-credentials", "--format",
/// "process"])`, the source every preset row presents on.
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

/// `heph.auth.literal(v)`.
fn literal(v: &str) -> Value {
    call("literal", vec![s(v)], &[])
}

/// `oidc("gh.actions")`, the one builtin source kind that reaches a vendor
/// function (`heph.gh.actions_id_token`), keeps its key bytes.
#[test]
fn vendor_source_resolution_keys_are_unchanged() {
    let cases: Vec<(&str, Value)> = vec![(
        "oidc_github_actions",
        call(
            "oidc",
            vec![s("gh.actions")],
            &[("audience", s("sts.amazonaws.com"))],
        ),
    )];
    check(cases, GOLDEN_SOURCES);
}

/// `heph.auth.oidc("gh.actions", audience = a)` is
/// `heph.gh.actions_id_token(audience = a)`, the function that gh declares for
/// the provider. Both have the key of the `heph.auth.http` source that a BUILD
/// file could write by hand.
#[test]
fn oidc_github_actions_maps_to_the_gh_http_source() {
    let aud = s("api://a b/$x");
    let legacy = call("oidc", vec![s("gh.actions")], &[("audience", aud.clone())]);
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
    assert_eq!(key_of(&legacy), key_of(&by_hand));
    assert_eq!(key_of(&gh), key_of(&by_hand));
}

/// Every vendor presentation preset, on a source, keeps its key bytes.
#[test]
fn golden_keys_for_every_vendor_preset() {
    let presets: Vec<(&str, Value)> = vec![
        ("aws_process", call_fn("aws", "process", vec![], &[])),
        (
            "aws_process_profile",
            call_fn(
                "aws",
                "process",
                vec![],
                &[("profile", s("ecr")), ("default", Value::Bool(true))],
            ),
        ),
        (
            "aws_web_identity",
            call_fn(
                "aws",
                "web_identity",
                vec![],
                &[("role", s("arn:aws:iam::1:role/deployer"))],
            ),
        ),
        (
            "gcp",
            call_fn(
                "gcp",
                "workload_identity",
                vec![],
                &[
                    ("audience", s("//iam.googleapis.com/projects/1/pool")),
                    ("impersonate", s("sa@p.iam.gserviceaccount.com")),
                ],
            ),
        ),
        ("github", call_fn("gh", "present", vec![], &[])),
        (
            "docker",
            call_fn("oci", "docker", vec![list(&["ghcr.io"])], &[]),
        ),
        (
            "git",
            call_fn("gh", "git", vec![list(&["github.com"])], &[]),
        ),
        (
            "azure_workload",
            call_fn(
                "azure",
                "workload",
                vec![],
                &[("client_id", s("cid")), ("tenant_id", s("tid"))],
            ),
        ),
    ];
    let cases = presets
        .into_iter()
        .map(|(n, p)| (n, with_present(exec_source(), p)))
        .collect();
    check(cases, GOLDEN_PRESETS);
}

/// `heph.<plugin>.<name>(...)` of a vendor plugin, as a BUILD file calls it:
/// the arguments are checked against its signature and defaults are filled in.
pub(crate) fn vendor_call(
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

/// A vendor function expands to the `heph.auth.exec(...)` that an author would
/// write by hand, as each docs/plugins/<plugin>.md shows. The dicts are equal
/// and the resolution keys are the same bytes.
#[test]
fn vendor_functions_key_as_the_hand_written_exec() {
    let aws = || hplugin_aws::functions::functions("aws");
    let cases: Vec<(&str, Value, Value)> = vec![
        (
            "aws.sso_profile",
            vendor_call(
                aws(),
                "sso_profile",
                &[("profile", s("main")), ("tools", s("//tools:aws"))],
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
                        "pass_env",
                        list(&hplugin_aws::functions::SSO_PROFILE_PASS_ENV),
                    ),
                    (
                        "present",
                        call_fn("aws", "process", vec![], &[("profile", s("main"))]),
                    ),
                ],
            ),
        ),
        (
            "aws.sso_profile with login, env and tools",
            vendor_call(
                aws(),
                "sso_profile",
                &[
                    ("profile", s("dev")),
                    ("tools", list(&["//tools:aws", "//tools:sso_setup"])),
                    ("login", Value::List(vec![list(&["sso-setup", "dev"])])),
                    (
                        "env",
                        map(&[("AWS_CONFIG_FILE", s("${workspace}/tools/aws/config"))]),
                    ),
                ],
            ),
            call(
                "exec",
                vec![list(&[
                    "aws",
                    "configure",
                    "export-credentials",
                    "--profile",
                    "dev",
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
                    ("login", Value::List(vec![list(&["sso-setup", "dev"])])),
                    ("tools", list(&["//tools:aws", "//tools:sso_setup"])),
                    (
                        "pass_env",
                        list(&hplugin_aws::functions::SSO_PROFILE_PASS_ENV),
                    ),
                    (
                        "env",
                        map(&[("AWS_CONFIG_FILE", s("${workspace}/tools/aws/config"))]),
                    ),
                    (
                        "present",
                        call_fn("aws", "process", vec![], &[("profile", s("dev"))]),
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
                    ("tools", s("//tools:aws")),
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
                &[("tools", s("//tools:gcloud"))],
            ),
            call(
                "exec",
                vec![list(&[
                    "gcloud",
                    "config",
                    "config-helper",
                    "--format=json",
                    "--min-expiry=15m",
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
                    ("pass_env", list(&hplugin_gcp::functions::PASS_ENV)),
                ],
            ),
        ),
        (
            "gcp.access_token with login and env",
            vendor_call(
                hplugin_gcp::functions::functions("gcp"),
                "access_token",
                &[
                    ("tools", s("//tools:gcloud")),
                    ("login", list(&["gcloud", "auth", "login", "--no-browser"])),
                    (
                        "env",
                        map(&[("CLOUDSDK_CONFIG", s("${workspace}/.gcloud"))]),
                    ),
                ],
            ),
            call(
                "exec",
                vec![list(&[
                    "gcloud",
                    "config",
                    "config-helper",
                    "--format=json",
                    "--min-expiry=15m",
                ])],
                &[
                    ("fields", map(&[("token", s("credential.access_token"))])),
                    ("expires", s("credential.token_expiry")),
                    ("kind", s("bearer")),
                    ("ttl", s("45m")),
                    (
                        "login",
                        Value::List(vec![list(&["gcloud", "auth", "login", "--no-browser"])]),
                    ),
                    ("tools", list(&["//tools:gcloud"])),
                    ("pass_env", list(&hplugin_gcp::functions::PASS_ENV)),
                    (
                        "env",
                        map(&[("CLOUDSDK_CONFIG", s("${workspace}/.gcloud"))]),
                    ),
                ],
            ),
        ),
        (
            "gcp.access_token with config_helper = False",
            vendor_call(
                hplugin_gcp::functions::functions("gcp"),
                "access_token",
                &[
                    ("tools", s("//tools:gcloud")),
                    ("config_helper", Value::Bool(false)),
                ],
            ),
            call(
                "exec",
                vec![list(&["gcloud", "auth", "print-access-token"])],
                &[
                    ("kind", s("bearer")),
                    ("ttl", s("5m")),
                    (
                        "login",
                        Value::List(vec![list(&["gcloud", "auth", "login"])]),
                    ),
                    ("tools", list(&["//tools:gcloud"])),
                    ("pass_env", list(&hplugin_gcp::functions::PASS_ENV)),
                ],
            ),
        ),
    ];
    for (name, vendor, by_hand) in cases {
        assert_eq!(vendor, by_hand, "{name}: the expansion");
        assert_eq!(key_of(&vendor), key_of(&by_hand), "{name}: the key");
    }
}

/// `heph.gcp.token_env()` and `token_env(adc = False)` are the presentations
/// that docs/plugins/gcp.md writes out. A source with either has the same key
/// as a source with the hand-written presentation. The default and an explicit
/// `adc = True` are one presentation, so one key. The keys are pinned: when
/// one moves, every credential that presents it is acquired again.
#[test]
fn gcp_token_env_keys_as_the_hand_written_presentations() {
    let gcp = || hplugin_gcp::functions::functions("gcp");
    let token_env = |named: &[(&str, Value)]| vendor_call(gcp(), "token_env", named);
    let default = token_env(&[]);
    let adc_on = token_env(&[("adc", Value::Bool(true))]);
    let adc_off = token_env(&[("adc", Value::Bool(false))]);
    let adc_by_hand = map(&[
        ("files", map(&[("access-token", s("${token}"))])),
        (
            "env",
            map(&[("CLOUDSDK_AUTH_ACCESS_TOKEN_FILE", s("${file:access-token}"))]),
        ),
        ("helper", map(&[("presenter", s("gcp.adc"))])),
    ]);
    let off_by_hand = map(&[
        ("files", map(&[("access-token", s("${token}"))])),
        (
            "env",
            map(&[
                ("GOOGLE_OAUTH_ACCESS_TOKEN", s("${token}")),
                ("CLOUDSDK_AUTH_ACCESS_TOKEN_FILE", s("${file:access-token}")),
            ]),
        ),
    ]);
    assert_eq!(default, adc_on, "the default is adc = True");
    assert_eq!(default, adc_by_hand, "the default's expansion");
    assert_eq!(adc_off, off_by_hand, "adc = False's expansion");
    let access_token = |config_helper: bool| {
        let mut args = vec![("tools", s("//tools:gcloud"))];
        if !config_helper {
            args.push(("config_helper", Value::Bool(false)));
        }
        vendor_call(gcp(), "access_token", &args)
    };
    check(
        vec![
            ("gcp_token_env", with_present(access_token(true), default)),
            (
                "gcp_token_env_adc_on",
                with_present(access_token(true), adc_on),
            ),
            (
                "gcp_token_env_adc_by_hand",
                with_present(access_token(true), adc_by_hand),
            ),
            (
                "gcp_token_env_adc_off",
                with_present(access_token(true), adc_off.clone()),
            ),
            (
                "gcp_token_env_adc_off_by_hand",
                with_present(access_token(true), off_by_hand),
            ),
            (
                "gcp_token_env_print_access_token",
                with_present(access_token(false), adc_off),
            ),
        ],
        GOLDEN_VENDOR_PRESENTATIONS,
    );
}

/// `heph.gh.netrc(hosts)` has the value and the key of `heph.auth.netrc(hosts,
/// login = "x-access-token")`. So a workspace that switches to it acquires
/// nothing again.
#[test]
fn gh_netrc_is_auth_netrc() {
    for hosts in [
        s("api.github.com"),
        s("github.acme.com"),
        list(&["api.github.com", "github.acme.com"]),
    ] {
        let gh = call_fn("gh", "netrc", vec![hosts.clone()], &[]);
        let by_hand = call("netrc", vec![hosts], &[("login", s("x-access-token"))]);
        assert_eq!(gh, by_hand);
        let source = || call_fn("gh", "job_token", vec![], &[]);
        assert_eq!(
            key_of(&with_present(source(), gh)),
            key_of(&with_present(source(), by_hand))
        );
    }
}

/// The default host is the API's: `heph.gh.netrc()` has the key of
/// `heph.auth.netrc` for that host.
#[test]
fn gh_netrc_defaults_to_the_api_host() {
    // The host fills in a default from the signature before it calls.
    let def = hplugin_gh::credential::functions("gh")
        .into_iter()
        .find(|d| d.name == "netrc")
        .expect("heph.gh.netrc");
    let hosts = def.signature.positional[0].default.clone();
    let hosts = hosts.expect("a default");
    assert_eq!(
        call_fn("gh", "netrc", vec![hosts], &[]),
        call(
            "netrc",
            vec![list(&["api.github.com"])],
            &[("login", s("x-access-token"))]
        )
    );
}

/// `heph.gh.app_token(...)` has the key of the component dict that an author
/// could write by hand. The key is pinned, because a credential derived
/// through the token is stored under a key that includes this one.
#[test]
fn gh_app_token_resolution_key() {
    let declared = call_fn(
        "gh",
        "app_token",
        vec![],
        &[
            ("app_id", s("123456")),
            ("private_key_env", s("GH_APP_PRIVATE_KEY")),
            ("owner", s("acme")),
            ("repositories", s("private-tool")),
            ("permissions", map(&[("contents", s("read"))])),
            ("hint", s("ask the platform team")),
            ("api_url", s("https://api.github.com")),
        ],
    );
    let by_hand = map(&[
        ("kind", s("gh.app_token")),
        (
            "config",
            map(&[
                ("repositories", list(&["private-tool"])),
                ("private_key_env", s("GH_APP_PRIVATE_KEY")),
                ("permissions", map(&[("contents", s("read"))])),
                ("owner", s("acme")),
                ("app_id", s("123456")),
                ("api_url", s("https://api.github.com")),
            ]),
        ),
        ("hint", s("ask the platform team")),
    ]);
    assert_eq!(key_of(&declared), key_of(&by_hand));
    check(vec![("gh_app_token", declared)], GOLDEN_GH_APP_TOKEN);
}

const GOLDEN_GH_APP_TOKEN: &[(&str, &str)] = &[("gh_app_token", "a5f5ef2db4dffec2")];

/// The source of `heph.aws.sso_account(...)` has the key of the component dict
/// that an author could write by hand. The order of the config keys does not
/// matter, because the config is keyed with its maps sorted. The key is pinned.
/// The sign-in generation is not part of this key: acquire adds it per user,
/// beside the parents.
#[test]
fn sso_account_resolution_key() {
    let aws = || hplugin_aws::functions::functions("aws");
    let declared = vendor_call(
        aws(),
        "sso_account",
        &[
            ("account_id", s("123456789012")),
            ("start_url", s("https://acme.awsapps.com/start/#/")),
            ("sso_region", s("eu-west-1")),
            ("tools", s("//tools:aws")),
            ("role", s("Developer")),
        ],
    );
    // The dict written by hand, with its config keys in reverse order.
    let by_hand = map(&[
        ("kind", s("aws.sso_account")),
        (
            "config",
            map(&[
                ("start_url", s("https://acme.awsapps.com/start")),
                ("sso_region", s("eu-west-1")),
                ("session", s("heph")),
                ("role", s("Developer")),
                ("bin", s("aws")),
                ("account_id", s("123456789012")),
            ]),
        ),
        ("tools", list(&["//tools:aws"])),
        (
            "present",
            map(&[("helper", map(&[("presenter", s("aws"))]))]),
        ),
    ]);
    let no_role = vendor_call(
        aws(),
        "sso_account",
        &[
            ("account_id", s("123456789012")),
            ("start_url", s("https://acme.awsapps.com/start")),
            ("sso_region", s("eu-west-1")),
            ("tools", s("//tools:aws")),
        ],
    );
    check(
        vec![
            ("aws_sso_account", declared),
            ("aws_sso_account_by_hand", by_hand),
            ("aws_sso_account_no_role", no_role),
        ],
        GOLDEN_SSO_ACCOUNT,
    );
}

const GOLDEN_SSO_ACCOUNT: &[(&str, &str)] = &[
    ("aws_sso_account", "60d142631d9718c8"),
    ("aws_sso_account_by_hand", "60d142631d9718c8"),
    ("aws_sso_account_no_role", "bdc5f69a008f3233"),
];

// Each key includes the source of these presentations,
// `heph.gcp.access_token`, with the flags and the `pass_env` it declares.
const GOLDEN_VENDOR_PRESENTATIONS: &[(&str, &str)] = &[
    // `adc = True` is the default.
    ("gcp_token_env", "a5c2e6570e99139c"),
    ("gcp_token_env_adc_on", "a5c2e6570e99139c"),
    ("gcp_token_env_adc_by_hand", "a5c2e6570e99139c"),
    ("gcp_token_env_adc_off", "71a610c9fa7a8312"),
    ("gcp_token_env_adc_off_by_hand", "71a610c9fa7a8312"),
    // `config_helper = False`.
    ("gcp_token_env_print_access_token", "a58326bde5646861"),
];

// The vendor row of the engine's `GOLDEN_SOURCES`. Its material is minted from
// the job's environment and never stored.
const GOLDEN_SOURCES: &[(&str, &str)] = &[("oidc_github_actions", "512ec27340763a5f")];

// The vendor rows of the engine's `GOLDEN_PRESETS`.
const GOLDEN_PRESETS: &[(&str, &str)] = &[
    ("aws_process", "d3976fb929a9d974"),
    ("aws_process_profile", "191c6b7799f83241"),
    ("aws_web_identity", "ac629f7b0be51a51"),
    ("gcp", "0bfedc00dafc7e08"),
    ("github", "d050edfaa44617bd"),
    ("docker", "81111ae75229946f"),
    ("git", "972ba32f57a9ce6c"),
    ("azure_workload", "153be47116abece1"),
];
