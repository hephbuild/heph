//! Which events a hook gets, and what is in them. `today` is an event after a round trip through
//! heph's own JSON.

use super::*;
use crate::convert::testing::sent;
use buffa::EnumValue;
use hcore::events::test_support::addr as typed_addr;
use hcore::events::{
    AdmittedKind, ExitData, FailedIn, FailureRecord, LeftBehindData, LogRef, TimedOutData,
};
use hplugin::diagnostic::{Diagnostic, Stage};
use serde_json::{Value, json};

fn event(kind: Event) -> BuildEvent {
    BuildEvent {
        at_unix_ms: 7,
        kind,
        fetch: None,
    }
}

/// What a hook gets for `e` when both sides have the newest protocol number.
fn told(e: &BuildEvent) -> Option<BuildEvent> {
    let mut got = events_request_from_pb(sent(&events_request_to_pb([e])));
    assert!(got.len() < 2, "{got:?}");
    got.pop()
}

fn today(e: &BuildEvent) -> Value {
    let json = serde_json::to_vec(e).expect("written");
    let read: BuildEvent = serde_json::from_slice(&json).expect("read");
    serde_json::to_value(read).expect("a value")
}

#[track_caller]
fn same(kind: Event) {
    let e = event(kind);
    let got = told(&e).expect("told");
    assert_eq!(serde_json::to_value(got).expect("a value"), today(&e));
}

/// `from` arrives as `to`.
#[track_caller]
fn arrives(from: Event, to: Event) {
    let got = told(&event(from)).expect("told");
    assert_eq!(
        serde_json::to_value(got).expect("a value"),
        today(&event(to))
    );
}

fn a() -> String {
    "//a:b".to_owned()
}

fn scratch() -> String {
    "//build:gocache@os=linux".to_owned()
}

#[test]
fn event_arrives_as_it_does_today() {
    same(Event::RequestConfig {
        max_workers: 3,
        fail_fast: true,
        scratch_disabled: true,
        resources: BTreeMap::from([
            // Two and a half CPUs are three workers.
            ("cpu".to_owned(), Some(2_500_000)),
            ("memory".to_owned(), None),
            ("gpu".to_owned(), Some(1)),
        ]),
        units: BTreeMap::from([
            ("cpu".to_owned(), "cpu".to_owned()),
            ("memory".to_owned(), "bytes".to_owned()),
            ("gpu".to_owned(), "count".to_owned()),
        ]),
    });
    same(Event::Matched {
        addrs: vec![a(), scratch()],
        complete: false,
    });
    same(Event::FamiliesSkipped { count: 4 });
    same(Event::ResultStart { addr: scratch() });
    same(Event::LocalCacheHit { addr: a() });
    same(Event::LocalCacheMiss { addr: a() });
    same(Event::RemoteCacheHit {
        addr: a(),
        cache: Some("main".to_owned()),
    });
    same(Event::RemoteCacheHit {
        addr: a(),
        cache: None,
    });
    same(Event::RemoteCacheMiss { addr: a() });
    for outcome in [CacheOutcomeKind::LocalHit, CacheOutcomeKind::RemoteHit] {
        same(Event::CacheOutcome {
            addr: a(),
            outcome,
            reason: None,
            stale_host_path: None,
        });
    }
    same(Event::CacheOutcome {
        addr: a(),
        outcome: CacheOutcomeKind::Miss,
        reason: Some("stale".to_owned()),
        stale_host_path: Some("/nix/store/x".to_owned()),
    });
    for was in [
        CacheHitKind::Local,
        CacheHitKind::Remote,
        CacheHitKind::Unknown,
    ] {
        same(Event::CacheHitRebuilt { addr: a(), was });
    }
    same(Event::LocalCacheWriteStart { addr: a() });
    same(Event::RemoteCacheReadStart { addr: a() });
    same(Event::RemoteCacheWriteStart { addr: a() });
    same(Event::ResultLockWaitEnd { addr: a() });
    same(Event::AdmissionWaitEnd { addr: a() });
    for phase in [
        CacheDisablePhase::Acquire,
        CacheDisablePhase::Kind,
        CacheDisablePhase::Refresh,
        CacheDisablePhase::Closure,
        CacheDisablePhase::Unknown,
    ] {
        same(Event::RemoteCacheDisabled {
            cache: "main".to_owned(),
            credential: scratch(),
            phase,
            reason: "no token".to_owned(),
            remedy: vec!["cloud".to_owned(), "login".to_owned()],
        });
    }
    same(Event::RemoteCacheCredentialWaitStart {
        addr: a(),
        credential: scratch(),
    });
    same(Event::ResultLockWaitStart {
        addr: a(),
        holder_pid: Some(12),
        in_use_by_readers: false,
    });
    same(Event::ResultLockWaitStart {
        addr: a(),
        holder_pid: None,
        in_use_by_readers: true,
    });
    same(Event::AdmissionWaitStart {
        addr: a(),
        pool: "sandbox".to_owned(),
        need: 1,
        free: 0,
        ahead: 5,
        removals_pending: Some(0),
        yielding_to: Some(YieldingToData {
            pool: "cpu".to_owned(),
            need: 8_000_000,
        }),
    });
    for (access, _) in ACCESS {
        same(Event::ScratchLockWaitStart {
            addr: a(),
            scratch: scratch(),
            access: (*access).to_owned(),
            holder_pid: Some(3),
        });
    }
    same(Event::ScratchLockWaitEnd {
        addr: a(),
        scratch: scratch(),
    });
    same(Event::ScratchPrepareStart {
        addr: a(),
        scratch: scratch(),
    });
    for (outcome, _) in OUTCOMES {
        same(Event::ScratchPrepareEnd {
            addr: a(),
            scratch: scratch(),
            outcome: (*outcome).to_owned(),
            bytes: 9,
            path_mismatch: true,
            error: None,
        });
    }
}

