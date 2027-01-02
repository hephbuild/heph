//! Every failure becomes a [`FailureRecord`] here. Every renderer, `--json`
//! and the failure slot read the record in place of the error chain.
//!
//! [`compact`] takes the culprit's error once, when the request records it,
//! and keeps only what the caps allow. The order is the contract: every text
//! is **scrubbed first** of the secrets the request handed the culprit, and
//! only then escaped and cut. Cutting first could leave the prefix of a secret
//! before the cut, where no later scrub would recognise it. The secrets are
//! the material of its credentials. A resolved deferred value is not a secret.
//!
//! Nothing here reaches a hash: the record is built from the error after the
//! run, and [`Scrub`] lives on the request, never on a def.

use crate::engine::credential::{ClientUnreachable, NoApplicableSourceError, ProducerRunFailed};
use crate::engine::failure_slot::{FailureSlot, RunStreamed};
use hcore::diagnostic::{FILE_CAP, HINT_CAP, Hint, HintKind, bound_text, one_line};
use hcore::failure::{
    CAUSE_CAP, CAUSES_CAP, ClientUnreachableData, CredentialSourceData, CredentialWalkData,
    ExitData, FailedIn, FailureRecord, LogRef, PluginFeatureAbsentData, RECORD_CAP,
    WALK_SOURCES_CAP,
};
use hcore::hmemoizer::{MultiError, downcast_chain_ref};
use hdriver_support::redact::{Needles, redact_str};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{
    Diagnostic, Stage, StageFrame, diagnostic_causes_bounded, find_diagnostic, member_cause,
};
use hplugin::error::{
    Culprit, Exit, FailureLog, FrozenCheckError, MissingDep, ProcessFailed, RemoteProcessFailed,
    RevisionChangedError, RunExit, TargetFailure, is_after_exit_frame,
};
use hplugin_abi::agree::TargetLacks;
use std::borrow::Cow;
use std::fmt;
use std::sync::{Arc, OnceLock};

/// The secret values a failure's text is scrubbed of before it is recorded:
/// the credential material a run was handed, and nothing else. Only what heph
/// knows for sure is a secret is scrubbed. It lives on the `RequestState`,
/// never on a def, so nothing about it reaches a hash.
///
/// Each is scrubbed in every form an error or an event can have it in
/// ([`encoded_forms`](hplugin_runtime::logs::encoded_forms)).
///
/// Its `Debug` says how many values it holds, never what they are.
#[derive(Clone, Default)]
pub struct Scrub {
    values: Vec<String>,
    /// What the process's own table scrubs ([`Self::extend_live`]): its
    /// values and their forms, so none is encoded once more.
    live: Vec<String>,
    /// The scrubber over all of them, built on first use and dropped by every
    /// change. The request's union is used many times: the text of every
    /// failure event is scrubbed with it
    /// ([`RequestStateData::scrub_event_text`](crate::engine::request_state::RequestStateData::scrub_event_text)).
    needles: OnceLock<Option<Arc<Needles>>>,
}

impl Scrub {
    /// The values in `values`.
    #[cfg(test)]
    pub fn new(values: impl IntoIterator<Item = String>) -> Self {
        Self {
            values: values.into_iter().collect(),
            ..Self::default()
        }
    }

    /// Also scrub `values`.
    pub fn extend(&mut self, values: impl IntoIterator<Item = String>) {
        self.values.extend(values);
        self.needles = OnceLock::new();
    }

    /// Also scrub `added` (those not scrubbed already), and stop scrubbing
    /// `removed`: a refreshed credential's swap
    /// ([`RequestState::rotate_scrub`](crate::engine::request_state::RequestState::rotate_scrub)).
    pub(crate) fn rotate(&mut self, added: &[Arc<str>], removed: &[Arc<str>]) {
        self.values.retain(|v| !removed.iter().any(|r| **r == **v));
        for v in added {
            if !self.values.iter().any(|x| **x == **v) {
                self.values.push(v.to_string());
            }
        }
        self.needles = OnceLock::new();
    }

    /// How many values it scrubs.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Also scrub what `other` scrubs.
    pub fn extend_from(&mut self, other: &Self) {
        self.live.extend(other.live.iter().cloned());
        self.extend(other.values.iter().cloned());
    }

    /// Also scrub what `live`, the process's own table of secrets
    /// ([`live_needles`](hplugin_runtime::logs::live_needles)), scrubs. One
    /// scrubber holds both sets. With two, a value that is the start of a
    /// longer value in the other set would leave the rest of it in the text.
    pub(crate) fn extend_live(&mut self, live: Option<&Needles>) {
        let values = live.into_iter().flat_map(Needles::values);
        let values = values.map(|v| String::from_utf8_lossy(v).into_owned());
        self.live.extend(values);
        self.needles = OnceLock::new();
    }

    /// The values scrubbed, without their encoded forms and without
    /// [`Self::extend_live`]'s: what a run's log is searched for.
    pub(crate) fn values(&self) -> impl Iterator<Item = &str> {
        self.values.iter().map(String::as_str)
    }

    /// Whether there is nothing to scrub.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.live.is_empty()
    }

    /// The scrubber over these values and their encoded forms; `None` when
    /// none is long enough to be scrubbed
    /// ([`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN)).
    fn needles(&self) -> Option<Arc<Needles>> {
        let build = || {
            let forms = |v: &String| hplugin_runtime::logs::encoded_forms(v);
            let encoded: Vec<String> = self.values.iter().flat_map(forms).collect();
            Needles::new(self.values.iter().chain(&self.live).chain(&encoded))
        };
        self.needles.get_or_init(build).clone()
    }

    /// `s` with every value replaced; `s` itself when there is nothing to
    /// scrub.
    pub(crate) fn apply<'s>(&self, s: &'s str) -> Cow<'s, str> {
        scrub_text(self.needles().as_ref(), s)
    }
}

impl fmt::Debug for Scrub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Scrub({} values)", self.values.len())
    }
}

/// `s` with every scrubbed value replaced, through the same scrubber the run
/// log's tee uses (one scrubber, as `hdriver_support::redact` asks). `s`
/// itself, uncopied, when there is nothing to scrub.
fn scrub_text<'s>(needles: Option<&Arc<Needles>>, s: &'s str) -> Cow<'s, str> {
    let Some(needles) = needles else {
        return Cow::Borrowed(s);
    };
    Cow::Owned(redact_str(needles, s))
}

/// `s` scrubbed of the credential material this process holds
/// ([`live_needles`](hplugin_runtime::logs::live_needles)). It is for a caller
/// without a request. With one,
/// [`known_scrub`](crate::engine::request_state::RequestStateData::known_scrub)
/// also has the request's own values.
pub(crate) fn scrub_live(s: &str) -> Cow<'_, str> {
    scrub_text(hplugin_runtime::logs::live_needles().as_ref(), s)
}

/// What a `warn` or louder log line on a target's failure path prints for
/// `e`. Its chain is scrubbed of `scrub` first, then put on one line (control
/// characters escaped) and cut to the record's message cap, as in [`compact`].
/// The caller may log the raw chain at `debug`, and only there: a `warn` line
/// reaches the same terminal the record does.
pub(crate) fn log_line(e: &anyhow::Error, scrub: &Scrub) -> String {
    scrub_line(&format!("{e:#}"), scrub)
}

/// `text` scrubbed of `scrub`, then control-escaped and within the record's
/// message cap: [`log_line`] for a text already formatted, such as an
/// event's `error`.
pub(crate) fn scrub_line(text: &str, scrub: &Scrub) -> String {
    let scrubbed = scrub_text(scrub.needles().as_ref(), text);
    bound_text(&scrubbed, hcore::diagnostic::MESSAGE_CAP, &mut false)
}

/// What the typed errors on `e`'s chain say to do about it. A record lists
/// them after its diagnostic's own hints, in this order:
///
/// 1. a builtin driver's hints about its run;
/// 2. what the engine saw beside the run, such as a credential whose refresh
///    ahead of its expiry failed;
/// 3. the hint of the exec runner that the command ran in, on one line;
/// 4. the command of a sign-in;
/// 5. a fresh invocation ID;
/// 6. how to break a credential loop;
/// 7. for material that lapsed before its run started, the sign-in that renews
///    the source's session, when one does, then the fix that fits the reason;
/// 8. a sign-in that may repair a failed source.
///
/// When `heph auth login` already signed in to a credential and it still
/// fails ([`SignedInAndStillFails`]), no hint offers that credential's
/// sign-in again: the failure's own hint says to look past it instead.
///
/// Every renderer's one source: [`compact`] appends them to a record's
/// hints, and the CLI prints them under an error no record carries.
/// Unscrubbed: a caller that shows them beside scrubbed text scrubs them.
pub fn chain_hints(e: &anyhow::Error) -> Vec<Hint> {
    use crate::engine::credential::{AcquireFailed, AuthRequiredError, SignedInAndStillFails};
    let still_fails = hcore::hmemoizer::find::<SignedInAndStillFails>(e);
    // A sign-in hint for `addr`, unless signing in to it already failed to
    // help.
    let offers = |addr: &Addr| still_fails.is_none_or(|s| s.credential != *addr);
    let mut hints = Vec::new();
    if let Some(h) = downcast_chain_ref::<hplugin::error::RunHints>(e) {
        hints.extend(h.hints.iter().cloned());
    }
    if let Some(h) = downcast_chain_ref::<hplugin::diagnostic::HintFrame>(e) {
        hints.extend(h.0.iter().cloned());
    }
    if let Some(h) = downcast_chain_ref::<hplugin::diagnostic::RunnerHintFrame>(e) {
        hints.push(Hint::new(HintKind::Other, one_line(&h.0)));
    }
    // The command is a hint of its own, never part of the message.
    if let Some(a) = sign_in_frame::<AuthRequiredError>(e, still_fails, |a| &a.addr) {
        hints.push(a.hint());
    }
    if let Some(u) = downcast_chain_ref::<crate::engine::invoke::InvocationInUse>(e) {
        hints.push(u.hint());
    }
    if let Some(l) = downcast_chain_ref::<crate::engine::credential::CredentialLoop>(e) {
        hints.push(l.hint());
    }
    if let Some(l) = hcore::hmemoizer::find::<crate::engine::credential::CredentialLapsed>(e) {
        // `hints` puts the sign-in first when it offers one; a login that
        // already signed in to this credential gets the lapse's own advice
        // alone.
        if offers(&l.credential) {
            hints.extend(l.hints());
        } else {
            hints.push(l.hint());
        }
    }
    if let Some(h) =
        sign_in_frame::<AcquireFailed>(e, still_fails, |f| &f.addr).and_then(AcquireFailed::hint)
    {
        hints.push(h);
    }
    if let Some(s) = still_fails {
        hints.push(s.hint());
    }
    hints
}

/// The `T` on `e`'s chain whose sign-in hint [`chain_hints`] offers: the
/// first one. With `still_fails`, signing in to that credential did not help,
/// so it is the first for another credential (a parent its source needs).
fn sign_in_frame<'e, T: std::error::Error + Send + Sync + 'static>(
    e: &'e anyhow::Error,
    still_fails: Option<&crate::engine::credential::SignedInAndStillFails>,
    addr: impl Fn(&T) -> &Addr,
) -> Option<&'e T> {
    let Some(s) = still_fails else {
        return downcast_chain_ref::<T>(e);
    };
    hcore::hmemoizer::walk(e, &mut |f| match f.downcast_ref::<T>() {
        Some(t) if *addr(t) != s.credential => std::ops::ControlFlow::Break(t),
        _ => std::ops::ControlFlow::Continue(()),
    })
    .break_value()
}

/// `e`, recorded against `culprit` and reached through `entry`, compacted:
/// scrubbed of `scrub`, within every cap, with the typed facts a renderer
/// reads.
///
/// A failure that reached this request as another request's recorded
/// [`TargetFailure`] (surfaced at that request's top) is that failure's own
/// record, marked `surface_top`, scrubbed and bounded again here: the facts
/// it carries are the inner run's, which this chain does not hold.
///
/// What failed after the exit ([`is_after_exit_frame`]) is never in the
/// record's message, with a diagnostic or without. It is only in the typed
/// fields `left_behind.outputs_not_kept` and the write-back's `cause` and
/// `detail`. Every renderer shows those once, in a row or a line of their own.
///
/// `path` is left empty: the request fills it.
pub(crate) fn compact(
    e: &anyhow::Error,
    culprit: &Culprit,
    entry: &Addr,
    scrub: &Scrub,
) -> FailureRecord {
    compact_as(e, Some(culprit), Some(entry), scrub)
}

