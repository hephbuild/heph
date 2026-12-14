//! The parse-time kind check (I14), table T-K: each source's yield, known
//! from its declaration, against what every presenter call of its
//! presentation reads.

use super::keys_golden::{call, call_fn, list, map, s};
use super::*;
use crate::engine::cache_test_support::addr;
use crate::engine::engine::PluginParts;
use hcore::htvalue::Value;

/// An engine with the vendor presenters' plugins configured beside auth's
/// (D7): the rows below present through aws, kubernetes and docker.
fn test_engine() -> (Engine, tempfile::TempDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let _rt = crate::engine::test_rt_enter();
    let mut engine = Engine::new(crate::engine::Config {
        parallelism: None,
        ..crate::engine::Config::for_tests(dir.path())
    })
    .expect("engine");
    for (plugin, presenters) in [
        (hplugin_aws::PLUGIN, hplugin_aws::presenters()),
        (hplugin_gcp::PLUGIN, hplugin_gcp::presenters()),
        ("gh", hplugin_gh::credential::presenters()),
        (hplugin_k8s::PLUGIN, hplugin_k8s::presenters()),
        ("oci", hplugin_oci::pluginoci::credential::presenters()),
    ] {
        // gh's presenter declares an identity-token provider naming one of
        // its functions, so its functions register with it (G8).
        let functions = if plugin == "gh" {
            hplugin_gh::credential::functions(plugin)
        } else {
            Vec::new()
        };
        engine
            .register_plugin(plugin, |_| {
                Ok(PluginParts::default()
                    .with_presenters(presenters)
                    .with_functions(functions))
            })
            .expect("register a presenter plugin");
    }
    (engine, dir)
}

/// What the check said about one declaration.
#[derive(Debug)]
enum Verdict {
    Accepted,
    /// Refused: the failing source's 1-based index, its label, and the
    /// fields it lacks.
    Refused(usize, &'static str, Vec<&'static str>),
}

/// `heph.auth.exec(["sh"], fields = {field: field, …})`.
fn exec_fields(fields: &[&str]) -> Value {
    let fields: Vec<(&str, Value)> = fields.iter().map(|f| (*f, s(f))).collect();
    call("exec", vec![list(&["sh"])], &[("fields", map(&fields))])
}

/// `heph.gcp.<name>(...)`, as a BUILD file calls it.
fn gcp(name: &str, named: &[(&str, Value)]) -> Value {
    super::keys_golden::vendor_call(hplugin_gcp::functions::functions("gcp"), name, named)
}

fn env_present(tmpl: &str) -> Value {
    map(&[("env", map(&[("T", s(tmpl))]))])
}