/// Every fact that heph's types hold and the schema leaves out on purpose.
#[test]
fn event_without_what_the_schema_leaves_out() {
    arrives(
        Event::SelectionIncomplete {
            skipped: 6,
            groups: vec![SelectionGap {
                stage: "probe".to_owned(),
                provider: String::new(),
                count: 6,
                examples: vec![SelectionGapExample {
                    scope: "//p".to_owned(),
                    cause: "no such file".to_owned(),
                }],
            }],
        },
        Event::SelectionIncomplete {
            skipped: 6,
            groups: vec![SelectionGap {
                stage: String::new(),
                provider: String::new(),
                count: 6,
                examples: vec![SelectionGapExample {
                    scope: "//p".to_owned(),
                    cause: "no such file".to_owned(),
                }],
            }],
        },
    );
    let groups = |hash: Option<&str>, artifacts| {
        ["", "out"].map(|group| OutputGroupSummary {
            group: group.to_owned(),
            size: Some(10),
            hash: hash.map(str::to_owned),
            artifacts,
        })
    };
    arrives(
        Event::ResultOutputs {
            addr: a(),
            groups: groups(Some("ab"), 1).to_vec(),
        },
        Event::ResultOutputs {
            addr: a(),
            groups: groups(None, 0).to_vec(),
        },
    );
    let reserved = Some(BTreeMap::from([("cpu".to_owned(), 0)]));
    arrives(
        Event::ExecuteStart {
            addr: a(),
            driver: "exec".to_owned(),
            cache: true,
            declared: Some(BTreeMap::from([("cpu".to_owned(), 5)])),
            reserved: reserved.clone(),
            queued_ms: Some(0),
            admitted: Some(AdmittedKind::Pass),
            output_groups: vec!["out".to_owned()],
            log_not_streamed: true,
        },
        Event::ExecuteStart {
            addr: a(),
            driver: "exec".to_owned(),
            cache: true,
            declared: None,
            reserved,
            queued_ms: Some(0),
            admitted: None,
            output_groups: Vec::new(),
            log_not_streamed: false,
        },
    );
    arrives(
        Event::PoolUsage {
            pool: "cpu".to_owned(),
            held: 2,
            capacity: 4,
            waiting: 1,
            removals_pending: 3,
        },
        Event::PoolUsage {
            pool: "cpu".to_owned(),
            held: 2,
            capacity: 0,
            waiting: 1,
            removals_pending: 0,
        },
    );
    arrives(
        Event::RemoteCacheCredentialWaitEnd {
            addr: a(),
            credential: scratch(),
            outcome: CredentialWaitOutcome::Released,
        },
        Event::RemoteCacheCredentialWaitEnd {
            addr: a(),
            credential: scratch(),
            outcome: CredentialWaitOutcome::Unknown,
        },
    );
    // A hook learns that a step failed, but not why.
    let steps: [fn(Option<String>) -> Event; 4] = [
        |error| Event::ExecuteEnd { addr: a(), error },
        |error| Event::LocalCacheWriteEnd { addr: a(), error },
        |error| Event::RemoteCacheReadEnd { addr: a(), error },
        |error| Event::RemoteCacheWriteEnd { addr: a(), error },
    ];
    for step in steps {
        same(step(None));
        arrives(
            step(Some("disk full".to_owned())),
            step(Some("failed".to_owned())),
        );
    }
}

