//! The build-progress events that the engine emits.
//!
//! Events serialize with serde, so that a client in another process could read
//! them. Most carry the target address as a `String` (`//pkg:name`). A failure's
//! end (`ResultEnd`'s `addr`, `FileFailed`'s `entry`) carries the typed `Addr`,
//! which serializes as that same canonical string. The engine stamps every event
//! with a wall-clock timestamp when it emits it (`at_unix_ms`), so elapsed times
//! stay correct even when the reader is at the other end of a channel.

use crate::engine::request_state::{RequestState, RequestStateData};
use std::future::Future;
use std::sync::Arc;

// The event types live in `hcore::events`, so that the TUI and telemetry can use
// them without a dependency on the engine. `emit_scope` is here because it needs
// `RequestState`.
pub use hcore::events::{
    BuildEvent, BuildEventKind, EventReceiver, EventSender, FetchScope, now_unix_ms,
};

/// What a failing scope knows about its failure, beyond the flattened message.
///
/// The emit site extracts it once, by downcasting. Without it, a consumer would
/// have to search the message, for example for `dependency failed (root: …)` to
/// tell a root failure from its dependents. Such a search breaks when the
/// wording changes.
#[derive(Debug, Default, Clone)]
pub struct ErrorDetail {
    /// The cause chain on one line, without the engine's stage frames and the
    /// empty frames.
    pub message: String,
    /// The root, when this target failed only because a dependency did.
    /// [`from_error`](Self::from_error) leaves it `None`, because the chain does
    /// not decide it. The result scope fills it from the failure classifier,
    /// which also decides what the run records as a root.
    pub upstream_of: Option<String>,
    /// The subprocess's exit status. When the driver reported a structured
    /// status, in process or from a loaded plugin, `Exit`'s `Display` writes it,
    /// so both read alike. Otherwise it is the driver's own text.
    pub exit_status: Option<String>,
    /// The code the subprocess exited with: `None` for a signal, or when the
    /// driver reported no structured status.
    pub exit_code: Option<i32>,
    /// The run outlasted the target's `timeout` (a
    /// [`TimedOutError`](crate::engine::run_timeout::TimedOutError) on the
    /// chain).
    pub timed_out: Option<hcore::events::TimedOutData>,
    /// A [`CancelledError`](hplugin::error::CancelledError) is on the chain.
    /// This alone does not say whether the run was stopped: a driver may report
    /// a stop as a bare `cancelled` of its own, which only the request's token
    /// tells apart ([`RequestState::end_is_cancelled`]).
    ///
    /// [`RequestState::end_is_cancelled`]: crate::engine::request_state::RequestState::end_is_cancelled
    pub cancelled: bool,
    /// A [`FailureSlot`](crate::engine::failure_slot::FailureSlot) is on the
    /// chain: `execute` already decided that this run *failed*, and kept it. A
    /// cancel after that decision, such as fail-fast on another root, does not
    /// turn the failure into a stop.
    pub kept: bool,
    /// What the run left in its failure slot: the log's path, what became of
    /// the sandbox, `out/` and the write-back. It becomes `ResultEnd`'s
    /// `left_behind`, which also says whether the log can be read. It is copied
    /// from the slot on the chain, without IO.
    pub left_behind: Option<hcore::events::LeftBehindData>,
    /// The run's output streamed to a terminal, as the slot or the recorded
    /// failure on the chain says. `ResultEnd` carries no log tail, so a reader
    /// of the end learns this from `streamed` in its `failure` record.
    pub streamed: bool,
}