/// [`compact`], where the culprit and the entry may both be missing. A
/// keep-going walk that skips a package, or a provider's package listing, has
/// a chain that may blame no target and no file.
///
/// With no culprit the record has no `addr` and no `file`. With no entry its
/// `entry` is empty. With no diagnostic and no engine frame its stage is
/// [`Stage::Eval`], a provider reading the workspace.
pub(crate) fn compact_as(
    e: &anyhow::Error,
    culprit: Option<&Culprit>,
    entry: Option<&Addr>,
    scrub: &Scrub,
) -> FailureRecord {
    let needles = scrub.needles();
    let clean = |s: &str| scrub_text(needles.as_ref(), s).into_owned();

    if let Some(tf) = downcast_chain_ref::<TargetFailure>(e) {
        let mut rec = (*tf.record).clone();
        rec.surface_top = true;
        return bound(scrubbed(rec, &clean));
    }

    let mut causes = Vec::new();
    let mut more_causes = 0;
    let mut end_in = EndIn::Absent;
    let found = find_diagnostic(e);
    let raised = found.is_some();
    let (exit, timed_out) = exec_facts(e);
    // A process can end without a diagnostic from its driver. The record then
    // words the end as every renderer's header does (`exit status 3`, `killed
    // by signal 9 (SIGKILL)`, `timed out after 1s (its timeout)`), not as the
    // chain's `process exited with status …`. Only the engine's words are
    // replaced: a timeout, and a local child's status. A cdylib's failure
    // message is the plugin's own text (a Go test's `--- FAIL` lines), and
    // stays.
    let end =
        if !raised && (timed_out.is_some() || downcast_chain_ref::<ProcessFailed>(e).is_some()) {
            let mut ended = FailureRecord::new(Diagnostic::new(Stage::Run, String::new()));
            ended.exit.clone_from(&exit);
            ended.timed_out.clone_from(&timed_out);
            ended.process_end_message()
        } else {
            None
        };
    // The culprit declared a dependency on a target that does not exist.
    let missing_dep = downcast_chain_ref::<MissingDep>(e)
        .filter(|m| culprit.and_then(Culprit::target) == Some(&m.declarer));
    let frame = hplugin::diagnostic::innermost_stage_frame(e);
    let mut diagnostic = match found {
        // Each frame under it is kept as a cause. For a plugin's host callback
        // that failed, those frames are the host's own words.
        Some(d) => {
            let (kept, more) = diagnostic_causes_bounded(e, CAUSES_CAP);
            causes = kept;
            more_causes = count(more);
            d.clone()
        }
        None => {
            // A dependent blamed for an input that does not exist failed while
            // it linked its inputs. The innermost frame is the input's
            // `get_def`, which would read as a parse failure.
            let stage = if missing_dep.is_some() {
                Stage::Link
            } else {
                frame.map(StageFrame::stage).unwrap_or(match culprit {
                    Some(Culprit::File(_)) | None => Stage::Eval,
                    Some(Culprit::Target(_)) => Stage::Run,
                })
            };
            let own = own_message(e, culprit, &mut causes, &mut more_causes, end.as_deref());
            end_in = own.end;
            let mut d = Diagnostic::new(stage, own.message);
            // The declaration the message names, for a renderer to point at.
            d.location = missing_dep
                .and_then(|m| m.at.as_ref())
                .map(hplugin::provider::DeclAt::location);
            d
        }
    };
    if diagnostic.addr.is_none()
        && let Some(Culprit::Target(addr)) = culprit
    {
        diagnostic.addr = Some(addr.format());
    }
    // Scrubbed with the rest of the record below, so a program word in a
    // hint is the scrubbed one.
    diagnostic.hints.extend(chain_hints(e));

    let mut rec = FailureRecord::new(diagnostic);
    rec.addr = culprit.and_then(Culprit::target).map(Addr::format);
    rec.file = culprit.and_then(Culprit::file).map(str::to_owned);
    // Before `scrubbed` and `bound`, which clean and cap the location's
    // file but not the culprit's.
    rec.location_is_culprit_file = matches!(
        (culprit.and_then(Culprit::file), &rec.diagnostic.location),
        (Some(file), Some(loc)) if loc.file == file
    );
    rec.entry = entry.map(Addr::format).unwrap_or_default();
    rec.causes = causes;
    // What the run's refresh-ahead timer did before the run failed.
    if let Some(r) = downcast_chain_ref::<hplugin::diagnostic::RefreshEventsFrame>(e) {
        let skip = r.0.len().saturating_sub(hcore::failure::REFRESH_EVENTS_CAP);
        rec.credential_refresh = r.0.iter().skip(skip).cloned().collect();
    }
    rec.more_causes = more_causes;
    match end_in {
        EndIn::Absent => {}
        EndIn::Alone => rec.message_is_end = true,
        EndIn::Beside(words) => rec.message_without_end = Some(words),
    }
    rec.boundary = frame.map(|f| f.boundary.as_str().to_owned());
    rec.missing_dep = missing_dep.map(|m| hcore::failure::MissingDepData {
        dep: m.dep.format(),
        declarer: m.declarer.format(),
    });
    rec.family_unbound =
        crate::engine::params::refusal::<hplugin::error::FamilyUnbound>(e).map(|f| {
            hcore::failure::FamilyUnboundData {
                missing: f.missing.iter().map(|n| n.as_str().to_owned()).collect(),
                attach: f.attach.clone(),
            }
        });
    if let Some(none) = downcast_chain_ref::<NoApplicableSourceError>(e) {
        // Each skipped source's fix is a hint of its own, in chain order,
        // as well as its step's: a reader of `hints` alone gets them all.
        rec.diagnostic.hints.extend(
            none.walk
                .iter()
                .filter(|s| s.skipped.is_some())
                .map(|s| Hint::new(HintKind::CredentialSource, s.hint.clone())),
        );
        rec.credential_walk = Some(walk_data(none));
    }
    // The message already ends with the presenter's remedy. As a hint too, a
    // box would print it twice.
    rec.client_unreachable =
        downcast_chain_ref::<ClientUnreachable>(e).map(client_unreachable_data);
    rec.plugin_feature_absent =
        downcast_chain_ref::<TargetLacks>(e).map(plugin_feature_absent_data);

    (rec.exit, rec.timed_out) = (exit, timed_out);
    let frozen = downcast_chain_ref::<FrozenCheckError>(e);
    rec.frozen_diff = frozen.map(|f| f.diff.clone());
    rec.cancelled = hplugin::error::is_cancelled(e);
    rec.streamed = RunStreamed::on(e);
    rec.failed_in = if rec.exit.is_some() || rec.timed_out.is_some() {
        FailedIn::Exec
    } else if frozen.is_some()
        || downcast_chain_ref::<RunStreamed>(e).is_some()
        || downcast_chain_ref::<FailureSlot>(e).is_some_and(|s| s.after_run)
        || downcast_chain_ref::<hplugin::error::AfterProcess>(e).is_some()
    {
        FailedIn::AfterRun
    } else {
        FailedIn::BeforeRun
    };

    if let Some(slot) = downcast_chain_ref::<FailureSlot>(e) {
        rec.left_behind = Some(hcore::events::LeftBehindData {
            kept: slot.kept.clone(),
            kept_more: slot.kept_more,
            ..hplugin::error::left_behind(
                slot.log.as_ref(),
                slot.sandbox.as_ref(),
                slot.out.as_deref(),
                slot.fixes.as_ref(),
                None,
            )
        });
        // A record names the first written paths and counts the rest, when
        // the slot's `fixes.txt` lists them all. Without that list every path
        // stays: a restore hint that names fewer would leave files behind.
        if let Some(hcore::events::FixesData::Written {
            paths,
            list: Some(_),
            paths_more,
            ..
        }) = rec.left_behind.as_mut().and_then(|l| l.fixes.as_mut())
            && paths.len() > hcore::events::FIXES_PATHS_CAP
        {
            *paths_more = count(paths.len() - hcore::events::FIXES_PATHS_CAP);
            paths.truncate(hcore::events::FIXES_PATHS_CAP);
        }
        rec.log = slot.log.as_ref().map(|log| LogRef {
            path: log.path().map(|p| p.display().to_string()),
            fill_id: slot.fill_id.clone(),
            lines: slot.log_lines,
            memory_tail: log.memory_tail().map(|t| t.text.clone()),
        });
        // The slot already cut the in-memory tail to the record cap. `bound`
        // sees a tail within the cap, so the cut is recorded here.
        if slot.log.as_ref().is_some_and(FailureLog::memory_cut) {
            rec.diagnostic.truncated = true;
        }
        // A material run's log never reaches the disk, so `heph log` has
        // none to read. The record says so here, for every box that reads it.
        // Otherwise only the target's own scope asks, and a producer that a
        // consumer reached has none: the box printed as it failed would have
        // no `log:` row while the report's box has one.
        if slot.material
            && let Some(left) = rec.left_behind.as_mut()
        {
            left.log_readable = Some(false);
        }
    }
    // What failed after the exit, typed on the chain. A streamed run shows it
    // in lines of its own. Scrubbed and capped below.
    if let Some(why) = hplugin::error::failure_out_not_kept(e) {
        rec.left_behind.get_or_insert_default().outputs_not_kept = why.to_vec();
    }
    // Only under a reason the line explains: a refusal under the moved source
    // or the built file, an error under the failed write. Under `--frozen` (or
    // a signal) nothing was attempted, so the record leaves out a collect's
    // error.
    if let Some(why) = downcast_chain_ref::<hplugin::error::FixesNotWrittenWhy>(e)
        && downcast_chain_ref::<FailureSlot>(e).is_some_and(|s| {
            matches!(
                s.fixes,
                Some(hplugin::error::FailureFixes::NotWritten(
                    hplugin::error::FixesNotWritten::WriteFailed
                        | hplugin::error::FixesNotWritten::MovedSource
                        | hplugin::error::FixesNotWritten::BuiltFile
                ))
            )
        })
        && let Some(hcore::events::FixesData::NotWritten { detail, cause, .. }) =
            rec.left_behind.as_mut().and_then(|l| l.fixes.as_mut())
    {
        *detail = why.detail().to_vec();
        // A newer plugin can send a kind this build does not know. The slot
        // inferred `WriteFailed` only from the presence of the line, so the
        // record says the cause is unknown and gets the generic row.
        if matches!(why, hplugin::error::FixesNotWrittenWhy::Unknown(_))
            && *cause == Some(hcore::events::NotWrittenCause::WriteFailed)
        {
            *cause = Some(hcore::events::NotWrittenCause::Unknown);
        }
    }
    bound(scrubbed(rec, &clean))
}

/// The record's [`CredentialWalkData`] of `none`: its walk as `heph auth
/// explain` reports it, the sources past [`WALK_SOURCES_CAP`] counted.
fn walk_data(none: &NoApplicableSourceError) -> CredentialWalkData {
    let sources = none
        .walk
        .iter()
        .take(WALK_SOURCES_CAP)
        .map(|s| CredentialSourceData {
            index: count(s.index),
            source: s.label.clone(),
            chosen: s.skipped.is_none(),
            skipped: s.skipped.clone(),
            hint: s.hint.clone(),
        })
        .collect();
    CredentialWalkData {
        addr: none.addr.format(),
        sources,
        more: count(none.walk.len().saturating_sub(WALK_SOURCES_CAP)),
    }
}

/// The record's [`ClientUnreachableData`]: the refusal's facts, the
/// endpoint and the runner's reason each within [`CAUSE_CAP`].
fn client_unreachable_data(refused: &ClientUnreachable) -> ClientUnreachableData {
    use hexecrunner::client::ClientEndpoint;
    let (kind, endpoint) = match &refused.endpoint {
        ClientEndpoint::Loopback(at) => (ClientUnreachableData::LOOPBACK, at.to_string()),
        ClientEndpoint::HelperSocket { path, .. } => (
            ClientUnreachableData::HELPER_SOCKET,
            path.display().to_string(),
        ),
        // A kind this heph does not name: the record words the endpoint as
        // the message does.
        other => ("other", other.to_string()),
    };
    let mut cut = false;
    ClientUnreachableData {
        credential: refused.credential.format(),
        component: refused.component.clone(),
        kind: kind.to_owned(),
        endpoint: bound_text(&endpoint, CAUSE_CAP, &mut cut),
        runner: refused.runner.format(),
        reason: bound_text(&refused.reason, CAUSE_CAP, &mut cut),
    }
}

/// The record's [`PluginFeatureAbsentData`], each word within [`CAUSE_CAP`]:
/// a manifest or a plugin wrote them.
fn plugin_feature_absent_data(lacks: &TargetLacks) -> PluginFeatureAbsentData {
    let short = |s: &str| bound_text(s, CAUSE_CAP, &mut false);
    PluginFeatureAbsentData {
        plugin: short(&lacks.plugin),
        version: lacks.version.as_deref().map(short),
        host: lacks.host.as_deref().map(short),
        feature: short(&lacks.feature),
        reason: lacks.reason.code().to_owned(),
        upgrade: lacks.upgrade.map(|side| side.word().to_owned()),
    }
}

/// The exit of `e`'s process, local or remote, and the local failure, whose
/// words are all there is where it knows no exit. What the run itself said
/// ([`RunExit`]) goes before both.
pub(crate) fn exit_of(e: &anyhow::Error) -> (Option<Exit>, Option<&ProcessFailed>) {
    if let Some(RunExit(said)) = downcast_chain_ref(e) {
        return (*said, None);
    }
    let local = downcast_chain_ref::<ProcessFailed>(e);
    let exit = local
        .and_then(|p| p.exit)
        .or_else(|| downcast_chain_ref::<RemoteProcessFailed>(e).map(|r| r.exit));
    (exit, local)
}

/// How `e`'s process ended, when `e` is a process that failed: its exit
/// (local or remote) and its timeout. Both `None` for any other failure.
/// What makes a record [`FailedIn::Exec`].
fn exec_facts(e: &anyhow::Error) -> (Option<ExitData>, Option<hcore::events::TimedOutData>) {
    let (exit, local) = exit_of(e);
    let exit = match (exit, local) {
        (Some(x), _) => Some(ExitData {
            code: match x {
                hcore::process::Exit::Code(c) => Some(c),
                hcore::process::Exit::Signal(_) => None,
            },
            signal: match x {
                hcore::process::Exit::Signal(s) => Some(s),
                hcore::process::Exit::Code(_) => None,
            },
            status: x.to_string(),
        }),
        (None, Some(p)) => Some(ExitData {
            code: None,
            signal: None,
            status: p.status.clone(),
        }),
        (None, None) => None,
    };
    let timed_out = crate::engine::run_timeout::timed_out(e).map(|t| hcore::events::TimedOutData {
        timeout_ms: t.timeout.as_millis(),
        abandoned: t.abandoned_after.is_some(),
    });
    (exit, timed_out)
}

/// Whether `e` is a process that ended, by exit, signal or timeout: what
/// [`exec_facts`] finds, and what makes a record [`FailedIn::Exec`].
pub(crate) fn process_ended(e: &anyhow::Error) -> bool {
    let (exit, timed_out) = exec_facts(e);
    exit.is_some() || timed_out.is_some()
}

/// Whether `e` is a command that ended by itself and failed, or whose program was
/// not found. A timeout is neither.
pub(crate) fn command_failed(e: &anyhow::Error) -> bool {
    let (exit, timed_out) = exec_facts(e);
    let not_found = || downcast_chain_ref::<hplugin::error::RunHints>(e).is_some();
    timed_out.is_none() && (exit.is_some() || not_found())
}

/// What a terminal wrapper is told of `addr`'s run the moment its process
/// failed. The record holds the addr, the exit, the timeout,
/// [`FailedIn::Exec`] and the diagnostic, which [`compact`] made and scrubbed
/// of `scrub`. That is enough for the line a streamed run gets
/// (`tui::failure_report::streamed_exec_line`). The line shows a driver's own
/// diagnostic and hints, because no box will.
///
/// Its message, like every record's, leaves out what failed after the exit
/// ([`is_after_exit_frame`]): separate lines tell that, once. `None` when the
/// run failed some other way, or was stopped: a stop is no failure.
pub(crate) fn exec_failure(addr: &Addr, e: &anyhow::Error, scrub: &Scrub) -> Option<FailureRecord> {
    if hplugin::error::is_cancelled(e) {
        return None;
    }
    let (exit, timed_out) = exec_facts(e);
    if exit.is_none() && timed_out.is_none() {
        return None;
    }
    let full = compact(e, &Culprit::Target(addr.clone()), addr, scrub);
    let mut rec = FailureRecord::new(full.diagnostic);
    rec.exit = full.exit;
    rec.timed_out = full.timed_out;
    rec.message_is_end = full.message_is_end;
    rec.message_without_end = full.message_without_end;
    rec.failed_in = FailedIn::Exec;
    rec.entry = full.entry;
    rec.addr = full.addr;
    Some(rec)
}

