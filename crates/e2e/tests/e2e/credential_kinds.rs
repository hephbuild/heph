//! The kind check (I14, E2): what a credential's source yields against what
//! its presentation reads. A source whose yield its declaration states is
//! checked when the declaration is parsed, before anything runs; a target
//! source is checked when its material is acquired, before any of it is
//! stored or presented. Either way the refusal is a typed [`KindMismatch`]
//! naming the source, and it never holds material.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::credential_errors::assert_absent_from_outputs;
use crate::credential_vendor_keys::{call, call_fn, list, map, s, vendor_call};
use crate::failure_slot::files_containing;
use crate::run_json::{JsonRun, run_json};
use hcore::htvalue::Value;
use heph::engine::Engine;
use heph::engine::credential::Chain;
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use hplugin::credential::source::{KindMismatch, Yield};
use std::sync::Arc;

/// The consumer.
const USE: &str = "//app:use";
/// The credential.
const CRED: &str = "//auth:c";
/// Material the producer prints into a field the presentation does not read.
const FIELD_SECRET: &str = "CRED-KINDS-FIELD-SECRET-4";
/// Material the producer writes into a file output.
const FILE_SECRET: &str = "CRED-KINDS-FILE-SECRET-8";

/// `//auth:c` from `auth` (its BUILD body), and `//app:use`, which holds it
/// and writes what it was presented to `o.txt`.
fn workspace(auth: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file("auth", auth);
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:c"], run = "printf '%s' \"$T\" > o.txt")
"#,
    );
    ws
}

/// `//auth:c` over a producer target printing `{"nope": FIELD_SECRET}` and
/// writing [`FILE_SECRET`] to a file output, presented as `${token}`: a yield
/// only acquiring it reveals, and one that does not fit.
fn target_source_workspace() -> Workspace {
    workspace(&format!(
        r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json", "kubeconfig": "kc"}},
       cache = False,
       run = ["printf '{{\"nope\":\"{FIELD_SECRET}\"}}' > cred.json", "printf {FILE_SECRET} > kc"])
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"],
       present = {{"env": {{"T": "${{token}}"}}, "files": {{"t": "${{token}}"}}}})
"#
    ))
}

/// `heph run //app:use --json`, which must fail.
async fn failed_run(ws: &Workspace) -> anyhow::Result<JsonRun> {
    let m = Matcher::Addr(parse_addr(USE)?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await?;
    assert!(run.res.is_err(), "{USE} must fail");
    ws.engine.failure_slots().writes_drained().await;
    Ok(run)
}

/// The consumer's def, which must be refused, and the typed refusal in it.
async fn refused_def(ws: &Workspace) -> anyhow::Result<(anyhow::Error, KindMismatch)> {
    let Err(e) = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr(USE)?)
        .await
    else {
        anyhow::bail!("{USE}'s def must be refused");
    };
    typed(e)
}

/// `e` and the [`KindMismatch`] somewhere in it, which it must hold.
fn typed(e: anyhow::Error) -> anyhow::Result<(anyhow::Error, KindMismatch)> {
    let Some(kind) = hcore::hmemoizer::find::<KindMismatch>(&e).cloned() else {
        anyhow::bail!("no typed KindMismatch in: {e:?}");
    };
    Ok((e, kind))
}

/// The credential's acquisition, which must be refused, and the typed
/// refusal in it.
async fn refused_acquire(ws: &Workspace) -> anyhow::Result<(anyhow::Error, KindMismatch)> {
    let rs = ws.engine.new_state();
    let Err(e) = ws
        .engine
        .acquire_credential(&rs, &parse_addr(CRED)?, &Chain::root())
        .await
    else {
        anyhow::bail!("{CRED} must not be acquired");
    };
    typed(e)
}

fn missing(k: &KindMismatch) -> Vec<&str> {
    k.missing.iter().map(|a| a.name.as_str()).collect()
}

/// T-K's parse-time rows, end to end: a source whose declared yield its
/// presentation cannot read is refused when the consumer's def is resolved,
/// naming the failing source's index, label and kind and the kinds the
/// presenter accepts — and no source runs, the one that fits included.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kind_mismatch_is_refused_at_parse() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("source-ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo > {ran}; printf '{{\"token\":\"t\"}}'"],
                      fields = {{"token": "token"}}),
                  heph.auth.env(["GITHUB_TOKEN"])],
       present = heph.gh.git(["github.com"]))
