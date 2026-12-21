//! How a consumer's failure reads when one of its credentials could not be
//! acquired or presented: what failed, in words that say what to do, with
//! the sign-in command as a hint rather than prose — and never a secret.
//!
//! Every fixture holds a planted secret: the material of a credential the
//! consumer holds first (`//auth:held`), which the failing source prints on
//! its stderr where it runs at all. Each test then searches every output the
//! failure reaches for it: `run --json`, the CI boxes, the interactive
//! report, `inspect failure --json`, the events and the slot's
//! `diagnostic.json`.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::run_json::{JsonRun, run_json, run_json_cancel_on_file};
use heph::commands::inspect::failure::{FailureView, inspect_view, print_to};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use hplugin::credential::source::{KindMismatch, Yield};
use serde_json::Value;
use std::io::{Read as _, Write as _};
use std::sync::Arc;

/// The held credential's material.
const SECRET: &str = "CRED-ERRORS-SECRET-9";

/// `//auth:held`, whose material is [`SECRET`], plus `//auth:<name>` from
/// `source` (a `heph.auth.*` source expression) presented as `present`, and
/// `//app:use`, which holds both.
fn workspace(source: &str, present: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "held", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"HELD": "${{token}}"}}}})
target(name = "c", driver = "auth.credential", sources = [{source}], present = {present})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:held", "//auth:c"],
       run = "true > o.txt")
"#,
    );
    ws
}

/// An env presentation of `${value}`.
const ENV_VALUE: &str = r#"{"env": {"C": "${value}"}}"#;

/// `heph run //app:use --json`, which must not succeed; the slots written.
async fn not_built(ws: &Workspace) -> JsonRun {
    let m = Matcher::Addr(parse_addr("//app:use").expect("addr"));
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await
    .expect("the run ends");
    assert!(run.res.is_err(), "//app:use must fail");
    ws.engine.failure_slots().writes_drained().await;
    run
}

/// `heph run //app:use --json`, which must fail as `//app:use`'s own
/// failure; its slot written.
async fn failed(ws: &Workspace) -> JsonRun {
    let run = not_built(ws).await;
    assert_eq!(
        run.entry("//app:use")["outcome"],
        "failed",
        "{:?}",
        run.entries
    );
    run
}

