//! A plugin's hook: what it hears of a build, and its end.

use super::features::saying;
use super::*;
use hcore::events::{
    BuildEvent, BuildEventKind, CacheDisablePhase, CacheHitKind, CacheOutcomeKind, ExitData,
    FailureRecord, LogRef, OutputGroupSummary, SelectionGap, SelectionGapExample, YieldingToData,
};
use hplugin::diagnostic::{Diagnostic, Hint, HintKind, SourceLoc};
use hplugin::hook::Hook;
use plugin_abi::agree::Switches;
use plugin_abi::convert::event::event_to_pb;
use plugin_abi::protocol::heph_hello;

/// The plugin's only hook, and the file it writes to. Nothing else of the plugin is kept.
fn hook() -> (Arc<dyn Hook>, tempfile::TempDir, PathBuf) {
    hook_by(&Switches::default(), "")
}

/// [`hook`], by a heph with `switches`, of a plugin that says `edits` in its hello.
fn hook_by(switches: &Switches, edits: &str) -> (Arc<dyn Hook>, tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().expect("heph's home");
    let file = home.path().join("heard");
    std::fs::write(&file, "").expect("the hook's file");
    let mut given = given("hooks", home.path());
    let path = file.to_str().expect("its path").to_owned();
    given.options.insert("file".to_owned(), path.into());
    given.switches = switches.clone();
    let loaded = saying(edits, || load(&library(), &given, Handle::current()));
    let loaded = loaded.expect("the library").expect("a plugin");
    let [(name, hook)] = <[_; 1]>::try_from(loaded.hooks).ok().expect("one hook");
    assert_eq!(name, "tells");
    assert_eq!(hook.name(), "tells");
    (hook, home, file)
}

fn event(target: &str) -> BuildEvent {
    BuildEvent {
        at_unix_ms: 1,
        kind: BuildEventKind::LocalCacheHit {
            addr: format!("//a:{target}"),
        },
        fetch: None,
    }
}

fn heard(file: &Path) -> String {
    std::fs::read_to_string(file).expect("the hook's file")
}

async fn until(file: &Path, done: impl Fn(&str) -> bool) {
    let waits = async {
        while !done(&heard(file)) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    };
    let waited = tokio::time::timeout(LONG, waits).await;
    assert!(waited.is_ok(), "it has only {:?}", heard(file));
}

async fn ends(hook: &dyn Hook) {
    let drained = tokio::time::timeout(LONG, hook.drain()).await;
    drained.expect("it is drained");
}

/// What `hook`, which writes to `file`, hears of a failed run's `log`, whose id is `mine`.
pub(super) async fn told_of_my_log(hook: &dyn Hook, file: &Path, log: &Path) -> LogRef {
    let path = Some(log.display().to_string());
    let diagnostic = Diagnostic::new(hplugin::diagnostic::Stage::Run, "m");
    let kind = BuildEventKind::ResultEnd {
        addr: hcore::events::test_support::addr("//a:t"),
        error: Some("m".to_owned()),
        upstream_of: None,
        upstream_file: None,
        path: Vec::new(),
        exit_status: None,
        exit_code: None,
        log_tail: None,
        timed_out: None,
        cancelled: false,
        duplicate: false,
        left_behind: None,
        failure: Some(Box::new(FailureRecord {
            log: Some(LogRef {
                path: path.clone(),
                fill_id: Some("mine".to_owned()),
                ..LogRef::default()
            }),
            ..FailureRecord::new(diagnostic)
        })),
    };
    hook.on_event(&BuildEvent {
        at_unix_ms: 1,
        kind,
        fetch: None,
    });
    until(file, |heard| heard.ends_with('\n')).await;
    let told: serde_json::Value = serde_json::from_str(&heard(file)).expect("an event");
    let told: BuildEvent = serde_json::from_value(told).expect("an event");
    let failure = match told.kind {
        BuildEventKind::ResultEnd { failure, .. } => failure,
        _ => None,
    };
    let told = failure.and_then(|failure| failure.log).expect("its log");
    assert_eq!(told.path, path);
    told
}

