//! A run's live credential end to end (refresh-ahead R-I5, R-I13, R-D10):
//! the refresh re-runs the source the host chose from the def kept at the
//! first fetch, a source with credentials of its own through the bounded
//! nested path under its first fetch's chain keys, a target source
//! never; and a helper call shares the one CLI run of the refresh in flight,
//! rewriting the run's files as any refresh does.
//!
//! The helper cases run a real consumer: a bash target whose git helper
//! points at the run's socket. In-process, the helper subcommand cannot be
//! executed (the current exe is this test binary), so the target writes the
//! helper's argv to a file and waits, and the test asks the socket itself,
//! as `heph __auth-helper gh.git` would.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::Workspace;
use crate::credential_refresh::never_acquired;
use anyhow::Context as _;
use heph::engine::Engine;
use heph::engine::credential::{Acquired, Chain};
use heph::engine::credential_refresh::{Clock, Timing};
use heph::engine::live_credential::{CannotRefresh, FailReason, LiveCredential, LiveRun, Outcome};
use heph::engine::wall_clock::WallClock;
use heph::htaddr::{Addr, parse_addr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The credential every case refreshes.
const CRED: &str = "//auth:c";

/// The host the git helper is configured for.
const HOST: &str = "git.example";

/// How long any wait here may take before it is a failure with a name.
const BOUND: Duration = Duration::from_secs(60);

/// The life of a [`HelperRun`]'s tokens until `fresh` exists, in seconds.
/// The refresh point is `L - min(60 s, L/2) - min(5 min, L/4)` = 3 s in,
/// less up to `L/20` of jitter: over 2.4 s for the consumer to start and
/// record the first token before the timer rewrites its file. The timer's
/// token then expires after the first one (it is fresher, and adopted).
const HELPER_TTL: u32 = 12;

/// The number a counter file holds, 0 when it was never written.
fn runs(counter: &Path) -> usize {
    std::fs::read_to_string(counter)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// A source script that counts its runs in `counter` and yields
/// `{"token": "t<n>", "exp": …}`: a `ttl`-second expiry until `fresh`
/// exists, then an hour after a 1-second pause, so concurrent askers overlap
/// the run they share.
fn counting_source(ws: &Workspace, name: &str, counter: &Path, fresh: &Path, ttl: u32) -> PathBuf {
    let rel = format!("scripts/{name}.sh");
    ws.write_file(
        &rel,
        &format!(
            r#"#!/bin/sh
c='{counter}'
n=$(( $(cat "$c" 2>/dev/null || echo 0) + 1 ))
echo "$n" > "$c"
if [ -e '{fresh}' ]; then
  sleep 1
  printf '{{"token":"t%s","exp":3600}}' "$n"
else
  printf '{{"token":"t%s","exp":{ttl}}}' "$n"
fi
"#,
            counter = counter.display(),
            fresh = fresh.display(),
        ),
    );
    ws.dir.path().join(rel)
}

/// Shell lines that publish the git helper's argv at `helper`, then wait (at
/// most a minute) for `go`.
fn publish_and_wait(helper: &Path, go: &Path) -> String {
    format!(
        r#"printf '%s' "$GIT_CONFIG_VALUE_0" > '{helper}.tmp' && mv '{helper}.tmp' '{helper}'
i=0; while [ ! -e '{go}' ] && [ "$i" -lt 600 ]; do sleep 0.1; i=$((i+1)); done"#,
        helper = helper.display(),
        go = go.display(),
    )
}

/// The contents of `path` once it exists.
async fn wait_for(path: &Path) -> anyhow::Result<String> {
    let deadline = tokio::time::Instant::now() + BOUND;
    loop {
        if let Ok(s) = std::fs::read_to_string(path) {
            return Ok(s);
        }
        anyhow::ensure!(
            tokio::time::Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The socket and token a git helper value (`!<exe> __auth-helper gh.git
/// --socket <path> --token <token>`, shell-quoted) names.
fn helper_args(value: &str) -> anyhow::Result<(PathBuf, String)> {
    let words: Vec<String> = value
        .trim_start_matches('!')
        .split_whitespace()
        .map(|w| w.trim_matches('\'').to_string())
        .collect();
    let after = |flag: &str| {
        words
            .iter()
            .position(|w| w == flag)
            .and_then(|i| words.get(i + 1))
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("no {flag} in the helper value {value:?}"))
    };
    Ok((PathBuf::from(after("--socket")?), after("--token")?))
}

/// What `git credential fill` would get for [`HOST`] from the helper: the
/// password line of the socket's answer.
async fn ask_git(socket: PathBuf, token: String) -> anyhow::Result<String> {
    let answer = tokio::task::spawn_blocking(move || {
        heph::engine::credential_socket::ask(
            &socket,
            &token,
            "gh.git",
            Some("get"),
            format!("protocol=https\nhost={HOST}\n\n").as_bytes(),
        )
    })
    .await??;
    let text = String::from_utf8(answer)?;
    text.lines()
        .find_map(|l| l.strip_prefix("password="))
        .map(str::to_string)
        .ok_or_else(|| anyhow::anyhow!("no password in the helper's answer {text:?}"))
}

/// The store entry of `addr`, as `(key, token, expires_at)`, one per key.
fn entries_of(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<(String, String, u64)>> {
    let mut out = Vec::new();
    let store = ws.engine.home.join("auth");
    let listing = std::fs::read_dir(&store)
        .with_context(|| format!("list the credential store {}", store.display()))?;
    for entry in listing {
        let path = entry?.path();
        if path.extension().is_none_or(|x| x != "json") {
            continue;
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        if v.pointer("/addr").and_then(serde_json::Value::as_str) != Some(addr) {
            continue;
        }
        let key = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let token = v
            .pointer("/material/fields/token")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_string();
        let exp = v
            .pointer("/material/expires_at")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or_default();
        out.push((key, token, exp));
    }
    out.sort();
    Ok(out)
}

/// Until the wall clock is past `expires_at` (Unix seconds): material
/// expiring then is no longer usable by anyone's margin.
async fn until_lapsed(expires_at: u64) -> anyhow::Result<()> {
    let at = UNIX_EPOCH + Duration::from_secs(expires_at) + Duration::from_millis(100);
    let wait = at.duration_since(SystemTime::now()).unwrap_or_default();
    anyhow::ensure!(wait < BOUND, "expiry {expires_at} is {wait:?} away");
    tokio::time::sleep(wait).await;
    Ok(())
}

/// `addr`'s declaration as `engine` reads it now: what a run's first fetch
/// keeps.
async fn kept_def(
    engine: &Arc<Engine>,
    addr: &Addr,
) -> anyhow::Result<hbuiltins::plugincredential::CredentialDef> {
    let spec = Arc::clone(engine)
        .get_spec(engine.new_state(), addr)
        .await?;
    hbuiltins::plugincredential::parse_declaration(&spec)
}

/// A live hold of `held` on `engine`, over a def kept earlier, perhaps by
/// another engine. A provider keeps a package it evaluated for its whole
/// life, so a declaration edited mid-run reaches only an engine that had
/// not read it yet: the reopened one, standing in for a provider that
/// resolves the edit.
fn live_on(
    engine: &Arc<Engine>,
    addr: &Addr,
    def: &hbuiltins::plugincredential::CredentialDef,
    held: Acquired,
) -> Arc<LiveCredential> {
    LiveCredential::new(
        engine,
        addr,
        def,
        held,
        &Chain::root(),
        Clock::new(Arc::new(WallClock::default())),
        LiveRun::detached(),
    )
}

fn token(m: &hplugin::credential::Material) -> &str {
    m.fields.get("token").map_or("", String::as_str)
}

/// A consumer whose credential is presented through the git helper and as a
/// file, running and waiting on the test.
struct HelperRun {
    ws: Workspace,
    run: tokio::task::JoinHandle<anyhow::Result<()>>,
    socket: PathBuf,
    token: String,
    counter: PathBuf,
    fresh: PathBuf,
    go: PathBuf,
    /// The file's contents before the consumer was let go, then after.
    before: PathBuf,
    after: PathBuf,
}

impl HelperRun {
    async fn start() -> anyhow::Result<Self> {
        // The timer's second attempt is a floor after its first: past any
        // wait here, so the timer runs the source exactly once.
        let ws = Workspace::with_refresh_timing(Timing {
            floor: Duration::from_secs(600),
            slice: Duration::from_secs(30),
        });
        let root = ws.dir.path().to_path_buf();
        let (counter, fresh, go) = (root.join("runs"), root.join("fresh"), root.join("go"));
        let (helper, before, after) =
            (root.join("helper"), root.join("before"), root.join("after"));
        let script = counting_source(&ws, "c", &counter, &fresh, HELPER_TTL);
        ws.write_build_file(
            "auth",
            &format!(
                r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{script}"], fields = {{"token": "token"}},
                                 expires = "exp")],
       present = {{"helper": {{"presenter": "gh.git", "hosts": ["{HOST}"]}},
                  "files": {{"tok": "${{token}}"}},
                  "env": {{"TOK": "${{file:tok}}"}}}})
"#,
                script = script.display(),
            ),
        );
        ws.write_build_file(
            "app",
            &format!(
                r#"target(name = "use", driver = "bash", out = "o.txt", cache = False,
       credentials = ["{CRED}"],
       run = """cat "$TOK" > '{before}'
{wait}
cat "$TOK" > '{after}'
echo done > o.txt""")
"#,
                before = before.display(),
                after = after.display(),
                wait = publish_and_wait(&helper, &go),
            ),
        );
        let engine = Arc::clone(&ws.engine);
        let run = tokio::spawn(async move {
            let addr = parse_addr("//app:use")?;
            let rs = engine.new_state();
            Arc::clone(&engine)
                .result_addr(
                    rs,
                    &addr,
                    heph::engine::OutputMatcher::All,
                    &heph::engine::ResultOptions::default(),
                )
                .await
                .map(drop)
        });
        let (socket, token) = helper_args(&wait_for(&helper).await?)?;
        Ok(Self {
            ws,
            run,
            socket,
            token,
            counter,
            fresh,
            go,
            before,
            after,
        })
    }

    fn ask(&self) -> impl Future<Output = anyhow::Result<String>> + use<> {
        ask_git(self.socket.clone(), self.token.clone())
    }

    /// The one store entry of [`CRED`].
    fn entry(&self) -> anyhow::Result<(String, String, u64)> {
        let mut all = entries_of(&self.ws, CRED)?;
        anyhow::ensure!(all.len() == 1, "one store entry, not {all:?}");
        all.pop().ok_or_else(|| anyhow::anyhow!("no store entry"))
    }

    /// The store entry once the run's own refresh-ahead timer has refreshed
    /// the first fetch's token: its first attempt comes at the token's
    /// refresh point (2.4 to 3 s in), and its next one a floor later, past
    /// the test (R-D8), so for the rest of the test the timer runs no source.
    /// `fresh` does not exist yet, so its token, `t2`, lives [`HELPER_TTL`]
    /// seconds too.
    ///
    /// The store can be empty for a moment: on a loaded machine the timer can
    /// fire after `t1` left its usable window, and its store read then deletes
    /// `t1` before the source writes `t2`. A poll in that gap waits on.
    async fn after_timer_refresh(&self) -> anyhow::Result<(String, String, u64)> {
        let deadline = tokio::time::Instant::now() + BOUND;
        loop {
            let mut all = entries_of(&self.ws, CRED)?;
            anyhow::ensure!(all.len() <= 1, "at most one store entry, not {all:?}");
            if let Some(entry) = all.pop()
                && entry.1 != "t1"
            {
                anyhow::ensure!(entry.1 == "t2", "the timer's token: {entry:?}");
                anyhow::ensure!(runs(&self.counter) == 2, "one timer run");
                return Ok(entry);
            }
            anyhow::ensure!(
                tokio::time::Instant::now() < deadline,
                "the run's timer never refreshed: {} source runs",
                runs(&self.counter)
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// Let the consumer finish, and wait for it.
    async fn finish(self) -> anyhow::Result<Workspace> {
        std::fs::write(&self.go, "")?;
        tokio::time::timeout(BOUND, self.run).await???;
        Ok(self.ws)
    }
}

/// R-D10: a helper call's refresh is adopted like any other, so the run's
/// files are rewritten with what the helper served; the consumer reading
/// its file again sees the refreshed token, not the lapsed one.
///
/// The token the helper meets lapsed is the run timer's `t2`: the timer
/// refreshes the first fetch's token at its point, then waits a
/// floor, so the lapse is the helper's to refresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_refresh_rewrites_the_files() -> anyhow::Result<()> {
    let run = HelperRun::start().await?;
    let (_, first, _) = run.entry()?;
    assert_eq!(first, "t1");
    let (_, _, exp) = run.after_timer_refresh().await?;
    until_lapsed(exp).await?;
    std::fs::write(&run.fresh, "")?;

    let served = tokio::time::timeout(BOUND, run.ask()).await??;
    assert_eq!(served, "t3", "the helper serves the refreshed token");
    assert_eq!(runs(&run.counter), 3, "one source run for the lapse");

    let (before, after) = (run.before.clone(), run.after.clone());
    // Held: the files live in its directory.
    let _ws = run.finish().await?;
    assert_eq!(std::fs::read_to_string(before)?, "t1");
    assert_eq!(
        std::fs::read_to_string(after)?,
        "t3",
        "the helper's refresh rewrote the run's file"
    );
    Ok(())
}

/// R-I13, R-D2: a refresh-ahead and helper calls of the same credential,
/// lapsing together, share the cell's one CLI run and all get its token.
/// The refresh-ahead here is a live credential of the same cell, as the
/// timer's is. The run's own timer has already refreshed once (`t2`) and
/// waits a floor before it would again, so the lapse is `t2`'s.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_helper_call_during_refresh_ahead_shares_one_cli_run() -> anyhow::Result<()> {
    let run = HelperRun::start().await?;
    let (key, _, exp) = run.after_timer_refresh().await?;
    // What the run holds: the timer's material, under its key.
    let held = Acquired::outside_fetch(
        hplugin::credential::Material {
            fields: [("token".to_string(), "t2".to_string())].into(),
            expires_at: Some(exp),
            ..Default::default()
        },
        "exec",
        key,
    );
    let ahead = run
        .ws
        .engine
        .live_credential(&run.ws.engine.new_state(), &parse_addr(CRED)?, held)
        .await?;
    until_lapsed(exp).await?;
    std::fs::write(&run.fresh, "")?;

    let refresh = tokio::spawn({
        let ahead = Arc::clone(&ahead);
        async move { ahead.refresh().await }
    });
    // Inside the source's 1-second run.
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (a, b) = tokio::try_join!(
        tokio::time::timeout(BOUND, run.ask()),
        tokio::time::timeout(BOUND, run.ask())
    )?;
    let outcome = tokio::time::timeout(BOUND, refresh).await??;

    assert_eq!((a?, b?), ("t3".to_string(), "t3".to_string()));
    assert!(
        matches!(outcome, Outcome::Refreshed { .. }),
        "the refresh-ahead adopted it too: {outcome:?}"
    );
    assert_eq!(token(&ahead.held().material), "t3");
    assert_eq!(runs(&run.counter), 3, "one CLI run for every caller");

    let after = run.after.clone();
    let _ws = run.finish().await?;
    assert_eq!(std::fs::read_to_string(after)?, "t3");
    Ok(())
}

/// R-I5: a simple source's refresh resolves no spec and probes nothing. The
/// BUILD file is broken once the live credential exists, and the only
/// source's `when` is unmet on this host (a probe would skip it): the
/// refresh still re-runs the source the first fetch chose, from the kept
/// def.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refresh_ahead_neither_resolves_a_spec_nor_probes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let root = ws.dir.path().to_path_buf();
    let (counter, fresh) = (root.join("runs"), root.join("fresh"));
    let script = counting_source(&ws, "c", &counter, &fresh, 3);
    let elsewhere = if cfg!(target_os = "macos") {
        "linux"
    } else {
        "darwin"
    };
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{script}"], fields = {{"token": "token"}},
                                 expires = "exp", when = "os:{elsewhere}")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            script = script.display(),
        ),
    );
    let addr = parse_addr(CRED)?;
    let def = kept_def(&ws.engine, &addr).await?;
    ws.write_build_file("auth", "this is not starlark(\n");
    let engine = ws.reopen()?;
    assert!(
        Arc::clone(&engine)
            .get_spec(engine.new_state(), &addr)
            .await
            .is_err(),
        "the declaration no longer resolves"
    );
    let live = live_on(&engine, &addr, &def, never_acquired());

    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(
        matches!(
            outcome,
            Outcome::Refreshed {
                from: heph::engine::live_credential::Origin::Source,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(runs(&counter), 1, "the kept source ran, unprobed");
    assert_eq!(token(&live.held().material), "t1");
    Ok(())
}

/// R-I13, R-D5: a refresh ahead of the held entry's own refresh point — a
/// jittered timer's always is — runs the source. The store's entry is the
/// held material itself, and still before its point, so `get_fresher`
/// accepts it; under the credential lock it was taken as the refresh's
/// result, which then did not move (`StillCurrent`). A timer told that
/// waits a floor, and a short-lived token lapses waiting: the stall seen as
/// "the run's timer never refreshed".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refresh_before_the_held_entrys_point_runs_the_source() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let root = ws.dir.path().to_path_buf();
    let (counter, fresh) = (root.join("runs"), root.join("fresh"));
    let script = counting_source(&ws, "c", &counter, &fresh, 3);
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{script}"], fields = {{"token": "token"}},
                                 expires = "exp")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            script = script.display(),
        ),
    );
    // Hour-long tokens, each a second after the last: `t2` expires later.
    std::fs::write(&fresh, "")?;
    let addr = parse_addr(CRED)?;
    let def = kept_def(&ws.engine, &addr).await?;
    let live = live_on(&ws.engine, &addr, &def, never_acquired());
    let first = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(matches!(first, Outcome::Refreshed { .. }), "{first:?}");
    assert_eq!(token(&live.held().material), "t1");
    assert_eq!(entries_of(&ws, CRED)?.len(), 1, "t1 is in the store");

    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(
        matches!(
            outcome,
            Outcome::Refreshed {
                from: heph::engine::live_credential::Origin::Source,
                ..
            }
        ),
        "the held entry is not a refresh's result: {outcome:?}"
    );
    assert_eq!(runs(&counter), 2, "the source ran again");
    assert_eq!(token(&live.held().material), "t2");
    Ok(())
}

