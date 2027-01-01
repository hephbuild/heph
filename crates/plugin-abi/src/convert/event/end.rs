//! How a target ended, and what failed: `TargetEnd`, `FileFailed`, `Failure`.
//!
//! heph's end has an `error` and flags beside it, which readers check in one
//! order. The schema has one `outcome` instead. No fact is read from the text of
//! `error`. That text is sent only for a target that failed or was stopped.
//!
//! The schema has no place for some fields of a [`FailureRecord`]. They are not
//! sent, and a reader gets their empty values. [`failure_to_pb`] lists them.

use super::{Event, addr, fields, msg, read_addr, text, texts, typed, word};
use crate::convert::diag::errors::{exit_from_pb, exit_to_pb};
use crate::convert::diag::{diagnostic_from_pb, diagnostic_to_pb};
use crate::convert::unless_empty;
use crate::protocol::pb;
use buffa::MessageField;
use hcore::events::{ExitData, FailedIn, FailureRecord, LeftBehindData, LogRef, TimedOutData};
use hcore::process::Exit;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{Diagnostic, Stage};
use pb::target_end::{self as m, outcome::Kind as Outcome};

/// The texts for an end whose own text the schema doesn't carry.
const FAILED: &str = "failed";
const FAILED_AGAIN: &str = "failed, as was already said";
const CANCELLED: &str = "cancelled";
const NOT_BUILT: &str = "not built";
const NO_WORD: &str = "ended in a way that this plugin has no word for";

/// `kind` is a `ResultEnd`: anything else is `None`.
pub(super) fn target_end_to_pb(kind: &Event) -> Option<pb::TargetEnd> {
    let Event::ResultEnd {
        addr: a,
        error,
        upstream_of,
        upstream_file,
        path,
        exit_status,
        exit_code,
        // Only an older heph sends it.
        log_tail: _,
        timed_out,
        cancelled,
        duplicate,
        left_behind,
        failure,
    } = kind
    else {
        return None;
    };
    let outcome = match error {
        None => Some(Outcome::from(msg!(m::Succeeded {}))),
        Some(_) if *cancelled && *duplicate => Some(Outcome::from(msg!(m::NotBuilt {}))),
        // A culprit that can't be named is left out, and so is `upstream_file`. The target was
        // stopped in any case.
        Some(error) if *cancelled => Some(Outcome::from(msg!(m::Cancelled {
            culprit: upstream_of
                .as_deref()
                .and_then(addr)
                .unwrap_or_else(MessageField::none),
            message: unless_empty(error),
        }))),
        Some(_) if upstream_of.is_some() || upstream_file.is_some() => {
            skipped_to_pb(upstream_of.as_deref(), upstream_file.as_deref())
        }
        Some(_) if *duplicate => Some(Outcome::from(msg!(m::FailedAgain {}))),
        Some(error) => Some(Outcome::from(failure_to_pb(Told {
            error,
            path,
            exit_text: exit_status.as_deref(),
            exit_code: *exit_code,
            timed_out: timed_out.as_ref(),
            left_behind: left_behind.as_deref(),
            record: failure.as_deref(),
        }))),
    };
    Some(msg!(pb::TargetEnd {
        addr: MessageField::some(super::sent_addr(a)?),
        outcome: outcome
            .map(|kind| msg!(m::Outcome { kind: Some(kind) }))
            .into(),
    }))
}

/// `None` when there is a culprit that can't be named. A message without it would
/// say that this target is one of `file`.
fn skipped_to_pb(culprit: Option<&str>, file: Option<&str>) -> Option<Outcome> {
    Some(Outcome::from(msg!(m::Skipped {
        culprit: match culprit {
            Some(culprit) => addr(culprit)?,
            None => MessageField::none(),
        },
        file: file.map(str::to_owned),
    })))
}