/// `e`'s cause as one message: each frame
/// [`cause_frames`](hplugin::diagnostic::cause_frames) reads, whole, joined
/// by `: `. No frame is cut against the next one's text: a frame that embeds
/// its source's text says it again, beside the source's own frame.
///
/// An aggregate is worded `{n} errors`, and its members are pushed onto
/// `causes` (each one's [`member_cause`]) in input order. Only the first
/// [`CAUSES_CAP`] are formatted, and the rest are counted into `more`, so an
/// aggregate of thousands does not cost thousands of formats.
///
/// With `end`, the process-exit frame itself (a local [`ProcessFailed`] or
/// the engine's timeout) is worded as `end`, once. Every other frame is kept
/// beside it: what a driver or a wrapper said about the failure, such as a
/// refused write-back or a remedy a driver adds to the exit.
///
/// A frame that names `culprit` as its own subject, typed ([`RevisionChangedError`]),
/// is worded without it: the record names the culprit already.
///
/// These frames are left out:
///
/// - One that names what failed after the exit ([`is_after_exit_frame`]): the
///   record carries it typed.
/// - A not-found that a [`MissingDep`] on `e` already says
///   ([`MissingDep::says`]).
/// - Every frame above the run of a culprit that is a credential producer
///   ([`ProducerRunFailed`] naming `culprit`). They tell how its consumer
///   reached it (`credential K via target(<culprit>)`), which the record's
///   path says.
fn own_message(
    e: &anyhow::Error,
    culprit: Option<&Culprit>,
    causes: &mut Vec<String>,
    more: &mut u32,
    end: Option<&str>,
) -> OwnMessage {
    let all = hcore::hmemoizer::frames(e);
    let culprit_target = culprit.and_then(Culprit::target);
    let own_run = all
        .iter()
        .rposition(|f| {
            f.downcast_ref::<ProducerRunFailed>()
                .is_some_and(|p| Some(&p.producer) == culprit_target)
        })
        .unwrap_or(0);
    let frames: Vec<(String, bool)> = all
        .into_iter()
        .skip(own_run)
        .filter(|f| {
            !hplugin::diagnostic::is_internal_frame(f)
                && !is_after_exit_frame(f)
                && !MissingDep::says(e, f)
        })
        .map(|f| {
            let is_end = end.is_some()
                && (f.downcast_ref::<ProcessFailed>().is_some()
                    || f.downcast_ref::<crate::engine::run_timeout::TimedOutError>()
                        .is_some());
            let text = if let Some(multi) = f.downcast_ref::<MultiError>() {
                let room = CAUSES_CAP.saturating_sub(causes.len()).min(multi.0.len());
                causes.extend(multi.0.iter().take(room).map(member_cause));
                *more = more.saturating_add(count(multi.0.len() - room));
                format!("{} errors", multi.0.len())
            } else if let Some(changed) = f.downcast_ref::<RevisionChangedError>()
                && culprit.and_then(Culprit::target) == Some(&changed.addr)
            {
                changed.what()
            } else if let Some(none) = f.downcast_ref::<NoApplicableSourceError>() {
                // Renderers draw the walk from the record's
                // `credential_walk`: the message keeps only its sentence.
                none.headline()
            } else if let Some(get) = f.downcast_ref::<crate::engine::discovery::InProvider>()
                && get.target.is_some()
                && culprit.and_then(Culprit::target) == get.target.as_ref()
            {
                // ``resolving target `<culprit>` ``: the box's header names
                // the address, so the message does not repeat it.
                String::new()
            } else {
                f.error().to_string()
            };
            (text, is_end)
        })
        .filter(|(s, is_end)| *is_end || !s.is_empty())
        .collect();
    let mut said_end = false;
    let mut parts = Vec::with_capacity(frames.len());
    // The same words without the end, for a renderer whose header already
    // says the end.
    let mut beside_end = Vec::with_capacity(frames.len());
    for (text, is_end) in &frames {
        if *is_end && let Some(end) = end {
            // A second exit frame (a timeout over the killed child's
            // status) adds nothing to the first.
            if !said_end {
                parts.push(end);
                said_end = true;
            }
            continue;
        }
        // Each frame whole: nothing is cut by comparing one frame's text with
        // another's.
        parts.push(text);
        beside_end.push(text.as_str());
    }
    let end = match (said_end, beside_end.is_empty()) {
        (false, _) => EndIn::Absent,
        (true, true) => EndIn::Alone,
        (true, false) => EndIn::Beside(beside_end.join(": ")),
    };
    OwnMessage {
        message: parts.join(": "),
        end,
    }
}

/// What [`own_message`] returns: the message, and where the process end is in
/// it. That place comes from the frame the end replaced, never from the text.
struct OwnMessage {
    message: String,
    end: EndIn,
}

/// Where the process end is in an [`OwnMessage`].
enum EndIn {
    /// The message does not say it: no end was given, or no exit frame was
    /// on the chain.
    Absent,
    /// The message is the end and nothing else
    /// ([`FailureRecord::message_is_end`]).
    Alone,
    /// The end beside other frames' words: those words, joined as the
    /// message joins them ([`FailureRecord::message_without_end`]).
    Beside(String),
}

/// Every text `rec` holds, scrubbed. Runs before any cap ([`bound`]).
///
/// Every struct is destructured whole, so a new field does not compile
/// until it is either scrubbed here or named as holding no secret.
fn scrubbed(mut rec: FailureRecord, clean: &impl Fn(&str) -> String) -> FailureRecord {
    let opt = |s: &mut Option<String>| {
        if let Some(s) = s {
            *s = clean(s);
        }
    };
    let FailureRecord {
        // Addresses and workspace paths the engine resolved, and counts.
        addr: _,
        file: _,
        entry: _,
        path: _,
        took_down: _,
        missing_dep: _,
        // Param names and the attach paths and globs a BUILD file declared.
        family_unbound: _,
        boundary: _,
        more_causes: _,
        location_is_culprit_file: _,
        failed_in: _,
        timed_out: _,
        message_is_end: _,
        cancelled: _,
        surface_top: _,
        streamed: _,
        // Addresses, file names, typed outcomes and times: the timer's
        // events carry no material.
        credential_refresh: _,
        left_behind,
        diagnostic,
        causes,
        message_without_end,
        frozen_diff,
        exit,
        log,
        credential_walk,
        client_unreachable,
        plugin_feature_absent,
    } = &mut rec;
    // The feature's name can be the plugin's word.
    if let Some(PluginFeatureAbsentData {
        plugin: _,
        version: _,
        host: _,
        feature,
        reason: _,
        upgrade: _,
    }) = plugin_feature_absent
    {
        *feature = clean(feature);
    }
    // Addresses and a component's name, then the endpoint and the runner's
    // reason: a runner's words, scrubbed all the same.
    if let Some(ClientUnreachableData {
        credential: _,
        component: _,
        kind: _,
        runner: _,
        endpoint,
        reason,
    }) = client_unreachable
    {
        *endpoint = clean(endpoint);
        *reason = clean(reason);
    }
    // A source's label, why it was skipped and its fix are facts the probe
    // states (a variable's name, a path, a program), never a value. But a
    // probe that failed gives its error text, so each is scrubbed.
    if let Some(CredentialWalkData {
        addr: _,
        sources,
        more: _,
    }) = credential_walk
    {
        for CredentialSourceData {
            index: _,
            chosen: _,
            source,
            skipped,
            hint,
        } in sources
        {
            *source = clean(source);
            opt(skipped);
            *hint = clean(hint);
        }
    }
    let Diagnostic {
        stage: _,
        truncated: _,
        restates_source: _,
        addr,
        message,
        location,
        snippet,
        hints,
        plugin,
    } = diagnostic;
    *message = clean(message);
    opt(addr);
    opt(snippet);
    opt(plugin);
    if let Some(hcore::diagnostic::SourceLoc {
        file,
        at: _,
        stale: _,
    }) = location
    {
        *file = clean(file);
    }
    for hcore::diagnostic::Hint { kind: _, text } in hints {
        *text = clean(text);
    }
    for cause in causes {
        *cause = clean(cause);
    }
    opt(message_without_end);
    // Line by line: each line of a diff starts with a marker, so the text of
    // the whole diff would not hold a multi-line value in one piece either.
    if let Some(hcore::failure::FrozenDiff {
        lines,
        truncated: _,
    }) = frozen_diff
    {
        for hcore::failure::DiffLine { op: _, text } in lines {
            *text = clean(text);
        }
    }
    if let Some(ExitData {
        code: _,
        signal: _,
        status,
    }) = exit
    {
        *status = clean(status);
    }
    if let Some(LogRef {
        // The slot's path and fill id: engine-made.
        path: _,
        fill_id: _,
        lines: _,
        memory_tail,
    }) = log
    {
        opt(memory_tail);
    }
    if let Some(hcore::events::LeftBehindData {
        // Engine-made paths (the slot's log, `out/`, the sandbox), the
        // write-back's workspace paths, and counts.
        log_path: _,
        sandbox: _,
        outputs: _,
        log_readable: _,
        kept: _,
        kept_more: _,
        log_fill_id: _,
        // Error text: why the keep or the write-back failed.
        outputs_not_kept,
        fixes,
    }) = left_behind
    {
        for frame in outputs_not_kept {
            *frame = clean(frame);
        }
        match fixes {
            Some(hcore::events::FixesData::Written {
                // Workspace paths the write-back wrote, the slot's list
                // (an engine-made path), and a count.
                root: _,
                paths: _,
                list: _,
                paths_more: _,
            })
            | None => {}
            Some(hcore::events::FixesData::NotWritten {
                // The engine's own words (`FixesNotWritten`'s).
                reason: _,
                // Error text: the refusal, or the write's error.
                detail,
                // Typed, no text.
                cause: _,
            }) => {
                for frame in detail {
                    *frame = clean(frame);
                }
            }
        }
    }
    rec
}

/// Bounds the frames of one fact about what failed after the exit.
///
/// Past [`CAUSES_CAP`] frames, the outermost half and the innermost half stay,
/// with a [`FramesElided`](hplugin::error::FramesElided) between them. Each
/// frame is control-escaped and within [`CAUSE_CAP`]. When all the frames
/// together are over that cap, each is cut to an equal share of it. Every kept
/// frame stays a frame of its own.
fn bound_frames(frames: &mut Vec<String>, cut: &mut bool) {
    if frames.len() > CAUSES_CAP {
        let keep = CAUSES_CAP / 2;
        let count = frames.len() - 2 * keep;
        frames.splice(
            keep..keep + count,
            [hplugin::error::FramesElided { count }.to_string()],
        );
        *cut = true;
    }
    let total: usize = frames.iter().map(String::len).sum();
    let share = if total <= CAUSE_CAP {
        CAUSE_CAP
    } else {
        CAUSE_CAP / frames.len().max(1)
    };
    for frame in frames.iter_mut() {
        *frame = bound_text(frame, share, cut);
    }
}

/// Sets the location of `rec`, as [`compact`] bounded it, to `at`, the
/// declaration a Parse-stage failure is about.
///
/// When the file changed since evaluation, the location is `stale` and the
/// message ends with ` (file changed since evaluation)`. The record stays
/// within [`MESSAGE_CAP`](hcore::diagnostic::MESSAGE_CAP) and [`RECORD_CAP`].
/// The message is cut before the marker is added: a cut after it could remove
/// the marker itself.
pub(crate) fn locate(rec: &mut FailureRecord, at: hplugin::provider::DeclAt) {
    rec.diagnostic.location = Some(at.location());
    let marker = at
        .changed
        .then(|| format!(" ({})", hplugin::provider::DeclAt::CHANGED));
    let extra = marker.as_ref().map_or(0, String::len);
    let over = (rec.text_len() + extra).saturating_sub(RECORD_CAP);
    let message = &rec.diagnostic.message;
    let room = hcore::diagnostic::MESSAGE_CAP
        .saturating_sub(extra)
        .min(message.len().saturating_sub(over));
    if message.len() > room {
        rec.diagnostic.message = bound_text(message, room, &mut rec.diagnostic.truncated);
    }
    if let Some(marker) = marker {
        rec.diagnostic.message.push_str(&marker);
    }
}

/// `rec`, as [`compact`] bounded it, with `hints` after its own and, when
/// given, `message` in place of its message. It carries the suggestions for a
/// target not found. Each text is scrubbed as `compact` scrubs, then the whole
/// is bounded again.
pub(crate) fn suggested(
    mut rec: FailureRecord,
    scrub: &Scrub,
    message: Option<String>,
    hints: Vec<hcore::diagnostic::Hint>,
) -> FailureRecord {
    if let Some(message) = message {
        rec.diagnostic.message = scrub.apply(&message).into_owned();
    }
    rec.diagnostic.hints.extend(hints.into_iter().map(|mut h| {
        h.text = scrub.apply(&h.text).into_owned();
        h
    }));
    bound(rec)
}

