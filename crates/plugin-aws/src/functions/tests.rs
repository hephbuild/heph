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
    functions("aws")
        .into_iter()
        .find(|d| d.name == name)
        .unwrap_or_else(|| panic!("no function heph.aws.{name}"))
}

fn expand(name: &str, named: &[(&str, Value)]) -> anyhow::Result<serde_json::Value> {
    call(&def(name), named).map(|v| canonical(&v))
}

/// D3: the expansion is the `heph.auth.exec(...)` docs/plugins/aws.md writes
/// out, field for field: argv, field map, expiry key, kind, login, tool and
/// the default presentation. The engine's golden test holds its key to the
/// hand-written call's.
#[test]
fn sso_profile_expands_to_the_documented_exec_source() -> anyhow::Result<()> {
    let got = expand(
        "sso_profile",
        &[("profile", s("main")), ("tool", s("//tools:aws"))],
    )?;
    assert_eq!(
        got,
        json!({
            "kind": "exec",
            "run": ["aws", "configure", "export-credentials", "--profile", "main",
                    "--format", "process"],
            "fields": {
                "access_key_id": "AccessKeyId",
                "secret_access_key": "SecretAccessKey",
                "session_token": "SessionToken",
            },
            "expires": "Expiration",
            "yields": "aws",
            "login": [["aws", "sso", "login", "--profile", "main"]],
            "tools": ["//tools:aws"],
            "present": {"helper": {"presenter": "aws", "profile": "main"}},
        })
    );
    Ok(())
}

/// `bin`, `ttl` and the common fields reach the declaration as written, and
/// an explicit `present` replaces the default one.
#[test]
fn sso_profile_passes_bin_ttl_and_the_common_fields_through() -> anyhow::Result<()> {
    let present = Value::Map(HashMap::from([(
        "env".to_string(),
        Value::Map(HashMap::from([("K".to_string(), s("${access_key_id}"))])),
    )]));
    let got = expand(
        "sso_profile",
        &[
            ("profile", s("dev")),
            ("tool", s("//tools:aws|bin")),
            ("bin", s("aws2")),
            ("ttl", s("30m")),
            ("when", s("env:LAPTOP")),
            ("credentials", Value::List(vec![s("//auth:base")])),
            ("hint", s("run `heph auth login //auth:aws`")),
            ("present", present),
        ],
    )?;
    assert_eq!(got["run"][0], "aws2");
    assert_eq!(
        got["login"],
        json!([["aws2", "sso", "login", "--profile", "dev"]])
    );
    assert_eq!(got["tools"], json!(["//tools:aws|bin"]));
    assert_eq!(got["ttl"], "30m");
    assert_eq!(got["when"], "env:LAPTOP");
    assert_eq!(got["credentials"], json!(["//auth:base"]));
    assert_eq!(got["hint"], "run `heph auth login //auth:aws`");
    assert_eq!(got["present"], json!({"env": {"K": "${access_key_id}"}}));
    Ok(())
}

/// The expansion's field map holds the literal username `AWS` (D21, tagged),
/// declares `basic` so the raw stdout lands in `password`, and carries the
/// ttl under the 12-hour token's life; it presents nothing of its own.
#[test]
fn ecr_login_yields_basic_with_username_aws() -> anyhow::Result<()> {
    let got = expand("ecr_login", &[("tool", s("//tools:aws"))])?;
    assert_eq!(
        got,
        json!({
            "kind": "exec",
            "run": ["aws", "ecr", "get-login-password"],
            "fields": {"username": {"literal": "AWS"}},
            "yields": "basic",
            "ttl": ECR_TTL,
            "tools": ["//tools:aws"],
        })
    );
    Ok(())
}

/// `registry` gives the CLI its region, read from the host's own spelling.
#[test]
fn ecr_login_reads_the_region_from_the_registry() -> anyhow::Result<()> {
    let got = expand(
        "ecr_login",
        &[
            ("tool", s("//tools:aws")),
            (
                "registry",
                s("111111111111.dkr.ecr.eu-west-1.amazonaws.com"),
            ),
            ("credentials", s("//auth:aws")),
        ],
    )?;
    assert_eq!(
        got["run"],
        json!(["aws", "ecr", "get-login-password", "--region", "eu-west-1"])
    );
    assert_eq!(got["credentials"], "//auth:aws");
    Ok(())
}