/// An end without an `outcome` that this build knows becomes an error that is
/// not counted. It must not look like a success, and nothing here can say that
/// it is a new failure.
pub(super) fn target_end_from_pb(e: pb::TargetEnd) -> Option<Event> {
    let fields!(pb::TargetEnd { addr, outcome }) = e;
    let end = End::new(typed(addr)?);
    let kind = outcome.into_option().and_then(|outcome| {
        let fields!(m::Outcome { kind }) = outcome;
        kind
    });
    let Some(kind) = kind else {
        return Some(end.again(NO_WORD));
    };
    Some(match kind {
        Outcome::Succeeded(_) => end.event(),
        Outcome::Failed(failure) => {
            let failure = failure_from_pb(*failure, &end.addr);
            let fill_id = failure.log.as_ref().and_then(|log| log.fill_id.clone());
            End {
                error: Some(failure.diagnostic.message.clone()),
                path: failure.path.clone(),
                exit_status: failure.exit.as_ref().and_then(|e| unless_empty(&e.status)),
                exit_code: failure.exit.as_ref().and_then(|e| e.code),
                timed_out: failure.timed_out.clone(),
                // Here `left_behind` also names the run. In a record, `log` does.
                left_behind: failure.left_behind.clone().map(|left| {
                    Box::new(LeftBehindData {
                        log_fill_id: fill_id,
                        ..left
                    })
                }),
                failure: Some(Box::new(FailureRecord {
                    addr: Some(end.addr.format()),
                    ..failure
                })),
                ..end
            }
            .event()
        }
        Outcome::Skipped(skipped) => {
            let fields!(m::Skipped { culprit, file }) = *skipped;
            // With no `culprit` after the next line, this means a culprit that can't be read.
            let unread = culprit.is_set();
            let culprit = text(culprit);
            let error = match (&culprit, &file) {
                (None, _) if unread => return Some(end.again(NO_WORD)),
                (Some(culprit), None) => format!("dependency failed (root: {culprit})"),
                (_, Some(file)) => format!("dependency failed (root: {file})"),
                (None, None) => return Some(end.again(NO_WORD)),
            };
            End {
                error: Some(error),
                // heph marks a target of the file itself with this flag. A target
                // that only needs something in the file does not have it.
                duplicate: culprit.is_none(),
                upstream_of: culprit,
                upstream_file: file,
                ..end
            }
            .event()
        }
        Outcome::FailedAgain(_) => end.again(FAILED_AGAIN),
        Outcome::Cancelled(cancelled) => {
            let fields!(m::Cancelled { culprit, message }) = *cancelled;
            End {
                error: Some(message.unwrap_or_else(|| CANCELLED.to_owned())),
                cancelled: true,
                upstream_of: text(culprit),
                ..end
            }
            .event()
        }
        Outcome::NotBuilt(_) => End {
            cancelled: true,
            ..end
        }
        .again(NOT_BUILT),
    })
}

/// `kind` is a `FileFailed`: anything else is `None`.
pub(super) fn file_failed_to_pb(kind: &Event) -> Option<pb::FileFailed> {
    let Event::FileFailed {
        file,
        entry,
        error,
        path,
        failure,
    } = kind
    else {
        return None;
    };
    Some(msg!(pb::FileFailed {
        file: Some(file.clone()),
        entry: MessageField::some(super::sent_addr(entry)?),
        failure: MessageField::some(failure_to_pb(Told {
            error,
            path,
            exit_text: None,
            exit_code: None,
            timed_out: None,
            left_behind: None,
            record: failure.as_deref(),
        })),
    }))
}

pub(super) fn file_failed_from_pb(e: pb::FileFailed) -> Option<Event> {
    let fields!(pb::FileFailed {
        file,
        entry,
        failure
    }) = e;
    let (file, entry) = (file?, typed(entry)?);
    let mut failure = failure_from_pb(failure.into_option().unwrap_or_default(), &entry);
    // The culprit is the file. The entry is only the target through which it was read.
    failure.diagnostic.addr = None;
    failure.file = Some(file.clone());
    Some(Event::FileFailed {
        error: failure.diagnostic.message.clone(),
        path: failure.path.clone(),
        failure: Some(Box::new(failure)),
        file,
        entry,
    })
}

/// Builds a `ResultEnd`. It starts as a success.
struct End {
    addr: Addr,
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
    fn new(addr: Addr) -> Self {
        Self {
            addr,
            error: None,
            upstream_of: None,
            upstream_file: None,
            path: Vec::new(),
            exit_status: None,
            exit_code: None,
            timed_out: None,
            cancelled: false,
            duplicate: false,
            left_behind: None,
            failure: None,
        }
    }

    /// The target was not built, but it does not count as another failure.
    fn again(self, why: &str) -> Event {
        Self {
            error: Some(why.to_owned()),
            duplicate: true,
            ..self
        }
        .event()
    }

    fn event(self) -> Event {
        let Self {
            addr,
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
        } = self;
        Event::ResultEnd {
            addr,
            error,
            upstream_of,
            upstream_file,
            path,
            exit_status,
            exit_code,
            log_tail: None,
            timed_out,
            cancelled,
            duplicate,
            left_behind,
            failure,
        }
    }
}