/// The consumer's `--json` `error`.
fn error(run: &JsonRun) -> String {
    run.entry("//app:use")["error"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

/// The consumer's `--json` hint texts, but a walk's own: those of kind
/// `credential_source` repeat a source's `hint`, read through [`walk`].
fn hints(run: &JsonRun) -> Vec<String> {
    run.entry("//app:use")["hints"]
        .as_array()
        .map(|hs| {
            hs.iter()
                .filter(|h| h["kind"] != "credential_source")
                .filter_map(|h| h["text"].as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

/// The consumer's `--json` `credential_walk`: each source's `skipped` and
/// `hint`, one line each.
fn walk(run: &JsonRun) -> String {
    let mut lines = Vec::new();
    let sources = run
        .entry("//app:use")
        .get("credential_walk")
        .and_then(|w| w.get("sources"))
        .and_then(serde_json::Value::as_array);
    for s in sources.into_iter().flatten() {
        lines.extend(
            ["skipped", "hint"]
                .into_iter()
                .filter_map(|k| s.get(k).and_then(|v| v.as_str()).map(str::to_string)),
        );
    }
    lines.join("\n")
}

/// Panic if any output of `run` holds [`SECRET`].
fn assert_no_secret(ws: &Workspace, run: &JsonRun) -> anyhow::Result<()> {
    assert_no_secret_for(ws, run, &["//app:use"])
}

/// [`assert_no_secret`], reading `inspect failure --json` and the slot's
/// `diagnostic.json` of each of `addrs`.
fn assert_no_secret_for(ws: &Workspace, run: &JsonRun, addrs: &[&str]) -> anyhow::Result<()> {
    assert_absent_from_outputs(ws, run, addrs, SECRET)
}

/// Panic if `needle` is in any output of `run` — `run --json`, the CI boxes,
/// the report, the events — or in `inspect failure --json` or the slot's
/// `diagnostic.json` of any of `addrs`.
pub(crate) fn assert_absent_from_outputs(
    ws: &Workspace,
    run: &JsonRun,
    addrs: &[&str],
    needle: &str,
) -> anyhow::Result<()> {
    let mut outputs = vec![
        ("run --json", serde_json::to_string(&run.entries)?),
        ("the CI boxes", run.boxes.clone()),
        ("the report", run.report.clone()),
        ("the events", format!("{:?}", run.events)),
    ];
    for addr in addrs {
        let addr = parse_addr(addr)?;
        let view = inspect_view(&ws.engine, &addr)?;
        let json = output::JsonArgs::<FailureView>::try_parse_from(["--json"])?;
        let mut buf = Vec::new();
        print_to(
            &json,
            &addr,
            view.as_ref(),
            &mut buf,
            output::Style::Compact,
        )?;
        outputs.push(("inspect failure --json", String::from_utf8(buf)?));
        let diag = ws
            .engine
            .failure_slots()
            .slot_dir(&addr)
            .join("diagnostic.json");
        if let Ok(text) = std::fs::read_to_string(&diag) {
            outputs.push(("diagnostic.json", text));
        }
    }
    for (what, text) in outputs {
        assert!(!text.contains(needle), "{what} holds the secret:\n{text}");
    }
    Ok(())
}

/// 1b: a program that is not installed is not something a sign-in fixes,
/// even on a source that declares a `login`: no "needs a sign-in", no
/// `heph auth login` hint, and the hint says where the program is looked up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missing_program_is_not_a_sign_in() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.auth.exec(["heph-e2e-no-such-tool"], login = [["heph-e2e-no-such-tool", "login"]])"#,
        ENV_VALUE,
    );
    let run = failed(&ws).await;
    let (err, hints, w) = (error(&run), hints(&run), walk(&run));
    assert!(!err.contains("sign-in"), "{err}");
    assert!(!w.contains("sign-in"), "{w}");
    assert!(err.contains("no source applies"), "{err}");
    assert!(
        hints.iter().all(|h| !h.contains("heph auth login")),
        "{hints:?}"
    );
    assert!(w.contains("on this host's PATH"), "{w}");
    assert!(
        !w.contains("heph auth login"),
        "no sign-in in its hint: {w}"
    );
    assert_no_secret(&ws, &run)
}

/// 1b: a chain whose sign-in-fixable source is not its first names that
/// source, and the command is a hint of its own, ending at the address.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_out_source_is_named_and_its_command_is_a_hint() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.auth.exec(["heph-e2e-no-such-tool"]),
           heph.auth.passthrough(paths = {"cfg": "/heph-e2e/no/such/dir"}, login = [["true"]])"#,
        r#"{"env": {"C": "${file:cfg}"}}"#,
    );
    let run = failed(&ws).await;
    let (err, hints) = (error(&run), hints(&run));
    assert!(err.contains("needs a sign-in (passthrough(cfg))"), "{err}");
    assert!(!err.contains("heph auth login"), "{err}");
    assert!(
        hints.iter().any(|h| h == "run `heph auth login //auth:c`"),
        "{hints:?}"
    );
    assert_no_secret(&ws, &run)
}

/// 2a: a command that fails says its exit code once, in heph's words, and a
/// source with a `login` offers it as a hint.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_command_says_its_code_and_offers_the_sign_in() -> anyhow::Result<()> {
    let ws = workspace(
        &format!(
            r#"heph.auth.exec(["sh", "-c", "echo 'denied for {SECRET}' >&2; exit 3"], login = [["true"]])"#
        ),
        ENV_VALUE,
    );
    let run = failed(&ws).await;
    let (err, hints) = (error(&run), hints(&run));
    assert!(err.contains("`sh` exited with code 3"), "{err}");
    assert!(!err.contains("exit status"), "{err}");
    assert!(err.contains("denied for [redacted]"), "{err}");
    assert!(
        hints.iter().any(|h| h == "run `heph auth login //auth:c`"),
        "{hints:?}"
    );
    assert_no_secret(&ws, &run)
}

/// 2b: a program named by path is checked as a path: one that is not there
/// "does not exist", one that cannot run "is not executable" — neither is
/// "not found on PATH".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_program_path_says_what_is_wrong_with_it() -> anyhow::Result<()> {
    let ws = workspace(r#"heph.auth.exec(["/heph-e2e/no/such/tool"])"#, ENV_VALUE);
    let run = failed(&ws).await;
    let w = walk(&run);
    assert!(w.contains("/heph-e2e/no/such/tool does not exist"), "{w}");
    assert!(!w.contains("on PATH"), "{w}");
    assert_no_secret(&ws, &run)?;

    let tools = tempfile::tempdir()?;
    let tool = tools.path().join("notexec");
    std::fs::write(&tool, "#!/bin/sh\necho hi\n")?;
    let ws = workspace(
        &format!(r#"heph.auth.exec(["{}"])"#, tool.display()),
        ENV_VALUE,
    );
    let run = failed(&ws).await;
    let w = walk(&run);
    assert!(
        w.contains(&format!("{} is not executable", tool.display())),
        "{w}"
    );
    assert_no_secret(&ws, &run)
}

/// 3b: a command that prints nothing is refused at acquire, rather than
/// presented as an empty value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_prints_nothing_is_refused() -> anyhow::Result<()> {
    let ws = workspace(r#"heph.auth.exec(["true"])"#, ENV_VALUE);
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(err.contains("`true` printed nothing"), "{err}");
    assert_no_secret(&ws, &run)
}

/// 3d: a netrc value with whitespace is refused where it is rendered, naming
/// the field and never the value or the sandbox path. The value holds the
/// planted secret, so a message quoting it fails the secret search too.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_netrc_value_with_whitespace_is_refused_at_render() -> anyhow::Result<()> {
    let ws = workspace(
        &format!(
            r#"heph.auth.exec(["sh", "-c", "printf '{{\"username\":\"u\",\"token\":\"a {SECRET}\"}}'"],
               fields = {{"username": "username", "token": "token"}})"#
        ),
        r#"heph.auth.netrc(["files.example"])"#,
    );
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(err.contains("`token` holds whitespace"), "{err}");
    assert!(!err.contains("sandbox"), "{err}");
    assert!(!err.contains("a [redacted]"), "{err}");
    assert_no_secret(&ws, &run)
}