/// The nested-path workspace: `//auth:c`'s one source names `//auth:p` as a
/// credential of its own. `c`'s command, when `edited`, yields another
/// token.
fn nested_workspace(ws: &Workspace, ran: &Path, edited: bool) {
    let token = if edited { "edited" } else { "kept" };
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "p", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"p\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"P": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> '{ran}'; printf '{{\"token\":\"{token}\"}}'"],
                                 fields = {{"token": "token"}}, credentials = ["//auth:p"])],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran = ran.display(),
        ),
    );
}

/// R-I5: a source with credentials of its own refreshes through the nested
/// path (its declaration resolved again, its credentials acquired), and
/// brings the source's material.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_source_with_its_own_credentials_refreshes_through_the_bounded_nested_path()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("ran");
    nested_workspace(&ws, &ran, false);
    let live = ws
        .engine
        .live_credential(&ws.engine.new_state(), &parse_addr(CRED)?, never_acquired())
        .await?;
    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(token(&live.held().material), "kept");
    assert_eq!(runs_lines(&ran), 1);
    Ok(())
}

/// R-I5: a nested source whose declaration was edited mid-run is not
/// refreshed from the edit: the outcome is `failed{declaration_changed}`,
/// and the edited command never runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declaration_edited_mid_run_reports_failed_declaration_changed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("ran");
    nested_workspace(&ws, &ran, false);
    let addr = parse_addr(CRED)?;
    let def = kept_def(&ws.engine, &addr).await?;
    nested_workspace(&ws, &ran, true);
    let engine = ws.reopen()?;
    assert_ne!(
        kept_def(&engine, &addr).await?,
        def,
        "the engine reads the edit"
    );
    let live = live_on(&engine, &addr, &def, never_acquired());

    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(
        matches!(
            outcome,
            Outcome::Failed {
                reason: FailReason::DeclarationChanged,
                ..
            }
        ),
        "{outcome:?}"
    );
    assert_eq!(runs_lines(&ran), 0, "nothing ran from the edit");
    assert_eq!(token(&live.held().material), "", "nothing adopted");
    Ok(())
}