"#,
            ran = ran.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"],
       run = "true > o.txt")
"#,
    );

    let (e, kind) = refused_def(&ws).await?;
    assert_eq!(kind.credential, CRED);
    assert_eq!((kind.index, kind.label.as_str()), (2, "env(GITHUB_TOKEN)"));
    assert_eq!(
        kind.yields,
        Yield::Fields(["github_token".to_owned()].into())
    );
    assert_eq!(kind.presenter, "gh.git");
    assert_eq!(missing(&kind), ["password"]);
    assert_eq!(kind.accepted, ["basic", "bearer"]);
    let text = format!("{e:#}");
    assert!(text.contains("source 2 (env(GITHUB_TOKEN))"), "{text}");

    let run = failed_run(&ws).await?;
    let c = run.entry(CRED);
    assert_eq!(c["outcome"], "failed", "{c}");
    assert!(
        !ran.exists(),
        "a source ran before the declaration was refused"
    );
    Ok(())
}

/// E2: a target source's yield is known only once it has run, so parse lets
/// it through and the same check runs at acquire, before presentation — the
/// consumer never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_source_kind_is_checked_before_present() -> anyhow::Result<()> {
    let ws = target_source_workspace();
    Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr(USE)?)
        .await?;

    let (_, kind) = refused_acquire(&ws).await?;
    assert_eq!(
        (kind.index, kind.label.as_str()),
        (1, "target(//auth:fetch)")
    );
    assert_eq!(kind.yields, Yield::Fields(["nope".to_owned()].into()));
    assert_eq!(kind.presenter, "auth.template");
    assert_eq!(missing(&kind), ["token"]);

    let run = failed_run(&ws).await?;
    assert_ne!(run.entry(USE)["outcome"], "succeeded");
    assert!(
        run.entries.iter().any(|e| e["error"]
            .as_str()
            .is_some_and(|t| t.contains("needs `token`"))),
        "{:?}",
        run.entries
    );
    assert!(!ws.dir.path().join("app/o.txt").exists());
    Ok(())
}

/// E2: a refused target source's material reaches neither the consumer's
/// sandbox nor the credential store — the staged file output goes with the
/// refusal.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_mismatching_target_source_writes_nothing() -> anyhow::Result<()> {
    let ws = target_source_workspace();
    let run = failed_run(&ws).await?;
    assert_ne!(run.entry(USE)["outcome"], "succeeded");
    // Refused for its kind, so the producer ran and its outputs were read.
    assert!(
        run.entries.iter().any(|e| e["error"]
            .as_str()
            .is_some_and(|t| t.contains("(fields: nope)"))),
        "{:?}",
        run.entries
    );
    assert!(
        !ws.engine.home.join("sandbox/app/__target_use").exists(),
        "the consumer's sandbox was set up"
    );
    let store = ws.engine.home.join("auth");
    for secret in [FIELD_SECRET, FILE_SECRET] {
        assert_eq!(
            files_containing(&store, secret),
            Vec::<std::path::PathBuf>::new(),
            "the credential store keeps refused material"
        );
    }
    Ok(())
}

/// The helper half of `a_target_source_reports_cannot_refresh_once` (O-R8,
/// R-I5): a helper refresh of a target source never re-runs it, since that
/// resolves a target under the run's lock; the helper is told so, naming
/// the credential, and nothing is acquired or stored. (A target source's
/// kind is checked on its first acquire; no refresh re-checks it any more,
/// since none re-runs it, and an exec source's kind is checked at parse.)
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_of_a_target_source_cannot_refresh() -> anyhow::Result<()> {
    let ws = target_source_workspace();
    let Err(e) = crate::credential_refresh::refresh_held(
        &ws.engine,
        CRED,
        crate::credential_refresh::never_acquired(),
    )
    .await
    else {
        panic!("a target source must not be refreshed");
    };
    let msg = format!("{e:#}");
    assert!(msg.contains(CRED), "names the credential: {msg}");
    assert!(
        hcore::hmemoizer::find::<heph::engine::credential::RefreshCannot>(&e)
            .is_some_and(|c| { c.why == heph::engine::credential::CannotRefresh::TargetSource }),
        "says why, typed: {msg}"
    );
    assert!(
        hcore::hmemoizer::find::<KindMismatch>(&e).is_none(),
        "never re-run, so never kind-checked: {msg}"
    );
    let store = ws.engine.home.join("auth");
    for secret in [FIELD_SECRET, FILE_SECRET] {
        assert_eq!(
            files_containing(&store, secret),
            Vec::<std::path::PathBuf>::new(),
            "a refused refresh leaves material in the credential store"
        );
    }
    Ok(())
}

