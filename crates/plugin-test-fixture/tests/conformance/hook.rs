//! The hooks: every kind of build event as a hook reads it. Also what happens
//! to a hook that is slow, panics, or never gets an event.

use crate::harness::{PATIENCE, Scenario};
use crate::link::{Link, Loaded};
use anyhow::Context as _;
use futures::FutureExt as _;
use hcore::events::{BuildEvent, BuildEventKind};
use hplugin::hook::Hook;
use plugin_test_fixture::script::GATE;
use serde_json::{Value as Json, json};

/// Lists the kinds of event. A kind that is not in the list fails to compile.
macro_rules! kinds {
    ($($kind:ident)*) => {
        const KINDS: &[&str] = &[$(stringify!($kind)),*];
        fn known(kind: &BuildEventKind) {
            match kind { $(BuildEventKind::$kind { .. })|* => {} }
        }
    };
}
kinds! {
    RequestConfig Matched SelectionIncomplete FamiliesSkipped ResultStart ResultOutputs ResultEnd
    ExecuteStart ExecuteEnd LocalCacheHit LocalCacheMiss CacheOutcome CacheHitRebuilt
    StaleOutputChanged LocalCacheWriteStart LocalCacheWriteEnd ResultLockWaitStart
    ResultLockWaitEnd AdmissionWaitStart AdmissionWaitEnd PoolUsage ScratchLockWaitStart
    ScratchLockWaitEnd ScratchPrepareStart ScratchPrepareEnd RemoteCacheHit RemoteCacheMiss
    RemoteCacheReadStart RemoteCacheReadEnd RemoteCacheWriteStart RemoteCacheWriteEnd
    GcTargetSwept GcFailureLogsSwept GcReplacedBlobsSwept GcCacheDb CodegenExcluded FileFailed
    CodegenImported InvocationStart RemoteCacheDisabled RemoteCacheSkips
    RemoteCacheCredentialWaitStart RemoteCacheCredentialWaitEnd RemoteCacheSkipped
    PluginAssetDownloadStart PluginAssetDownloadProgress PluginAssetDownloadRetry
    PluginAssetDownloadEnd PluginAssetWaitStart PluginAssetWaitEnd CredentialRefresh Unknown
}

/// What a failed target left behind, with every field set.
fn left_behind() -> Json {
    json!({
        "log_path": "l", "sandbox": "s", "outputs": "o", "outputs_not_kept": ["n"],
        "fixes": {"kind": "written", "root": "r", "paths": ["p"], "list": "l", "paths_more": 1},
        "log_readable": true, "kept": [{"name": "g", "dir": true, "files": 2}], "kept_more": 1,
        "log_fill_id": "f",
    })
}

/// A failure with every field set.
fn failure() -> Json {
    json!({
        "addr": "//p:t", "file": "p/f", "entry": "//p:e",
        "diagnostic": {
            "stage": "run", "addr": "//p:t", "message": "é",
            "location": {"file": "p/f", "line": 1, "col": 2, "stale": true},
            "snippet": "x", "hints": [{"kind": "see_log", "text": "h"}], "plugin": "x",
            "truncated": true, "restates_source": true,
        },
        "location_is_culprit_file": true, "causes": ["c"], "more_causes": 1, "path": ["//p:t"],
        "failed_in": "exec", "exit": {"code": 3, "signal": 9, "status": "s"},
        "timed_out": {"timeout_ms": 1, "abandoned": true}, "message_is_end": true,
        "message_without_end": "m",
        "frozen_diff": {"lines": [{"op": "added", "text": "t"}], "truncated": true},
        "cancelled": true, "surface_top": true, "left_behind": left_behind(),
        "log": {"path": "l", "fill_id": "f", "lines": 4}, "streamed": true,
        "took_down": {"named": ["//p:u"], "total": 2}, "boundary": "b",
        "missing_dep": {"dep": "//p:d", "declarer": "//p:t"},
        "family_unbound": {"missing": ["m"], "attach": ["a"]},
        "credential_walk": {"addr": "//p:c", "more": 1, "sources": [
            {"index": 1, "source": "s", "chosen": true, "skipped": "k", "hint": "h"}]},
        "client_unreachable": {"credential": "//p:c", "component": "c", "kind": "k",
                               "endpoint": "e", "runner": "r", "reason": "w"},
        "plugin_feature_absent": {"plugin": "p", "version": "v", "feature": "f",
                                  "reason": "r", "upgrade": "u"},
        "credential_refresh": [refresh()],
    })
}