/// Leaving out an event that isn't sent, or isn't known, does not lose the others.
#[test]
fn event_without_an_arm_is_left_out_of_the_batch() {
    let batch = [
        event(Event::ResultStart { addr: a() }),
        event(Event::StaleOutputChanged { addr: a() }),
        event(Event::Unknown),
        event(Event::CacheOutcome {
            addr: a(),
            outcome: CacheOutcomeKind::Unknown,
            reason: None,
            stale_host_path: None,
        }),
        event(Event::GcTargetSwept {
            revisions_removed: 1,
            bytes_removed: 2,
        }),
        event(Event::AdmissionWaitEnd { addr: a() }),
    ];
    let mut request = events_request_to_pb(&batch);
    assert_eq!(request.events.len(), 2);

    // A newer heph can send an event whose kind is unknown here, and one whose
    // only value is unknown here.
    let unknown = pb::BuildEvent {
        kind: None,
        ..request.events.first().expect("an event").clone()
    };
    let new_tier = pb::BuildEvent {
        kind: Some(Kind::from(msg!(pb::CacheLookup {
            addr: addr("//a:b").expect("an address"),
            tier: Some(EnumValue::Unknown(99)),
            cache: None,
            found: Some(true),
        }))),
        ..unknown.clone()
    };
    request.events.splice(1..1, [unknown, new_tier]);
    let got = events_request_from_pb(request);
    assert!(
        matches!(
            got.as_slice(),
            [
                BuildEvent {
                    kind: Event::ResultStart { .. },
                    ..
                },
                BuildEvent {
                    kind: Event::AdmissionWaitEnd { .. },
                    ..
                }
            ]
        ),
        "{got:?}"
    );
}

#[test]
fn event_text_that_is_no_address_is_left_out() {
    let bad = || "not an address".to_owned();
    let start = event(Event::ResultStart { addr: bad() });
    assert!(event_to_pb(&start).is_none());

    arrives(
        Event::Matched {
            addrs: vec![bad(), a()],
            complete: true,
        },
        Event::Matched {
            addrs: vec![a()],
            complete: true,
        },
    );

    // Work for a credential must not look like the user's own work.
    let mut fetch = event(Event::ResultStart { addr: a() });
    fetch.fetch = Some(FetchScope {
        credential: scratch(),
    });
    let got = told(&fetch).expect("told");
    assert_eq!(got.fetch, fetch.fetch);
    fetch.fetch = Some(FetchScope { credential: bad() });
    assert!(event_to_pb(&fetch).is_none());

    // heph holds this one as an address, but it breaks the rules for an address.
    let mut end = End::failed("x").event();
    if let Event::ResultEnd { addr, .. } = &mut end.kind {
        *addr = Addr::new("a".into(), String::new(), Default::default());
    }
    assert!(event_to_pb(&end).is_none());

    // A path with a gap would name steps that aren't there.
    let failed = |path: Vec<String>| End {
        path,
        ..End::failed("x")
    };
    let got = failed(vec![a(), bad(), "//a:t".to_owned()]).told();
    assert_eq!(got.path, Vec::<String>::new());
    let whole = vec![a(), "//a:t".to_owned()];
    assert_eq!(failed(whole.clone()).told().path, whole);

    // A skipped target whose culprit can't be read is no success, and no failure to count.
    let got = End {
        upstream_of: Some(bad()),
        upstream_file: Some("d/BUILD".to_owned()),
        ..End::failed("x")
    }
    .told();
    assert_eq!(got.upstream_of, None);
    assert_eq!(got.upstream_file, None);
    assert!(got.error.is_some() && got.duplicate && !got.cancelled);
}