/// 3c: a `present` naming a field the source does not yield is the
/// credential's declaration defect, as a missing dep is its declarer's: the
/// credential is the culprit, located at its `present`, and the consumer is
/// skipped with the edge to it in its path. It is refused when the
/// declaration is parsed (I14), before the source runs: a typed
/// [`KindMismatch`] naming the source and the field it lacks.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unknown_present_field_blames_the_credential() -> anyhow::Result<()> {
    let ws = workspace(
        r#"heph.auth.exec(["sh", "-c", "printf tok"])"#,
        r#"{"env": {"C": "${nope}"}}"#,
    );
    let m = Matcher::Addr(parse_addr("//app:use")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await?;
    assert!(run.res.is_err(), "//app:use must fail");
    ws.engine.failure_slots().writes_drained().await;
    let use_ = run.entry("//app:use");
    assert_eq!(use_["outcome"], "skipped", "{use_}");
    assert_eq!(use_["root"], "//auth:c", "{use_}");
    assert_eq!(
        use_["path"],
        serde_json::json!(["//app:use", "//auth:c"]),
        "{use_}"
    );
    let c = run.entry("//auth:c");
    assert_eq!(c["outcome"], "failed", "{c}");
    assert_eq!(c["root"], "//auth:c", "{c}");
    // Refused when the consumer's def is resolved, nothing acquired; typed
    // there, since a run's failure record keeps no chain.
    let Err(res) = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr("//app:use")?)
        .await
    else {
        panic!("//app:use's def must be refused");
    };
    let kind = hcore::hmemoizer::find::<KindMismatch>(&res)
        .unwrap_or_else(|| panic!("a typed KindMismatch: {res:?}"));
    assert_eq!(kind.credential, "//auth:c");
    assert_eq!((kind.index, kind.label.as_str()), (1, "exec(sh)"));
    assert_eq!(kind.yields, Yield::Fields(["value".to_owned()].into()));
    assert_eq!(kind.presenter, "auth.template");
    assert_eq!(
        kind.missing
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["nope"]
    );
    let err = c["error"].as_str().unwrap_or_default();
    assert!(err.contains("needs `nope`"), "{err}");
    // `present = …` on the credential's line of `auth/BUILD`.
    let line = "target(name = \"c\", driver = \"auth.credential\", sources = \
                [heph.auth.exec([\"sh\", \"-c\", \"printf tok\"])], ";
    assert_eq!(
        c["location"],
        serde_json::json!({"file": "auth/BUILD", "line": 6, "col": line.len() + 1, "stale": false}),
        "at its `present`: {c}"
    );
    assert_no_secret(&ws, &run)
}

/// 5: a target that is no credential, listed under `credentials`, is located
/// at that `credentials` option, not at the start of the call.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_wrong_kind_credential_is_located_at_its_credentials() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"target(name = "c", driver = "bash", out = "o.txt", run = "true > o.txt")"#,
    );
    let call = r#"target(name = "use", driver = "bash", out = "o.txt", "#;
    ws.write_build_file(
        "app",
        &format!(r#"{call}credentials = ["//auth:c"], run = "true > o.txt")"#),
    );
    let run = failed(&ws).await;
    let use_ = run.entry("//app:use");
    assert!(error(&run).contains("is a `bash` target"), "{use_}");
    assert_eq!(
        use_["location"],
        serde_json::json!({"file": "app/BUILD", "line": 1, "col": call.len() + 1, "stale": false}),
        "at `credentials`: {use_}"
    );
    Ok(())
}

/// 6b: a credential listed under `deps` or `tools` is refused, located at
/// that option. It used to be given nothing, silently.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_credential_in_deps_or_tools_is_refused_at_that_option() -> anyhow::Result<()> {
    for option in ["deps", "tools"] {
        let ws = Workspace::new();
        ws.write_build_file(
            "auth",
            &format!(
                r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.env(["CRED_ERRORS_NEVER_READ"])], present = {ENV_VALUE})"#
            ),
        );
        let call = r#"target(name = "use", driver = "bash", out = "o.txt", "#;
        ws.write_build_file(
            "app",
            &format!(r#"{call}{option} = ["//auth:c"], run = "true > o.txt")"#),
        );
        let run = failed(&ws).await;
        let use_ = run.entry("//app:use");
        assert!(
            error(&run).contains(&format!(
                "//auth:c is a credential: name it in `credentials = [...]`, not `{option}`"
            )),
            "{use_}"
        );
        assert_eq!(
            use_["location"],
            serde_json::json!({"file": "app/BUILD", "line": 1, "col": call.len() + 1, "stale": false}),
            "at `{option}`: {use_}"
        );
    }
    Ok(())
}

