//! How a consumer's failure reads when one of its credentials could not be
//! acquired or presented. The text says what failed and what to do. The sign-in
//! command is a hint, not part of the text. No output holds a secret.
//!
//! Every fixture holds a planted secret: the material of `//auth:held`, a
//! credential that the consumer holds first. A failing source that runs prints
//! the secret on its stderr. Each test then searches for the secret in every
//! output that the failure reaches: `run --json`, the CI boxes, the interactive
//! report, `inspect failure --json`, the events and the `diagnostic.json` of
//! the slot.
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

/// Runs `heph run //app:use --json`, which must not succeed, and waits until
/// the failure slots are written.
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

/// Runs `heph run //app:use --json`, which must fail as the failure of
/// `//app:use` itself. Its failure slot is written on return.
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

/// The consumer's `--json` hint texts, without those of kind
/// `credential_source`. These repeat the `hint` of a source, which [`walk`]
/// reads.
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

/// Panic if `needle` is in any output of `run` (`run --json`, the CI boxes, the
/// report, the events). Panic too if it is in `inspect failure --json` or the
/// slot's `diagnostic.json` of any of `addrs`.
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

/// A sign-in does not fix a program that is not installed, even on a source
/// that declares a `login`. So the failure has no "needs a sign-in" and no
/// `heph auth login` hint. Its hint says where heph looks the program up.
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

/// When a sign-in fixes a source that is not the first of its chain, the
/// failure names that source. The command is a separate hint and ends with the
/// address.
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

/// The failure of a command gives its exit code once, in heph's words. A source
/// with a `login` offers the sign-in as a hint.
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

/// heph checks a program named by path as a path. A missing one "does not
/// exist", and one that cannot run "is not executable". Neither is "not found
/// on PATH".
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

/// A command that prints nothing is refused at acquire, and not presented as an
/// empty value.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_command_that_prints_nothing_is_refused() -> anyhow::Result<()> {
    let ws = workspace(r#"heph.auth.exec(["true"])"#, ENV_VALUE);
    let run = failed(&ws).await;
    let err = error(&run);
    assert!(err.contains("`true` printed nothing"), "{err}");
    assert_no_secret(&ws, &run)
}

/// A netrc value with whitespace is refused where heph renders it. The message
/// names the field, and never the value or the sandbox path. The value holds
/// the planted secret, so a message that quotes it fails the secret search too.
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

/// A `present` that names a field the source does not yield is a mistake in the
/// credential's declaration. So the credential is the culprit, located at its
/// `present`, and the consumer is skipped with the edge to it in its path. A
/// missing dep blames the target that declares it in the same way.
///
/// heph refuses it when it parses the declaration, before the source runs. The
/// error is a typed [`KindMismatch`] that names the source and the missing
/// field.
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
    // heph refuses it when it resolves the consumer's def, before it acquires
    // anything. The test reads the typed error from `get_def`, because the
    // failure record of a run keeps no error chain.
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

/// When `credentials` lists a target that is not a credential, the error is
/// located at that `credentials` option, not at the start of the call.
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

/// A credential listed under `deps` or `tools` is refused, located at that
/// option. Without the refusal, the target gets nothing from it and no error.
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

/// `heph run <credential>` is refused, and the refusal points at
/// `heph auth explain`. heph acquires a credential for the targets that name it,
/// and never runs it.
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

/// Line 1 of `auth/BUILD` is `//auth:held`, whose material is [`SECRET`]. From
/// line 2, each `(name, needs)` is one credential on its own line, whose one
/// source needs `//auth:<needs>`. `//app:use` holds `//auth:held`, then
/// `//auth:<first>`.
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

/// A credential loop is the failure of the credential whose source closes it.
/// It is located at the `sources` of that credential, the option that names the
/// earlier member. The text is only the loop, in walk order from the member
/// that the walk reached first, like the text of a dependency cycle. The
/// consumer is skipped because of the culprit, and heph exits 1.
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

/// `a` needs `b` and `b` needs `a`, so `b` closes the loop.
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