/// R-I5, R-I6: a nested refresh waits on its own credentials' locks as
/// boundedly as on its source's: a sign-in holding the nested credential's
/// lock makes the refresh `busy` after that credential's source `timeout`
/// (2s, under the 20s bound), not `timed_out` at `R_MAX`, and the busy is
/// not remembered: once the lock is free, the next refresh runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_refresh_is_bounded_by_the_lock_wait_and_timeout() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran_p = ws.dir.path().join("ran-p");
    let ran_c = ws.dir.path().join("ran-c");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "p", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> '{ran_p}'; printf '{{\"token\":\"p\"}}'"],
                                 fields = {{"token": "token"}}, timeout = "2s")],
       ttl = "10m",
       present = {{"env": {{"P": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "echo x >> '{ran_c}'; printf '{{\"token\":\"c\"}}'"],
                                 fields = {{"token": "token"}}, credentials = ["//auth:p"])],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran_p = ran_p.display(),
            ran_c = ran_c.display(),
        ),
    );
    // `p`'s key, as the nested acquire keys it: no parent keys.
    let p = ws
        .engine
        .acquire_credential(
            &ws.engine.new_state(),
            &parse_addr("//auth:p")?,
            &Chain::root(),
        )
        .await?;
    assert_eq!(runs_lines(&ran_p), 1);
    // Before the sign-in takes the lock: `c` kept no resolution, so this
    // resolves its source, a first fetch of `p`, which waits on another
    // process's sign-in with no bound (T31). Under the lock held below it
    // would wait on this test's own hold. `p` is in the cell: nothing runs.
    let engine = Arc::clone(&ws.engine);
    let live = tokio::time::timeout(
        BOUND,
        engine.live_credential(&engine.new_state(), &parse_addr(CRED)?, never_acquired()),
    )
    .await??;
    assert_eq!(runs_lines(&ran_p), 1);
    // `p` lapsed: it is gone from this process and from the store.
    engine.forget_credential(&parse_addr("//auth:p")?)?;
    let login = heph::engine::credential::CredentialLock::new(
        heph::engine::LockBackend::Fs,
        engine.home.join("lock").join("auth"),
    );
    let held = login.write(&p.key).await?;

    let started = std::time::Instant::now();
    let outcome = tokio::time::timeout(Duration::from_secs(15), live.refresh())
        .await
        .context("the nested credential's lock wait is bounded")?;
    let took = started.elapsed();
    assert!(matches!(outcome, Outcome::Busy), "{outcome:?}");
    assert!(
        took >= Duration::from_secs(2) && took < Duration::from_secs(15),
        "bounded by the nested source's timeout: {took:?}"
    );
    assert_eq!(runs_lines(&ran_p), 1, "nothing ran under the held lock");
    assert_eq!(runs_lines(&ran_c), 0);

    drop(held);
    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(
        matches!(outcome, Outcome::Refreshed { .. }),
        "a busy is not remembered: {outcome:?}"
    );
    assert_eq!(token(&live.held().material), "c");
    // `p` ran once more, for the refresh's nested acquire (the command's
    // presentation is that same fetch), `c` once.
    assert_eq!(runs_lines(&ran_p), 2);
    assert_eq!(runs_lines(&ran_c), 1);
    Ok(())
}