impl ErrorDetail {
    /// Pull the structured detail out of an error chain.
    ///
    /// Some failures have none of the optional fields: a target can fail before
    /// it starts a process, and an internal engine error comes from neither a
    /// dependency nor a subprocess.
    pub fn from_error(e: &anyhow::Error) -> Self {
        use hplugin::error::TargetFailure;
        let slot =
            hcore::hmemoizer::downcast_chain_ref::<crate::engine::failure_slot::FailureSlot>(e);
        let mut d = Self {
            // The cause as the user reads it: the diagnostic when the chain
            // has one, else the chain's frames. The engine's stage frames
            // (`execute //p:t`) and the frames with an empty `Display` (a
            // failure's artifacts) are left out. `chain_message` is for
            // `debug!`.
            message: hplugin::diagnostic::cause_frames(e).join(": "),
            cancelled: hplugin::error::is_cancelled(e),
            kept: slot.is_some(),
            streamed: crate::engine::failure_slot::RunStreamed::on(e),
            left_behind: slot.map(|s| hcore::events::LeftBehindData {
                // With this id, a reader of an end with no record reads the
                // log of this run, never the log of a newer one.
                log_fill_id: s.fill_id.clone(),
                ..hplugin::error::left_behind(
                    s.log.as_ref(),
                    s.sandbox.as_ref(),
                    s.out.as_deref(),
                    s.fixes.as_ref(),
                    None,
                )
            }),
            ..Self::default()
        };
        // A recorded failure of another request says whether its run streamed.
        // The log itself is never read here: `ResultEnd` carries only the
        // record's reference to it.
        let surfaced = hcore::hmemoizer::downcast_chain_ref::<TargetFailure>(e);
        if let Some(t) = surfaced {
            d.streamed |= t.streamed;
        }
        // `exit_of` looks through the memoizer's shared wrappers. A run's own
        // failure reaches `ResultEnd` from the `execute` memoizer, so its
        // `ProcessFailed` and its slot are behind a `SharedAnyhow`, where a
        // plain walk of the chain stops.
        // The failure of a loaded plugin's driver arrives as
        // `RemoteProcessFailed`, whose status is structured. `Exit`'s `Display`
        // writes a structured status on both paths: std would add a signal's
        // name and `(core dumped)`, which the plugin protocol does not carry.
        // Only a driver that reports no structured status keeps its own text.
        let (exit, local) = crate::engine::failure_record::exit_of(e);
        d.exit_status = match exit {
            Some(x) => Some(x.to_string()),
            None => local.map(|p| p.status.clone()),
        };
        d.exit_code = match exit {
            Some(hcore::process::Exit::Code(c)) => Some(c),
            _ => None,
        };
        // `timed_out` looks through the memoizer's shared wrappers too.
        if let Some(t) = crate::engine::run_timeout::timed_out(e) {
            d.timed_out = Some(hcore::events::TimedOutData {
                timeout_ms: t.timeout.as_millis(),
                abandoned: t.abandoned_after.is_some(),
            });
        }
        // A recorded failure holds no chain, so its record gives what the chain
        // did not.
        if let Some(record) = surfaced.map(|t| &t.record) {
            if d.exit_status.is_none()
                && let Some(x) = &record.exit
            {
                d.exit_status = Some(x.status.clone());
                d.exit_code = x.code;
            }
            if d.timed_out.is_none() {
                d.timed_out.clone_from(&record.timed_out);
            }
        }
        d
    }

    /// [`from_error`](Self::from_error) for an event. The message and the exit
    /// status, which can be a driver's own words, are scrubbed of every secret
    /// heph knows and cut to the message cap
    /// ([`RequestStateData::scrub_event_text`]). An event reaches
    /// `events.ndjson`, the session store and hook plugins, so every detail
    /// that an event carries must be built here.
    pub(crate) fn for_event(e: &anyhow::Error, data: &RequestStateData) -> Self {
        let mut d = Self::from_error(e);
        d.message = data.scrub_event_text(&d.message);
        d.exit_status = d.exit_status.map(|s| data.scrub_event_text(&s));
        d
    }

    /// Only the flattened message, for the scopes whose end events carry nothing
    /// more (`ExecuteEnd`, the cache spans). The structured detail is on
    /// `ResultEnd`, from which a consumer reports a target's outcome. The inner
    /// spans would only duplicate it.
    pub fn into_message(self) -> String {
        self.message
    }
}

/// How the body of a scope went, by the time the scope's end is built.
#[derive(Debug, Default)]
pub enum ScopeEnd {
    /// The body never returned: the caller that awaited the scope dropped it,
    /// because the caller went on without it or was itself dropped. The body
    /// neither succeeded nor failed.
    #[default]
    Dropped,
    Ok,
    /// Boxed: every scope's future holds one of these.
    Failed(Box<ErrorDetail>),
}

/// The error of a step that was stopped before it was done. It does not say how
/// the target went. The target's `ResultEnd` does.
pub(crate) const STOPPED: &str = "stopped before its end";