/// 6b: `heph run <credential>` is refused, pointing at `heph auth explain`:
/// a credential is acquired for the targets that name it, never run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn running_a_credential_points_at_auth_explain() -> anyhow::Result<()> {
    let ws = workspace(r#"heph.auth.env(["CRED_ERRORS_NEVER_READ"])"#, ENV_VALUE);
    let m = Matcher::Addr(parse_addr("//auth:c")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await
    .expect("the run ends");
    let err = format!(
        "{:#}",
        run.res.expect_err("running a credential is refused")
    );
    assert!(
        err.contains("//auth:c is a credential") && err.contains("heph auth explain //auth:c"),
        "{err}"
    );
    Ok(())
}

/// The start of credential `name`'s call in [`loop_workspace`], up to its
/// `sources` option.
fn loop_call(name: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "auth.credential", present = {{"env": {{"C_{name}": "${{value}}"}}}}, "#
    )
}

/// How a credential of [`loop_workspace`] needs another.
#[derive(Clone, Copy)]
enum Needs<'a> {
    /// Its exec source lists it under `credentials`.
    Exec(&'a str),
    /// Its source is that credential (a delegation).
    Delegate(&'a str),
}

/// `auth/BUILD` holding `//auth:held` (line 1), whose material is
/// [`SECRET`], then one credential per `(name, needs)` on its own line (line
/// 2 onwards), whose one source needs `//auth:<needs>`. `//app:use` holds
/// `//auth:held`, then `//auth:<first>`.
fn loop_workspace(creds: &[(&str, Needs<'_>)], first: &str) -> Workspace {
    let ws = Workspace::new();
    let mut build = format!(
        r#"target(name = "held", driver = "auth.credential", sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"], fields = {{"token": "token"}})], present = {{"env": {{"HELD": "${{token}}"}}}})"#
    );
    for (name, needs) in creds {
        build.push('\n');
        build.push_str(&loop_call(name));
        build.push_str(&match needs {
            Needs::Exec(needs) => format!(
                r#"sources = [heph.auth.exec(["sh", "-c", "printf {name}"], credentials = ["//auth:{needs}"])])"#
            ),
            Needs::Delegate(needs) => format!(r#"sources = ["//auth:{needs}"])"#),
        });
    }
    build.push('\n');
    ws.write_build_file("auth", &build);
    ws.write_build_file(
        "app",
        &format!(
            r#"target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:held", "//auth:{first}"], run = "true > o.txt")"#
        ),
    );
    ws
}

/// 6c: a credential loop is the failure of the credential whose source
/// closes it, located at that credential's `sources`, the option that names
/// the earlier member. The text is the loop alone, in walk order from the
/// member the walk reached first, as a dependency cycle's is; the consumer
/// is skipped behind the culprit; heph exits 1.
async fn a_loop_blames_its_closing_credential(
    creds: &[(&str, Needs<'_>)],
    first: &str,
    culprit: &str,
    line: usize,
    path: &str,
) -> anyhow::Result<()> {
    let ws = loop_workspace(creds, first);
    let m = Matcher::Addr(parse_addr("//app:use")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await?;
    ws.engine.failure_slots().writes_drained().await;
    let err = run.res.as_ref().expect_err("//app:use must fail");
    // Exit 1: neither a cancel (130) nor an output failure (2).
    assert!(!heph::commands::errors::is_cancelled(err), "{err:#}");
    assert_eq!(output::exit_code(err), None, "{err:#}");
    let use_ = run.entry("//app:use");
    assert_eq!(use_["outcome"], "skipped", "{use_}");
    assert_eq!(use_["root"], culprit, "{use_}");
    let c = run.entry(culprit);
    assert_eq!(c["outcome"], "failed", "{c}");
    assert_eq!(c["root"], culprit, "{c}");
    let loop_text = format!("credential loop: {path}");
    assert_eq!(c["error"], loop_text, "{c}");
    let hint = format!("give {culprit}'s source a bootstrap credential");
    assert!(c["hints"].to_string().contains(&hint), "{c}");
    let name = culprit.trim_start_matches("//auth:");
    assert_eq!(
        c["location"],
        serde_json::json!({"file": "auth/BUILD", "line": line, "col": loop_call(name).len() + 1, "stale": false}),
        "at the closing credential's `sources`: {c}"
    );
    assert_eq!(run.box_count(), 1, "{}", run.boxes);
    assert_eq!(run.boxes.matches(&loop_text).count(), 1, "{}", run.boxes);
    assert_no_secret_for(&ws, &run, &["//app:use", culprit])
}

/// 6c: `a` needs `b`, `b` needs `a`: `b` closes the loop.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_two_credential_loop_blames_the_closing_credential() -> anyhow::Result<()> {
    a_loop_blames_its_closing_credential(
        &[("a", Needs::Exec("b")), ("b", Needs::Exec("a"))],
        "a",
        "//auth:b",
        3,
        "//auth:a → //auth:b → //auth:a",
    )
    .await
}

/// 6c: a credential whose source names itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_self_loop_blames_the_credential() -> anyhow::Result<()> {
    a_loop_blames_its_closing_credential(
        &[("a", Needs::Exec("a"))],
        "a",
        "//auth:a",
        2,
        "//auth:a → //auth:a",
    )
    .await
}

/// 6c: the same through delegations, `a`'s source being `b` and `b`'s `a`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_delegation_loop_blames_the_closing_credential() -> anyhow::Result<()> {
    a_loop_blames_its_closing_credential(
        &[("a", Needs::Delegate("b")), ("b", Needs::Delegate("a"))],
        "a",
        "//auth:b",
        3,
        "//auth:a → //auth:b → //auth:a",
    )
    .await
}

/// 6c: the consumer names `x`, which needs `a`; `a` → `b` → `c` → `a` is
/// the loop, `c` closes it, and `x`, outside it, is not in its text.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_three_credential_loop_reached_through_another_blames_its_closing_credential()
-> anyhow::Result<()> {
    a_loop_blames_its_closing_credential(
        &[
            ("x", Needs::Exec("a")),
            ("a", Needs::Exec("b")),
            ("b", Needs::Exec("c")),
            ("c", Needs::Exec("a")),
        ],
        "x",
        "//auth:c",
        5,
        "//auth:a → //auth:b → //auth:c → //auth:a",
    )
    .await
}

/// `auth/BUILD` holding `//auth:held`, `//auth:c` minted by the producer
/// `//auth:mint`, which uses `mint_uses`, and `extra`; `//app:use` holds
/// `//auth:held`, then `//auth:c`.
fn producer_workspace(mint_uses: &str, extra: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "held", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"HELD": "${{token}}"}}}})
target(name = "mint", driver = "bash", cache = False, credentials = ["{mint_uses}"],
       out = {{"credential": "cred.json"}},
       run = ["printf '{{\"token\":\"kc\",\"expires_in\":3600}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"C": "${{token}}"}}}})
{extra}
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:held", "//auth:c"], run = "true > o.txt")"#,
    );
    ws
}