/// heph's type holds the word as text, and the schema has no value for it.
#[test]
fn event_word_that_is_none_of_the_set_is_left_out() {
    arrives(
        Event::RequestConfig {
            max_workers: 0,
            fail_fast: false,
            scratch_disabled: false,
            resources: BTreeMap::from([("disk".to_owned(), Some(3))]),
            units: BTreeMap::from([("disk".to_owned(), "Bytes".to_owned())]),
        },
        Event::RequestConfig {
            max_workers: 0,
            fail_fast: false,
            scratch_disabled: false,
            resources: BTreeMap::from([("disk".to_owned(), Some(3))]),
            units: BTreeMap::new(),
        },
    );
    let wait = |access: &str| Event::ScratchLockWaitStart {
        addr: a(),
        scratch: scratch(),
        access: access.to_owned(),
        holder_pid: None,
    };
    arrives(wait("exclusive "), wait(""));
}

/// The fields of a `ResultEnd`, for `//a:t`.
#[derive(Debug, Clone, Default, PartialEq)]
struct End {
    error: Option<String>,
    upstream_of: Option<String>,
    upstream_file: Option<String>,
    path: Vec<String>,
    exit_status: Option<String>,
    exit_code: Option<i32>,
    timed_out: Option<TimedOutData>,
    cancelled: bool,
    duplicate: bool,
    left_behind: Option<Box<LeftBehindData>>,
    failure: Option<Box<FailureRecord>>,
}

impl End {
    fn failed(error: &str) -> Self {
        Self {
            error: Some(error.to_owned()),
            ..Self::default()
        }
    }

    fn event(self) -> BuildEvent {
        event(Event::ResultEnd {
            addr: typed_addr("//a:t"),
            error: self.error,
            upstream_of: self.upstream_of,
            upstream_file: self.upstream_file,
            path: self.path,
            exit_status: self.exit_status,
            exit_code: self.exit_code,
            log_tail: None,
            timed_out: self.timed_out,
            cancelled: self.cancelled,
            duplicate: self.duplicate,
            left_behind: self.left_behind,
            failure: self.failure,
        })
    }

    #[track_caller]
    fn told(self) -> Self {
        let got = told(&self.event()).expect("told");
        let Event::ResultEnd {
            addr,
            error,
            upstream_of,
            upstream_file,
            path,
            exit_status,
            exit_code,
            log_tail,
            timed_out,
            cancelled,
            duplicate,
            left_behind,
            failure,
        } = got.kind
        else {
            panic!("another event: {got:?}");
        };
        assert_eq!(addr, typed_addr("//a:t"));
        assert_eq!(log_tail, None);
        Self {
            error,
            upstream_of,
            upstream_file,
            path,
            exit_status,
            exit_code,
            timed_out,
            cancelled,
            duplicate,
            left_behind,
            failure,
        }
    }
}