fn refresh() -> Json {
    json!({
        "credential": "//p:c", "consumer": "//p:t", "files": ["f"], "via": "file",
        "from": "source", "acquired_at": 1, "old_expires_at": 2, "new_expires_at": 3,
        "attempt": 4, "next_attempt_at": 5,
        "outcome": {"kind": "armed", "first_point": 1, "lead_secs": 2, "floor_secs": 3},
    })
}

/// Calls `json!` for each item, because the list is too long for one `json!`.
macro_rules! jsons {
    ($($each:tt),* $(,)?) => { vec![$(json!($each)),*] };
}

/// One event of each kind with every field set. `ResultEnd` and `ExecuteEnd`
/// each have a second event, with as little as the kind allows.
fn events() -> Vec<Json> {
    let left_behind = left_behind();
    let refresh = crate::driver::with(&refresh(), &json!({"type": "CredentialRefresh"}));
    let end = json!({
        "type": "ResultEnd", "addr": "//p:t@a=1", "error": "e", "upstream_of": "//p:u",
        "upstream_file": "f", "path": ["//p:t"], "exit_status": "s", "exit_code": 3,
        "log_tail": {"text": "é", "start_line": 1, "streamed": true},
        "timed_out": {"timeout_ms": 1, "abandoned": true}, "cancelled": true, "duplicate": true,
        "left_behind": left_behind, "failure": failure(),
    });
    jsons![
        {"type": "RequestConfig", "max_workers": 2, "fail_fast": true, "scratch_disabled": true,
         "resources": {"cpu": 2000, "x": null}, "units": {"cpu": "milli"}},
        {"type": "Matched", "addrs": ["//p:t"], "complete": true},
        {"type": "SelectionIncomplete", "skipped": 1, "groups": [
            {"stage": "s", "provider": "p", "count": 1, "examples": [{"scope": "s", "cause": "c"}]}]},
        {"type": "FamiliesSkipped", "count": 1},
        {"type": "ResultStart", "addr": "//p:t"},
        {"type": "ResultOutputs", "addr": "//p:t", "groups": [
            {"group": "", "size": 1, "hash": "h", "artifacts": 1},
            {"group": "g", "size": null, "hash": null, "artifacts": 0}]},
        end,
        {"type": "ResultEnd", "addr": "//p:t", "error": null, "upstream_of": null,
         "exit_status": null, "log_tail": null, "timed_out": null},
        {"type": "ExecuteStart", "addr": "//p:t", "driver": "d", "cache": true,
         "declared": {"cpu": 1}, "reserved": {"cpu": 1}, "queued_ms": 1, "admitted": "handoff",
         "output_groups": ["g"], "log_not_streamed": true},
        {"type": "ExecuteEnd", "addr": "//p:t", "error": "e"},
        {"type": "ExecuteEnd", "addr": "//p:t", "error": null},
        {"type": "LocalCacheHit", "addr": "//p:t"},
        {"type": "LocalCacheMiss", "addr": "//p:t"},
        {"type": "CacheOutcome", "addr": "//p:t", "outcome": "miss", "reason": "r",
         "stale_host_path": "h"},
        {"type": "CacheHitRebuilt", "addr": "//p:t", "was": "remote"},
        {"type": "StaleOutputChanged", "addr": "//p:t"},
        {"type": "LocalCacheWriteStart", "addr": "//p:t"},
        {"type": "LocalCacheWriteEnd", "addr": "//p:t", "error": "e"},
        {"type": "ResultLockWaitStart", "addr": "//p:t", "holder_pid": 1, "in_use_by_readers": true},
        {"type": "ResultLockWaitEnd", "addr": "//p:t"},
        {"type": "AdmissionWaitStart", "addr": "//p:t", "pool": "cpu", "need": 1, "free": 2,
         "ahead": 3, "removals_pending": 4, "yielding_to": {"pool": "cpu", "need": 5}},
        {"type": "AdmissionWaitEnd", "addr": "//p:t"},
        {"type": "PoolUsage", "pool": "cpu", "held": 1, "capacity": 2, "waiting": 3,
         "removals_pending": 4},
        {"type": "ScratchLockWaitStart", "addr": "//p:t", "scratch": "s", "access": "a",
         "holder_pid": 1},
        {"type": "ScratchLockWaitEnd", "addr": "//p:t", "scratch": "s"},
        {"type": "ScratchPrepareStart", "addr": "//p:t", "scratch": "s"},
        {"type": "ScratchPrepareEnd", "addr": "//p:t", "scratch": "s", "outcome": "o", "bytes": 1,
         "path_mismatch": true, "error": "e"},
        {"type": "RemoteCacheHit", "addr": "//p:t", "cache": "c"},
        {"type": "RemoteCacheMiss", "addr": "//p:t"},
        {"type": "RemoteCacheReadStart", "addr": "//p:t"},
        {"type": "RemoteCacheReadEnd", "addr": "//p:t", "error": "e"},
        {"type": "RemoteCacheWriteStart", "addr": "//p:t"},
        {"type": "RemoteCacheWriteEnd", "addr": "//p:t", "error": "e"},
        {"type": "GcTargetSwept", "revisions_removed": 1, "bytes_removed": u64::MAX},
        {"type": "GcFailureLogsSwept", "removed": 1, "bytes_removed": 2},
        {"type": "GcReplacedBlobsSwept", "removed": 1, "bytes_removed": 2, "revisions_left": 3},
        {"type": "GcCacheDb", "file_bytes": 1, "wal_bytes": 2, "live_bytes": 3, "free_bytes": 4,
         "mode": "m", "action": "a", "freed_bytes": 5, "needed_bytes": 6, "available_bytes": 7,
         "detail": "d"},
        {"type": "CodegenExcluded", "path": "f", "status": "s", "reason": "r", "addr": "//p:t"},
        {"type": "FileFailed", "file": "f", "entry": "//p:t", "error": "e", "path": ["//p:t"],
         "failure": failure()},
        {"type": "CodegenImported", "files": 1, "skipped": 2},
        {"type": "InvocationStart", "addr": "//p:t", "invocation": "i", "sandbox": "s",
         "endpoints": [{"name": "e", "protocol": "http", "address": "a"}]},
        {"type": "RemoteCacheDisabled", "cache": "c", "credential": "//p:c", "phase": "refresh",
         "reason": "r", "remedy": ["m"]},
        {"type": "RemoteCacheSkips", "cache": "c", "credential": "//p:c", "skips": {"s": 1}},
        {"type": "RemoteCacheCredentialWaitStart", "addr": "//p:t", "credential": "//p:c"},
        {"type": "RemoteCacheCredentialWaitEnd", "addr": "//p:t", "credential": "//p:c",
         "outcome": "released"},
        {"type": "RemoteCacheSkipped", "addr": "//p:t", "cache": "c", "credential": "//p:c",
         "reason": "r", "cause": "abandoned", "needed_by": "//p:u"},
        refresh,
        // Only heph's own displays use the next six. A hook gets none of them.
        {"type": "PluginAssetDownloadStart", "id": 7, "plugin": "p", "asset": "a"},
        {"type": "PluginAssetDownloadProgress", "id": 7, "bytes": 1, "total_bytes": 2},
        {"type": "PluginAssetDownloadRetry", "id": 7, "attempt": 1, "wait_ms": 1, "reason": "r"},
        {"type": "PluginAssetDownloadEnd", "id": 7, "outcome": "failed", "bytes": 1, "error": "e"},
        {"type": "PluginAssetWaitStart", "addr": "//p:t", "id": 7},
        {"type": "PluginAssetWaitEnd", "addr": "//p:t", "id": 7},
        {"type": "Unknown"},
    ]
}