fn check(engine: &Engine, sources: Vec<Value>, present: Value) -> anyhow::Result<()> {
    let spec = hplugin::provider::TargetSpec {
        addr: addr("c"),
        driver: DRIVER_NAME.to_string(),
        config: [
            ("sources".to_string(), Value::List(sources)),
            ("present".to_string(), present),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let def = parse_declaration(&spec).expect("the declaration parses");
    engine.check_declared_kinds(&spec.addr, &def)
}

/// T-K, every row the parse-time check answers. A `s3://` cache row is the
/// bootstrap's (stage 6), and git stands in for the `github` row's
/// presenter: `heph.gh.present` is a template plus the git helper.
#[test]
fn kind_matching() {
    use Verdict::{Accepted, Refused};
    let (engine, _dir) = test_engine();
    let aws = || call_fn("aws", "process", vec![], &[]);
    let git = || call_fn("gh", "git", vec![list(&["github.com"])], &[]);
    let kubernetes = map(&[
        ("helper", s("k8s.kubernetes")),
        (
            "files",
            map(&[("kubeconfig", s("command: ${helper:command}"))]),
        ),
        ("env", map(&[("KUBECONFIG", s("${file:kubeconfig}"))])),
    ]);
    let oidc = || call("oidc", vec![s("generic")], &[("audience", s("aud"))]);
    let rows: Vec<(&str, Vec<Value>, Value, Verdict)> = vec![
        (
            "exec key pair to aws",
            vec![exec_fields(&["access_key_id", "secret_access_key"])],
            aws(),
            Accepted,
        ),
        (
            "the key pair in PascalCase",
            vec![exec_fields(&["AccessKeyId", "SecretAccessKey"])],
            aws(),
            Accepted,
        ),
        (
            "access_key_id only",
            vec![exec_fields(&["access_key_id"])],
            aws(),
            Refused(1, "exec(sh)", vec!["secret_access_key"]),
        ),
        (
            "env(GITHUB_TOKEN) to git",
            vec![call("env", vec![list(&["GITHUB_TOKEN"])], &[])],
            git(),
            Refused(1, "env(GITHUB_TOKEN)", vec!["password"]),
        ),
        (
            "env(GITHUB_TOKEN) to github",
            vec![call("env", vec![list(&["GITHUB_TOKEN"])], &[])],
            call_fn("gh", "present", vec![], &[]),
            Refused(1, "env(GITHUB_TOKEN)", vec!["token"]),
        ),
        (
            "env(PASSWORD) to git",
            vec![call("env", vec![list(&["PASSWORD"])], &[])],
            git(),
            Accepted,
        ),
        (
            "a raw file (value) to docker",
            vec![call("file", vec![s("~/.svc/token")], &[])],
            call_fn("oci", "docker", vec![list(&["ghcr.io"])], &[]),
            Refused(1, "file(~/.svc/token)", vec!["username"]),
        ),
        (
            "a raw file (value) to docker, under a configured username",
            vec![call("file", vec![s("~/.svc/token")], &[])],
            call_fn(
                "oci",
                "docker",
                vec![list(&["ghcr.io"])],
                &[("username", s("x-access-token"))],
            ),
            Accepted,
        ),
        ("oidc to kubernetes", vec![oidc()], kubernetes, Accepted),
        (
            "oidc to aws_process",
            vec![oidc()],
            aws(),
            Refused(
                1,
                "oidc(generic)",
                vec!["access_key_id", "secret_access_key"],
            ),
        ),
        (
            "oidc to aws_web_identity",
            vec![oidc()],
            call_fn(
                "aws",
                "web_identity",
                vec![],
                &[("role", s("arn:aws:iam::1:role/deployer"))],
            ),
            Accepted,
        ),
        (
            "username and password to docker",
            vec![exec_fields(&["username", "password"])],
            call_fn("oci", "docker", vec![list(&["ghcr.io"])], &[]),
            Accepted,
        ),
        (
            "token and password to docker",
            vec![exec_fields(&["token", "password"])],
            call_fn("oci", "docker", vec![list(&["ghcr.io"])], &[]),
            Refused(1, "exec(sh)", vec!["username"]),
        ),
        (
            "${Token} against token",
            vec![exec_fields(&["token"])],
            env_present("${Token}"),
            Refused(1, "exec(sh)", vec!["Token"]),
        ),
        (
            "a target source",
            vec![s("//auth:minted")],
            env_present("${nope}"),
            Accepted,
        ),
        (
            "two sources, the second does not fit",
            vec![
                exec_fields(&["token"]),
                call("env", vec![list(&["PASSWORD"])], &[]),
            ],
            env_present("${token}"),
            Refused(2, "env(PASSWORD)", vec!["token"]),
        ),
        (
            "a non-ASCII field name",
            vec![exec_fields(&["tokén"])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
        (
            "a field name holding a control byte",
            vec![exec_fields(&["tok\u{1}en"])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
        // D4: a declared kind, checked by name.
        (
            "a raw exec declared bearer, to ${token}",
            vec![call("exec", vec![list(&["sh"])], &[("kind", s("bearer"))])],
            env_present("${token}"),
            Accepted,
        ),
        (
            "the same raw exec undeclared, to ${token}",
            vec![call("exec", vec![list(&["sh"])], &[])],
            env_present("${token}"),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
        (
            "env(GITHUB_TOKEN) declared bearer, to github",
            vec![call(
                "env",
                vec![list(&["GITHUB_TOKEN"])],
                &[("kind", s("bearer"))],
            )],
            call_fn("gh", "present", vec![], &[]),
            Accepted,
        ),
        (
            "a raw exec declared basic with a literal username, to git",
            vec![call(
                "exec",
                vec![list(&["sh"])],
                &[
                    ("kind", s("basic")),
                    (
                        "fields",
                        map(&[("username", map(&[("literal", s("AWS"))]))]),
                    ),
                ],
            )],
            git(),
            Accepted,
        ),
        (
            "a raw exec declared bearer, to aws_process",
            vec![call("exec", vec![list(&["sh"])], &[("kind", s("bearer"))])],
            aws(),
            Refused(1, "exec(sh)", vec!["access_key_id", "secret_access_key"]),
        ),
        (
            "heph.gcp.access_token to heph.gcp.token_env",
            vec![gcp("access_token", &[("tool", s("//tools:gcloud"))])],
            gcp("token_env", &[]),
            Accepted,
        ),
        (
            "an id_token to heph.gcp.token_env",
            vec![oidc()],
            gcp("token_env", &[]),
            Refused(1, "oidc(generic)", vec!["token"]),
        ),
        (
            "a key pair to heph.gcp.token_env",
            vec![exec_fields(&["access_key_id", "secret_access_key"])],
            gcp("token_env", &[]),
            Refused(1, "exec(sh)", vec!["token"]),
        ),
    ];
    for (row, sources, present, want) in rows {
        let got = check(&engine, sources, present);
        match (want, got) {
            (Accepted, Ok(())) => {}
            (Refused(index, label, missing), Err(e)) => {
                let k = e
                    .downcast_ref::<KindMismatch>()
                    .unwrap_or_else(|| panic!("{row}: not a KindMismatch: {e:#}"));
                assert_eq!((k.index, k.label.as_str()), (index, label), "{row}");
                assert_eq!(
                    k.missing
                        .iter()
                        .map(|a| a.name.as_str())
                        .collect::<Vec<_>>(),
                    missing,
                    "{row}"
                );
                assert_eq!(k.credential, "//pkg:c", "{row}");
                let text = e.to_string();
                assert!(
                    text.contains(&format!("source {index} ({label})")),
                    "{row}: {text}"
                );
            }
            (want, got) => panic!("{row}: wanted {want:?}, got {got:?}"),
        }
    }
}

/// The `github` row as T-K states it: the kinds the presenter accepts are
/// named, and so is what the source yields.
#[test]
fn a_kind_refusal_names_what_was_yielded_and_what_is_accepted() {
    let (engine, _dir) = test_engine();
    let e = check(
        &engine,
        vec![call("env", vec![list(&["GITHUB_TOKEN"])], &[])],
        call_fn("gh", "git", vec![list(&["github.com"])], &[]),
    )
    .expect_err("refused");
    let k = e.downcast_ref::<KindMismatch>().expect("a KindMismatch");
    assert_eq!(k.presenter, "gh.git");
    // The registered kinds, in name order.
    assert_eq!(k.accepted, ["basic", "bearer"]);
    let text = e.to_string();
    for want in [
        "github_token",
        "basic, bearer",
        "`password` (spelled token or password or value)",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }
}

/// A bearer token presented through `oci.docker` with no `username` is
/// refused at parse, not when the registry answers: the presenter accepts
/// only `basic` then, and the refusal ends with its hint naming the setting.
/// With `username`, the same source accepts `bearer` too.
#[test]
fn a_bearer_token_to_docker_needs_a_username() {
    let (engine, _dir) = test_engine();
    let token = || vec![call("env", vec![list(&["TOKEN"])], &[])];
    let e = check(
        &engine,
        token(),
        call_fn("oci", "docker", vec![list(&["ghcr.io"])], &[]),
    )
    .expect_err("refused");
    let k = e.downcast_ref::<KindMismatch>().expect("a KindMismatch");
    assert_eq!(k.presenter, "oci.docker");
    assert_eq!(k.accepted, ["basic"]);
    let text = e.to_string();
    for want in [
        "yields bearer",
        "`username`",
        "username = \"…\"",
        "oauth2accesstoken",
    ] {
        assert!(text.contains(want), "{want}: {text}");
    }

    check(
        &engine,
        token(),
        call_fn(
            "oci",
            "docker",
            vec![list(&["ghcr.io"])],
            &[("username", s("oauth2accesstoken"))],
        ),
    )
    .expect("a bearer token, under the configured username");
}