/// Every reader in heph classifies an end by its flags, so the flags stay as
/// they are. The text of `error` never decides.
#[test]
fn end_keeps_who_is_to_blame() {
    assert_eq!(End::default().told(), End::default());

    let end = |words: &str| End::failed(words);
    let (of, file) = (Some(a()), Some("d/BUILD".to_owned()));
    for (from, words) in [
        (
            End {
                upstream_of: of.clone(),
                ..end("cancelled")
            },
            "dependency failed (root: //a:b)",
        ),
        (
            End {
                upstream_of: of.clone(),
                upstream_file: file.clone(),
                ..end("x")
            },
            "dependency failed (root: d/BUILD)",
        ),
        (
            End {
                upstream_file: file,
                duplicate: true,
                ..end("x")
            },
            "dependency failed (root: d/BUILD)",
        ),
        (
            End {
                duplicate: true,
                ..end("x")
            },
            "failed, as was already said",
        ),
        (
            End {
                cancelled: true,
                ..end("x")
            },
            "x",
        ),
        (
            End {
                cancelled: true,
                duplicate: true,
                ..end("x")
            },
            "not built",
        ),
    ] {
        let expected = End {
            error: Some(words.to_owned()),
            ..from.clone()
        };
        assert_eq!(from.told(), expected);
    }

    // An end without a text of its own gets a fixed one.
    let stopped = End {
        cancelled: true,
        ..end("")
    };
    assert_eq!(stopped.told().error.as_deref(), Some("cancelled"));
}

/// A hook can tell whether a target was stopped itself or because of another
/// target. A stop without a culprit is read as a stop of the target itself. A
/// file is no cause of a stop, so it is not sent.
#[test]
fn end_of_a_stop_keeps_its_cause() {
    let file = || Some("d/BUILD".to_owned());
    for upstream_of in [None, Some(a())] {
        let end = End {
            cancelled: true,
            upstream_of,
            ..End::failed("the build was stopped")
        };
        assert_eq!(end.clone().told(), end);
        let of_a_file = End {
            upstream_file: file(),
            ..end.clone()
        };
        assert_eq!(of_a_file.told(), end);
    }

    // A culprit that can't be sent or can't be read is left out, and it is still a stop.
    let stopped = End {
        cancelled: true,
        ..End::failed("x")
    };
    let unnamed = End {
        upstream_of: Some("no address".to_owned()),
        ..stopped.clone()
    };
    assert_eq!(unnamed.told(), stopped);
    let cancelled = pb::target_end::Cancelled {
        culprit: pb::Addr::default().into(),
        ..Default::default()
    };
    let end = pb::TargetEnd {
        addr: super::sent_addr(&typed_addr("//a:t")).into(),
        outcome: pb::target_end::Outcome {
            kind: Some(cancelled.into()),
            ..Default::default()
        }
        .into(),
        ..Default::default()
    };
    let got = super::end::target_end_from_pb(end).expect("an end");
    assert!(
        matches!(
            &got,
            Event::ResultEnd {
                error: Some(error),
                upstream_of: None,
                upstream_file: None,
                cancelled: true,
                duplicate: false,
                ..
            } if error == "cancelled"
        ),
        "{got:?}"
    );
}

/// A record as the engine makes it for a process that failed. It has every kind
/// of fact that a hook gets.
fn record() -> FailureRecord {
    let diagnostic = Diagnostic::new(Stage::Run, "tests failed").with_addr("//a:t");
    FailureRecord {
        addr: Some("//a:t".to_owned()),
        entry: "//a:t".to_owned(),
        causes: vec!["one".to_owned(), "two".to_owned()],
        more_causes: 3,
        path: vec![a(), "//a:t".to_owned()],
        failed_in: FailedIn::Exec,
        exit: Some(ExitData {
            code: Some(2),
            signal: None,
            status: "exit status: 2".to_owned(),
        }),
        timed_out: Some(TimedOutData {
            timeout_ms: 100,
            abandoned: true,
        }),
        left_behind: Some(LeftBehindData {
            log_path: Some("/h/log.txt".to_owned()),
            outputs: Some("/h/out".to_owned()),
            ..LeftBehindData::default()
        }),
        log: Some(LogRef {
            path: Some("/h/log.txt".to_owned()),
            ..LogRef::default()
        }),
        ..FailureRecord::new(diagnostic)
    }
}