/// What a hook reads of a failed target's log after another run has replaced the log. The hook reads it as
/// the hook of the GitHub comment does. If either side speaks only protocol number 1, the hook gets the path
/// without the id, and shows whatever log is there.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_runs_log_is_known_where_both_have_the_id() {
    let heph = |max: Option<&str>, without: Option<&str>| {
        let own = heph_hello("heph").expect("its hello");
        let switches = Switches::parse(max.map(AsRef::as_ref), without.map(AsRef::as_ref), &own);
        switches.expect("switches")
    };
    let log = |dir: &Path, id: &str| {
        std::fs::write(dir.join("log.txt"), id).expect("the log");
        let manifest = format!(r#"{{"version":1,"addr":"//a:t","failed_at":1,"fill_id":"{id}"}}"#);
        std::fs::write(dir.join("manifest.json"), manifest).expect("the manifest");
    };
    for (switches, plugin, id) in [
        (heph(None, None), "", Some("mine")),
        // An older plugin, an older heph, and both.
        (heph(None, None), "older", None),
        (heph(Some("1"), None), "", None),
        (heph(Some("1"), None), "older", None),
        // Both speak the same number, and heph holds the feature back.
        (heph(None, Some("failure.log_id")), "", None),
    ] {
        let at = format!("{switches:?}, plugin: {plugin:?}");
        let (hook, home, file) = hook_by(&switches, plugin);
        let told = told_of_my_log(&*hook, &file, &home.path().join("log.txt")).await;
        assert_eq!(told.fill_id.as_deref(), id, "{at}");

        let read = || hcore::failure_log::read_tail(&told, 10, 1024).map(|tail| tail.text);
        log(home.path(), "mine");
        assert_eq!(read().as_deref(), Some("mine"), "{at}");
        log(home.path(), "newer");
        let shown = id.is_none().then_some("newer");
        assert_eq!(read().as_deref(), shown, "{at}");
        // The hook writes to its file in `home` until it is gone, so wait before `home` is deleted.
        drop(hook);
        until(&file, |heard| heard.ends_with("gone\n")).await;
    }
}

/// The hook is busy with the first event while more events come than fit in two requests. heph does not
/// wait for the hook, and no event is lost. heph drops the plugin after the hook's end, even while heph
/// still holds the hook.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_hears_every_event_in_order_and_one_end() {
    let (hook, _home, file) = hook();
    let mut expected = "//a:blocks\n".to_owned();
    hook.on_event(&event("blocks"));
    until(&file, |heard| !heard.is_empty()).await;
    for number in 0..2500 {
        let name = format!("n{number}");
        hook.on_event(&event(&name));
        expected += &format!("//a:{name}\n");
    }
    // A request ends, and another one begins.
    hook.on_close();
    hook.on_event(&event("next"));
    hook.on_close();
    assert_eq!(heard(&file), "//a:blocks\n");
    let mut drained = hook.drain();
    assert!((&mut drained).now_or_never().is_none(), "it is still busy");
    hook.on_event(&event("late"));

    std::fs::write(file.with_extension("go"), "").expect("the sign to go on");
    let drained = tokio::time::timeout(LONG, drained).await;
    drained.expect("it is drained");
    expected += "//a:next\nclosed\ndrained\n";
    assert!(heard(&file).starts_with(&expected), "{}", heard(&file));
    ends(&*hook).await;
    expected += "gone\n";
    until(&file, |heard| heard == expected).await;
}