/// Emits the scope's end event once, when it drops, if `make_end` builds one. So
/// the event is also sent on an early return (`?`) and when the scope's future is
/// dropped before it is done. The guard is held in that future, so the closure
/// needs no box.
///
/// It holds the shared [`RequestStateData`], not only the event channel, so that
/// the end event also reaches the registered hooks. A hook that counts pairs of
/// start and end events, such as the GitHub Actions status plugin, would
/// otherwise count none.
struct EndGuard<K: Into<Option<BuildEventKind>>, M: FnOnce(ScopeEnd) -> K> {
    data: Option<Arc<RequestStateData>>,
    make_end: Option<M>,
    end: ScopeEnd,
    /// The start's fetch scope, so the end carries it too.
    fetch: Option<FetchScope>,
}

impl<K: Into<Option<BuildEventKind>>, M: FnOnce(ScopeEnd) -> K> Drop for EndGuard<K, M> {
    fn drop(&mut self) {
        if let (Some(data), Some(make_end)) = (self.data.take(), self.make_end.take())
            && let Some(kind) = make_end(std::mem::take(&mut self.end)).into()
        {
            data.dispatch(BuildEvent {
                at_unix_ms: now_unix_ms(),
                kind,
                fetch: self.fetch.take(),
            });
        }
    }
}

/// Emit `start`, run `fut`, then emit `make_end(error)` when `fut` completes,
/// fails or is cancelled.
///
/// A drop guard, armed before the await, emits the end event, so it is sent even
/// if `fut` is cancelled during the await. Both events carry `at_unix_ms`.
///
/// A scope that is dropped ends here with [`STOPPED`] as its error, so that no
/// reader takes a step that was stopped early for one that is done. A scope whose
/// end says how a target went must use [`emit_scope_with`] instead.
pub async fn emit_scope<T>(
    rs: &RequestState,
    start: BuildEventKind,
    make_end: impl FnOnce(Option<ErrorDetail>) -> BuildEventKind + Send + 'static,
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    emit_scope_with(
        rs,
        start,
        |end| {
            make_end(match end {
                ScopeEnd::Failed(e) => Some(*e),
                ScopeEnd::Dropped => Some(ErrorDetail {
                    message: STOPPED.to_owned(),
                    ..ErrorDetail::default()
                }),
                ScopeEnd::Ok => None,
            })
        },
        |e| (e, None::<std::future::Ready<()>>),
        fut,
    )
    .await
}