fn end_of(record: FailureRecord) -> End {
    End {
        path: record.path.clone(),
        exit_status: record.exit.as_ref().map(|e| e.status.clone()),
        exit_code: record.exit.as_ref().and_then(|e| e.code),
        timed_out: record.timed_out.clone(),
        left_behind: record.left_behind.clone().map(Box::new),
        error: Some(record.diagnostic.message.clone()),
        failure: Some(Box::new(record)),
        ..End::default()
    }
}

#[test]
fn failure_of_a_run_arrives_as_it_does_today() {
    let end = end_of(record());
    assert_eq!(end.clone().told(), end);

    let killed = end_of(FailureRecord {
        exit: Some(ExitData {
            code: None,
            signal: Some(9),
            status: "signal: 9 (SIGKILL)".to_owned(),
        }),
        failed_in: FailedIn::BeforeRun,
        ..record()
    });
    assert_eq!(killed.clone().told(), killed);
}

/// Every fact of a record that the schema leaves out on purpose.
#[test]
fn failure_without_what_the_schema_leaves_out() {
    let more = FailureRecord {
        location_is_culprit_file: true,
        message_is_end: true,
        message_without_end: Some("w".to_owned()),
        surface_top: true,
        streamed: true,
        boundary: Some("execute".to_owned()),
        left_behind: Some(LeftBehindData {
            sandbox: Some("kept".to_owned()),
            outputs_not_kept: vec!["disk full".to_owned()],
            log_readable: Some(true),
            kept_more: 2,
            ..record().left_behind.expect("there")
        }),
        log: Some(LogRef {
            lines: 40,
            memory_tail: Some("MARKER".to_owned()),
            ..record().log.expect("there")
        }),
        ..record()
    };
    let end = end_of(more);
    let request = events_request_to_pb([&end.clone().event()]);
    assert!(!format!("{request:?}").contains("MARKER"));
    assert_eq!(end.told(), end_of(record()));
}

/// The record's own log wins over the log that the end names beside it. Each log
/// keeps the id of the run that wrote it, never the id of the other.
#[test]
fn failure_names_its_log_and_the_run_that_wrote_it() {
    let left = |path: &str, id: Option<&str>| {
        Some(LeftBehindData {
            log_path: Some(path.to_owned()),
            log_fill_id: id.map(str::to_owned),
            ..LeftBehindData::default()
        })
    };
    let log = |path: Option<&str>, id: &str| {
        Some(LogRef {
            path: path.map(str::to_owned),
            fill_id: Some(id.to_owned()),
            ..LogRef::default()
        })
    };
    let none = || None::<LogRef>;
    for (beside, own, own_log, expected) in [
        (
            left("/1", Some("one")),
            None,
            none(),
            Some(("/1", Some("one"))),
        ),
        (left("/1", None), None, none(), Some(("/1", None))),
        (
            left("/1", Some("one")),
            left("/2", None),
            none(),
            Some(("/2", None)),
        ),
        (
            left("/1", Some("one")),
            None,
            log(Some("/2"), "two"),
            Some(("/2", Some("two"))),
        ),
        // The record names two logs: the one in `log` wins over the one in `left_behind`.
        (
            None,
            left("/1", None),
            log(Some("/2"), "two"),
            Some(("/2", Some("two"))),
        ),
        // An id without a log is left out, because there is no file to read.
        (None, None, log(None, "two"), None),
    ] {
        let got = End {
            left_behind: beside.map(Box::new),
            failure: Some(Box::new(FailureRecord {
                left_behind: own,
                log: own_log,
                ..FailureRecord::new(Diagnostic::new(Stage::Run, "m"))
            })),
            ..End::failed("m")
        }
        .told();
        assert_eq!(
            got.failure.and_then(|f| f.log),
            expected.map(|(path, id)| LogRef {
                path: Some(path.to_owned()),
                fill_id: id.map(str::to_owned),
                ..LogRef::default()
            })
        );
        assert_eq!(
            got.left_behind.map(|left| *left),
            expected.and_then(|(path, id)| left(path, id))
        );
    }

    // The same holds without a record.
    let got = End {
        left_behind: left("/1", Some("one")).map(Box::new),
        ..End::failed("m")
    }
    .told();
    let log = got.failure.and_then(|f| f.log).expect("there");
    assert_eq!(log.path.as_deref(), Some("/1"));
    assert_eq!(log.fill_id.as_deref(), Some("one"));

    // The sender can still send an id without a path. The reader leaves it out.
    let failed = pb::Failure {
        log: pb::FailureLog::default().with_fill_id("f").into(),
        ..Default::default()
    };
    let got = super::end::failure_from_pb(failed, &typed_addr("//a:t"));
    assert_eq!((got.log, got.left_behind), (None, None));
}