/// heph's targets run in parallel, and each thread tells the hook by itself, the first event included. The
/// hook still sees one build with one end. No event is lost or comes twice, and the events of each thread
/// keep their order.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_many_threads_tell_hears_all_of_them() {
    const THREADS: usize = 8;
    const EVENTS: usize = 400;
    let (hook, _home, file) = hook();
    let begin = std::sync::Barrier::new(THREADS);
    std::thread::scope(|threads| {
        for thread in 0..THREADS {
            let (hook, begin) = (&hook, &begin);
            threads.spawn(move || {
                begin.wait();
                for number in 0..EVENTS {
                    hook.on_event(&event(&format!("{thread}-{number}")));
                }
            });
        }
    });
    ends(&*hook).await;
    until(&file, |heard| heard.ends_with("gone\n")).await;

    let heard = heard(&file);
    let (told, end) = heard.split_once("closed\n").expect("an end");
    assert_eq!(end, "drained\ngone\n");
    let mut of_thread = vec![Vec::new(); THREADS];
    for line in told.lines() {
        let event = line.strip_prefix("//a:").and_then(|it| it.split_once('-'));
        let (thread, number) = event.expect("a whole event");
        let thread: usize = thread.parse().expect("a thread");
        let number: usize = number.parse().expect("a number");
        of_thread[thread].push(number);
    }
    for (thread, numbers) in of_thread.iter().enumerate() {
        assert!(
            numbers.iter().copied().eq(0..EVENTS),
            "of thread {thread}: {numbers:?}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_heard_nothing_is_closed_too() {
    let (hook, _home, file) = hook();
    hook.on_close();
    ends(&*hook).await;
    assert!(heard(&file).starts_with("closed\ndrained\n"));
}

/// The kinds of event that a hook can be told, by their names in the schema.
fn kinds() -> Vec<&'static str> {
    let schema = include_str!("../../../../proto/protocol/event.proto");
    let kinds = schema.split_once("message BuildEvent {\n");
    let kinds = kinds.and_then(|(_, event)| event.split_once("  oneof kind {\n"));
    let kinds = kinds.and_then(|(_, kinds)| kinds.split_once("  }\n"));
    let (kinds, _) = kinds.expect("the kinds of an event");
    let name = |line: &'static str| Some(line.split_once(" = ")?.0.split_once(' ')?.1);
    kinds.lines().filter_map(|line| name(line.trim())).collect()
}