/// A producer whose dependency closure uses the credential it produces is a
/// loop, caught before the producer runs: never a wait on that credential's
/// own cell.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_producer_using_its_own_credential_is_a_loop() -> anyhow::Result<()> {
    let ws = producer_workspace("//auth:c", "");
    let m = Matcher::Addr(parse_addr("//app:use")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await
    .expect("a producer loop ends");
    ws.engine.failure_slots().writes_drained().await;
    run.res.as_ref().expect_err("//app:use must fail");
    let c = run.entry("//auth:c");
    assert_eq!(c["outcome"], "failed", "{c}");
    assert_eq!(c["error"], "credential loop: //auth:c → //auth:c", "{c}");
    assert!(
        c["hints"]
            .to_string()
            .contains("give //auth:c's source a bootstrap credential"),
        "{c}"
    );
    assert_no_secret_for(&ws, &run, &["//app:use", "//auth:c"])
}

/// Two producers, each using the credential the other produces, are one
/// loop: the failure of the credential whose producer closes it, in walk
/// order, never the dependency cycle the producers' edges also form.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn producers_using_each_others_credentials_are_a_loop() -> anyhow::Result<()> {
    let ws = producer_workspace(
        "//auth:d",
        r#"target(name = "mint2", driver = "bash", cache = False, credentials = ["//auth:c"],
       out = {"credential": "cred.json"},
       run = ["printf '{\"token\":\"kd\",\"expires_in\":3600}' > cred.json"])
target(name = "d", driver = "auth.credential", sources = ["//auth:mint2"],
       present = {"env": {"D": "${token}"}})"#,
    );
    let m = Matcher::Addr(parse_addr("//app:use")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        run_json(&ws.engine, &m, &["--json"], None),
    )
    .await
    .expect("a producer loop ends");
    ws.engine.failure_slots().writes_drained().await;
    run.res.as_ref().expect_err("//app:use must fail");
    let d = run.entry("//auth:d");
    assert_eq!(d["outcome"], "failed", "{d}");
    assert_eq!(
        d["error"], "credential loop: //auth:c → //auth:d → //auth:c",
        "{d}"
    );
    assert_no_secret_for(&ws, &run, &["//app:use", "//auth:d"])
}

/// A credential the producer's closure uses that is signed out fails the
/// produced credential naming which target uses it, and offers that
/// credential's sign-in.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_out_closure_credential_names_its_user_and_offers_its_sign_in()
-> anyhow::Result<()> {
    let ws = producer_workspace(
        "//auth:g",
        r#"target(name = "g", driver = "auth.credential",
       sources = [heph.auth.passthrough(paths = {"cfg": "/heph-e2e/no/such/dir"}, login = [["true"]])],
       present = {"env": {"G": "${file:cfg}"}})"#,
    );
    let run = failed(&ws).await;
    let (err, hints) = (error(&run), hints(&run));
    assert!(err.contains("//auth:mint uses //auth:g"), "{err}");
    assert!(err.contains("needs a sign-in"), "{err}");
    assert!(
        hints.iter().any(|h| h == "run `heph auth login //auth:g`"),
        "{hints:?}"
    );
    assert_no_secret(&ws, &run)
}

/// A source's stderr is kept to its last lines: the end of a long one, and
/// how much was left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_long_stderr_is_capped_to_its_tail() -> anyhow::Result<()> {
    let ws = workspace(
        &format!(
            r#"heph.auth.exec(["sh", "-c", "echo {SECRET} >&2; i=1; while [ $i -le 100 ]; do printf 'line-%03d\n' $i >&2; i=$((i+1)); done; exit 1"])"#
        ),
        ENV_VALUE,
    );
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(err.contains("line-100"), "{err}");
    assert!(!err.contains("line-050"), "{err}");
    assert!(err.contains("earlier lines of stderr not shown"), "{err}");
    assert_no_secret(&ws, &run)
}