/// What heph's event holds about a failure: the record, and the event's own
/// fields beside it. An event can lack the record. A fact in the record wins
/// over the field beside it.
struct Told<'a> {
    error: &'a str,
    path: &'a [String],
    exit_text: Option<&'a str>,
    exit_code: Option<i32>,
    timed_out: Option<&'a TimedOutData>,
    left_behind: Option<&'a LeftBehindData>,
    record: Option<&'a FailureRecord>,
}

fn failure_to_pb(t: Told<'_>) -> pb::Failure {
    let Told {
        error,
        path,
        exit_text,
        exit_code,
        timed_out,
        left_behind,
        record,
    } = t;
    let beside = Files::of(left_behind, None);
    let exit = exit_code.map(|code| exit_to_pb(Exit::Code(code)));
    let Some(record) = record else {
        // Nobody knows the stage without the record, so none is sent.
        let mut diagnostic = diagnostic_to_pb(&Diagnostic::new(Stage::Run, error));
        diagnostic.stage = None;
        return msg!(pb::Failure {
            diagnostic: MessageField::some(diagnostic),
            causes: Vec::new(),
            more_causes: None,
            path: path_to_pb(path),
            phase: None,
            exit: exit.into(),
            exit_text: exit_text.map(str::to_owned),
            timed_out: timed_out.map(timed_out_to_pb).into(),
            outputs_dir: beside.outputs,
            log: beside.log.into(),
        });
    };
    let FailureRecord {
        // The event itself has these three.
        addr: _,
        file: _,
        entry: _,
        diagnostic,
        location_is_culprit_file: _,
        causes,
        more_causes,
        path: own_path,
        failed_in,
        exit: own_exit,
        timed_out: own_timed_out,
        message_is_end: _,
        message_without_end: _,
        frozen_diff: _,
        // A cancelled target has its own outcome, which is not a failure.
        cancelled: _,
        surface_top: _,
        left_behind: own_left_behind,
        log,
        streamed: _,
        // heph learns it later, and never sends it with an event.
        took_down: _,
        boundary: _,
        missing_dep: _,
        family_unbound: _,
        credential_walk: _,
        client_unreachable: _,
        network: _,
        plugin_feature_absent: _,
        credential_refresh: _,
    } = record;
    let own = Files::of(own_left_behind.as_ref(), log.as_ref());
    let (own_exit, own_exit_text) = match own_exit {
        Some(exit) => exit_parts(exit),
        None => (None, None),
    };
    msg!(pb::Failure {
        diagnostic: MessageField::some(diagnostic_to_pb(diagnostic)),
        causes: causes.clone(),
        more_causes: (*more_causes > 0).then_some(*more_causes),
        path: path_to_pb(if own_path.is_empty() { path } else { own_path }),
        phase: Some(phase_to_pb(*failed_in).into()),
        exit: own_exit.or(exit).into(),
        exit_text: own_exit_text.or_else(|| exit_text.map(str::to_owned)),
        timed_out: own_timed_out
            .as_ref()
            .or(timed_out)
            .map(timed_out_to_pb)
            .into(),
        outputs_dir: own.outputs.or(beside.outputs),
        log: own.log.or(beside.log).into(),
    })
}

/// `culprit` is the target that failed.
pub(super) fn failure_from_pb(f: pb::Failure, culprit: &Addr) -> FailureRecord {
    let fields!(pb::Failure {
        diagnostic,
        causes,
        more_causes,
        path,
        phase,
        exit,
        exit_text,
        timed_out,
        outputs_dir,
        log
    }) = f;
    let log = log.into_option().and_then(|log| {
        let fields!(pb::FailureLog { path, fill_id }) = log;
        // An id without a path is useless: there is no file to read.
        path.is_some().then(|| LogRef {
            path,
            fill_id,
            ..LogRef::default()
        })
    });
    let mut diagnostic = diagnostic
        .into_option()
        .and_then(diagnostic_from_pb)
        .unwrap_or_else(|| Diagnostic::new(Stage::Run, FAILED));
    diagnostic.addr = Some(culprit.format());
    let exit = exit.into_option().and_then(exit_from_pb);
    let exit = (exit.is_some() || exit_text.is_some()).then(|| ExitData {
        code: match exit {
            Some(Exit::Code(code)) => Some(code),
            Some(Exit::Signal(_)) | None => None,
        },
        signal: match exit {
            Some(Exit::Signal(signal)) => Some(signal),
            Some(Exit::Code(_)) | None => None,
        },
        status: exit_text.unwrap_or_default(),
    });
    let left_behind = (log.is_some() || outputs_dir.is_some()).then(|| LeftBehindData {
        log_path: log.as_ref().and_then(|log| log.path.clone()),
        outputs: outputs_dir,
        ..LeftBehindData::default()
    });
    FailureRecord {
        entry: culprit.format(),
        causes,
        more_causes: more_causes.unwrap_or_default(),
        path: whole(path),
        failed_in: phase_from_pb(word(phase)),
        exit,
        timed_out: timed_out.into_option().and_then(timed_out_from_pb),
        left_behind,
        log,
        ..FailureRecord::new(diagnostic)
    }
}