/// heph's events of this kind, with `text` in every field that holds free text. An address, a name from the
/// user's configuration and one of heph's own paths are not free text: a hook looks things up by them.
#[expect(clippy::panic, reason = "a new kind has to fail the test")]
fn events_of(kind: &str, text: &str) -> Vec<BuildEventKind> {
    use BuildEventKind as E;
    let (addr, scratch) = ("//a:b".to_owned(), "//a:scratch".to_owned());
    let typed = parse_addr(&addr).expect("an address");
    let text = || text.to_owned();
    let failure = || {
        let location = SourceLoc::file_only(text()).expect("a location");
        let diagnostic = Diagnostic::new(Stage::Run, text())
            .with_location(location)
            .with_snippet(text())
            .with_hint(Hint::new(HintKind::Other, text()))
            .with_plugin(text());
        Some(Box::new(FailureRecord {
            causes: vec![text(), text()],
            exit: Some(ExitData {
                code: Some(3),
                signal: None,
                status: text(),
            }),
            ..FailureRecord::new(diagnostic)
        }))
    };
    let ends = |failure, upstream_file, exit_status| E::ResultEnd {
        addr: typed.clone(),
        error: Some(text()),
        upstream_of: None,
        upstream_file,
        path: Vec::new(),
        exit_status,
        exit_code: None,
        log_tail: None,
        timed_out: None,
        cancelled: false,
        duplicate: false,
        left_behind: None,
        failure,
    };
    vec![match kind {
        "build_config" => E::RequestConfig {
            max_workers: 1,
            fail_fast: true,
            scratch_disabled: false,
            resources: [("cpu".to_owned(), Some(1))].into(),
            units: Default::default(),
        },
        "targets_matched" => E::Matched {
            addrs: vec![addr],
            complete: true,
        },
        "selection_incomplete" => E::SelectionIncomplete {
            skipped: 1,
            groups: vec![SelectionGap {
                stage: String::new(),
                provider: "buildfile".to_owned(),
                count: 1,
                examples: vec![SelectionGapExample {
                    scope: text(),
                    cause: text(),
                }],
            }],
        },
        "families_skipped" => E::FamiliesSkipped { count: 1 },
        "target_start" => E::ResultStart { addr },
        "target_end" => {
            let mut stopped = ends(None, Some(text()), None);
            if let E::ResultEnd { cancelled, .. } = &mut stopped {
                *cancelled = true;
            }
            return vec![
                ends(failure(), None, None),
                // From a heph, or for a failure, that has no record.
                ends(None, None, Some(text())),
                ends(None, Some(text()), None),
                stopped,
            ];
        }
        "target_outputs" => E::ResultOutputs {
            addr,
            groups: vec![OutputGroupSummary {
                group: "out".to_owned(),
                size: Some(1),
                hash: None,
                artifacts: 0,
            }],
        },
        "file_failed" => E::FileFailed {
            file: text(),
            entry: typed,
            error: text(),
            path: Vec::new(),
            failure: failure(),
        },
        "execute_start" => E::ExecuteStart {
            addr,
            driver: "bash".to_owned(),
            cache: true,
            declared: None,
            reserved: Some([("cpu".to_owned(), 1)].into()),
            queued_ms: None,
            admitted: None,
            output_groups: Vec::new(),
            log_not_streamed: false,
        },
        "execute_end" => E::ExecuteEnd {
            addr,
            error: Some(text()),
        },
        "cache_lookup" => E::RemoteCacheHit {
            addr,
            cache: Some("shared".to_owned()),
        },
        "cache_outcome" => E::CacheOutcome {
            addr,
            outcome: CacheOutcomeKind::Miss,
            reason: Some(text()),
            stale_host_path: Some(text()),
        },
        "cache_hit_rebuilt" => E::CacheHitRebuilt {
            addr,
            was: CacheHitKind::Local,
        },
        "local_cache_write_start" => E::LocalCacheWriteStart { addr },
        "local_cache_write_end" => E::LocalCacheWriteEnd {
            addr,
            error: Some(text()),
        },
        "remote_cache_read_start" => E::RemoteCacheReadStart { addr },
        "remote_cache_read_end" => E::RemoteCacheReadEnd {
            addr,
            error: Some(text()),
        },
        "remote_cache_write_start" => E::RemoteCacheWriteStart { addr },
        "remote_cache_write_end" => E::RemoteCacheWriteEnd {
            addr,
            error: Some(text()),
        },
        "remote_cache_disabled" => E::RemoteCacheDisabled {
            cache: "shared".to_owned(),
            credential: addr,
            phase: CacheDisablePhase::Refresh,
            reason: text(),
            remedy: vec!["login".to_owned(), text()],
        },
        "cache_credential_wait_start" => E::RemoteCacheCredentialWaitStart {
            addr,
            credential: scratch,
        },
        "cache_credential_wait_end" => E::RemoteCacheCredentialWaitEnd {
            addr,
            credential: scratch,
            outcome: Default::default(),
        },
        "result_lock_wait_start" => E::ResultLockWaitStart {
            addr,
            holder_pid: None,
            in_use_by_readers: false,
        },
        "result_lock_wait_end" => E::ResultLockWaitEnd { addr },
        "admission_wait_start" => E::AdmissionWaitStart {
            addr,
            pool: "cpu".to_owned(),
            need: 1,
            free: 0,
            ahead: 0,
            removals_pending: None,
            yielding_to: Some(YieldingToData {
                pool: "cpu".to_owned(),
                need: 1,
            }),
        },
        "admission_wait_end" => E::AdmissionWaitEnd { addr },
        "pool_usage" => E::PoolUsage {
            pool: "cpu".to_owned(),
            held: 1,
            capacity: 1,
            waiting: 0,
            removals_pending: 0,
        },
        "scratch_lock_wait_start" => E::ScratchLockWaitStart {
            addr,
            scratch,
            access: text(),
            holder_pid: None,
        },
        "scratch_lock_wait_end" => E::ScratchLockWaitEnd { addr, scratch },
        "scratch_prepare_start" => E::ScratchPrepareStart { addr, scratch },
        "scratch_prepare_end" => E::ScratchPrepareEnd {
            addr,
            scratch,
            outcome: text(),
            bytes: 0,
            path_mismatch: false,
            error: Some(text()),
        },
        new => panic!("{new:?} is a new kind of event: say here where words can stand in it"),
    }]
}