/// `rec` within every cap. Each cut marks the diagnostic `truncated`.
///
/// First each field gets its own cap: the diagnostic's own caps, the causes
/// (the first [`CAUSES_CAP`], each within [`CAUSE_CAP`]), the frozen diff as a
/// snippet, the in-memory log tail (its end kept), each identity field within
/// [`FILE_CAP`] and the exit status within [`HINT_CAP`].
///
/// Then the whole gets within [`RECORD_CAP`], in this order:
///
/// 1. drop the refresh timer's events, oldest first;
/// 2. drop causes from the end;
/// 3. drop the snippet, then the frozen diff, then hints from the end;
/// 4. drop a credential walk's sources from the end;
/// 5. cut the message, then its words without the end
///    ([`FailureRecord::message_without_end`]);
/// 6. cut the exit status, then the identity fields, the least useful first.
fn bound(mut rec: FailureRecord) -> FailureRecord {
    rec.diagnostic = rec.diagnostic.bounded();
    // `compact` already left out the causes it only counted.
    let mut cut = rec.more_causes > 0;
    // The message without the end has the same cap as the message.
    if let Some(words) = &mut rec.message_without_end {
        *words = bound_text(words, hcore::diagnostic::MESSAGE_CAP, &mut cut);
    }
    for field in identity(&mut rec) {
        *field = bound_text(field, FILE_CAP, &mut cut);
    }
    if let Some(exit) = &mut rec.exit {
        exit.status = bound_text(&exit.status, HINT_CAP, &mut cut);
    }
    if rec.causes.len() > CAUSES_CAP {
        let more = rec.causes.len() - CAUSES_CAP;
        rec.more_causes = rec.more_causes.saturating_add(count(more));
        rec.causes.truncate(CAUSES_CAP);
        cut = true;
    }
    // One line per cause, for every consumer: the box's `- ` row, the
    // streamed line, `run --json`, `inspect failure`.
    for cause in &mut rec.causes {
        *cause = bound_text(&one_line(cause), CAUSE_CAP, &mut cut);
    }
    // One line per source, as every renderer draws it.
    if let Some(walk) = &mut rec.credential_walk {
        cut |= walk.more > 0;
        for s in &mut walk.sources {
            s.source = bound_text(&one_line(&s.source), FILE_CAP, &mut cut);
            if let Some(why) = &mut s.skipped {
                *why = bound_text(&one_line(why), CAUSE_CAP, &mut cut);
            }
            s.hint = bound_text(&one_line(&s.hint), HINT_CAP, &mut cut);
        }
    }
    if let Some(diff) = rec.frozen_diff.take() {
        rec.frozen_diff = Some(diff.bounded(&mut cut));
    }
    if let Some(tail) = rec.log.as_mut().and_then(|l| l.memory_tail.as_mut()) {
        cut |= keep_end(tail, RECORD_CAP);
    }
    // The after-exit lines' error text. All the frames of one fact together
    // stay within the cap of one cause.
    if let Some(left) = &mut rec.left_behind {
        bound_frames(&mut left.outputs_not_kept, &mut cut);
        if let Some(hcore::events::FixesData::NotWritten { detail, .. }) = &mut left.fixes {
            bound_frames(detail, &mut cut);
        }
    }

    // The refresh timer's events first, oldest first: the failure's own
    // hint already says what the last failed refresh means.
    // At most `REFRESH_EVENTS_CAP` of them, so the shifts are cheap.
    while rec.text_len() > RECORD_CAP && !rec.credential_refresh.is_empty() {
        rec.credential_refresh.remove(0);
        cut = true;
    }
    while rec.text_len() > RECORD_CAP && rec.causes.pop().is_some() {
        rec.more_causes = rec.more_causes.saturating_add(1);
        cut = true;
    }
    if rec.text_len() > RECORD_CAP && rec.diagnostic.snippet.take().is_some() {
        cut = true;
    }
    if rec.text_len() > RECORD_CAP && rec.frozen_diff.take().is_some() {
        cut = true;
    }
    while rec.text_len() > RECORD_CAP && rec.diagnostic.hints.pop().is_some() {
        cut = true;
    }
    // A credential's walk, from its last source: each repeats its own `hints`
    // entry, and `more` tells a reader how many are left out.
    while rec.text_len() > RECORD_CAP
        && let Some(walk) = rec.credential_walk.as_mut()
        && walk.sources.pop().is_some()
    {
        walk.more = walk.more.saturating_add(1);
        cut = true;
    }
    let len = rec.text_len();
    if len > RECORD_CAP {
        let message = &rec.diagnostic.message;
        let room = message.len().saturating_sub(len - RECORD_CAP);
        rec.diagnostic.message = bound_text(message, room, &mut cut);
    }
    // The record can still be over: the message's words without the end, the
    // exit status and the identity fields are each within their own cap, but
    // their sum may not fit.
    let mut over = rec.text_len().saturating_sub(RECORD_CAP);
    if over > 0 {
        if let Some(words) = &mut rec.message_without_end {
            over = shed(words, over, &mut cut);
        }
        if let Some(exit) = &mut rec.exit {
            over = shed(&mut exit.status, over, &mut cut);
        }
        for field in identity(&mut rec) {
            over = shed(field, over, &mut cut);
        }
    }
    rec.diagnostic.truncated |= cut;
    rec
}

/// The record's identity texts, the least useful first: the order the last
/// step of [`bound`] cuts them in. The culprit's own address comes last.
fn identity(rec: &mut FailureRecord) -> impl Iterator<Item = &mut String> {
    let d = &mut rec.diagnostic;
    let (dep, declarer) = match &mut rec.missing_dep {
        Some(m) => (Some(&mut m.dep), Some(&mut m.declarer)),
        None => (None, None),
    };
    [
        rec.boundary.as_mut(),
        rec.credential_walk.as_mut().map(|w| &mut w.addr),
        d.location.as_mut().map(|l| &mut l.file),
        rec.file.as_mut(),
        declarer,
        dep,
        Some(&mut rec.entry),
        d.addr.as_mut(),
        rec.addr.as_mut(),
    ]
    .into_iter()
    .flatten()
}

/// Shortens `s` by up to `over` bytes and returns what is still over. `…`
/// marks the cut; `s` is emptied when what is left would not hold it.
fn shed(s: &mut String, over: usize, cut: &mut bool) -> usize {
    if over == 0 || s.is_empty() {
        return over;
    }
    let before = s.len();
    let room = before.saturating_sub(over);
    if room < '…'.len_utf8() {
        s.clear();
        *cut = true;
    } else {
        *s = bound_text(s, room, cut);
    }
    over.saturating_sub(before.saturating_sub(s.len()))
}

fn count(n: usize) -> u32 {
    u32::try_from(n).unwrap_or(u32::MAX)
}

