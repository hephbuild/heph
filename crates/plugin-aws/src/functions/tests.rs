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

/// The expansion is the `heph.auth.exec(...)` that docs/plugins/aws.md writes
/// out, field for field: argv, field map, expiry key, kind, login, tool and
/// the default presentation. The engine's golden test holds its key to the
/// hand-written call's.
#[test]
fn sso_profile_expands_to_the_documented_exec_source() -> anyhow::Result<()> {
    let got = expand(
        "sso_profile",
        &[("profile", s("main")), ("tools", s("//tools:aws"))],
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
            "pass_env": ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"],
            "present": {"helper": {"presenter": "aws", "profile": "main"}},
        })
    );
    Ok(())
}

/// `pass_env` defaults to the variables that choose the CLI's files (not
/// `AWS_PROFILE`, which `--profile` overrides, and no secret). A list
/// replaces the default rather than adding to it, sorted as `heph.auth.exec`
/// sorts it; `[]` passes none and writes nothing; a name that is not a
/// variable, `PATH` or a duplicate is refused, naming the function.
/// `ecr_login` passes none by default: its identity is its `credentials`'.
#[test]
fn pass_env_defaults_to_the_config_selecting_variables() -> anyhow::Result<()> {
    let base = [("profile", s("main")), ("tools", s("//tools:aws"))];
    let with = |pass: Value| {
        let mut args = base.to_vec();
        args.push(("pass_env", pass));
        expand("sso_profile", &args)
    };
    assert_eq!(
        expand("sso_profile", &base)?["pass_env"],
        json!(SSO_PROFILE_PASS_ENV)
    );
    assert_eq!(
        with(Value::List(vec![s("AWS_PROFILE"), s("AWS_CONFIG_FILE")]))?["pass_env"],
        json!(["AWS_CONFIG_FILE", "AWS_PROFILE"])
    );
    assert_eq!(with(s("AWS_PROFILE"))?["pass_env"], json!(["AWS_PROFILE"]));
    let none = with(Value::List(vec![]))?;
    assert!(none.get("pass_env").is_none(), "{none}");
    for (bad, says) in [
        ("AWS_*", "not a variable name"),
        ("PATH", "may not pass `PATH`"),
    ] {
        let err = with(Value::List(vec![s(bad)])).expect_err(bad);
        let msg = format!("{err:#}");
        assert!(
            msg.contains("heph.aws.sso_profile") && msg.contains(says),
            "{bad}: {msg}"
        );
    }
    let twice = with(Value::List(vec![s("AWS_PROFILE"), s("AWS_PROFILE")])).expect_err("twice");
    assert!(format!("{twice:#}").contains("twice"), "{twice:#}");

    let ecr = expand("ecr_login", &[("tools", s("//tools:aws"))])?;
    assert!(ecr.get("pass_env").is_none(), "{ecr}");
    let ecr = expand(
        "ecr_login",
        &[
            ("tools", s("//tools:aws")),
            ("pass_env", Value::List(vec![s("AWS_REGION")])),
        ],
    )?;
    assert_eq!(ecr["pass_env"], json!(["AWS_REGION"]));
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
            ("tools", s("//tools:aws|bin")),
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

/// `login` and `env` are written only when set. Without them, the
/// declaration must stay byte for byte the pinned one: a change to it moves
/// the resolution key of every existing credential. One `tools` string and a
/// list of that one target are the same declaration.
#[test]
fn sso_profile_without_login_env_is_byte_identical() -> anyhow::Result<()> {
    const PINNED: &str = concat!(
        r#"{"expires":"Expiration","fields":{"access_key_id":"AccessKeyId","#,
        r#""secret_access_key":"SecretAccessKey","session_token":"SessionToken"},"#,
        r#""kind":"exec","login":[["aws","sso","login","--profile","main"]],"#,
        r#""pass_env":["AWS_CONFIG_FILE","AWS_SHARED_CREDENTIALS_FILE"],"#,
        r#""present":{"helper":{"presenter":"aws","profile":"main"}},"#,
        r#""run":["aws","configure","export-credentials","--profile","main","--format","process"],"#,
        r#""tools":["//tools:aws"],"yields":"aws"}"#,
    );
    let got = expand(
        "sso_profile",
        &[("profile", s("main")), ("tools", s("//tools:aws"))],
    )?;
    assert_eq!(serde_json::to_string(&got)?, PINNED);
    let listed = expand(
        "sso_profile",
        &[
            ("profile", s("main")),
            ("tools", Value::List(vec![s("//tools:aws")])),
        ],
    )?;
    assert_eq!(serde_json::to_string(&listed)?, PINNED);
    Ok(())
}

/// `login` replaces the default sign-in, `env` reaches the exec as written,
/// and `tools` reach it in the order given.
#[test]
fn sso_profile_forwards_login_env_and_tools() -> anyhow::Result<()> {
    let got = expand(
        "sso_profile",
        &[
            ("profile", s("dev")),
            (
                "tools",
                Value::List(vec![
                    s("//tools:aws"),
                    s("//tools:sso_setup"),
                    s("//tools:python"),
                ]),
            ),
            (
                "login",
                Value::List(vec![
                    Value::List(vec![s("sso-setup"), s("dev")]),
                    Value::List(vec![
                        s("aws"),
                        s("sso"),
                        s("login"),
                        s("--profile"),
                        s("dev"),
                    ]),
                ]),
            ),
            (
                "env",
                Value::Map(HashMap::from([(
                    "AWS_CONFIG_FILE".to_string(),
                    s("${workspace}/tools/aws/config"),
                )])),
            ),
        ],
    )?;
    assert_eq!(
        got["login"],
        json!([
            ["sso-setup", "dev"],
            ["aws", "sso", "login", "--profile", "dev"]
        ])
    );
    assert_eq!(
        got["tools"],
        json!(["//tools:aws", "//tools:sso_setup", "//tools:python"])
    );
    assert_eq!(
        got["env"],
        json!({"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"})
    );
    // The rest of the declaration is the default one's.
    assert_eq!(
        got["run"],
        json!([
            "aws",
            "configure",
            "export-credentials",
            "--profile",
            "dev",
            "--format",
            "process"
        ])
    );
    assert_eq!(got["yields"], "aws");
    Ok(())
}

/// `login` takes `heph.auth.exec`'s two shapes: a flat argv is one login, and
/// a bare string inside a list is a one-word argv. `[]` declares no login.
#[test]
fn sso_profile_reads_login_as_exec_does() -> anyhow::Result<()> {
    let base = [("profile", s("dev")), ("tools", s("//tools:aws"))];
    let with = |extra: Vec<(&'static str, Value)>| {
        let mut args = base.to_vec();
        args.extend(extra);
        expand("sso_profile", &args)
    };
    let flat = with(vec![("login", Value::List(vec![s("sso-setup"), s("dev")]))])?;
    assert_eq!(flat["login"], json!([["sso-setup", "dev"]]));
    let mixed = with(vec![(
        "login",
        Value::List(vec![s("relogin"), Value::List(vec![s("aws"), s("sso")])]),
    )])?;
    assert_eq!(mixed["login"], json!([["relogin"], ["aws", "sso"]]));
    let none = with(vec![("login", Value::List(vec![]))])?;
    assert!(none.get("login").is_none(), "{none}");
    Ok(())
}

/// The expansion's field map holds the username `AWS`, tagged as a `literal`
/// so it is not read as the name of an output field. It declares `basic`, so
/// the raw stdout becomes the `password`. Its ttl is shorter than the 12
/// hours the token lives. It has no presentation of its own.
#[test]
fn ecr_login_yields_basic_with_username_aws() -> anyhow::Result<()> {
    let got = expand("ecr_login", &[("tools", s("//tools:aws"))])?;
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
            ("tools", s("//tools:aws")),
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

/// A host that only looks like an ECR registry is refused, not read as some
/// region.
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
        ("sso_profile", &[("tools", s("//tools:aws"))], "profile"),
        ("sso_profile", &[("profile", s("main"))], "tools"),
        (
            "sso_profile",
            &[("profile", s("")), ("tools", s("//tools:aws"))],
            "heph.aws.sso_profile: `profile` must not be empty",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                ("bin", s("")),
            ],
            "heph.aws.sso_profile: `bin` must not be empty",
        ),
        (
            "sso_profile",
            &[("profile", Value::Int(1)), ("tools", s("//tools:aws"))],
            "profile",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                ("region", s("x")),
            ],
            "region",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                ("login", s("aws sso login")),
            ],
            "login",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                ("login", Value::List(vec![Value::List(vec![Value::Int(1)])])),
            ],
            "login",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                (
                    "login",
                    Value::List(vec![Value::List(vec![]), Value::List(vec![s("aws")])]),
                ),
            ],
            "heph.aws.sso_profile: `login` holds an empty argv",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                (
                    "env",
                    Value::Map(HashMap::from([("AWS_PROFILE".to_string(), Value::Int(1))])),
                ),
            ],
            "env",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", s("//tools:aws")),
                ("env", Value::List(vec![s("AWS_CONFIG_FILE")])),
            ],
            "env",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", Value::List(vec![Value::Int(1)])),
            ],
            "tools",
        ),
        (
            "sso_profile",
            &[
                ("profile", s("main")),
                ("tools", Value::List(vec![s("//tools:aws"), s("")])),
            ],
            "heph.aws.sso_profile: `tools` holds an empty string",
        ),
        (
            "sso_profile",
            &[("profile", s("main")), ("tools", Value::List(vec![]))],
            "heph.aws.sso_profile: `tools` must not be empty",
        ),
        ("ecr_login", &[], "tools"),
        (
            "ecr_login",
            &[("tools", Value::List(vec![]))],
            "heph.aws.ecr_login: `tools` must not be empty",
        ),
        (
            "ecr_login",
            &[
                ("tools", s("//tools:aws")),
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

/// Same arguments, same declaration, with the environment (`AWS_*`
/// included), `$HOME` and the cwd changed between the calls.
#[test]
fn convenience_functions_are_pure() {
    const BAIT: &[(&str, &str)] = &[
        ("AWS_PROFILE", "heph-purity"),
        ("AWS_REGION", "heph-purity-1"),
        ("AWS_CONFIG_FILE", "/nonexistent/heph-purity-aws"),
    ];
    assert_pure_across_environments(
        "functions::tests::convenience_functions_are_pure",
        BAIT,
        || {
            let mut out = serde_json::Map::new();
            for (name, args) in [
                // With `env` too: `${workspace}` stays as written, for the host
                // to substitute at the run, not from this process's environment.
                (
                    "sso_profile",
                    vec![
                        ("profile", s("main")),
                        (
                            "tools",
                            Value::List(vec![s("//tools:aws"), s("//tools:sso_setup")]),
                        ),
                        ("login", Value::List(vec![s("sso-setup"), s("main")])),
                        (
                            "env",
                            Value::Map(HashMap::from([(
                                "AWS_CONFIG_FILE".to_string(),
                                s("${workspace}/tools/aws/config"),
                            )])),
                        ),
                    ],
                ),
                (
                    "ecr_login",
                    vec![
                        ("tools", s("//tools:aws")),
                        (
                            "registry",
                            s("111111111111.dkr.ecr.eu-west-1.amazonaws.com"),
                        ),
                    ],
                ),
                ("process", vec![("profile", s("ecr"))]),
                ("sso_account", sso_account_args(&[])),
                ("s3_auth", vec![]),
                (
                    "s3_object",
                    vec![
                        ("name", s("m")),
                        ("uri", s("s3://b-1/m")),
                        ("region", s("eu-west-1")),
                    ],
                ),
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
        },
    );
}

/// A function, its arguments, and the dict it must return.
type Expansion<'a> = (&'a str, Vec<(&'a str, Value)>, serde_json::Value);

/// Each presentation function returns the dict an author could write by hand.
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
        // An empty `profile` is no profile.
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
        // With a `profile`, the role is in the target's one AWS config, not
        // in the environment. The three variables can name only one role per
        // target, but the config can name one role per profile.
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

/// `heph.aws.sso_account`'s required arguments, then `extra` over them.
fn sso_account_args<'a>(extra: &[(&'a str, Value)]) -> Vec<(&'a str, Value)> {
    let mut args = vec![
        ("account_id", s("123456789012")),
        ("start_url", s("https://ACME.awsapps.com/start/#/")),
        ("sso_region", s("eu-west-1")),
        ("tools", s("//tools:aws")),
    ];
    for (k, v) in extra {
        args.retain(|(n, _)| n != k);
        args.push((k, v.clone()));
    }
    args
}

/// The component source dict: the config the source reads, `start_url`
/// normalised, the tools, and `heph.aws.process()` unless `present` is
/// given.
#[test]
fn sso_account_expands_to_the_component_source() -> anyhow::Result<()> {
    assert_eq!(
        expand("sso_account", &sso_account_args(&[]))?,
        json!({
            "kind": "aws.sso_account",
            "config": {
                "account_id": "123456789012",
                "start_url": "https://acme.awsapps.com/start",
                "sso_region": "eu-west-1",
                "session": "heph",
                "bin": "aws",
            },
            "tools": ["//tools:aws"],
            "present": {"helper": {"presenter": "aws"}},
        })
    );
    let got = expand(
        "sso_account",
        &sso_account_args(&[
            ("role", s("Developer")),
            ("session", s("acme")),
            ("bin", s("aws2")),
            ("ttl", s("30m")),
            (
                "tools",
                Value::List(vec![s("//tools:aws"), s("//tools:py")]),
            ),
            ("when", s("!ci")),
            ("hint", s("ask #infra")),
            (
                "present",
                json_value(&json!({"env": {"K": "${access_key_id}"}})),
            ),
        ]),
    )?;
    assert_eq!(
        got,
        json!({
            "kind": "aws.sso_account",
            "config": {
                "account_id": "123456789012",
                "start_url": "https://acme.awsapps.com/start",
                "sso_region": "eu-west-1",
                "session": "acme",
                "role": "Developer",
                "bin": "aws2",
                "ttl": "30m",
            },
            "tools": ["//tools:aws", "//tools:py"],
            "when": "!ci",
            "hint": "ask #infra",
            "present": {"env": {"K": "${access_key_id}"}},
        })
    );
    // The source reads exactly what the function wrote.
    crate::sso_account::SsoAccount::from_config(&got["config"])?;
    Ok(())
}

#[test]
fn sso_account_refuses_bad_arguments_naming_them() {
    let cases: Vec<(Vec<(&str, Value)>, &str)> = vec![
        (
            sso_account_args(&[("account_id", s("1234567890123"))]),
            "heph.aws.sso_account: `account_id` must be the 12-digit",
        ),
        (
            sso_account_args(&[("start_url", s("http://acme.awsapps.com/start"))]),
            "heph.aws.sso_account: `start_url` must start with `https://`",
        ),
        (
            sso_account_args(&[("start_url", s("https://a.awsapps.com/start\n[profile x]"))]),
            "`start_url` may not hold whitespace",
        ),
        (
            sso_account_args(&[("sso_region", s("eu west 1"))]),
            "`sso_region` must be an AWS region",
        ),
        (
            sso_account_args(&[("session", s("a]b"))]),
            "`session` must be 1 to 64",
        ),
        (
            sso_account_args(&[("role", s("Dev\nsso_role_name = Admin"))]),
            "`role` must be an IAM role name",
        ),
        (
            sso_account_args(&[("role", s(""))]),
            "`role` must not be empty",
        ),
        (sso_account_args(&[("bin", s("bin/aws"))]), "`bin` must be"),
        (
            sso_account_args(&[("ttl", s("0s"))]),
            "`ttl` must be at least 1s",
        ),
        (sso_account_args(&[("region", s("eu-west-1"))]), "region"),
        (
            sso_account_args(&[])
                .into_iter()
                .filter(|(k, _)| *k != "tools")
                .collect(),
            "tools",
        ),
    ];
    for (args, want) in cases {
        let err = expand("sso_account", &args).expect_err(want);
        assert!(format!("{err:#}").contains(want), "{want}: {err:#}");
    }
}

fn json_value(v: &serde_json::Value) -> Value {
    match v {
        serde_json::Value::String(t) => s(t),
        serde_json::Value::Object(m) => {
            Value::Map(m.iter().map(|(k, v)| (k.clone(), json_value(v))).collect())
        }
        other => panic!("not needed here: {other}"),
    }
}

/// `heph.aws.s3_auth` returns the helper dict. It refuses a setting that its
/// presenter refuses, so the error comes at the declaration.
#[test]
fn s3_auth_expands_to_the_signing_helper() -> anyhow::Result<()> {
    let endpoint = "https://objects.acme.dev:8443/storage/s3";
    let cases: Vec<Expansion<'_>> = vec![
        (
            "s3_auth",
            vec![],
            json!({"helper": {"presenter": "aws.s3"}}),
        ),
        (
            "s3_auth",
            vec![("endpoint", s(endpoint)), ("region", s("auto"))],
            json!({
                "helper": {"presenter": "aws.s3", "endpoint": endpoint, "region": "auto"},
            }),
        ),
    ];
    for (name, args, want) in cases {
        assert_eq!(expand(name, &args)?, want, "{args:?}");
    }
    // One case is enough: `s3_tests.rs` covers the settings that the presenter
    // refuses.
    let e = expand("s3_auth", &[("region", s("a b"))]).expect_err("not a region");
    let e = format!("{e:#}");
    assert!(
        e.contains("heph.aws.s3_auth") && e.contains("`region` is not a region name"),
        "{e}"
    );
    Ok(())
}