/// R-I5: a simple source's declaration edited mid-run does not reach the
/// refresh, which re-runs the def kept from the first fetch.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_declaration_edited_mid_run_refreshes_from_the_kept_def() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let declare = |token: &str| {
        ws.write_build_file(
            "auth",
            &format!(
                r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"{token}\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#
            ),
        );
    };
    declare("kept");
    let addr = parse_addr(CRED)?;
    let def = kept_def(&ws.engine, &addr).await?;
    declare("edited");
    let engine = ws.reopen()?;
    assert_ne!(
        kept_def(&engine, &addr).await?,
        def,
        "the engine reads the edit"
    );
    let live = live_on(&engine, &addr, &def, never_acquired());

    let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
    assert!(matches!(outcome, Outcome::Refreshed { .. }), "{outcome:?}");
    assert_eq!(token(&live.held().material), "kept");
    Ok(())
}

/// The number of lines in `path`, 0 when it does not exist.
fn runs_lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// R-I5, O-R8: a target source is never re-run by a refresh (that would
/// resolve a target under the run's result lock). Each refresh reports
/// `cannot_refresh{target_source}`, nothing is remembered as a failure, and
/// the target ran only for the first fetch. The timer reporting it once and
/// stopping is [`the_timer_reports_a_target_sources_cannot_refresh_once`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_target_source_reports_cannot_refresh_once() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("ran");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}},
       cache = False,
       run = ["echo x >> '{ran}'", "printf '{{\"token\":\"t\"}}' > cred.json"])
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "10m",
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            ran = ran.display(),
        ),
    );
    let addr = parse_addr(CRED)?;
    let first = ws
        .engine
        .acquire_credential(&ws.engine.new_state(), &addr, &Chain::root())
        .await?;
    assert_eq!(token(&first.material), "t");
    assert_eq!(runs_lines(&ran), 1);

    let live = ws
        .engine
        .live_credential(&ws.engine.new_state(), &addr, never_acquired())
        .await?;
    for attempt in ["first", "again"] {
        let outcome = tokio::time::timeout(BOUND, live.refresh()).await?;
        assert!(
            matches!(outcome, Outcome::CannotRefresh(CannotRefresh::TargetSource)),
            "{attempt}: {outcome:?}"
        );
    }
    assert_eq!(runs_lines(&ran), 1, "the target never re-ran");
    Ok(())
}