/// This holds whoever wrote the text, and whether or not the engine has already redacted it. The test covers
/// every kind of event in the schema, with the secret in all of its texts at once. The hook must hear the
/// same as if `[redacted]` had been there from the start, so nothing else is changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_hears_a_secret_in_no_event() {
    const SECRET: &str = "hooks-secret-0123456789";
    logs::add_log_redaction("hooks", [SECRET]);
    let (hook, _home, file) = hook();
    let (mut told, mut arms) = (Vec::new(), std::collections::HashSet::new());
    for kind in kinds() {
        let secret = events_of(kind, &format!("a/{SECRET}/b"));
        let blanked = events_of(kind, "a/[redacted]/b");
        for (secret, blanked) in secret.into_iter().zip(blanked) {
            for kind in [secret, blanked] {
                let event = BuildEvent { kind, ..event("") };
                let sent = event_to_pb(&event).and_then(|sent| sent.kind);
                arms.insert(std::mem::discriminant(&sent.expect("it is sent")));
                hook.on_event(&event);
            }
            told.push(kind);
        }
    }
    assert_eq!(arms.len(), kinds().len(), "a case is not of its kind");
    ends(&*hook).await;

    let heard = heard(&file);
    let heard: Vec<_> = heard.lines().take(told.len() * 2).collect();
    let (pairs, []) = heard.as_chunks::<2>() else {
        panic!("{} events", heard.len());
    };
    assert_eq!(pairs.len(), told.len());
    let mut texts = Vec::new();
    let mut leaks = Vec::new();
    for (kind, [secret, blanked]) in told.iter().zip(pairs) {
        if blanked.contains("[redacted]") {
            texts.push(*kind);
        }
        if secret.contains(SECRET) {
            leaks.push(*kind);
        } else {
            assert_eq!(secret, blanked, "{kind}");
        }
    }
    assert!(leaks.is_empty(), "the secret is in {leaks:?}");
    // If this fails, a case above has lost its texts.
    let end = "target_end";
    let some = [
        "selection_incomplete",
        end,
        end,
        end,
        end,
        "file_failed",
        "cache_outcome",
        "remote_cache_disabled",
    ];
    assert_eq!(texts, some);
}

/// This happens when an engine is dropped and nobody waits for its hooks.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_hook_still_hears_the_rest_and_its_end() {
    let (hook, _home, file) = hook();
    hook.on_event(&event("one"));
    hook.on_event(&event("two"));
    drop(hook);
    let expected = "//a:one\n//a:two\nclosed\ndrained\ngone\n";
    until(&file, |heard| heard == expected).await;
}

/// heph goes on, and says once which plugin's hook panicked. The hook then hears neither the events after
/// the panic nor the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_hook_that_panics_hears_nothing_more() {
    listen();
    let (hook, _home, file) = hook();
    for name in ["one", "panics", "two"] {
        hook.on_event(&event(name));
    }
    until(&file, |heard| heard.ends_with("gone\n")).await;
    hook.on_event(&event("three"));
    ends(&*hook).await;
    assert_eq!(heard(&file), "//a:one\n//a:panics\ngone\n");

    let lines = lines("plugin_runtime::components::hook");
    let [(level, _, line)] = &*lines else {
        panic!("one line: {lines:?}");
    };
    assert_eq!(*level, Level::WARN);
    let says = "a plugin's hook failed, and hears nothing more of what heph does plugin=hooks \
                hook=tells error=plugin `hooks` panicked in hook `hooks.tells` during on_event: \
                a panic in a hook";
    assert!(without_guest("hooks", line).starts_with(says), "{line}");
}