/// A source that hangs is stopped at its `timeout` and fails saying so: a
/// failure, not a cancellation. It prints the planted secret first, so a
/// timeout message carrying its stderr unredacted fails the secret search.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_hung_source_times_out() -> anyhow::Result<()> {
    let ws = workspace(
        &format!(r#"heph.auth.exec(["sh", "-c", "echo {SECRET} >&2; sleep 20"], timeout = "1s")"#),
        ENV_VALUE,
    );
    let started = std::time::Instant::now();
    let run = failed(&ws).await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(15),
        "stopped at its timeout: {:?}",
        started.elapsed()
    );
    let err = error(&run);
    assert!(err.contains("`sh` timed out after 1s"), "{err}");
    assert_no_secret(&ws, &run)
}

/// 8: Ctrl-C while a credential source runs is a cancellation: the request
/// says so, the consumer's entry is `cancelled`, no box is printed and no
/// failure slot is written.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cancel_during_a_credential_source_is_a_cancellation() -> anyhow::Result<()> {
    let marker_dir = tempfile::tempdir()?;
    let marker = marker_dir.path().join("started");
    let ws = workspace(
        &format!(
            r#"heph.auth.exec(["sh", "-c", "echo {SECRET} >&2; : > '{}'; sleep 20"])"#,
            marker.display()
        ),
        ENV_VALUE,
    );
    let m = Matcher::Addr(parse_addr("//app:use")?);
    let run = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        run_json_cancel_on_file(&ws.engine, &m, &["--json"], &marker),
    )
    .await
    .expect("the cancelled run ends");
    ws.engine.failure_slots().writes_drained().await;
    let err = run.res.as_ref().expect_err("cancelled");
    assert!(heph::commands::errors::is_cancelled(err), "{err:#}");
    let entry: &Value = run.entry("//app:use");
    assert_eq!(entry["outcome"], "cancelled", "{entry}");
    assert_eq!(run.box_count(), 0, "{}", run.boxes);
    assert!(!run.report.contains('✗'), "{}", run.report);
    let slot = ws
        .engine
        .failure_slots()
        .slot_dir(&parse_addr("//app:use")?);
    assert!(!slot.exists(), "no failure slot: {}", slot.display());
    assert_no_secret(&ws, &run)
}

/// A loopback server answering every request with `status` (`"401
/// Unauthorized"`) and no body, and its base url.
fn serve_status(status: &'static str) -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let url = format!("http://{}", listener.local_addr().expect("addr"));
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut buf = [0u8; 4096];
            // Best effort: a client that hung up gets nothing.
            if sock.read(&mut buf).is_ok() {
                let _sent: std::io::Result<()> = write!(
                    sock,
                    "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
            }
        }
    });
    url
}

/// `//auth:c`, whose token is [`SECRET`], presented as the netrc entry for
/// 127.0.0.1, and `//app:use`, an `http_fetch` of `url` sending it.
fn fetch_workspace(url: &str) -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"username\":\"u\",\"token\":\"{SECRET}\"}}'"],
           fields = {{"username": "username", "token": "token"}})],
       present = heph.auth.netrc(["127.0.0.1"]))
"#
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "use", driver = "http_fetch", url = "{url}", credentials = ["//auth:c"],
       cache = False)
"#
        ),
    );
    ws
}

/// What a refused fetch's message must not carry: the HTTP library's own
/// text and where the download was going.
const FETCH_NOISE: [&str; 6] = [
    "client error",
    "Unauthorized",
    "Forbidden",
    "Not Found",
    "download to",
    "sandbox",
];

/// 4: a server refusing the credential sent says so first, with the
/// response's status: the credential named, the url once, and nothing of the
/// HTTP library's text or the sandbox.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_credential_leads_with_the_status() -> anyhow::Result<()> {
    for (line, code) in [("401 Unauthorized", 401), ("403 Forbidden", 403)] {
        let url = format!("{}/x", serve_status(line));
        let ws = fetch_workspace(&url);
        let run = failed(&ws).await;
        let err = error(&run);
        assert!(
            err.starts_with(&format!("server refused credential //auth:c (HTTP {code})")),
            "{err}"
        );
        assert_eq!(err.matches(&url).count(), 1, "the url once: {err}");
        for noise in FETCH_NOISE {
            assert!(!err.contains(noise), "{noise:?} in {err}");
        }
        assert_no_secret(&ws, &run)?;
    }
    Ok(())
}

/// 7′: a 404 to a request that carried a credential says the credential was
/// sent: GitHub answers 404 for a repository the token cannot see.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_404_with_a_credential_says_it_was_sent() -> anyhow::Result<()> {
    let url = format!("{}/x", serve_status("404 Not Found"));
    let ws = fetch_workspace(&url);
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(
        err.starts_with("sent credential //auth:c; the server answered 404"),
        "{err}"
    );
    assert_eq!(err.matches(&url).count(), 1, "the url once: {err}");
    for noise in FETCH_NOISE {
        assert!(!err.contains(noise), "{noise:?} in {err}");
    }
    assert_no_secret(&ws, &run)
}