/// R-I5, O-R8, the timer's half: a run's timer reports
/// `cannot_refresh{target_source}` once and stops trying: one event, and
/// the producer ran once.
#[tokio::test]
async fn the_timer_reports_a_target_sources_cannot_refresh_once() -> anyhow::Result<()> {
    use crate::credential_refresh_ahead::{
        FILE, USE, assert_stopped_last, refreshes, run, starts, workspace, write_consumer,
    };
    use hcore::events::{CannotRefreshReason, RefreshOutcome};
    let ws = workspace();
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "fetch", driver = "bash", out = {{"credential": "cred.json"}}, cache = False,
       run = "printf '{{\"token\":\"t\"}}' > cred.json")
target(name = "c", driver = "auth.credential", sources = ["//auth:fetch"], ttl = "20s",
       present = {FILE})
"#
        ),
    );
    // Long enough for several floors past the refresh point.
    write_consumer(&ws, &["sleep 9", "echo hi > o.txt"], "cache = False,");
    let run = run(&ws.engine, USE).await?;
    run.res?;
    let events = refreshes(&run.events);
    let cannot: Vec<_> = events
        .iter()
        .filter(|d| matches!(d.outcome, RefreshOutcome::CannotRefresh { .. }))
        .collect();
    assert_eq!(cannot.len(), 1, "reported once: {events:?}");
    assert_eq!(
        cannot.first().map(|d| &d.outcome),
        Some(&RefreshOutcome::CannotRefresh {
            reason: CannotRefreshReason::TargetSource
        })
    );
    let (attempts, refreshed, _) = assert_stopped_last(&events)?;
    assert_eq!((attempts, refreshed), (1, 0), "{events:?}");
    assert_eq!(
        starts(&run.events, "//auth:fetch"),
        1,
        "the producer ran once"
    );
    Ok(())
}