/// T-K: the refusal still names the source's index, label and kinds once it
/// has been through the memoizer — typed when the def is read again, and in
/// words in a run's failure, whose chain is compacted to text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_kind_error_survives_the_memoizer() -> anyhow::Result<()> {
    let ws = workspace(
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf t"], fields = {"token": "token"}),
                  heph.auth.env(["PASSWORD"])],
       present = {"env": {"T": "${token}"}})
"#,
    );
    let words = [
        "source 2 (env(PASSWORD))",
        "(fields: password)",
        "`auth.template` needs `token`",
        "it accepts bearer",
    ];
    let rs = ws.engine.new_state();
    for read in ["first", "memoized"] {
        let Err(e) = Arc::clone(&ws.engine)
            .get_def(rs.clone(), &parse_addr(USE)?)
            .await
        else {
            panic!("{USE}'s def must be refused");
        };
        let kind = hcore::hmemoizer::find::<KindMismatch>(&e)
            .unwrap_or_else(|| panic!("{read}: a typed KindMismatch: {e:?}"));
        assert_eq!(
            (kind.index, kind.label.as_str()),
            (2, "env(PASSWORD)"),
            "{read}"
        );
        assert_eq!(kind.accepted, ["bearer"], "{read}");
        let text = format!("{e:#}");
        for w in words {
            assert!(text.contains(w), "{read}: {w}: {text}");
        }
    }

    let run = failed_run(&ws).await?;
    let err = run.entry(CRED)["error"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    for w in words {
        assert!(err.contains(w), "{w}: {err}");
    }
    Ok(())
}

/// T-K: a refusal over material — a target source whose fields and file hold
/// secrets — carries field and file names, never their values, in the error,
/// a run's every output, `inspect failure` and the failure slots.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn kind_errors_carry_no_material() -> anyhow::Result<()> {
    let ws = target_source_workspace();
    let (e, _) = refused_acquire(&ws).await?;
    for secret in [FIELD_SECRET, FILE_SECRET] {
        for text in [format!("{e:#}"), format!("{e:?}")] {
            assert!(!text.contains(secret), "the refusal holds material: {text}");
        }
    }

    let run = failed_run(&ws).await?;
    let addrs = [USE, CRED, "//auth:fetch"];
    for secret in [FIELD_SECRET, FILE_SECRET] {
        assert_absent_from_outputs(&ws, &run, &addrs, secret)?;
        for addr in addrs {
            let slot = ws.engine.failure_slots().slot_dir(&parse_addr(addr)?);
            assert_eq!(
                files_containing(&slot, secret),
                Vec::<std::path::PathBuf>::new(),
                "{addr}'s failure slot"
            );
        }
    }
    Ok(())
}

/// `//auth:c` over a command printing a bare token, presented as `${token}`,
/// with `kind` passed to the source as written (empty for none).
fn raw_stdout_workspace(kind: &str) -> Workspace {
    workspace(&format!(
        r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf raw-tok-1"]{kind})],
       present = {{"env": {{"T": "${{token}}"}}}})
"#
    ))
}

/// D4: a raw stdout declared `kind = "bearer"` is the token: the bearer
/// presentation's check passes at parse, and the consumer is handed it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declared_kind_makes_a_raw_stdout_a_bearer() -> anyhow::Result<()> {
    let ws = raw_stdout_workspace(r#", kind = "bearer""#);
    let out = crate::common::artifact_string(&*ws.run(USE).await?);
    assert_eq!(out, "raw-tok-1");
    Ok(())
}