/// The event at time `at`, from its JSON form. Fails if the event does not give
/// the same JSON back. Without this, heph could ignore a field of a sample.
pub fn event(at: usize, kind: &Json, fetch: Option<&str>) -> anyhow::Result<BuildEvent> {
    let mut plain = json!({"at_unix_ms": at, "kind": kind});
    if let (Some(credential), Some(o)) = (fetch, plain.as_object_mut()) {
        o.insert("fetch".to_owned(), json!({"credential": credential}));
    }
    let event: BuildEvent =
        serde_json::from_value(plain.clone()).with_context(|| kind.to_string())?;
    known(&event.kind);
    let back = serde_json::to_value(&event).context("an event as JSON")?;
    anyhow::ensure!(back == plain, "{plain}\nreads back as\n{back}");
    Ok(event)
}

pub fn of<'a>(loaded: &'a Loaded, name: &str) -> anyhow::Result<&'a dyn Hook> {
    let found = loaded.hooks.iter().find(|(n, _)| n == name);
    Ok(&*found
        .with_context(|| format!("the script's hook {name}"))?
        .1)
}

/// The end of a command: heph closes a hook, then waits for it.
pub async fn ends(hook: &dyn Hook) -> anyhow::Result<()> {
    hook.on_close();
    let drained = tokio::time::timeout(PATIENCE, hook.drain()).await;
    drained.with_context(|| format!("{} is never done", hook.name()))
}