/// R-I5 with the chain keys (`a_nested_helper_presentation_refreshes_under_its_chain_keys`,
/// end to end): a credential presented through a helper to another
/// credential's command is the one its first fetch acquired, under the keys
/// of the command's credentials before it (`b0`'s), and its refresh re-runs
/// under those same keys, so it replaces the one entry it was served from
/// rather than writing one under the root chain's key.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_nested_helper_presentation_refreshes_under_its_first_fetch_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let root = ws.dir.path().to_path_buf();
    let (counter, fresh, go, helper) = (
        root.join("runs"),
        root.join("fresh"),
        root.join("go"),
        root.join("helper"),
    );
    let inner = counting_source(&ws, "c", &counter, &fresh, 3);
    ws.write_file(
        "scripts/o.sh",
        &format!(
            "#!/bin/sh\n{}\nprintf '{{\"token\":\"o\"}}'\n",
            publish_and_wait(&helper, &go)
        ),
    );
    let outer = root.join("scripts/o.sh");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "b0", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"b0\"}}'"],
                                 fields = {{"token": "token"}})],
       ttl = "10m",
       present = {{"env": {{"B0": "${{token}}"}}}})
target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{inner}"], fields = {{"token": "token"}},
                                 expires = "exp")],
       present = heph.gh.git(["{HOST}"]))