/// D4: the same source with no declared kind is still typed from its
/// fields: it yields `value`, which the presentation does not read, and is
/// refused at parse, before it runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_undeclared_raw_stdout_is_still_refused_at_parse() -> anyhow::Result<()> {
    let ws = raw_stdout_workspace("");
    let (_, kind) = refused_def(&ws).await?;
    assert_eq!((kind.index, kind.label.as_str()), (1, "exec(sh)"));
    assert_eq!(kind.yields, Yield::Fields(["value".to_owned()].into()));
    assert_eq!(missing(&kind), ["token"]);
    Ok(())
}

/// An engine with the vendor presenters' plugins configured beside auth's
/// (D7), each registered directly (no ABI round trip), gh's with its
/// functions, since its presenter declares an identity-token provider naming
/// one of them (G8).
fn vendor_engine() -> anyhow::Result<htestkit::Workspace> {
    htestkit::WorkspaceBuilder::new()?
        .with_plugin(hplugin_aws::PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(hplugin_aws::presenters()))
        })
        .with_plugin(hplugin_gcp::PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(hplugin_gcp::presenters()))
        })
        .with_plugin("gh", |_| {
            Ok(heph::engine::PluginParts::default()
                .with_presenters(hplugin_gh::credential::presenters())
                .with_credential_decl(hplugin_gh::credential::credential_decl())
                .with_functions(hplugin_gh::credential::functions("gh")))
        })
        .with_plugin(hplugin_k8s::PLUGIN, |_| {
            Ok(heph::engine::PluginParts::default().with_presenters(hplugin_k8s::presenters()))
        })
        .with_plugin("oci", |_| {
            Ok(heph::engine::PluginParts::default()
                .with_presenters(hplugin_oci::pluginoci::credential::presenters()))
        })
        .build()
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
    vendor_call(hplugin_gcp::functions::functions("gcp"), name, named)
}

/// The parse-time check of `//pkg:c` over `sources`, presented as `present`.
fn check_kinds(engine: &Engine, sources: Vec<Value>, present: Value) -> anyhow::Result<()> {
    let spec = hplugin::provider::TargetSpec {
        addr: parse_addr("//pkg:c")?,
        driver: hbuiltins::plugincredential::DRIVER_NAME.to_string(),
        config: [
            ("sources".to_string(), Value::List(sources)),
            ("present".to_string(), present),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    let def = hbuiltins::plugincredential::parse_declaration(&spec)?;
    engine.check_declared_kinds(&spec.addr, &def)
}

/// T-K, every row the parse-time check answers through a vendor plugin's
/// presenter (the template's rows are the engine's `kind_matching`). A `s3://`
/// cache row is the bootstrap's (stage 6), and git stands in for the
/// `github` row's presenter: `heph.gh.present` is a template plus the git
/// helper.
#[tokio::test]
async fn vendor_kind_matching() -> anyhow::Result<()> {
    use Verdict::{Accepted, Refused};
    let ws = vendor_engine()?;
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
    let oidc = || call("oidc", vec![s("auth.generic")], &[("audience", s("aud"))]);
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
            vec![gcp("access_token", &[("tools", s("//tools:gcloud"))])],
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
        let got = check_kinds(&ws.engine, sources, present);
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
    Ok(())
}

/// The `github` row as T-K states it: the kinds the presenter accepts are
/// named, and so is what the source yields.
#[tokio::test]
async fn a_kind_refusal_names_what_was_yielded_and_what_is_accepted() -> anyhow::Result<()> {
    let ws = vendor_engine()?;
    let e = check_kinds(
        &ws.engine,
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
    Ok(())
}

/// A bearer token presented through `oci.docker` with no `username` is
/// refused at parse, not when the registry answers: the presenter accepts
/// only `basic` then, and the refusal ends with its hint naming the setting.
/// With `username`, the same source accepts `bearer` too.
#[tokio::test]
async fn a_bearer_token_to_docker_needs_a_username() -> anyhow::Result<()> {
    let ws = vendor_engine()?;
    let token = || vec![call("env", vec![list(&["TOKEN"])], &[])];
    let e = check_kinds(
        &ws.engine,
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

    check_kinds(
        &ws.engine,
        token(),
        call_fn(
            "oci",
            "docker",
            vec![list(&["ghcr.io"])],
            &[("username", s("oauth2accesstoken"))],
        ),
    )
    .expect("a bearer token, under the configured username");
    Ok(())
}