/// `//auth:a` (login `ua`, token `<SECRET>-a`) presented as the netrc entry
/// for `a_hosts`, `//auth:b` (`ub`, `<SECRET>-b`) for `b_hosts`, and one
/// `http_fetch` per `(name, url)` in `//app`, each holding both.
fn two_netrc_workspace(a_hosts: &str, b_hosts: &str, fetches: &[(&str, &str)]) -> Workspace {
    let ws = Workspace::new();
    let cred = |name: &str, user: &str, hosts: &str| {
        format!(
            r#"
target(name = "{name}", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"username\":\"{user}\",\"token\":\"{SECRET}-{name}\"}}'"],
           fields = {{"username": "username", "token": "token"}})],
       present = heph.auth.netrc({hosts}))
"#
        )
    };
    ws.write_build_file(
        "auth",
        &[cred("a", "ua", a_hosts), cred("b", "ub", b_hosts)].concat(),
    );
    let app: String = fetches
        .iter()
        .map(|(name, url)| {
            format!(
                r#"
target(name = "{name}", driver = "http_fetch", url = "{url}",
       credentials = ["//auth:a", "//auth:b"], cache = False)
"#
            )
        })
        .collect();
    ws.write_build_file("app", &app);
    ws
}

/// A loopback server answering 200 to every request, and a channel of each
/// request's `(Host, Authorization)` headers.
fn serve_recording_hosts() -> (u16, std::sync::mpsc::Receiver<(String, String)>) {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut buf = [0u8; 4096];
            let n = sock.read(&mut buf).unwrap_or(0);
            let head = String::from_utf8_lossy(buf.get(..n).unwrap_or_default()).into_owned();
            let header = |name: &str| {
                head.lines()
                    .find_map(|l| {
                        l.split_once(':')
                            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                            .map(|(_, v)| v.trim().to_string())
                    })
                    .unwrap_or_default()
            };
            let _sent = tx.send((header("host"), header("authorization")));
            let _sent: std::io::Result<()> = write!(
                sock,
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n\r\nx"
            );
        }
    });
    (port, rx)
}

/// 6a: two netrc credentials covering two hosts work on one consumer: their
/// presentations merge into one netrc, and each request sends the entry of
/// the credential that covers its host.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn two_netrc_credentials_for_two_hosts_each_send_their_own() -> anyhow::Result<()> {
    let (port, seen) = serve_recording_hosts();
    let ws = two_netrc_workspace(
        r#"["127.0.0.1"]"#,
        r#"["localhost"]"#,
        &[
            ("ip", &format!("http://127.0.0.1:{port}/x")),
            ("name", &format!("http://localhost:{port}/x")),
        ],
    );
    ws.run("//app:ip").await?;
    ws.run("//app:name").await?;
    let mut got: Vec<(String, String)> = seen.try_iter().collect();
    got.sort();
    assert_eq!(
        got,
        [
            // base64("ua:<SECRET>-a")
            (
                format!("127.0.0.1:{port}"),
                "Basic dWE6Q1JFRC1FUlJPUlMtU0VDUkVULTktYQ==".to_string()
            ),
            // base64("ub:<SECRET>-b")
            (
                format!("localhost:{port}"),
                "Basic dWI6Q1JFRC1FUlJPUlMtU0VDUkVULTktYg==".to_string()
            ),
        ]
    );
    Ok(())
}

/// 6a: a 401 on a consumer holding two netrc credentials names the one whose
/// entry was sent, and only that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refusal_names_the_netrc_credential_that_was_sent() -> anyhow::Result<()> {
    let url = format!("{}/x", serve_status("401 Unauthorized"));
    let ws = two_netrc_workspace(r#"["localhost"]"#, r#"["127.0.0.1"]"#, &[("use", &url)]);
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(
        err.starts_with("server refused credential //auth:b (HTTP 401)"),
        "{err}"
    );
    assert!(!err.contains("//auth:a"), "{err}");
    assert_no_secret(&ws, &run)
}

/// 6a: two netrc credentials covering one machine are refused before
/// anything is acquired, naming both and the machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_machine_in_two_netrc_credentials_is_refused() -> anyhow::Result<()> {
    let ws = two_netrc_workspace(
        r#"["127.0.0.1", "localhost"]"#,
        r#"["LOCALHOST"]"#,
        &[("use", "http://127.0.0.1:1/x")],
    );
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(
        err.contains(
            "//app:use declares both //auth:a and //auth:b, and both present the netrc machine \
             `localhost`"
        ),
        "{err}"
    );
    assert_no_secret(&ws, &run)
}

/// What the failing producer `//auth:mint` writes to its stderr: the line
/// that says what is wrong.
const PRODUCER_SAYS: &str = "mint: the session expired, sign in again";

/// `//auth:c` minted by `//auth:mint`, which prints the held credential's
/// material, then [`PRODUCER_SAYS`], to its stderr and exits 1; `//app:use`
/// holds `//auth:c`, and `//app:tool`, an entrypoint, does too.
fn failing_producer_workspace() -> Workspace {
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "held", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{SECRET}\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"HELD": "${{token}}"}}}})
target(name = "mint", driver = "bash", cache = False, credentials = ["//auth:held"],
       out = {{"credential": "cred.json"}},
       run = ["echo \"held $HELD\" >&2", "echo '{PRODUCER_SAYS}' >&2", "exit 1"])