/// `s` cut to its last `cap` bytes, at a char boundary. True when it cut.
fn keep_end(s: &mut String, cap: usize) -> bool {
    if s.len() <= cap {
        return false;
    }
    let mut start = s.len() - cap;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s.drain(..start);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::diagnostic::{HINT_CAP, HINTS_CAP, Hint, HintKind, MESSAGE_CAP, SNIPPET_LINES_CAP};
    use hcore::failure::{DiffLine, DiffOp, FrozenDiff};
    use hplugin::error::{CancelledError, Exit, FailureFixes, SandboxFate};

    fn addr(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("addr")
    }

    fn target(s: &str) -> Culprit {
        Culprit::Target(addr(s))
    }

    /// `e` compacted as the culprit `//p:t`'s own failure, nothing scrubbed.
    fn of(e: &anyhow::Error) -> FailureRecord {
        compact(e, &target("//p:t"), &addr("//p:t"), &Scrub::default())
    }

    fn many(n: usize, text: impl Fn(usize) -> String) -> anyhow::Error {
        MultiError((0..n).map(|i| anyhow::anyhow!(text(i))).collect()).into()
    }

    /// The record cuts a memory tail at a char boundary and keeps its end, also
    /// when the cut point falls inside a 3-byte char.
    #[test]
    fn memory_tail_cap_at_char_boundary() {
        let mut tail = "€".repeat(RECORD_CAP / 3 + 100);
        assert_ne!(
            (tail.len() - RECORD_CAP) % 3,
            0,
            "the cut falls inside a char"
        );
        assert!(keep_end(&mut tail, RECORD_CAP));
        assert!(tail.len() <= RECORD_CAP && tail.len() > RECORD_CAP - 3);
        assert!(tail.chars().all(|c| c == '€'));
        assert!(!keep_end(&mut tail, RECORD_CAP), "within the cap: kept");
    }

    #[test]
    fn message_cap_2k_at_char_boundary() {
        // Two-byte chars: the cap (less the `…`) falls inside one.
        let e = anyhow::anyhow!("é".repeat(1500));
        let rec = of(&e);
        let m = &rec.diagnostic.message;
        assert!(m.len() <= MESSAGE_CAP, "{} bytes", m.len());
        assert_eq!(*m, format!("{}…", "é".repeat(1022)));
        assert!(rec.diagnostic.truncated);
    }

    #[test]
    fn hint_count_cap_8() {
        let mut d = Diagnostic::new(Stage::Run, "boom");
        for i in 0..12 {
            d = d.with_hint(Hint::new(HintKind::Other, format!("hint {i}")));
        }
        let rec = of(&anyhow::Error::new(d));
        let hints: Vec<&str> = rec
            .diagnostic
            .hints
            .iter()
            .map(|h| h.text.as_str())
            .collect();
        assert_eq!(hints.len(), HINTS_CAP);
        assert_eq!(hints.first(), Some(&"hint 0"));
        assert_eq!(hints.last(), Some(&"+5 more"));
        assert!(rec.diagnostic.truncated);
    }

    #[test]
    fn hint_len_cap_256() {
        let d = Diagnostic::new(Stage::Run, "boom")
            .with_hint(Hint::new(HintKind::DidYouMean, "h".repeat(1000)));
        let rec = of(&anyhow::Error::new(d));
        let hint = &rec.diagnostic.hints.first().expect("hint").text;
        assert!(hint.len() <= HINT_CAP, "{} bytes", hint.len());
        assert!(hint.ends_with('…'));
        assert!(rec.diagnostic.truncated);
    }

    /// The frames under a failure's own diagnostic are its record's causes,
    /// outermost first, each with its frame's own text. An empty frame is
    /// dropped, and a frame over the diagnostic is not a cause. A diagnostic
    /// that restates the error under it ([`Diagnostic::restates_source`]) has
    /// no causes, and the chain's own text says each frame once, with no empty
    /// one.
    #[test]
    fn a_diagnostics_causes_are_the_frames_under_it() {
        let d = Diagnostic::new(Stage::Spec, "plugin `cb`: host callback `note_dep` failed");
        let e = anyhow::anyhow!("io: refused")
            .context("")
            .context("host resolving //dep:x")
            .context(d.clone())
            .context("listing via note_dep");
        let rec = of(&e);
        assert_eq!(rec.diagnostic.message, d.message);
        assert_eq!(rec.causes, ["host resolving //dep:x", "io: refused"]);
        assert_eq!(rec.more_causes, 0);

        let restating = Diagnostic {
            restates_source: true,
            ..Diagnostic::new(Stage::Parse, "unknown option `x` for driver `bash`")
        };
        let restated = anyhow::anyhow!("unknown option `x`").context(restating);
        assert_eq!(of(&restated).causes, Vec::<String>::new());
        assert_eq!(
            format!("{restated:#}"),
            "unknown option `x` for driver `bash`: unknown option `x`"
        );
    }

    #[test]
    fn cause_cap_16_in_input_order() {
        let rec = of(&many(20, |i| format!("member {i}")));
        assert_eq!(rec.diagnostic.message, "20 errors");
        let want: Vec<String> = (0..CAUSES_CAP).map(|i| format!("member {i}")).collect();
        assert_eq!(rec.causes, want);
        assert_eq!(rec.more_causes, 4);
        assert!(rec.diagnostic.truncated);
    }

    /// An aggregate of thousands formats only its first [`CAUSES_CAP`] members,
    /// and counts the rest.
    #[test]
    fn only_the_kept_causes_are_formatted() {
        #[derive(Debug)]
        struct Counted(Arc<std::sync::atomic::AtomicUsize>, usize);
        impl std::fmt::Display for Counted {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                write!(f, "member {}", self.1)
            }
        }
        impl std::error::Error for Counted {}

        let formats = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let n = 5000;
        let e: anyhow::Error = MultiError(
            (0..n)
                .map(|i| anyhow::Error::new(Counted(Arc::clone(&formats), i)))
                .collect(),
        )
        .into();
        let rec = of(&e);
        assert_eq!(rec.causes.len(), CAUSES_CAP);
        assert_eq!(rec.causes.first().map(String::as_str), Some("member 0"));
        assert_eq!(rec.more_causes as usize, n - CAUSES_CAP);
        assert!(rec.diagnostic.truncated);
        let formatted = formats.load(std::sync::atomic::Ordering::Relaxed);
        // Each kept member may be formatted a few times (its frames, then
        // its own part); never once per member of the aggregate.
        assert!(
            formatted <= 4 * CAUSES_CAP,
            "{formatted} formats for {n} members"
        );
    }

    /// The causes under a diagnostic are bounded as an aggregate's are: the
    /// first [`CAUSES_CAP`] frames are formatted, and the rest are counted. An
    /// aggregate frame past the cap is never formatted. One within the cap
    /// formats only its first [`CAUSES_CAP`] members.
    #[test]
    fn only_the_kept_causes_under_a_diagnostic_are_formatted() {
        #[derive(Debug)]
        struct Counted(Arc<std::sync::atomic::AtomicUsize>, usize);
        impl std::fmt::Display for Counted {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                write!(f, "member {}", self.1)
            }
        }
        impl std::error::Error for Counted {}
        let n = 5000;
        let aggregate = |formats: &Arc<std::sync::atomic::AtomicUsize>| -> anyhow::Error {
            MultiError(
                (0..n)
                    .map(|i| anyhow::Error::new(Counted(Arc::clone(formats), i)))
                    .collect(),
            )
            .into()
        };
        let formats = || Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let d = Diagnostic::new(Stage::Run, "plugin `p`: host callback `c` failed");

        // 20 frames over the aggregate: 21 causes, 16 kept, 5 counted.
        let counted = formats();
        let mut e = aggregate(&counted);
        for i in 0..20 {
            e = e.context(format!("frame {i}"));
        }
        let rec = of(&e.context(d.clone()));
        let want: Vec<String> = (4..20).rev().map(|i| format!("frame {i}")).collect();
        assert_eq!(rec.causes, want);
        assert_eq!(rec.more_causes, 5);
        assert!(rec.diagnostic.truncated);
        assert_eq!(
            counted.load(std::sync::atomic::Ordering::Relaxed),
            0,
            "an aggregate past the cap is counted, not formatted"
        );

        // The aggregate right under it: one cause, its members bounded.
        let counted = formats();
        let rec = of(&aggregate(&counted).context(d));
        assert_eq!(rec.causes.len(), 1);
        let cause = rec.causes.first().expect("the aggregate's cause");
        assert!(cause.starts_with("5000 errors:"), "{cause}");
        let formatted = counted.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            formatted <= 4 * CAUSES_CAP,
            "{formatted} formats for {n} members"
        );
    }

    /// Every cause is kept on one line, whatever its frame's text: a
    /// multi-line frame under a diagnostic, an aggregate under it, and an
    /// aggregate's member that is itself an aggregate.
    #[test]
    fn a_record_keeps_each_cause_on_one_line() {
        let d = Diagnostic::new(Stage::Run, "plugin `p`: host callback failed");
        let nested: anyhow::Error =
            MultiError(vec![anyhow::anyhow!("a"), anyhow::anyhow!("b\r\nc")]).into();
        let e = nested
            .context("reading cfg.json:\n  line 3\n\n  line 4")
            .context(d);
        assert_eq!(
            of(&e).causes,
            ["reading cfg.json: line 3 line 4", "2 errors: [0] a [1] b c"]
        );
        let nested: anyhow::Error =
            MultiError(vec![anyhow::anyhow!("x"), anyhow::anyhow!("y\nz")]).into();
        let e: anyhow::Error = MultiError(vec![nested, anyhow::anyhow!("w")]).into();
        assert_eq!(of(&e).causes, ["2 errors: [0] x [1] y z", "w"]);
    }

    /// In the record's causes, an aggregate member with its own diagnostic
    /// shows that diagnostic's causes after it. A diagnostic that restates
    /// them shows only its message.
    #[test]
    fn an_aggregate_members_diagnostic_keeps_its_causes() {
        let member = anyhow::anyhow!("io: refused")
            .context("reading cfg.json")
            .context(Diagnostic::new(
                Stage::Run,
                "plugin `p`: host callback failed",
            ));
        let restating = anyhow::anyhow!("unknown option `x`").context(Diagnostic {
            restates_source: true,
            ..Diagnostic::new(Stage::Parse, "unknown option `x` for driver `bash`")
        });
        let e: anyhow::Error = MultiError(vec![member, restating]).into();
        let rec = of(&e);
        assert_eq!(
            rec.causes,
            [
                "plugin `p`: host callback failed: reading cfg.json: io: refused",
                "unknown option `x` for driver `bash`",
            ]
        );
    }

    #[test]
    fn cause_len_cap_512() {
        let rec = of(&many(2, |i| {
            if i == 0 {
                "c".repeat(2000)
            } else {
                "short".into()
            }
        }));
        let first = rec.causes.first().expect("cause");
        assert!(first.len() <= CAUSE_CAP, "{} bytes", first.len());
        assert!(first.ends_with('…'));
        assert_eq!(rec.causes.get(1).map(String::as_str), Some("short"));
        assert!(rec.diagnostic.truncated);
    }

    #[test]
    fn snippet_cap_10_lines() {
        let snippet: Vec<String> = (0..30).map(|i| format!("line {i}")).collect();
        let d = Diagnostic::new(Stage::Eval, "bad").with_snippet(snippet.join("\n"));
        let rec = of(&anyhow::Error::new(d));
        let kept = rec.diagnostic.snippet.as_deref().expect("snippet");
        let lines: Vec<&str> = kept.lines().collect();
        assert_eq!(lines.len(), SNIPPET_LINES_CAP + 1, "{kept}");
        assert_eq!(lines.first(), Some(&"line 0"));
        assert_eq!(lines.last(), Some(&"…"));
        assert!(rec.diagnostic.truncated);
    }

    /// Past the per-field caps, a record over 8 KiB drops causes from the
    /// end, and keeps the snippet and hints while that is enough.
    #[test]
    fn record_total_cap_8k() {
        let mut d = Diagnostic::new(Stage::Run, "m".repeat(2000))
            .with_snippet(vec!["s".repeat(150); 10].join("\n"));
        for _ in 0..HINTS_CAP {
            d = d.with_hint(Hint::new(HintKind::Other, "h".repeat(200)));
        }
        let mut inner = FailureRecord::new(d);
        inner.causes = (0..CAUSES_CAP)
            .map(|i| format!("{i:03}{}", "c".repeat(497)))
            .collect();
        assert!(inner.text_len() > RECORD_CAP, "the fixture is over the cap");
        let tf = TargetFailure::new(addr("//p:t")).with_record(Arc::new(inner.clone()));
        let rec = of(&anyhow::Error::new(tf));
        assert!(rec.text_len() <= RECORD_CAP, "{} bytes", rec.text_len());
        assert!(rec.diagnostic.truncated);
        assert!(!rec.causes.is_empty() && rec.causes.len() < CAUSES_CAP);
        assert_eq!(
            rec.causes,
            inner.causes.get(..rec.causes.len()).expect("prefix")
        );
        assert_eq!(rec.more_causes as usize, CAUSES_CAP - rec.causes.len());
        assert_eq!(rec.diagnostic.snippet, inner.diagnostic.snippet);
        assert_eq!(rec.diagnostic.hints.len(), HINTS_CAP);
    }

    /// When causes alone cannot bring it under the cap, the snippet goes,
    /// then the hints, and last the message is cut.
    #[test]
    fn record_total_cap_8k_cuts_the_message_last() {
        let mut d = Diagnostic::new(Stage::Run, "m".repeat(2000))
            .with_snippet("snippet")
            .with_addr("a".repeat(1000))
            .with_plugin("p".repeat(200));
        for _ in 0..HINTS_CAP {
            d = d.with_hint(Hint::new(HintKind::Other, "h".repeat(200)));
        }
        let mut inner = FailureRecord::new(d);
        // Identity fields, each within its own cap, fill the record.
        inner.entry = "e".repeat(6000);
        inner.file = Some("f".repeat(FILE_CAP));
        inner.diagnostic.location = Some(loc("l".repeat(FILE_CAP)));
        inner.missing_dep = Some(hcore::failure::MissingDepData {
            dep: "d".repeat(FILE_CAP),
            declarer: "r".repeat(FILE_CAP),
        });
        let tf = TargetFailure::new(addr("//p:t")).with_record(Arc::new(inner));
        let rec = of(&anyhow::Error::new(tf));
        assert!(rec.text_len() <= RECORD_CAP, "{} bytes", rec.text_len());
        assert_eq!(rec.diagnostic.snippet, None);
        assert!(rec.diagnostic.hints.is_empty());
        assert!(rec.diagnostic.message.ends_with('…'));
        assert!(rec.diagnostic.message.len() > 1000, "only cut what is over");
        assert!(rec.diagnostic.truncated);
        // The identity fields are within their caps, and not cut further.
        assert_eq!(rec.entry.len(), FILE_CAP);
        assert!(rec.entry.ends_with('…'));
        assert_eq!(rec.file, Some("f".repeat(FILE_CAP)));
        let dep = rec.missing_dep.as_ref().expect("missing_dep");
        assert_eq!(dep.dep, "d".repeat(FILE_CAP));
    }

    /// The refresh timer's events count toward `RECORD_CAP`. Past it, the
    /// oldest are dropped first (before any cause), the latest are kept, and
    /// the record says it was cut.
    #[test]
    fn record_cap_sheds_the_oldest_refresh_events_first() {
        use hcore::events::{CredentialRefreshData, RefreshFailReason, RefreshOutcome};
        let event = |i: usize| CredentialRefreshData {
            credential: format!("//auth:c{i}"),
            consumer: "//p:t".into(),
            files: vec!["f".repeat(200)],
            attempt: u32::try_from(i).expect("small"),
            outcome: RefreshOutcome::Failed {
                reason: RefreshFailReason::LoginRequired {
                    command: format!("heph auth login {}", "x".repeat(200)),
                },
                remedy: vec!["heph".into(), "x".repeat(100)],
            },
            ..CredentialRefreshData::default()
        };
        let mut inner = FailureRecord::new(Diagnostic::new(Stage::Run, "boom"));
        inner.causes = vec!["a cause".into()];
        inner.credential_refresh = (0..hcore::failure::REFRESH_EVENTS_CAP).map(event).collect();
        assert!(inner.text_len() > RECORD_CAP, "the fixture is over the cap");
        let tf = TargetFailure::new(addr("//p:t")).with_record(Arc::new(inner));
        let rec = of(&anyhow::Error::new(tf));
        assert!(rec.text_len() <= RECORD_CAP, "{} bytes", rec.text_len());
        assert!(rec.diagnostic.truncated);
        assert_eq!(rec.causes, ["a cause"], "events go before causes");
        assert!(!rec.credential_refresh.is_empty(), "some are kept");
        let kept = rec.credential_refresh.len();
        let last = hcore::failure::REFRESH_EVENTS_CAP - 1;
        assert_eq!(
            rec.credential_refresh.last().map(|e| e.attempt),
            Some(u32::try_from(last).expect("small")),
            "the latest is kept"
        );
        assert_eq!(
            rec.credential_refresh.first().map(|e| e.attempt),
            Some(u32::try_from(last + 1 - kept).expect("small")),
            "the oldest went first"
        );
    }

    /// Identity fields can each be within their own cap and together be over
    /// `RECORD_CAP`. They are cut after the message, the least useful first and
    /// the culprit's address last, so the cap holds for every record.
    #[test]
    fn record_total_cap_8k_cuts_identity_after_the_message() {
        let big = |c: &str| c.repeat(6000);
        let mut d = Diagnostic::new(Stage::Run, big("m")).with_addr(big("a"));
        d.location = Some(loc(big("l")));
        let mut inner = FailureRecord::new(d);
        inner.addr = Some(format!("//p:{}", big("t")));
        inner.file = Some(big("f"));
        inner.entry = big("e");
        inner.boundary = Some(big("b"));
        inner.exit = Some(ExitData {
            code: Some(1),
            signal: None,
            status: big("s"),
        });
        inner.missing_dep = Some(hcore::failure::MissingDepData {
            dep: big("d"),
            declarer: big("r"),
        });
        let tf = TargetFailure::new(addr("//p:t")).with_record(Arc::new(inner));
        let rec = of(&anyhow::Error::new(tf));
        assert!(rec.text_len() <= RECORD_CAP, "{} bytes", rec.text_len());
        assert!(rec.diagnostic.truncated);
        assert_eq!(rec.diagnostic.message, "…");
        assert_eq!(rec.exit.as_ref().map(|x| x.status.as_str()), Some(""));
        // Cut after the status, as far as the cap needs.
        let boundary = rec.boundary.as_deref().expect("boundary");
        assert!(
            boundary.len() < 6000 && boundary.ends_with('…'),
            "{} bytes",
            boundary.len()
        );
        // The most useful fields are kept, within their own cap.
        let culprit = rec.addr.as_deref().expect("addr");
        assert!(culprit.starts_with("//p:t") && culprit.len() == FILE_CAP);
        assert_eq!(rec.entry.len(), FILE_CAP);
        assert_eq!(
            rec.diagnostic.addr.as_ref().map(String::len),
            Some(FILE_CAP)
        );
    }

    fn loc(file: String) -> hcore::diagnostic::SourceLoc {
        hcore::diagnostic::SourceLoc {
            file,
            at: Some(hcore::diagnostic::LineCol { line: 1, col: 1 }),
            stale: false,
        }
    }

    #[test]
    fn typed_facts_survive_compaction_exit_signal() {
        let e = anyhow::Error::new(ProcessFailed::new("signal: 9", Some(Exit::Signal(9))))
            .context(FailureSlot::default());
        let rec = of(&e);
        let exit = rec.exit.expect("exit");
        assert_eq!((exit.code, exit.signal), (None, Some(9)));
        assert_eq!(exit.status, Exit::Signal(9).to_string());
        assert_eq!(rec.failed_in, FailedIn::Exec);
    }

    /// A run can say that the exit in the chain is another program's. The
    /// message then tells that exit, and the record does not give it as the
    /// target's.
    #[test]
    fn a_record_has_the_exit_that_the_run_said() {
        let of_git = || {
            let failed = ProcessFailed::new("exit status: 3", Some(Exit::Code(3)));
            anyhow::Error::new(failed).context("asking git")
        };
        let e = hplugin::error::with_run_exit(of_git(), None).context(FailureSlot::default());
        let rec = of(&e);
        assert_eq!(rec.exit, None);
        assert_ne!(rec.failed_in, FailedIn::Exec);
        assert_eq!(
            rec.diagnostic.message,
            "asking git: process exited with status 3"
        );

        let said = Diagnostic::new(Stage::Run, "go vet found 2 issues");
        let e = hplugin::error::with_run_exit(said.into(), Some(Exit::Code(4)));
        let rec = of(&e.context(FailureSlot::default()));
        assert_eq!(rec.exit.and_then(|x| x.code), Some(4));
        assert_eq!(rec.failed_in, FailedIn::Exec);
    }

    #[test]
    fn typed_facts_survive_compaction_timed_out() {
        let e = anyhow::Error::new(crate::engine::run_timeout::TimedOutError {
            addr: addr("//p:t"),
            timeout: hplugin::driver::Timeout::new(std::time::Duration::from_secs(10))
                .expect("timeout"),
            abandoned_after: Some(std::time::Duration::from_secs(10)),
        });
        let rec = of(&e);
        assert_eq!(
            rec.diagnostic.message,
            format!(
                "timed out after 10s (its timeout); {}",
                hcore::failure::ABANDONED
            )
        );
        let t = rec.timed_out.expect("timed out");
        assert_eq!((t.timeout_ms, t.abandoned), (10_000, true));
        assert_eq!(rec.failed_in, FailedIn::Exec);
    }

    /// A local child's end with no diagnostic is worded as the box header
    /// words it. A driver's own diagnostic, and a cdylib's own message, are
    /// kept as they are.
    #[test]
    fn a_process_end_is_said_as_the_header_says_it() {
        let local = |exit: Exit| {
            anyhow::Error::new(ProcessFailed::new(exit.to_string(), Some(exit)))
                .context(hplugin::diagnostic::DriverCall("driver run"))
                .context(FailureSlot::default())
        };
        let code = of(&local(Exit::Code(3)));
        assert_eq!(code.diagnostic.message, "exit status 3");
        // The record says it typed: no reader compares the text.
        assert!(code.message_is_end && code.message_is_status(), "{code:?}");
        assert_eq!(code.message_without_end, None);
        assert_eq!(
            of(&local(Exit::Signal(9))).diagnostic.message,
            "killed by signal 9 (SIGKILL)"
        );

        let raised = anyhow::Error::new(Diagnostic::new(Stage::Run, "go vet found 2 issues"))
            .context(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let rec = of(&raised);
        assert_eq!(rec.diagnostic.message, "go vet found 2 issues");
        assert!(!rec.message_is_end && rec.message_without_end.is_none());

        let remote = anyhow::Error::new(RemoteProcessFailed::new(
            "--- FAIL: TestX\nexit status: 1".into(),
            Exit::Code(1),
        ));
        let rec = of(&remote);
        assert_eq!(rec.diagnostic.message, "--- FAIL: TestX\nexit status: 1");
        assert_eq!(rec.exit.and_then(|x| x.code), Some(1));
        // A cdylib's own text is the plugin's words, never the engine's end.
        assert!(!rec.message_is_end && rec.message_without_end.is_none());
    }

    /// Only the exit frame is reworded. What a driver added over the exit (its
    /// remedy) and what the engine joined onto the run's error (a refused
    /// write-back) are kept beside the status. So the message is not only the
    /// status, and a renderer shows it.
    #[test]
    fn a_process_end_keeps_the_wrappers_context() {
        let e = anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))))
            .context("image_build //app:img: select a builder with `builder = \"heph\"`")
            .context(hplugin::diagnostic::DriverCall("driver run"))
            .context(FailureSlot::default())
            .context("//fix:upper rewrites //fix:src in place, and it changed while it ran");
        let rec = of(&e);
        assert_eq!(
            rec.diagnostic.message,
            "//fix:upper rewrites //fix:src in place, and it changed while it ran: \
             image_build //app:img: select a builder with `builder = \"heph\"`: exit status 1"
        );
        assert!(!rec.message_is_status(), "{rec:?}");
        // The wrappers' words without the end, joined as the message joins
        // them: what a box under an `exit status 1` header shows.
        assert_eq!(
            rec.message_without_end.as_deref(),
            Some(
                "//fix:upper rewrites //fix:src in place, and it changed while it ran: \
                 image_build //app:img: select a builder with `builder = \"heph\"`"
            )
        );
        assert!(!rec.message_is_end);
        assert_eq!(rec.exit.and_then(|x| x.code), Some(1));

        // When the culprit's own revision changed, the message leaves out its
        // address, which the record names already. Another target's keeps it.
        let changed = |of: &str| {
            anyhow::Error::new(RevisionChangedError {
                addr: addr(of),
                hashin: "abc".into(),
            })
        };
        let own = of(&changed("//p:t")).diagnostic.message;
        assert!(own.starts_with("its cached output (revision abc)"), "{own}");
        let other = of(&changed("//q:u")).diagnostic.message;
        assert!(other.starts_with("//q:u: its cached output"), "{other}");

        // A timeout's own frame is reworded the same way; its context stays.
        let timeout = anyhow::Error::new(crate::engine::run_timeout::TimedOutError {
            addr: addr("//p:t"),
            timeout: hplugin::driver::Timeout::new(std::time::Duration::from_secs(1))
                .expect("timeout"),
            abandoned_after: None,
        })
        .context("its fixes were not written");
        let rec = of(&timeout);
        assert_eq!(
            rec.diagnostic.message,
            "its fixes were not written: timed out after 1s (its timeout)"
        );
        assert_eq!(
            rec.message_without_end.as_deref(),
            Some("its fixes were not written")
        );
    }

    /// The words without the end are text the record holds: scrubbed as the
    /// message is, and counted by [`FailureRecord::text_len`].
    #[test]
    fn message_without_end_is_scrubbed_and_counted() {
        let e = anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))))
            .context("token SECRET-VALUE-1 refused");
        let scrub = Scrub::new(["SECRET-VALUE-1".to_owned()]);
        let rec = compact(&e, &target("//p:t"), &addr("//p:t"), &scrub);
        assert_eq!(
            rec.message_without_end.as_deref(),
            Some("token [redacted] refused")
        );
        let mut bare = rec.clone();
        bare.message_without_end = None;
        assert_eq!(
            rec.text_len(),
            bare.text_len() + "token [redacted] refused".len()
        );
    }

    /// The message has each frame whole. A frame whose text embeds its
    /// source's says it again: nothing is cut by comparing one frame's text
    /// with the next one's.
    #[test]
    fn a_frame_that_embeds_its_source_is_said_whole() {
        #[derive(Debug)]
        struct Embeds(std::io::Error);
        impl std::fmt::Display for Embeds {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "reading x: {}", self.0)
            }
        }
        impl std::error::Error for Embeds {
            fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
                Some(&self.0)
            }
        }
        let e = anyhow::Error::new(Embeds(std::io::Error::other("denied"))).context("loading");
        assert_eq!(
            of(&e).diagnostic.message,
            "loading: reading x: denied: denied"
        );
    }

    /// What a streamed run's wrapper is told carries a driver's own diagnostic
    /// and hints, scrubbed, as the record will. The wrapper's line is all the
    /// run says, so nothing else would show them. A plain exit's message is
    /// the status.
    #[test]
    fn exec_failure_keeps_a_raised_diagnostic() {
        let raised = anyhow::Error::new(
            Diagnostic::new(Stage::Run, "go vet found 2 issues in SECRET-VALUE-1")
                .with_hint(Hint::new(HintKind::Other, "run go vet")),
        )
        .context(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let scrub = Scrub::new(["SECRET-VALUE-1".to_owned()]);
        let told = exec_failure(&addr("//p:t"), &raised, &scrub).expect("a process failure");
        assert_eq!(
            told.diagnostic.message,
            "go vet found 2 issues in [redacted]"
        );
        assert_eq!(told.diagnostic.hints.len(), 1);
        assert!(!told.message_is_status());
        assert_eq!(told.addr.as_deref(), Some("//p:t"));
        assert_eq!(told.failed_in, FailedIn::Exec);

        let plain = anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let told = exec_failure(&addr("//p:t"), &plain, &scrub).expect("a process failure");
        assert!(told.message_is_status(), "{told:?}");
    }

    /// A driver records inside its run what failed after the exit: a
    /// `failure_out` it could not keep, fixes it could not write. That is
    /// never in a record's message, the streamed line's or the box's, with a
    /// diagnostic or without. It is only in the record's typed fields, which
    /// separate lines and rows show once. A plain exit's message stays the
    /// status.
    #[test]
    fn exec_failure_leaves_out_what_failed_after_the_exit() {
        use hplugin::error::{
            FailureFixes, FailureOutNotKept, FixesNotWritten, FixesNotWrittenWhy,
        };
        let not_kept = || vec!["create output tar".to_owned(), "Not a directory".to_owned()];
        let slot = |why| FailureSlot {
            fixes: Some(FailureFixes::NotWritten(why)),
            ..FailureSlot::default()
        };
        let exited =
            || anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let raised = || {
            anyhow::Error::new(Diagnostic::new(Stage::Run, "go vet found 2 issues"))
                .context(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))))
        };
        // (case, error, its message, the fixes detail the record carries)
        let cases = [
            (
                "write failed, no diagnostic",
                exited()
                    .context(slot(FixesNotWritten::WriteFailed))
                    .context(FixesNotWrittenWhy::WriteFailed(vec![
                        "permission denied".into(),
                    ]))
                    .context(FailureOutNotKept(not_kept()))
                    .context(hplugin::diagnostic::DriverCall("driver run")),
                "exit status 1",
                "permission denied",
            ),
            (
                "refused, no diagnostic",
                exited()
                    .context(slot(FixesNotWritten::MovedSource))
                    .context(FixesNotWrittenWhy::Refused(vec![
                        "p/src.txt changed".into(),
                    ]))
                    .context(FailureOutNotKept(not_kept())),
                "exit status 1",
                "p/src.txt changed",
            ),
            (
                "write failed, diagnostic",
                raised()
                    .context(slot(FixesNotWritten::WriteFailed))
                    .context(FixesNotWrittenWhy::WriteFailed(vec![
                        "permission denied".into(),
                    ]))
                    .context(FailureOutNotKept(not_kept())),
                "go vet found 2 issues",
                "permission denied",
            ),
            (
                "refused, diagnostic",
                raised()
                    .context(slot(FixesNotWritten::MovedSource))
                    .context(FixesNotWrittenWhy::Refused(vec![
                        "p/src.txt changed".into(),
                    ]))
                    .context(FailureOutNotKept(not_kept())),
                "go vet found 2 issues",
                "p/src.txt changed",
            ),
        ];
        for (case, e, message, detail) in cases {
            let told =
                exec_failure(&addr("//p:t"), &e, &Scrub::default()).expect("a process failure");
            let full = of(&e);
            for rec in [&told, &full] {
                assert_eq!(rec.diagnostic.message, message, "{case}: {rec:?}");
                assert!(
                    rec.causes.iter().all(|c| !c.contains("not kept")
                        && !c.contains("not written")
                        && !c.contains(detail)),
                    "{case}: {rec:?}"
                );
            }
            // The facts are in the full record's fields.
            let left = full.left_behind.as_ref().expect("left behind");
            assert_eq!(left.outputs_not_kept, not_kept(), "{case}");
            assert!(
                matches!(
                    &left.fixes,
                    Some(hcore::events::FixesData::NotWritten { detail: d, .. })
                        if *d == [detail]
                ),
                "{case}: {left:?}"
            );
        }
        let told = exec_failure(
            &addr("//p:t"),
            &exited().context(FailureOutNotKept(not_kept())),
            &Scrub::default(),
        )
        .expect("a process failure");
        assert!(told.message_is_status(), "{told:?}");
    }

    /// The hint for a spawn's `ENOENT` is on the error as `RunHints`. The
    /// record appends the hint, and the program word in it is scrubbed, as it
    /// is in the message.
    #[test]
    fn spawn_hint_program_word_scrubbed() {
        let e = hplugin::error::RunHints::error(
            "spawn child process \"SECRET-VALUE-1\": No such file or directory".to_owned(),
            vec![Hint::new(
                HintKind::DeclareTool,
                "`SECRET-VALUE-1` is not on this target's PATH",
            )],
        );
        let scrub = Scrub::new(["SECRET-VALUE-1".to_owned()]);
        let rec = compact(&e, &Culprit::Target(addr("//p:t")), &addr("//p:t"), &scrub);
        assert!(
            !rec.diagnostic.message.contains("SECRET-VALUE-1"),
            "{rec:?}"
        );
        assert_eq!(
            rec.diagnostic.hints,
            vec![Hint::new(
                HintKind::DeclareTool,
                "`[redacted]` is not on this target's PATH"
            )]
        );
    }

    #[test]
    fn typed_facts_survive_compaction_frozen_diff() {
        let diff = (0..30)
            .map(|i| DiffLine::new(DiffOp::Added, format!("+line {i}")))
            .collect();
        let e = anyhow::Error::new(FrozenCheckError {
            addr: addr("//p:t"),
            diff,
        });
        let rec = of(&e);
        let kept = rec.frozen_diff.expect("diff");
        assert_eq!(
            kept.lines.first(),
            Some(&DiffLine::new(DiffOp::Added, "+line 0"))
        );
        assert_eq!(kept.lines.len(), SNIPPET_LINES_CAP);
        assert!(kept.truncated);
        assert!(kept.lines.iter().all(|l| l.op == DiffOp::Added));
        assert_eq!(rec.failed_in, FailedIn::AfterRun);
        assert!(rec.diagnostic.truncated);
    }

    #[test]
    fn typed_facts_survive_compaction_cancelled() {
        let rec = of(&anyhow::Error::new(CancelledError).context("building //p:t"));
        assert!(rec.cancelled);
        assert_eq!(rec.failed_in, FailedIn::BeforeRun);
    }

    #[test]
    fn typed_facts_survive_compaction_fixes() {
        let slot = FailureSlot {
            fixes: Some(FailureFixes::Written {
                root: "/ws".into(),
                paths: vec!["a.go".into()],
                list: None,
            }),
            ..FailureSlot::default()
        };
        let e = anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))))
            .context(slot);
        let rec = of(&e);
        let left = rec.left_behind.expect("left behind");
        assert_eq!(
            left.fixes,
            Some(hcore::events::FixesData::Written {
                root: "/ws".into(),
                paths: vec!["a.go".into()],
                list: None,
                paths_more: 0,
            })
        );
        assert_eq!(rec.exit.and_then(|x| x.code), Some(1));
    }

    /// What failed after the exit, typed on the chain, reaches the record
    /// scrubbed and within a cause's cap: why `failure_out` was not kept, and
    /// the line under "fixes not written". A chain without them records
    /// neither. A detail alone does not make the record say that fixes were
    /// not written.
    #[test]
    fn after_exit_facts_survive_compaction_scrubbed() {
        use hplugin::error::{FailureOutNotKept, FixesNotWritten, FixesNotWrittenWhy};
        let secret = "PLANTED-SECRET-0123456789";
        let exited =
            || anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let slot = |fixes| FailureSlot {
            fixes,
            ..FailureSlot::default()
        };
        let e = exited()
            .context(slot(Some(FailureFixes::NotWritten(
                FixesNotWritten::MovedSource,
            ))))
            .context(FailureOutNotKept(vec![
                format!("create output tar {secret}"),
                "x".repeat(2 * CAUSE_CAP),
            ]))
            .context(FixesNotWrittenWhy::Refused(vec![format!(
                "src.txt changed {secret}"
            )]));
        let rec = compact(
            &e,
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new([secret.to_owned()]),
        );
        let left = rec.left_behind.as_ref().expect("left behind");
        let why = &left.outputs_not_kept;
        assert_eq!(why.len(), 2, "every frame stays a frame: {why:?}");
        assert_eq!(
            why.first().map(String::as_str),
            Some("create output tar [redacted]")
        );
        assert!(why.get(1).is_some_and(|f| f.starts_with('x')), "{why:?}");
        assert!(
            why.iter().map(String::len).sum::<usize>() <= CAUSE_CAP,
            "{why:?}"
        );
        assert!(rec.diagnostic.truncated, "the cut is said");
        assert_eq!(
            left.fixes,
            Some(hcore::events::FixesData::NotWritten {
                reason: FixesNotWritten::MovedSource.to_string(),
                detail: vec!["src.txt changed [redacted]".into()],
                cause: Some(hcore::events::NotWrittenCause::MovedSource),
            })
        );
        assert!(!format!("{rec:?}").contains(secret));

        // A failed write's detail is its error, without the box's
        // `in_place fixes not written: `, and within a cause's cap (`bound`'s
        // detail branch).
        let failed = exited()
            .context(slot(Some(FailureFixes::NotWritten(
                FixesNotWritten::WriteFailed,
            ))))
            .context(FixesNotWrittenWhy::WriteFailed(vec![
                "create output tar".into(),
                "y".repeat(2 * CAUSE_CAP),
            ]));
        let rec = of(&failed);
        assert_eq!(
            rec.diagnostic.message, "exit status 1",
            "the fact is in its field, not the message"
        );
        let Some(hcore::events::FixesData::NotWritten { detail, .. }) =
            rec.left_behind.as_ref().and_then(|l| l.fixes.as_ref())
        else {
            panic!("a detail: {rec:?}");
        };
        assert_eq!(
            detail.first().map(String::as_str),
            Some("create output tar")
        );
        assert!(
            detail.get(1).is_some_and(|f| f.starts_with('y')),
            "{detail:?}"
        );
        assert!(
            detail.iter().map(String::len).sum::<usize>() <= CAUSE_CAP,
            "{detail:?}"
        );
        assert!(rec.diagnostic.truncated, "the cut is said");

        // Over [`CAUSES_CAP`] frames: the outermost and innermost halves stay,
        // each frame on its own, with one frame between them that counts the
        // rest.
        let deep: Vec<String> = (0..CAUSES_CAP + 4).map(|i| format!("f{i}")).collect();
        let rec = of(&exited()
            .context(slot(None))
            .context(FailureOutNotKept(deep.clone())));
        let half = CAUSES_CAP / 2;
        let mut want: Vec<String> = deep.get(..half).expect("head").to_vec();
        want.push(hplugin::error::FramesElided { count: 4 }.to_string());
        want.extend_from_slice(deep.get(deep.len() - half..).expect("tail"));
        assert_eq!(rec.left_behind.expect("left behind").outputs_not_kept, want);
        assert!(rec.diagnostic.truncated, "the cut is said");

        // A newer plugin can send a line of a kind this build does not know.
        // It keeps its detail, and its cause is unknown: it gets the generic
        // row, not the write-failed one.
        let unknown = of(&exited()
            .context(slot(Some(FailureFixes::NotWritten(
                FixesNotWritten::WriteFailed,
            ))))
            .context(FixesNotWrittenWhy::Unknown(vec!["quota exceeded".into()])));
        assert_eq!(
            unknown.left_behind.and_then(|l| l.fixes),
            Some(hcore::events::FixesData::NotWritten {
                reason: FixesNotWritten::WriteFailed.to_string(),
                detail: vec!["quota exceeded".into()],
                cause: Some(hcore::events::NotWrittenCause::Unknown),
            })
        );

        // Under `--frozen` (or a signal) nothing was attempted, so a collect's
        // error is no detail under that reason.
        for why in [FixesNotWritten::Frozen, FixesNotWritten::Signal(9)] {
            let rec = of(&exited()
                .context(slot(Some(FailureFixes::NotWritten(why))))
                .context(FixesNotWrittenWhy::WriteFailed(vec![
                    "create output tar".into(),
                ])));
            assert_eq!(
                rec.left_behind.and_then(|l| l.fixes),
                Some(hcore::events::FixesData::NotWritten {
                    reason: why.to_string(),
                    detail: Vec::new(),
                    cause: Some(why.cause()),
                }),
                "{why:?}"
            );
        }

        let plain = of(&exited().context(slot(None)));
        let left = plain.left_behind.expect("left behind");
        assert_eq!((left.outputs_not_kept, left.fixes), (Vec::new(), None));
        // Written fixes take no detail: there is no "not written" to put
        // it under.
        let written = of(&exited()
            .context(slot(Some(FailureFixes::Written {
                root: "/ws".into(),
                paths: vec!["a.go".into()],
                list: None,
            })))
            .context(FixesNotWrittenWhy::WriteFailed(vec!["x".into()])));
        assert!(matches!(
            written.left_behind.and_then(|l| l.fixes),
            Some(hcore::events::FixesData::Written { .. })
        ));
    }

    /// With `fixes.txt` kept, the record names the first
    /// [`FIXES_PATHS_CAP`](hcore::events::FIXES_PATHS_CAP) paths and counts
    /// the rest. Without it, every path stays for the restore hint.
    #[test]
    fn fixes_paths_capped_when_the_list_is_kept() {
        let cap = hcore::events::FIXES_PATHS_CAP;
        let paths: Vec<String> = (0..cap + 7).map(|i| format!("f{i:03}.go")).collect();
        for list in [Some(std::path::PathBuf::from("/slot/fixes.txt")), None] {
            let slot = FailureSlot {
                fixes: Some(FailureFixes::Written {
                    root: "/ws".into(),
                    paths: paths.clone(),
                    list: list.clone(),
                }),
                ..FailureSlot::default()
            };
            let e = anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))))
                .context(slot);
            let rec = of(&e);
            let Some(hcore::events::FixesData::Written {
                paths: got,
                paths_more,
                ..
            }) = rec.left_behind.and_then(|l| l.fixes)
            else {
                panic!("fixes written");
            };
            if list.is_some() {
                assert_eq!(got.len(), cap);
                assert_eq!(got.first().map(String::as_str), Some("f000.go"));
                assert_eq!(paths_more, 7);
            } else {
                assert_eq!(got.len(), cap + 7, "no list: every path stays");
                assert_eq!(paths_more, 0);
            }
        }
    }

    #[test]
    fn typed_facts_survive_compaction_sandbox() {
        let slot = FailureSlot::default().with_sandbox(Some(SandboxFate::Kept("/sb/t".into())));
        let rec = of(&anyhow::anyhow!("boom").context(slot));
        let left = rec.left_behind.expect("left behind");
        assert_eq!(left.sandbox.as_deref(), Some("/sb/t (kept)"));
    }

    /// Another request's recorded failure keeps its own facts, marked as
    /// surfaced, and is scrubbed again with this request's values.
    #[test]
    fn typed_facts_survive_compaction_surface_top() {
        let secret = "tok-0123456789abcdef";
        let mut inner = FailureRecord::new(Diagnostic::new(
            Stage::Run,
            format!("auth {secret} refused"),
        ));
        inner.exit = Some(ExitData {
            code: Some(3),
            signal: None,
            status: "exit status: 3".into(),
        });
        inner.failed_in = FailedIn::Exec;
        let tf = TargetFailure::new(addr("//q:inner")).with_record(Arc::new(inner));
        let e = anyhow::Error::new(tf).context("calling //q:inner");
        let rec = compact(
            &e,
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new([secret.to_owned()]),
        );
        assert!(rec.surface_top);
        assert_eq!(rec.exit.and_then(|x| x.code), Some(3));
        assert_eq!(rec.failed_in, FailedIn::Exec);
        assert_eq!(rec.diagnostic.message, "auth [redacted] refused");
    }

    /// The secret lies across the message cap and a cause's cap. Cut first, its
    /// start would stay before the cut, where no scrub sees a whole secret.
    /// Scrubbed first, nothing of it stays.
    #[test]
    fn scrub_before_truncate_secret_across_the_cut() {
        let secret = "SECRET-0123456789-abcdefghijklmnop";
        let message = format!(
            "{}{secret}{}",
            "x".repeat(MESSAGE_CAP - 16),
            "y".repeat(100)
        );
        let cause = format!("{}{secret}{}", "c".repeat(CAUSE_CAP - 16), "z".repeat(100));
        let e = || -> anyhow::Error {
            anyhow::Error::new(MultiError(vec![anyhow::anyhow!(cause.clone())]))
                .context(message.clone())
        };
        let leaks = |rec: &FailureRecord| -> Vec<String> {
            let texts = std::iter::once(&rec.diagnostic.message).chain(&rec.causes);
            texts
                .flat_map(|t| {
                    (8..=secret.len())
                        .filter_map(|n| secret.get(..n))
                        .filter(|p| t.contains(p))
                        .map(|p| format!("{p:?} in {} bytes", t.len()))
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        // The fixture can fail: unscrubbed, a prefix stays after each cut.
        let raw = of(&e());
        assert!(raw.diagnostic.message.len() <= MESSAGE_CAP);
        assert_eq!(
            leaks(&raw).len(),
            2 * (16 - '…'.len_utf8() - 8 + 1),
            "{:?}",
            leaks(&raw)
        );

        let rec = compact(
            &e(),
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new([secret.to_owned()]),
        );
        assert_eq!(leaks(&rec), Vec::<String>::new());
        assert!(rec.diagnostic.message.contains("[redacted]"));
        assert!(rec.causes.first().is_some_and(|c| c.contains("[redacted]")));
        assert!(rec.diagnostic.truncated);
    }

    /// A secret put in every text field of a record is in none of them once
    /// the record is compacted.
    #[test]
    fn scrub_reaches_every_text_field() {
        let secret = "PLANTED-SECRET-0123456789";
        let s = |what: &str| format!("{what} {secret} {what}");
        let mut d = Diagnostic::new(Stage::Run, s("message"));
        d.addr = Some(s("addr"));
        d.snippet = Some(s("snippet"));
        d.plugin = Some(s("plugin"));
        d.location = Some(hcore::diagnostic::SourceLoc {
            file: s("file"),
            at: Some(hcore::diagnostic::LineCol { line: 1, col: 1 }),
            stale: false,
        });
        d = d.with_hint(Hint::new(HintKind::Other, s("hint")));
        let mut inner = FailureRecord::new(d);
        inner.causes = vec![s("cause")];
        inner.message_without_end = Some(s("without_end"));
        inner.frozen_diff = Some(FrozenDiff::from_iter([DiffLine::new(
            DiffOp::Added,
            s("diff"),
        )]));
        inner.exit = Some(ExitData {
            code: None,
            signal: None,
            status: s("status"),
        });
        inner.log = Some(LogRef {
            path: None,
            fill_id: None,
            lines: 1,
            memory_tail: Some(s("tail")),
        });
        // The fixture can fail: every field holds the secret at the start.
        let planted = format!("{inner:?}").matches(secret).count();
        assert_eq!(planted, 11, "{inner:?}");

        let tf = TargetFailure::new(addr("//p:t")).with_record(Arc::new(inner));
        let rec = compact(
            &anyhow::Error::new(tf),
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new([secret.to_owned()]),
        );
        // `Debug` prints every field, `memory_tail` (never serialized)
        // included.
        let all = format!("{rec:?}");
        assert!(!all.contains(secret), "{all}");
        assert_eq!(all.matches("[redacted]").count(), planted, "{all}");
    }

    /// The scrubber is built once per `Scrub`, and again after a change, which
    /// it then covers.
    #[test]
    fn needles_built_once_and_rebuilt_on_change() {
        let mut s = Scrub::new(["hunter2-hunter2".to_owned()]);
        let first = s.needles().expect("needles");
        assert!(Arc::ptr_eq(&first, &s.needles().expect("needles")));
        s.extend(["another-secret".to_owned()]);
        assert!(!Arc::ptr_eq(&first, &s.needles().expect("needles")));
        assert_eq!(
            s.apply("another-secret hunter2-hunter2"),
            "[redacted] [redacted]"
        );
    }

    /// The process's table has its forms already. Encoded once more, each of
    /// its values would be searched for dozens of times.
    #[test]
    fn the_live_table_is_not_encoded_again() {
        let live = Needles::new(["hunter2/hunter2", "hunter2%2Fhunter2"]).expect("needles");
        let mut s = Scrub::default();
        s.extend_live(Some(&live));
        assert_eq!(s.needles().expect("needles").len(), live.len());
        assert_eq!(s.values().count(), 0);
        let mut both = Scrub::new(["another-secret".to_owned()]);
        both.extend_from(&s);
        let text = "another-secret hunter2%2Fhunter2";
        assert_eq!(both.apply(text), "[redacted] [redacted]");
    }

    /// A scrub with nothing to scrub returns the text uncopied.
    #[test]
    fn nothing_to_scrub_is_not_copied() {
        let text = "no secret here";
        assert!(matches!(
            Scrub::new(Vec::<String>::new()).apply(text),
            Cow::Borrowed(t) if std::ptr::eq(t, text)
        ));
        assert!(matches!(
            Scrub::new(["hunter2-hunter2".to_owned()]).apply("hunter2-hunter2"),
            Cow::Owned(t) if t == "[redacted]"
        ));
    }

    #[test]
    fn scrub_debug_never_prints_a_value() {
        let s = Scrub::new(["hunter2-hunter2".to_owned()]);
        assert_eq!(format!("{s:?}"), "Scrub(1 values)");
    }

    /// The stage: the diagnostic's, else the innermost stage frame, else the
    /// culprit's kind.
    #[test]
    fn stage_falls_back_from_frame_to_culprit() {
        let e = anyhow::anyhow!("boom");
        assert_eq!(of(&e).diagnostic.stage, Stage::Run);
        let file = Culprit::File(Arc::from("p/BUILD"));
        let rec = compact(&e, &file, &addr("//p:t"), &Scrub::default());
        assert_eq!(rec.diagnostic.stage, Stage::Eval);
        assert_eq!((rec.addr, rec.file.as_deref()), (None, Some("p/BUILD")));
        let framed = hplugin::diagnostic::with_stage(
            anyhow::anyhow!("boom"),
            hplugin::diagnostic::Boundary::GetDef,
            &addr("//p:t"),
        );
        let rec = of(&framed);
        assert_eq!(rec.diagnostic.stage, Stage::Parse);
        assert_eq!(rec.diagnostic.message, "boom");
    }

    /// `n` sources of `//auth:tok`, none applying, as the credentials
    /// boundary of `//p:t` raises them.
    fn no_source_applies(n: usize, skipped: impl Fn(usize) -> String) -> anyhow::Error {
        use crate::engine::credential::WalkStep;
        let walk = (0..n)
            .map(|index| WalkStep {
                index,
                label: format!("env(TOKEN_{index})"),
                skipped: Some(skipped(index)),
                hint: format!("set TOKEN_{index} in this environment"),
                sign_in_repairs: false,
            })
            .collect();
        hplugin::diagnostic::with_stage(
            anyhow::Error::new(NoApplicableSourceError {
                addr: addr("//auth:tok"),
                walk,
            }),
            hplugin::diagnostic::Boundary::Credentials,
            &addr("//p:t"),
        )
    }

    /// A credential none of whose sources applies is typed in the record. Its
    /// walk has one source per step, the fix of each skip is a hint of kind
    /// `credential_source`, and the boundary is `credentials`. The message is
    /// only its sentence, which names the credential once. A probe's words are
    /// scrubbed like any other text.
    #[test]
    fn credential_walk_is_typed_and_the_message_says_its_address_once() {
        let e = no_source_applies(3, |i| match i {
            1 => "file holds hunter2-hunter2, not a token".to_owned(),
            _ => format!("TOKEN_{i} unset"),
        });
        let rec = compact(
            &e,
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new(["hunter2-hunter2".to_owned()]),
        );
        assert_eq!(rec.boundary.as_deref(), Some("credentials"));
        assert_eq!(
            rec.diagnostic.message,
            "credential //auth:tok — no source applies here"
        );
        let walk = rec.credential_walk.as_ref().expect("walk typed");
        assert_eq!((walk.addr.as_str(), walk.more), ("//auth:tok", 0));
        let sources: Vec<(u32, &str, bool, Option<&str>, &str)> = walk
            .sources
            .iter()
            .map(|s| {
                (
                    s.index,
                    s.source.as_str(),
                    s.chosen,
                    s.skipped.as_deref(),
                    s.hint.as_str(),
                )
            })
            .collect();
        assert_eq!(
            sources,
            [
                (
                    0,
                    "env(TOKEN_0)",
                    false,
                    Some("TOKEN_0 unset"),
                    "set TOKEN_0 in this environment"
                ),
                (
                    1,
                    "env(TOKEN_1)",
                    false,
                    Some("file holds [redacted], not a token"),
                    "set TOKEN_1 in this environment"
                ),
                (
                    2,
                    "env(TOKEN_2)",
                    false,
                    Some("TOKEN_2 unset"),
                    "set TOKEN_2 in this environment"
                ),
            ]
        );
        let hints: Vec<(HintKind, &str)> = rec
            .diagnostic
            .hints
            .iter()
            .map(|h| (h.kind, h.text.as_str()))
            .collect();
        assert_eq!(
            hints,
            (0..3)
                .map(|i| (HintKind::CredentialSource, walk.sources[i].hint.as_str()))
                .collect::<Vec<_>>()
        );
        // Said once: not in a cause, nor a context over the walk.
        let all = serde_json::to_string(&rec).expect("json");
        assert!(!all.contains("hunter2"), "{all}");
        let said = std::iter::once(&rec.diagnostic.message)
            .chain(&rec.causes)
            .map(|t| t.matches("//auth:tok").count())
            .sum::<usize>();
        assert_eq!(said, 1, "{:?} {:?}", rec.diagnostic.message, rec.causes);
        assert!(
            !rec.diagnostic.message.contains("skipped") && rec.causes.is_empty(),
            "the walk is not text: {rec:?}"
        );
    }

    /// A run refused because it has no route to the client is typed in the
    /// record: the credential, the component, the endpoint and its kind, the
    /// runner and the runner's reason. The runner's words are scrubbed like
    /// any other text.
    #[test]
    fn a_refusal_for_want_of_a_route_is_typed_and_scrubbed() {
        let e = hplugin::diagnostic::with_stage(
            anyhow::Error::new(ClientUnreachable {
                target: addr("//p:t"),
                credential: addr("//auth:tok"),
                component: "p.listening".to_owned(),
                endpoint: hexecrunner::client::ClientEndpoint::HelperSocket {
                    path: "/h/helper.sock".into(),
                    command: "/bin/heph".into(),
                },
                runner: addr("//r:remote"),
                reason: "it said hunter2-hunter2".to_owned(),
                hint: "present it another way".to_owned(),
            }),
            hplugin::diagnostic::Boundary::Credentials,
            &addr("//p:t"),
        );
        let rec = compact(
            &e,
            &target("//p:t"),
            &addr("//p:t"),
            &Scrub::new(["hunter2-hunter2".to_owned()]),
        );
        assert_eq!(rec.boundary.as_deref(), Some("credentials"));
        assert_eq!(
            rec.client_unreachable,
            Some(ClientUnreachableData {
                credential: "//auth:tok".to_owned(),
                component: "p.listening".to_owned(),
                kind: ClientUnreachableData::HELPER_SOCKET.to_owned(),
                endpoint: "/h/helper.sock".to_owned(),
                runner: "//r:remote".to_owned(),
                reason: "it said [redacted]".to_owned(),
            })
        );
        let all = serde_json::to_string(&rec).expect("json");
        assert!(!all.contains("hunter2"), "{all}");
        assert!(
            rec.diagnostic.message.ends_with("present it another way"),
            "{}",
            rec.diagnostic.message
        );
        assert_eq!(of(&anyhow::anyhow!("boom")).client_unreachable, None);
    }

    /// A target that needs a feature its plugin lacks is typed in the record,
    /// from the error and not from its words. What the plugin wrote is cut,
    /// escaped and scrubbed. A record of an older heph, without the field,
    /// still reads.
    #[test]
    fn a_feature_that_is_absent_is_typed_and_scrubbed() {
        let lacks = |feature: &str| {
            let refused = TargetLacks {
                plugin: "acme".to_owned(),
                version: Some("1.4.0".to_owned()),
                host: Some("text.lines".to_owned()),
                feature: feature.to_owned(),
                reason: hplugin_abi::agree::Reason::PluginLacksFeature,
                upgrade: Some(hplugin_abi::feature::Side::Plugin),
                message: "words that name nothing".to_owned(),
            };
            let e = anyhow::anyhow!("a cause")
                .context(refused)
                .context("around");
            let scrub = Scrub::new(["hunter2-hunter2".to_owned()]);
            let rec = compact(&e, &target("//p:t"), &addr("//p:t"), &scrub);
            rec.plugin_feature_absent.expect("typed")
        };
        assert_eq!(
            lacks("driver.x"),
            PluginFeatureAbsentData {
                plugin: "acme".to_owned(),
                version: Some("1.4.0".to_owned()),
                host: Some("text.lines".to_owned()),
                feature: "driver.x".to_owned(),
                reason: "plugin_lacks_feature".to_owned(),
                upgrade: Some("plugin".to_owned()),
            }
        );
        assert_eq!(lacks("a hunter2-hunter2").feature, "a [redacted]");
        assert!(!lacks("\u{1b}[2J").feature.contains('\u{1b}'));
        assert!(lacks(&"x".repeat(1 << 16)).feature.len() <= CAUSE_CAP);

        let before = of(&anyhow::anyhow!("boom"));
        assert_eq!(before.plugin_feature_absent, None);
        let json = serde_json::to_string(&before).expect("json");
        assert!(!json.contains("plugin_feature_absent"), "{json}");
        // A field a newer heph adds is ignored, and the rest of the record is
        // read. An older heph does the same with this field.
        let newer = json.replacen('{', r#"{"of_a_newer_heph": {"plugin": "acme"}, "#, 1);
        let read: FailureRecord = serde_json::from_str(&newer).expect("ignored");
        assert_eq!(read, before);
    }

    /// The walk keeps [`WALK_SOURCES_CAP`] sources and counts the rest. A
    /// record over [`RECORD_CAP`] drops sources from the end, and counts them
    /// too.
    #[test]
    fn credential_walk_caps_sources_and_counts_the_rest() {
        let rec = of(&no_source_applies(WALK_SOURCES_CAP + 4, |i| {
            format!("TOKEN_{i} unset")
        }));
        let walk = rec.credential_walk.as_ref().expect("walk");
        assert_eq!((walk.sources.len(), walk.more), (WALK_SOURCES_CAP, 4));
        assert_eq!(
            walk.sources.last().map(|s| s.index),
            Some(count(WALK_SOURCES_CAP - 1))
        );
        assert!(rec.diagnostic.truncated);

        let rec = of(&no_source_applies(WALK_SOURCES_CAP, |i| {
            format!("{i}{}", "x".repeat(CAUSE_CAP * 2))
        }));
        assert!(rec.text_len() <= RECORD_CAP, "{}", rec.text_len());
        let walk = rec.credential_walk.as_ref().expect("walk");
        assert!(
            walk.sources.len() < WALK_SOURCES_CAP,
            "{}",
            walk.sources.len()
        );
        assert_eq!(
            walk.sources.len() + usize::try_from(walk.more).expect("more"),
            WALK_SOURCES_CAP
        );
        assert!(
            walk.sources
                .iter()
                .all(|s| s.skipped.as_ref().is_some_and(|w| w.len() <= CAUSE_CAP))
        );
    }

    /// Whether the location is in the culprit file is decided from the paths as
    /// resolved, before the scrub. A secret in the path is scrubbed from the
    /// location's file but not from the culprit's, and the record still says
    /// that they are the same file. For another file, or a target culprit, it
    /// does not.
    #[test]
    fn location_is_culprit_file_is_decided_before_the_scrub() {
        let path = "d/hunter2-hunter2/BUILD";
        let raised = |file: &str| {
            anyhow::Error::new(Diagnostic::new(Stage::Eval, "bad").with_location(
                hcore::diagnostic::SourceLoc::file_only(file.to_owned()).expect("loc"),
            ))
        };
        let scrub = Scrub::new(["hunter2-hunter2".to_owned()]);
        let file = Culprit::File(Arc::from(path));

        let rec = compact(&raised(path), &file, &addr("//d:t"), &scrub);
        assert_eq!(rec.file.as_deref(), Some(path));
        let loc = rec.diagnostic.location.as_ref().expect("location");
        assert_eq!(loc.file, "d/[redacted]/BUILD");
        assert!(rec.location_is_culprit_file, "{rec:?}");

        let other = compact(&raised("d/other.bzl"), &file, &addr("//d:t"), &scrub);
        assert!(!other.location_is_culprit_file, "{other:?}");
        let of_target = compact(&raised(path), &target("//d:t"), &addr("//d:t"), &scrub);
        assert!(!of_target.location_is_culprit_file, "{of_target:?}");
    }

    /// A dependent blamed for an input that does not exist failed at link,
    /// although the innermost frame is the input's `get_def`. The input's own
    /// not-found (no `MissingDep` names it) stays a parse failure.
    #[test]
    fn missing_dep_is_the_declarers_link_failure() {
        use hplugin::diagnostic::{Boundary, with_stage};
        let missing = || {
            with_stage(
                anyhow::Error::new(hplugin::error::TargetNotFoundError {
                    addr: addr("//d:missing"),
                }),
                Boundary::GetDef,
                &addr("//d:missing"),
            )
        };
        let e = with_stage(
            missing().context(MissingDep {
                dep: addr("//d:missing"),
                declarer: addr("//d:t"),
                option: Some("deps"),
                at: hcore::diagnostic::SourceLoc::checked("d/defs".to_owned(), 4, 5)
                    .ok()
                    .map(|loc| hplugin::provider::DeclAt {
                        loc,
                        changed: false,
                    }),
            }),
            Boundary::GetDef,
            &addr("//d:t"),
        );
        let rec = compact(&e, &target("//d:t"), &addr("//d:t"), &Scrub::default());
        assert_eq!(rec.diagnostic.stage, Stage::Link);
        // The declaration the message names is the record's location.
        let at = rec.diagnostic.location.as_ref().expect("a location");
        assert_eq!(at.to_string(), "d/defs:4:5");
        assert!(
            rec.diagnostic.message.contains("declared at d/defs:4:5"),
            "{}",
            rec.diagnostic.message
        );
        let rec = compact(
            &missing(),
            &target("//d:other"),
            &addr("//d:other"),
            &Scrub::default(),
        );
        assert_eq!(rec.diagnostic.stage, Stage::Parse);
    }

    /// In `//a:root → //b:x → //c:y`, `//c:y` declares `//d:missing`. The
    /// declarer's message is only its `MissingDep`'s words. No dependent's
    /// `InputDefFailed` puts its `origin_id` (`dep|lib`) or `//c:y` before
    /// them. The not-found under them says the same, so it does not follow
    /// them (`: target not found: //d:missing`).
    #[test]
    fn a_missing_dep_message_is_its_own_words_once() {
        use hplugin::diagnostic::{Boundary, with_stage};
        use hplugin::error::{InputDefFailed, TargetNotFoundError};
        let missing = MissingDep {
            dep: addr("//d:missing"),
            declarer: addr("//c:y"),
            option: Some("deps"),
            at: None,
        };
        let said = missing.to_string();
        assert!(
            said.starts_with("//c:y depends on //d:missing, which no provider defines (`deps`, "),
            "{said}"
        );
        let input = |e: anyhow::Error, input: &str, declarer: &str| {
            // Returned through a memoizer cell that another waiter also holds.
            let arc = Arc::new(e);
            let waiter = Arc::clone(&arc);
            let shared = hcore::hmemoizer::unwrap_arc_err(arc);
            drop(waiter);
            with_stage(
                shared.context(InputDefFailed {
                    input: addr(input),
                    declarer: addr(declarer),
                    origin_id: "dep|lib".to_owned(),
                }),
                Boundary::GetDef,
                &addr(declarer),
            )
        };
        let e = with_stage(
            anyhow::Error::new(TargetNotFoundError {
                addr: addr("//d:missing"),
            }),
            Boundary::GetDef,
            &addr("//d:missing"),
        )
        .context(missing);
        let e = with_stage(e, Boundary::GetDef, &addr("//c:y"));
        let e = input(input(e, "//c:y", "//b:x"), "//b:x", "//a:root");
        let rec = compact(&e, &target("//c:y"), &addr("//a:root"), &Scrub::default());
        assert_eq!(rec.diagnostic.message, said);
        assert_eq!(
            rec.missing_dep.as_ref().map(|m| m.dep.as_str()),
            Some("//d:missing")
        );
    }

    /// An invocation ID in use carries the typed `fresh_invocation_id` hint,
    /// found by type: on its own, under a context, and behind a memoizer's
    /// shared wrapper, as a run's chain carries it.
    #[test]
    fn an_invocation_in_use_hints_a_fresh_id() {
        use crate::engine::invoke::InvocationInUse;
        use crate::engine::invoke_sandbox::InvocationId;
        let in_use = || InvocationInUse {
            addr: addr("//p:t"),
            invocation: InvocationId::new("sess-1").expect("id"),
            holder_pid: Some(42),
            holder_session: None,
        };
        for e in [
            anyhow::Error::new(in_use()),
            anyhow::Error::new(in_use()).context("invoke //p:t"),
            hcore::hmemoizer::nest(anyhow::Error::new(in_use())).context("invoke //p:t"),
        ] {
            let rec = of(&e);
            let hints: Vec<_> = rec
                .diagnostic
                .hints
                .iter()
                .filter(|h| h.kind == HintKind::FreshInvocationId)
                .collect();
            assert_eq!(hints.len(), 1, "{e:#}: {:?}", rec.diagnostic.hints);
            assert!(hints[0].text.contains("stop pid 42"), "{:?}", hints[0]);
        }
    }

    /// The location of a missing dep is `stale` in the JSON output when the
    /// file that declares the dep changed since evaluation. Otherwise it is
    /// not.
    #[test]
    fn a_missing_dep_in_a_changed_file_is_located_stale() {
        use hplugin::diagnostic::{Boundary, with_stage};
        for changed in [false, true] {
            let e = with_stage(
                anyhow::Error::new(hplugin::error::TargetNotFoundError {
                    addr: addr("//d:missing"),
                })
                .context(MissingDep {
                    dep: addr("//d:missing"),
                    declarer: addr("//d:t"),
                    option: Some("deps"),
                    at: hcore::diagnostic::SourceLoc::checked("d/defs".to_owned(), 4, 5)
                        .ok()
                        .map(|loc| hplugin::provider::DeclAt { loc, changed }),
                }),
                Boundary::GetDef,
                &addr("//d:t"),
            );
            let rec = compact(&e, &target("//d:t"), &addr("//d:t"), &Scrub::default());
            let at = rec.diagnostic.location.as_ref().expect("a location");
            assert_eq!(at.stale, changed, "{at:?}");
        }
    }

    /// When signing in to a credential did not repair it, no frame's hint
    /// offers its sign-in again: not a failed acquisition's, not that of a
    /// source that needs a sign-in, not that of lapsed material. The marker's
    /// own hint takes its place. A parent credential's sign-in is still
    /// offered, and without the marker every frame offers its own.
    #[test]
    fn signed_in_and_still_fails_drops_only_that_credentials_sign_in_hints() {
        use crate::engine::credential::{
            AcquireFailed, AuthRequiredError, CredentialLapsed, LapseCause, SignedInAndStillFails,
        };
        let me = addr("//auth:me");
        let parent = addr("//auth:parent");
        let login = |a: &Addr| Hint::new(HintKind::Other, format!("run `heph auth login {a}`"));
        let still = SignedInAndStillFails {
            credential: me.clone(),
            source: "exec(tool)".to_owned(),
        };
        let failed = |a: &Addr| AcquireFailed {
            addr: a.clone(),
            source: "exec(tool)".to_owned(),
            sign_in: true,
            remember: false,
        };
        let lapsed = CredentialLapsed {
            credential: me.clone(),
            consumer: me.clone(),
            source_index: 0,
            source: "exec(tool)".to_owned(),
            source_hint: None,
            left: None,
            waited: std::time::Duration::ZERO,
            cause: LapseCause::LapsedWhenGot,
            sign_in: true,
        };
        let required = |a: &Addr| AuthRequiredError {
            addr: a.clone(),
            source: "exec(tool)".to_owned(),
            login: Vec::new(),
            remember: false,
            reason: None,
        };

        // Each frame for the credential signed in to.
        for e in [
            anyhow::anyhow!("exit 1").context(failed(&me)),
            anyhow::Error::new(lapsed.clone()),
            anyhow::Error::new(required(&me)),
        ] {
            let without = chain_hints(&e);
            assert!(without.contains(&login(&me)), "{without:?}");
            let hints = chain_hints(&e.context(still.clone()));
            assert!(!hints.contains(&login(&me)), "{hints:?}");
            assert!(hints.contains(&still.hint()), "{hints:?}");
        }

        // A parent the source needs, under the credential's own failure. It is
        // one level down, as the shared error of its own acquisition is:
        // anyhow cannot tell apart two contexts of one type on one level.
        for e in [
            hcore::hmemoizer::nest(anyhow::anyhow!("exit 1").context(failed(&parent)))
                .context(failed(&me)),
            anyhow::Error::new(required(&parent)),
        ] {
            let hints = chain_hints(&e.context(still.clone()));
            assert!(hints.contains(&login(&parent)), "{hints:?}");
            assert!(!hints.contains(&login(&me)), "{hints:?}");
        }
    }
}