/// The source of a credential names that credential.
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

/// A loop through delegations: the source of `a` is `b`, and the source of `b`
/// is `a`.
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

/// The consumer names `x`, which needs `a`. The loop is `a` → `b` → `c` → `a`,
/// and `c` closes it. `x` is outside the loop, so it is not in the text.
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

/// `auth/BUILD` holds `//auth:held`, `//auth:c` and `extra`. The target
/// `//auth:mint`, which uses `mint_uses`, produces the material of `//auth:c`.
/// `//app:use` holds `//auth:held`, then `//auth:c`.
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

/// A producer whose dependency closure uses the credential that it produces is a
/// loop. heph finds the loop before the producer runs. Otherwise the credential
/// would wait on its own cell.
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

/// Two producers that each use the credential of the other are one loop. It is
/// the failure of the credential whose producer closes it, in walk order. The
/// edges of the producers also form a dependency cycle, but heph never reports
/// that cycle.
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

/// When the closure of a producer uses a credential that is signed out, the
/// produced credential fails. The failure names the target that uses the
/// signed-out credential, and offers the sign-in of that credential.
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

/// heph keeps only the last lines of a long stderr of a source, and says how
/// much it left out.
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

/// heph stops a source that hangs at its `timeout`. The message says so, and it
/// is a failure, not a cancellation. The source prints the planted secret first,
/// so a timeout message with its unredacted stderr fails the secret search.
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

/// Ctrl-C while a credential source runs is a cancellation. The request says so,
/// and the consumer's entry is `cancelled`. heph prints no box and writes no
/// failure slot.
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

/// `//auth:c`, whose token is [`SECRET`], is presented as the netrc entry for
/// 127.0.0.1. `//app:use` is an `http_fetch` of `url` that sends it.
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

/// What the message of a refused fetch must not hold: the text of the HTTP
/// library and the destination of the download.
const FETCH_NOISE: [&str; 6] = [
    "client error",
    "Unauthorized",
    "Forbidden",
    "Not Found",
    "download to",
    "sandbox",
];

/// When a server refuses the credential, the message starts with that and the
/// status of the response. It names the credential, and gives the url once. It
/// holds nothing of the HTTP library's text or of the sandbox.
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

/// The message for a 404 says that the request sent a credential, if it did.
/// GitHub answers 404 for a repository that the token cannot see.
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

/// Two netrc credentials for two hosts work on one consumer. Their
/// presentations merge into one netrc, and each request sends the entry of the
/// credential that covers its host.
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

/// When a consumer holds two netrc credentials, the message for a 401 names
/// only the credential whose entry was sent.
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

/// Two netrc credentials for one machine are refused before heph acquires
/// anything. The refusal names both credentials and the machine.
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

/// `//auth:mint` produces the material of `//auth:c`. It prints the material of
/// the held credential, then [`PRODUCER_SAYS`], to its stderr and exits 1.
/// `//app:use` and the entrypoint `//app:tool` both hold `//auth:c`.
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

/// The box of a failed credential producer shows the end of its log, without the
/// material that the producer held. Like every box with a log, it ends with a
/// `log:` row. This holds for the box printed at the failure and for the
/// report.
///
/// heph never writes this log to disk. So the row says that no log was kept and
/// why, and does not offer a `heph log` that finds nothing.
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

/// When the producer of a credential exits non-zero, it is the culprit, as a
/// failing dependency is. The header of its box holds the producer and its own
/// exit. The consumer never ran, so it is skipped and names the producer. The
/// header is never `✗ //app:use · exit status 1`, which would say that the
/// command of the consumer exited 1.
///
/// The box has the same parts as that of a failing dependency: the header, then
/// `reached by:` and `took down:`. There is no
/// `credential //auth:c via target(//auth:mint)` line between them, because
/// `reached by:` already says how the consumer reached the producer.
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

/// The producer of a credential fails under an invocation. The error that heph
/// prints names the run of the producer and shows the end of its log, without
/// the material that the producer held, as a failure box does.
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
