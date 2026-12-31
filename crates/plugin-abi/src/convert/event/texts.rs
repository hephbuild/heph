//! The texts of an event that can hold a secret.

use super::fields;
use crate::protocol::pb;
use pb::build_event::Kind;
use pb::cache_outcome::{Miss, Outcome};
use pb::selection_incomplete::{Example, Gap};
use pb::target_end::{self, Cancelled, Skipped, outcome::Kind as End};

/// Every text of `event` that heph removes secrets from, whoever wrote it. An event has none unless
/// something went wrong.
///
/// The other texts stay as they are, because a hook looks things up by them:
///
/// - addresses;
/// - the names of what the user has configured (a pool, a driver, a provider, a cache, an output
///   group);
/// - the paths of a failed run's log and outputs, which heph made.
pub fn texts_mut(event: &mut pb::BuildEvent) -> Vec<&mut String> {
    let fields!(pb::BuildEvent {
        at_unix_ms: _,
        for_cache_credential: _,
        kind,
    }) = event;
    let Some(kind) = kind else {
        return Vec::new();
    };
    match kind {
        Kind::SelectionIncomplete(m) => {
            let fields!(pb::SelectionIncomplete { skipped: _, gaps }) = &mut **m;
            let examples = gaps.iter_mut().flat_map(|gap| {
                let fields!(Gap {
                    provider: _,
                    count: _,
                    examples
                }) = gap;
                examples
            });
            let texts = examples.flat_map(|example| {
                let fields!(Example { scope, cause }) = example;
                scope.iter_mut().chain(cause)
            });
            texts.collect()
        }
        Kind::TargetEnd(m) => {
            let fields!(pb::TargetEnd { addr: _, outcome }) = &mut **m;
            let kind = outcome.as_option_mut().and_then(|outcome| {
                let fields!(target_end::Outcome { kind }) = outcome;
                kind.as_mut()
            });
            match kind {
                Some(End::Failed(failure)) => failure_texts(failure),
                Some(End::Skipped(m)) => {
                    let fields!(Skipped { culprit: _, file }) = &mut **m;
                    file.iter_mut().collect()
                }
                Some(End::Cancelled(m)) => {
                    let fields!(Cancelled {
                        culprit: _,
                        message
                    }) = &mut **m;
                    message.iter_mut().collect()
                }
                Some(End::Succeeded(_) | End::FailedAgain(_) | End::NotBuilt(_)) | None => {
                    Vec::new()
                }
            }
        }
        Kind::FileFailed(m) => {
            let fields!(pb::FileFailed {
                file,
                entry: _,
                failure
            }) = &mut **m;
            let failure = failure.as_option_mut().map(failure_texts);
            file.iter_mut()
                .chain(failure.into_iter().flatten())
                .collect()
        }
        Kind::CacheOutcome(m) => {
            let fields!(pb::CacheOutcome { addr: _, outcome }) = &mut **m;
            match outcome {
                Some(Outcome::Miss(m)) => {
                    let fields!(Miss {
                        reason,
                        gone_host_path
                    }) = &mut **m;
                    reason.iter_mut().chain(gone_host_path).collect()
                }
                Some(Outcome::Hit(_)) | None => Vec::new(),
            }
        }
        Kind::RemoteCacheDisabled(m) => {
            let fields!(pb::RemoteCacheDisabled {
                cache: _,
                credential: _,
                cause: _,
                reason,
                remedy
            }) = &mut **m;
            reason.iter_mut().chain(remedy).collect()
        }
        // Only addresses, names, numbers and words of a closed set.
        Kind::BuildConfig(_)
        | Kind::TargetsMatched(_)
        | Kind::FamiliesSkipped(_)
        | Kind::TargetStart(_)
        | Kind::TargetOutputs(_)
        | Kind::ExecuteStart(_)
        | Kind::ExecuteEnd(_)
        | Kind::CacheLookup(_)
        | Kind::CacheHitRebuilt(_)
        | Kind::LocalCacheWriteStart(_)
        | Kind::LocalCacheWriteEnd(_)
        | Kind::RemoteCacheReadStart(_)
        | Kind::RemoteCacheReadEnd(_)
        | Kind::RemoteCacheWriteStart(_)
        | Kind::RemoteCacheWriteEnd(_)
        | Kind::CacheCredentialWaitStart(_)
        | Kind::CacheCredentialWaitEnd(_)
        | Kind::ResultLockWaitStart(_)
        | Kind::ResultLockWaitEnd(_)
        | Kind::AdmissionWaitStart(_)
        | Kind::AdmissionWaitEnd(_)
        | Kind::PoolUsage(_)
        | Kind::ScratchLockWaitStart(_)
        | Kind::ScratchLockWaitEnd(_)
        | Kind::ScratchPrepareStart(_)
        | Kind::ScratchPrepareEnd(_) => Vec::new(),
    }
}

fn failure_texts(failure: &mut pb::Failure) -> Vec<&mut String> {
    let fields!(pb::Failure {
        diagnostic,
        causes,
        more_causes: _,
        path: _,
        phase: _,
        exit: _,
        exit_text,
        timed_out: _,
        outputs_dir: _,
        log: _,
    }) = failure;
    let mut texts: Vec<_> = causes.iter_mut().chain(exit_text).collect();
    if let Some(diagnostic) = diagnostic.as_option_mut() {
        let fields!(pb::Diagnostic {
            message,
            location,
            snippet,
            hints,
            stage: _,
            plugin,
            truncated: _,
            restates_source: _,
        }) = diagnostic;
        let file = location.as_option_mut().and_then(|it| it.file.as_mut());
        let hints = hints.iter_mut().filter_map(|hint| hint.text.as_mut());
        texts.extend(message.iter_mut().chain(snippet).chain(plugin));
        texts.extend(file.into_iter().chain(hints));
    }
    texts
}