target(name = "c", driver = "auth.credential", sources = ["//auth:mint"],
       present = {{"env": {{"C": "${{token}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "use", driver = "bash", out = "o.txt", credentials = ["//auth:c"], run = "true > o.txt")
target(name = "tool", driver = "bash", entrypoint = True, credentials = ["//auth:c"], run = "true")
"#,
    );
    ws
}

/// A credential's producer that failed shows its log tail in its box,
/// scrubbed of the material the producer held, and ends it as every box
/// with a log does, with a `log:` row: in the box printed as it failed and
/// in the report alike. Its log never reached the disk, so the row says
/// none was kept and why, rather than offering a `heph log` that finds
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_producer_shows_its_log_in_its_box() -> anyhow::Result<()> {
    let ws = failing_producer_workspace();
    let run = not_built(&ws).await;
    for (what, text) in [("the CI boxes", &run.boxes), ("the report", &run.report)] {
        assert!(text.contains(PRODUCER_SAYS), "{what}:\n{text}");
        assert!(text.contains("held [redacted]"), "{what}:\n{text}");
        assert!(
            text.ends_with("    ╰────\n  log: none kept (credential material)\n"),
            "{what}: the log row ends the box, right under the tail:\n{text}"
        );
    }
    assert_no_secret_for(&ws, &run, &["//app:use", "//auth:mint"])
}

/// A credential's producer that exits non-zero is the failure's culprit, as
/// a failing dependency is: its box is headed by the producer and its own
/// exit, and the consumer, which never ran, is skipped naming it. Never
/// `✗ //app:use · exit status 1`, which says the consumer's command exited 1.
///
/// The box reads as a failing dependency's: the header, then `reached by:`
/// and `took down:`. No `credential //auth:c via target(//auth:mint)` line
/// between them: that is how the consumer reached the producer, which
/// `reached by:` already says.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_producer_is_the_culprit_not_its_consumer() -> anyhow::Result<()> {
    let ws = failing_producer_workspace();
    let run = not_built(&ws).await;
    for (what, text) in [("the CI boxes", &run.boxes), ("the report", &run.report)] {
        assert!(
            !text.contains("✗ //app:use"),
            "{what}: the consumer never ran, so it heads no box:\n{text}"
        );
        assert!(
            text.contains(
                "✗ //auth:mint · exit status 1\n\
                 \x20 reached by: //app:use → //auth:c → //auth:mint\n\
                 \x20 took down: //app:use\n"
            ),
            "{what}: the producer heads the box with its own exit, as a dependency does:\n{text}"
        );
        assert!(!text.contains("via target("), "{what}:\n{text}");
        assert!(text.contains(PRODUCER_SAYS), "{what}:\n{text}");
    }
    assert_eq!(run.box_count(), 1, "{}", run.boxes);

    let consumer = run.entry("//app:use");
    assert_eq!(consumer["outcome"], "skipped", "{consumer}");
    assert_eq!(consumer["root"], "//auth:mint", "{consumer}");
    assert!(consumer["exit_code"].is_null(), "{consumer}");
    let producer = run.entry("//auth:mint");
    assert_eq!(producer["outcome"], "failed", "{producer}");
    assert_eq!(producer["exit_code"], 1, "{producer}");
    // Its error is its exit, as a failing dependency's is.
    assert_eq!(producer["error"], "exit status 1", "{producer}");
    assert_eq!(producer["error_is_end"], true, "{producer}");
    assert_no_secret_for(&ws, &run, &["//app:use", "//auth:mint"])
}

/// An invocation whose credential's producer failed: the error heph prints
/// names the producer's run and shows its log tail, scrubbed of the material
/// the producer held, as a failure box shows it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failing_producer_shows_its_log_under_an_invocation() -> anyhow::Result<()> {
    use heph::engine::{InvokeOutcome, InvokeRequest};
    let ws = failing_producer_workspace();
    let req = InvokeRequest::new(
        parse_addr("//app:tool")?,
        ws.dir.path(),
        vec![("PATH".into(), "/usr/bin:/bin".into())],
    );
    let outcome = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        Arc::clone(&ws.engine).invoke(ws.engine.new_state(), req),
    )
    .await
    .expect("the invocation ends");
    let err = match outcome {
        Ok(InvokeOutcome::Failed(e)) | Err(e) => e,
        Ok(other) => panic!("the invocation must fail: {other:?}"),
    };
    let text =
        heph::commands::errors::render_error_to_string(&err, false).expect("the error renders");
    assert!(
        text.contains("credential //auth:c via target(//auth:mint)"),
        "{text}"
    );
    assert!(text.contains("run //auth:mint"), "names what ran: {text}");
    assert!(text.contains(PRODUCER_SAYS), "the producer's log: {text}");
    assert!(text.contains("held [redacted]"), "scrubbed: {text}");
    assert!(!text.contains(SECRET), "{text}");
    Ok(())
}