/// The hook that writes the GitHub comment reads a log like this. It gets the
/// log of the run in the event, or no log if a newer run has replaced it.
#[test]
fn a_hook_reads_no_newer_runs_log() {
    let dir = tempfile::tempdir().expect("tempdir");
    let log = dir.path().join("log.txt");
    let fill = |id: &str, text: &str| {
        std::fs::write(&log, text).expect("the log");
        let manifest = format!(r#"{{"version":1,"addr":"//a:t","failed_at":1,"fill_id":"{id}"}}"#);
        std::fs::write(dir.path().join("manifest.json"), manifest).expect("the manifest");
    };
    let sent = LogRef {
        path: Some(log.display().to_string()),
        fill_id: Some("mine".to_owned()),
        ..LogRef::default()
    };
    let got = end_of(FailureRecord {
        log: Some(sent),
        ..record()
    })
    .told();
    let got = got.failure.and_then(|f| f.log).expect("a log");
    let read = |log| hcore::failure_log::read_tail(log, 10, 1024).map(|tail| tail.text);

    fill("mine", "mine\n");
    assert_eq!(read(&got).as_deref(), Some("mine"));

    fill("newer", "newer\n");
    assert_eq!(read(&got), None);

    fill("mine", "mine\n");
    std::fs::remove_file(&log).expect("a cleared slot");
    assert_eq!(read(&got), None);
}

/// Without a record, the facts come from the end's own fields.
#[test]
fn failure_without_a_record_says_what_the_end_does() {
    let got = End {
        exit_status: Some("exit status: 1".to_owned()),
        exit_code: Some(1),
        ..End::failed("a cycle")
    }
    .told();
    assert_eq!(got.error.as_deref(), Some("a cycle"));
    assert_eq!(got.exit_status.as_deref(), Some("exit status: 1"));
    assert_eq!(got.exit_code, Some(1));
    assert!(!got.duplicate && !got.cancelled);
    let record = got.failure.expect("always one");
    assert_eq!(record.diagnostic.message, "a cycle");
    // The phase isn't known. `AfterRun` is the phase that no display hides.
    assert_eq!(record.failed_in, FailedIn::AfterRun);

    // An empty failure is still a failure.
    let mute = event_from_pb(pb::BuildEvent {
        at_unix_ms: Some(1),
        kind: Some(Kind::from(msg!(pb::TargetEnd {
            addr: addr("//a:t").expect("an address"),
            outcome: MessageField::some(msg!(pb::target_end::Outcome {
                kind: Some(pb::target_end::outcome::Kind::from(pb::Failure::default())),
            })),
        }))),
        ..Default::default()
    });
    let mute = serde_json::to_value(mute.expect("told")).expect("a value");
    assert_eq!(mute.pointer("/kind/error"), Some(&json!("failed")));
}

#[test]
fn file_that_failed_arrives_as_it_does_today() {
    let failure = FailureRecord {
        file: Some("d/BUILD".to_owned()),
        entry: "//d:x".to_owned(),
        path: vec![a(), "//d:x".to_owned()],
        ..FailureRecord::new(Diagnostic::new(Stage::Eval, "undefined name"))
    };
    same(Event::FileFailed {
        file: "d/BUILD".to_owned(),
        entry: typed_addr("//d:x"),
        error: "undefined name".to_owned(),
        path: failure.path.clone(),
        failure: Some(Box::new(failure)),
    });
}