/// The registry parser's adversarial table: each near miss is refused rather
/// than read as some region.
#[test]
fn ecr_region_accepts_only_an_ecr_host() {
    let cases: &[(&str, Option<&str>)] = &[
        (
            "111111111111.dkr.ecr.eu-west-1.amazonaws.com",
            Some("eu-west-1"),
        ),
        (
            "111111111111.dkr.ecr-fips.us-east-1.amazonaws.com",
            Some("us-east-1"),
        ),
        (
            "111111111111.dkr.ecr.cn-north-1.amazonaws.com.cn",
            Some("cn-north-1"),
        ),
        ("11111111111.dkr.ecr.eu-west-1.amazonaws.com", None),
        ("1111111111111.dkr.ecr.eu-west-1.amazonaws.com", None),
        ("11111111111a.dkr.ecr.eu-west-1.amazonaws.com", None),
        ("111111111111.dkr.ecr.eu-west-1.amazonaws.com/repo", None),
        ("https://111111111111.dkr.ecr.eu-west-1.amazonaws.com", None),
        ("111111111111.dkr.ecr.EU-WEST-1.amazonaws.com", None),
        ("111111111111.dkr.ecr..amazonaws.com", None),
        ("111111111111.dkr.ecr.eu-west-1.amazonaws.com.", None),
        ("111111111111.dkr.ecr.eu-west-1.example.com", None),
        ("111111111111.dkr.ecr.eu-west-1", None),
        ("public.ecr.aws", None),
        ("europe-docker.pkg.dev", None),
        ("111111111111.dkr.ecr.eu-wést-1.amazonaws.com", None),
        ("", None),
    ];
    for (registry, want) in cases {
        assert_eq!(ecr_region(registry), *want, "{registry:?}");
    }
}

/// A bad argument fails at BUILD evaluation, naming the function and the
/// argument.
#[test]
fn bad_arguments_are_refused_naming_the_function() {
    let cases: &[Refusal<'_>] = &[
        ("sso_profile", &[("tool", s("//tools:aws"))], "profile"),
        ("sso_profile", &[("profile", s("main"))], "tool"),
        (
            "sso_profile",
            &[("profile", s("")), ("tool", s("//tools:aws"))],
            "heph.aws.sso_profile: `profile` must not be empty",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tool", s("//tools:aws")),
                ("bin", s("")),
            ],
            "heph.aws.sso_profile: `bin` must not be empty",
        ),
        (
            "sso_profile",
            &[("profile", Value::Int(1)), ("tool", s("//tools:aws"))],
            "profile",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tool", s("//tools:aws")),
                ("region", s("x")),
            ],
            "region",
        ),
        ("ecr_login", &[], "tool"),
        (
            "ecr_login",
            &[
                ("tool", s("//tools:aws")),
                ("registry", s("public.ecr.aws")),
            ],
            "heph.aws.ecr_login: `registry` must be an ECR registry host",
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
    for d in functions("aws") {
        assert!(!d.doc.is_empty(), "heph.aws.{} has no doc", d.name);
    }
}

/// Same arguments, same declaration, with the environment, `$HOME` and the
/// cwd changed between the calls.
#[test]
fn convenience_functions_are_pure() {
    assert_pure_across_environments("functions::tests::convenience_functions_are_pure", || {
        let mut out = serde_json::Map::new();
        for (name, args) in [
            (
                "sso_profile",
                vec![("profile", s("main")), ("tool", s("//tools:aws"))],
            ),
            (
                "ecr_login",
                vec![
                    ("tool", s("//tools:aws")),
                    (
                        "registry",
                        s("111111111111.dkr.ecr.eu-west-1.amazonaws.com"),
                    ),
                ],
            ),
            ("process", vec![("profile", s("ecr"))]),
            (
                "web_identity",
                vec![("role", s("arn:aws:iam::123:role/deployer"))],
            ),
        ] {
            let v = expand(name, &args).unwrap_or_else(|e| panic!("{name}: {e:#}"));
            out.insert(name.to_string(), v);
        }
        let mut every: Vec<String> = functions("aws").into_iter().map(|d| d.name).collect();
        every.sort();
        let mut rendered: Vec<String> = out.keys().cloned().collect();
        rendered.sort();
        assert_eq!(rendered, every, "every function is rendered");
        serde_json::Value::Object(out)
    });
}