target(name = "o", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "{outer}"], fields = {{"token": "token"}},
                                 credentials = ["//auth:b0", "{CRED}"])],
       ttl = "10m",
       present = {{"env": {{"O": "${{token}}"}}}})
"#,
            inner = inner.display(),
            outer = outer.display(),
        ),
    );
    let engine = Arc::clone(&ws.engine);
    let acquire = tokio::spawn(async move {
        let addr = parse_addr("//auth:o")?;
        engine
            .acquire_credential(&engine.new_state(), &addr, &Chain::root())
            .await
    });
    let (socket, token_arg) = helper_args(&wait_for(&helper).await?)?;
    // `c` was acquired once, under `b0`'s key, for `o`'s key (`t1`); the
    // presentation to `o`'s command is that same fetch, and the helper
    // serves it.
    let before = entries_of(&ws, CRED)?;
    let key_of = |entries: &[(String, String, u64)], t: &str| {
        entries
            .iter()
            .find(|(_, tok, _)| tok == t)
            .map(|(k, _, _)| k.clone())
    };
    let Some(first_fetch_key) = key_of(&before, "t1") else {
        panic!("the first fetch's entry: {before:?}");
    };
    assert_eq!(before.len(), 1, "one fetch, one entry: {before:?}");
    assert_eq!(runs(&counter), 1, "the presentation ran no second fetch");
    let lapse = before
        .iter()
        .map(|(_, _, exp)| *exp)
        .max()
        .unwrap_or_default();
    until_lapsed(lapse).await?;
    std::fs::write(&fresh, "")?;

    let served = tokio::time::timeout(BOUND, ask_git(socket, token_arg)).await??;
    assert_eq!(served, "t2", "the helper serves a refresh");
    assert_eq!(runs(&counter), 2, "one source run for the refresh");
    let after = entries_of(&ws, CRED)?;
    assert_eq!(
        (key_of(&after, "t2"), after.len()),
        (Some(first_fetch_key), 1),
        "the refresh replaced the entry under the first-fetch key it was served from, and \
         wrote none under the root chain's: {after:?}"
    );

    std::fs::write(&go, "")?;
    let outer_material = tokio::time::timeout(BOUND, acquire).await???;
    assert_eq!(token(&outer_material.material), "o");
    Ok(())
}
