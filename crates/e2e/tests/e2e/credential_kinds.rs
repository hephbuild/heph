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
use crate::failure_slot::files_containing;
use crate::run_json::{JsonRun, run_json};
use heph::engine::credential::Chain;
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use hplugin::credential::source::{KindMismatch, MaterialKind, Yield};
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
       present = heph.auth.git(["github.com"]))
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
    assert_eq!(kind.presenter, "auth.git");
    assert_eq!(missing(&kind), ["password"]);
    assert_eq!(kind.accepted, [MaterialKind::Bearer, MaterialKind::Basic]);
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
    assert!(msg.contains("resolves a target"), "says why: {msg}");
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
        assert_eq!(kind.accepted, [MaterialKind::Bearer], "{read}");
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