/// A function, its arguments, and the dict it must return.
type Expansion<'a> = (&'a str, Vec<(&'a str, Value)>, serde_json::Value);

/// The presentation functions, moved here from `heph.auth` (G7): each returns
/// the dict an author could write by hand, unchanged but for the name.
#[test]
fn process_and_web_identity_expand_to_the_documented_presentations() -> anyhow::Result<()> {
    let role = s("arn:aws:iam::123:role/deployer");
    let cases: Vec<Expansion<'_>> = vec![
        ("process", vec![], json!({"helper": {"presenter": "aws"}})),
        (
            "process",
            vec![("profile", s("ecr")), ("default", Value::Bool(true))],
            json!({"helper": {"presenter": "aws", "profile": "ecr", "default": true}}),
        ),
        // An empty `profile` is no profile, as `heph.auth.aws_process` had it.
        (
            "process",
            vec![("profile", s(""))],
            json!({"helper": {"presenter": "aws"}}),
        ),
        (
            "web_identity",
            vec![("role", role.clone())],
            json!({
                "files": {"token": "${id_token}"},
                "env": {
                    "AWS_WEB_IDENTITY_TOKEN_FILE": "${file:token}",
                    "AWS_ROLE_ARN": "arn:aws:iam::123:role/deployer",
                    "AWS_ROLE_SESSION_NAME": "heph",
                },
            }),
        ),
        // With a `profile`, the role moves out of the environment and into
        // the target's one AWS config: three variables can name one role per
        // target, a profile section one role per profile.
        (
            "web_identity",
            vec![
                ("role", role.clone()),
                ("profile", s("ecr")),
                ("session_name", s("ci")),
                ("default", Value::Bool(true)),
            ],
            json!({
                "files": {"token": "${id_token}"},
                "helper": {
                    "presenter": "aws",
                    "profile": "ecr",
                    "default": true,
                    "role": "arn:aws:iam::123:role/deployer",
                    "session_name": "ci",
                },
            }),
        ),
    ];
    for (name, args, want) in cases {
        assert_eq!(expand(name, &args)?, want, "{name} {args:?}");
    }
    Ok(())
}

/// Every helper the presentation functions write passes this plugin's own
/// parse-time check, beside the files they present.
#[test]
fn the_presentations_pass_the_presenters_check() -> anyhow::Result<()> {
    let role = s("arn:aws:iam::123:role/deployer");
    let cases: Vec<(&str, Vec<(&str, Value)>)> = vec![
        ("process", vec![]),
        (
            "process",
            vec![("profile", s("ecr")), ("default", Value::Bool(true))],
        ),
        (
            "web_identity",
            vec![("role", role.clone()), ("profile", s("ecr"))],
        ),
    ];
    for (name, args) in cases {
        let got = expand(name, &args)?;
        let mut config = got["helper"].clone();
        let presenter = config
            .as_object_mut()
            .and_then(|o| o.remove("presenter"))
            .unwrap_or_else(|| panic!("{name}: no presenter"));
        assert_eq!(presenter, crate::PLUGIN);
        let files: Vec<(&str, &str)> = got
            .get("files")
            .and_then(|f| f.as_object())
            .map(|f| {
                f.iter()
                    .map(|(k, v)| (k.as_str(), v.as_str().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        hplugin::credential::kit::testing::check(&crate::Aws, config, &[], &files)
            .unwrap_or_else(|e| panic!("{name} {args:?}: {e:#}"));
    }
    Ok(())
}

/// `default` alone is the environment form already, so it is refused rather
/// than silently ignored; a missing `role` is refused at BUILD evaluation.
#[test]
fn web_identity_refuses_default_without_a_profile_and_a_missing_role() {
    let cases: &[Refusal<'_>] = &[
        (
            "web_identity",
            &[
                ("role", s("arn:aws:iam::123:role/deployer")),
                ("default", Value::Bool(true)),
            ],
            "heph.aws.web_identity: `default = True` needs a `profile`",
        ),
        ("web_identity", &[], "role"),
    ];
    for (name, args, want) in cases {
        let err = expand(name, args).expect_err(name);
        assert!(
            format!("{err:#}").contains(want),
            "{name} {args:?}: {err:#}"
        );
    }
}