/// The files of a failed run that a hook is told of.
#[derive(Default)]
struct Files {
    log: Option<pb::FailureLog>,
    outputs: Option<String>,
}

impl Files {
    fn of(left_behind: Option<&LeftBehindData>, log: Option<&LogRef>) -> Self {
        // An id is sent only together with the path of a log.
        let log_to_pb = |path: &Option<String>, fill_id: &Option<String>| {
            path.is_some().then(|| {
                msg!(pb::FailureLog {
                    path: path.clone(),
                    fill_id: fill_id.clone(),
                })
            })
        };
        let (kept, outputs) = match left_behind {
            Some(LeftBehindData {
                log_path,
                sandbox: _,
                outputs,
                outputs_not_kept: _,
                fixes: _,
                log_readable: _,
                kept: _,
                kept_more: _,
                log_fill_id,
            }) => (log_to_pb(log_path, log_fill_id), outputs.clone()),
            None => (None, None),
        };
        let log = log.and_then(|log| {
            let LogRef {
                path,
                fill_id,
                lines: _,
                // It can hold a credential's own text, so it never leaves heph.
                memory_tail: _,
            } = log;
            log_to_pb(path, fill_id)
        });
        Self {
            log: log.or(kept),
            outputs,
        }
    }
}

/// The whole path, or none if one address can't be read. A path with a gap would
/// name steps that aren't there.
fn path_to_pb(path: &[String]) -> Vec<pb::Addr> {
    let path: Option<_> = path.iter().map(|a| read_addr(a)).collect();
    path.unwrap_or_default()
}

fn whole(path: Vec<pb::Addr>) -> Vec<String> {
    let sent = path.len();
    let path = texts(path);
    if path.len() < sent { Vec::new() } else { path }
}

fn exit_parts(exit: &ExitData) -> (Option<pb::ExitStatus>, Option<String>) {
    let ExitData {
        code,
        signal,
        status,
    } = exit;
    let exit = signal.map(Exit::Signal).or(code.map(Exit::Code));
    (exit.map(exit_to_pb), unless_empty(status))
}

fn timed_out_to_pb(t: &TimedOutData) -> pb::TimedOut {
    let TimedOutData {
        timeout_ms,
        abandoned,
    } = t;
    msg!(pb::TimedOut {
        timeout_ms: Some(*timeout_ms),
        abandoned: abandoned.then_some(true),
    })
}

fn timed_out_from_pb(t: pb::TimedOut) -> Option<TimedOutData> {
    let fields!(pb::TimedOut {
        timeout_ms,
        abandoned
    }) = t;
    Some(TimedOutData {
        timeout_ms: timeout_ms?,
        abandoned: abandoned.unwrap_or_default(),
    })
}

fn phase_to_pb(failed_in: FailedIn) -> pb::FailurePhase {
    match failed_in {
        FailedIn::BeforeRun => pb::FailurePhase::BeforeRun,
        FailedIn::Exec => pb::FailurePhase::Run,
        FailedIn::AfterRun => pb::FailurePhase::AfterRun,
    }
}

/// An unknown phase is read as `AfterRun`, as [`FailedIn`] itself reads one,
/// because nothing hides a failure after the run.
fn phase_from_pb(phase: Option<pb::FailurePhase>) -> FailedIn {
    match phase {
        Some(pb::FailurePhase::BeforeRun) => FailedIn::BeforeRun,
        Some(pb::FailurePhase::Run) => FailedIn::Exec,
        Some(pb::FailurePhase::AfterRun)
        | Some(pb::FailurePhase::FAILURE_PHASE_UNSPECIFIED)
        | None => FailedIn::AfterRun,
    }
}