/// [`emit_scope`], but it hands a failure to `on_error` before the end event is
/// built.
///
/// `on_error` returns the error that the scope returns. The result scope
/// classifies the error there, so its end knows whether it won the culprit's
/// claim. `on_error` may also return a future, for an end that carries something
/// only an await can learn. The future stores it where `make_end` reads it.
///
/// The failure's detail is taken first, from the error as the body returned it.
/// So a scope that is cancelled during that await still ends as the failure it
/// was, without what the await would have added.
///
/// [`ScopeEnd`] tells `make_end` whether the scope was dropped or succeeded.
/// `make_end` may build no event, when the end has to be held back
/// ([`RequestState::withhold_end`]). `start` may be none, for the scope that
/// later continues a scope whose end was held back.
pub async fn emit_scope_with<T, F: Future<Output = ()>, K: Into<Option<BuildEventKind>>>(
    rs: &RequestState,
    start: impl Into<Option<BuildEventKind>>,
    make_end: impl FnOnce(ScopeEnd) -> K + Send + 'static,
    on_error: impl FnOnce(anyhow::Error) -> (anyhow::Error, Option<F>),
    fut: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    if let Some(start) = start.into() {
        rs.emit(start);
    }
    let mut guard = EndGuard {
        data: Some(rs.data()),
        make_end: Some(make_end),
        end: ScopeEnd::Dropped,
        fetch: rs.fetch_scope(),
    };
    // The guard emits the end event when it drops: at return, or when this
    // future is cancelled during the await.
    match fut.await {
        Ok(v) => {
            guard.end = ScopeEnd::Ok;
            Ok(v)
        }
        Err(e) => {
            guard.end = ScopeEnd::Failed(Box::new(ErrorDetail::for_event(&e, &rs.data)));
            let (e, more) = on_error(e);
            if let Some(more) = more {
                more.await;
            }
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::hook::Hook;
    use crate::engine::{Config, Engine};

    /// Each `ResultStart`/`ResultEnd` a hook saw, as `(start?, error)`.
    #[derive(Default)]
    struct Rec {
        seen: parking_lot::Mutex<Vec<(bool, Option<String>)>>,
    }

    impl Hook for Rec {
        fn name(&self) -> String {
            "rec".into()
        }
        fn on_event(&self, ev: &BuildEvent) {
            match &ev.kind {
                BuildEventKind::ResultStart { .. } => self.seen.lock().push((true, None)),
                BuildEventKind::ResultEnd { error, .. } => {
                    self.seen.lock().push((false, error.clone()));
                }
                _ => {}
            }
        }
        fn on_close(&self) {}
    }

    fn end(error: Option<ErrorDetail>) -> BuildEventKind {
        BuildEventKind::ResultEnd {
            failure: None,
            duplicate: false,
            left_behind: None,
            cancelled: false,
            addr: hmodel::htaddr::parse_addr("//a:b").expect("addr"),
            error: error.map(ErrorDetail::into_message),
            upstream_of: None,
            upstream_file: None,
            path: Vec::new(),
            exit_status: None,
            exit_code: None,
            log_tail: None,
            timed_out: None,
        }
    }

    /// A scope dropped while `on_error`'s future is pending still pairs its
    /// start with one end, and that end is the failure the body returned. The
    /// detail is taken before the await, so the cancel loses only what the
    /// await would have added.
    #[tokio::test]
    async fn emit_scope_with_cancelled_during_on_error_still_ends() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let _rt = crate::engine::test_rt_enter();
        let mut e = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        let rec = Arc::new(Rec::default());
        e.register_hook(Arc::clone(&rec) as Arc<dyn Hook>)?;
        let engine = Arc::new(e);
        let state = engine.new_state_with_events(false, None);

        let awaiting = tokio::sync::Notify::new();
        let scope = emit_scope_with(
            &state,
            BuildEventKind::ResultStart {
                addr: "//a:b".into(),
            },
            |how| {
                end(match how {
                    ScopeEnd::Failed(e) => Some(*e),
                    ScopeEnd::Ok | ScopeEnd::Dropped => None,
                })
            },
            |e| {
                let more = async {
                    awaiting.notify_one();
                    std::future::pending::<()>().await;
                };
                (e, Some(more))
            },
            async { Err::<(), _>(anyhow::anyhow!("boom")) },
        );
        let cancelled = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            tokio::select! {
                _ = scope => false,
                () = awaiting.notified() => true,
            }
        })
        .await?;
        assert!(cancelled, "the scope ended before on_error's await");
        // `scope` was dropped when the select returned: the cancel.

        assert_eq!(
            rec.seen.lock().clone(),
            [(true, None), (false, Some("boom".to_string()))],
            "one Start, one End carrying the body's failure"
        );
        Ok(())
    }

    /// A step that is dropped before its end has not succeeded. Without this, a
    /// hook that counts the successful runs would count it.
    #[tokio::test]
    async fn emit_scope_that_is_dropped_ends_as_stopped() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let _rt = crate::engine::test_rt_enter();
        let mut e = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })?;
        let rec = Arc::new(Rec::default());
        e.register_hook(Arc::clone(&rec) as Arc<dyn Hook>)?;
        let state = Arc::new(e).new_state_with_events(false, None);
        let start = || BuildEventKind::ResultStart {
            addr: "//a:b".into(),
        };

        let forever = std::future::pending::<anyhow::Result<()>>();
        let scope = emit_scope(&state, start(), end, forever);
        assert!(futures::FutureExt::now_or_never(scope).is_none());
        emit_scope(&state, start(), end, async { Ok(()) }).await?;

        assert_eq!(
            rec.seen.lock().clone(),
            [
                (true, None),
                (false, Some(STOPPED.to_owned())),
                (true, None),
                (false, None),
            ],
        );
        Ok(())
    }

    /// The event's message is the cause as the user reads it. It has none of the
    /// engine's stage frames (`execute //p:t`, `run`) and no empty frame, which
    /// would read as `: :`. The context that a driver added stays.
    #[test]
    fn error_detail_message_leaves_out_stage_frames() {
        use hplugin::diagnostic::{Boundary, with_stage};
        let a = hmodel::htaddr::parse_addr("//p:t").expect("addr");
        let e = anyhow::anyhow!("exit status: 1").context("driver run");
        let e = with_stage(with_stage(e, Boundary::Run, &a), Boundary::Execute, &a);
        assert_eq!(
            ErrorDetail::from_error(&e).message,
            "driver run: exit status: 1"
        );
        assert!(
            hcore::hmemoizer::chain_message(&e).contains("execute //p:t"),
            "the debug chain keeps them"
        );
    }
}