pub async fn hooks(link: &dyn Link) -> anyhow::Result<()> {
    let s = Scenario::new("hooks")?;
    let panics = json!([{"panic": "the script says so"}]);
    let script = json!({"hooks": {
        "all": {}, "silent": {},
        "slow": {"on_event": {"ResultStart": [{"gate": "slow"}]}},
        "panics": {"on_event": {"ResultStart": panics}},
        "panics_at_the_end": {"on_close": panics},
        "after": {},
    }});
    let loaded = s.load(link, &script, json!({}))?;
    let mut names: Vec<String> = loaded.hooks.iter().map(|(_, h)| h.name()).collect();
    names.sort();
    s.got("names", Ok(json!(names)));
    let start = json!({"type": "ResultStart", "addr": "//p:t"});
    let hit = json!({"type": "LocalCacheHit", "addr": "//p:t"});

    let all = of(&loaded, "all")?;
    let (events, mut left) = (events(), KINDS.to_vec());
    for (at, kind) in events.iter().enumerate() {
        left.retain(|k| *k != kind["type"]);
        all.on_event(&event(at, kind, None)?);
    }
    anyhow::ensure!(left.is_empty(), "no sample of {left:?}");
    all.on_event(&event(0, &start, Some("//p:c"))?);
    ends(all).await?;
    // The next request of the same command.
    all.on_event(&event(1, &start, None)?);
    ends(all).await?;

    // No event ever came.
    ends(of(&loaded, "silent")?).await?;

    // heph continues while the hook is busy, and waits for it at the end.
    let (slow, from) = (of(&loaded, "slow")?, s.here()?);
    for kind in [&start, &hit] {
        slow.on_event(&event(0, kind, None)?);
    }
    slow.on_close();
    s.says(GATE, from).await?;
    let mut drained = slow.drain();
    let early = drained.as_mut().now_or_never().is_some();
    s.got("done while the hook is busy", Ok(json!(early)));
    s.open("slow")?;
    let r = tokio::time::timeout(PATIENCE, drained).await;
    r.context("the slow hook is never done")?;

    for name in ["panics", "panics_at_the_end", "after"] {
        let hook = of(&loaded, name)?;
        for kind in [&hit, &start, &hit] {
            hook.on_event(&event(0, kind, None)?);
        }
        ends(hook).await?;
        s.got(name, Ok(json!("done")));
    }
    s.check(loaded).await
}
