//! What a hook is told (`event.proto`, and `EventsRequest` in `hook.proto`).
//!
//! Only heph writes events, and only a plugin reads them. A plugin reads them
//! into heph's own types, so a hook written for those types keeps working.
//!
//! Nothing here can fail, because an error would lose the events around it. An
//! event is left out if one side does not know it, or if it lacks a required
//! field. An optional field that can't be sent or read is left out alone.
//!
//! heph's types hold most addresses, and some closed sets of words, as text.
//! The messages hold them typed. A text that heph itself can't read as an
//! address, or a word that is not in the set, is left out too.
//!
//! Some fields of the types that a hook reads hold less than heph's own:
//!
//! - A field that the schema does not have is empty, zero, `None` or `Unknown`.
//! - When something other than a target or a file fails, the reason is not sent.
//!   The `error` of an `ExecuteEnd` and of similar events is one fixed text.
//! - When a target did not itself fail, its `error` is a text made here.

mod end;
mod texts;

pub use texts::texts_mut;

use super::addr::{addr_from_pb, addr_to_pb};
use crate::protocol::pb;
use buffa::{EnumValue, Enumeration, MessageField, ProtoBox};
use hcore::capacity::{CPU, MICROS_PER_CPU, Unit};
use hcore::events::{
    BuildEvent, BuildEventKind as Event, CacheDisablePhase, CacheHitKind, CacheOutcomeKind,
    CredentialWaitOutcome, FetchScope, OutputGroupSummary, SelectionGap, SelectionGapExample,
    YieldingToData,
};
use hmodel::htaddr::{Addr, parse_addr};
use pb::build_event::Kind;
use std::collections::BTreeMap;

/// A message built with every field named.
macro_rules! msg {
    ($($m:ident)::+ { $($field:ident $(: $value:expr)?),* $(,)? }) => {
        $($m)::+ { $($field $(: $value)?,)* __buffa_unknown_fields: Default::default() }
    };
}
/// The pattern that takes a message apart, with every field named.
macro_rules! fields {
    ($($m:ident)::+ { $($field:ident $(: $pattern:pat)?),* $(,)? }) => {
        $($m)::+ { $($field $(: $pattern)?,)* __buffa_unknown_fields: _ }
    };
}
use {fields, msg};

/// The `error` of a failed step. The schema says only that the step failed.
const STEP_FAILED: &str = "failed";

/// The events that the schema has an arm for, in their order. The caller puts at
/// most [`EVENTS_MAX`](crate::limits::EVENTS_MAX) events in one request, and
/// does not send a request that comes out empty.
pub fn events_request_to_pb<'a>(
    events: impl IntoIterator<Item = &'a BuildEvent>,
) -> pb::EventsRequest {
    msg!(pb::EventsRequest {
        events: events.into_iter().filter_map(event_to_pb).collect(),
    })
}

/// The events that this build knows, in their order.
pub fn events_request_from_pb(r: pb::EventsRequest) -> Vec<BuildEvent> {
    let fields!(pb::EventsRequest { events }) = r;
    events.into_iter().filter_map(event_from_pb).collect()
}

/// `None` for an event that isn't sent.
pub fn event_to_pb(e: &BuildEvent) -> Option<pb::BuildEvent> {
    let BuildEvent {
        at_unix_ms,
        kind,
        fetch,
    } = e;
    let for_cache_credential = match fetch {
        // An event without the field is ordinary work, whose failures count. So an event whose
        // credential can't be sent is left out.
        Some(FetchScope { credential }) => addr(credential)?,
        None => MessageField::none(),
    };
    Some(msg!(pb::BuildEvent {
        at_unix_ms: Some(*at_unix_ms),
        for_cache_credential,
        kind: Some(kind_to_pb(kind)?),
    }))
}

/// `None` for an event that this build does not know.
pub fn event_from_pb(e: pb::BuildEvent) -> Option<BuildEvent> {
    let fields!(pb::BuildEvent {
        at_unix_ms,
        for_cache_credential,
        kind
    }) = e;
    let fetch = match for_cache_credential.into_option() {
        Some(credential) => Some(FetchScope {
            credential: addr_from_pb(credential).ok()?.format(),
        }),
        None => None,
    };
    Some(BuildEvent {
        at_unix_ms: at_unix_ms?,
        kind: kind_from_pb(kind?)?,
        fetch,
    })
}

fn kind_to_pb(kind: &Event) -> Option<Kind> {
    Some(match kind {
        Event::RequestConfig {
            // The capacity of the `cpu` pool is the same number.
            max_workers: _,
            fail_fast,
            scratch_disabled,
            resources,
            units,
        } => Kind::from(msg!(pb::BuildConfig {
            fail_fast: Some(*fail_fast),
            scratch_disabled: Some(*scratch_disabled),
            pools: resources
                .iter()
                .map(|(name, capacity)| {
                    let unit = units.get(name).and_then(|unit| Unit::from_name(unit));
                    let pool = msg!(pb::Pool {
                        capacity: *capacity,
                        unit: unit.map(|unit| unit_to_pb(unit).into()),
                    });
                    (name.clone(), pool)
                })
                .collect(),
        })),
        Event::Matched { addrs, complete } => Kind::from(msg!(pb::TargetsMatched {
            targets: addrs.iter().filter_map(|a| read_addr(a)).collect(),
            complete: Some(*complete),
        })),
        Event::SelectionIncomplete { skipped, groups } => {
            Kind::from(msg!(pb::SelectionIncomplete {
                skipped: Some(count_to_pb(*skipped)),
                gaps: groups.iter().map(gap_to_pb).collect(),
            }))
        }
        Event::FamiliesSkipped { count } => Kind::from(msg!(pb::FamiliesSkipped {
            count: Some(count_to_pb(*count)),
        })),
        Event::ResultStart { addr: a } => Kind::from(msg!(pb::TargetStart { addr: addr(a)? })),
        // `..` is right here and at `FileFailed`, because the functions in `end` name every field.
        Event::ResultEnd { .. } => Kind::from(end::target_end_to_pb(kind)?),
        Event::ResultOutputs { addr: a, groups } => Kind::from(msg!(pb::TargetOutputs {
            addr: addr(a)?,
            groups: groups.iter().map(group_to_pb).collect(),
        })),
        Event::FileFailed { .. } => Kind::from(end::file_failed_to_pb(kind)?),
        Event::ExecuteStart {
            addr: a,
            driver,
            cache,
            declared: _,
            reserved,
            queued_ms,
            admitted: _,
            output_groups: _,
            log_not_streamed: _,
        } => Kind::from(msg!(pb::ExecuteStart {
            addr: addr(a)?,
            driver: Some(driver.clone()),
            cacheable: Some(*cache),
            reserved: (reserved.iter().flatten())
                .map(|(pool, amount)| (pool.clone(), *amount))
                .collect(),
            queued_ms: *queued_ms,
        })),
        Event::ExecuteEnd { addr: a, error } => Kind::from(msg!(pb::ExecuteEnd {
            addr: addr(a)?,
            succeeded: Some(error.is_none()),
        })),
        Event::LocalCacheHit { addr } => lookup_to_pb(addr, pb::CacheTier::Local, None, true)?,
        Event::LocalCacheMiss { addr } => lookup_to_pb(addr, pb::CacheTier::Local, None, false)?,
        Event::RemoteCacheHit { addr, cache } => {
            lookup_to_pb(addr, pb::CacheTier::Remote, cache.clone(), true)?
        }
        Event::RemoteCacheMiss { addr } => lookup_to_pb(addr, pb::CacheTier::Remote, None, false)?,
        Event::CacheOutcome {
            addr: a,
            outcome,
            reason,
            stale_host_path,
        } => {
            use pb::cache_outcome::{self as m, Outcome};
            let hit = |tier: pb::CacheTier| {
                Outcome::from(msg!(m::Hit {
                    tier: Some(tier.into()),
                }))
            };
            let outcome = match outcome {
                CacheOutcomeKind::LocalHit => hit(pb::CacheTier::Local),
                CacheOutcomeKind::RemoteHit => hit(pb::CacheTier::Remote),
                CacheOutcomeKind::Miss => Outcome::from(msg!(m::Miss {
                    reason: reason.clone(),
                    gone_host_path: stale_host_path.clone(),
                })),
                CacheOutcomeKind::Unknown => return None,
            };
            Kind::from(msg!(pb::CacheOutcome {
                addr: addr(a)?,
                outcome: Some(outcome),
            }))
        }
        Event::CacheHitRebuilt { addr: a, was } => Kind::from(msg!(pb::CacheHitRebuilt {
            addr: addr(a)?,
            tier: match was {
                CacheHitKind::Local => Some(pb::CacheTier::Local.into()),
                CacheHitKind::Remote => Some(pb::CacheTier::Remote.into()),
                CacheHitKind::Unknown => None,
            },
        })),
        Event::LocalCacheWriteStart { addr: a } => {
            Kind::from(msg!(pb::LocalCacheWriteStart { addr: addr(a)? }))
        }
        Event::LocalCacheWriteEnd { addr: a, error } => Kind::from(msg!(pb::LocalCacheWriteEnd {
            addr: addr(a)?,
            succeeded: Some(error.is_none()),
        })),
        Event::RemoteCacheReadStart { addr: a } => {
            Kind::from(msg!(pb::RemoteCacheReadStart { addr: addr(a)? }))
        }
        Event::RemoteCacheReadEnd { addr: a, error } => Kind::from(msg!(pb::RemoteCacheReadEnd {
            addr: addr(a)?,
            succeeded: Some(error.is_none()),
        })),
        Event::RemoteCacheWriteStart { addr: a } => {
            Kind::from(msg!(pb::RemoteCacheWriteStart { addr: addr(a)? }))
        }
        Event::RemoteCacheWriteEnd { addr: a, error } => {
            Kind::from(msg!(pb::RemoteCacheWriteEnd {
                addr: addr(a)?,
                succeeded: Some(error.is_none()),
            }))
        }
        Event::RemoteCacheDisabled {
            cache,
            credential,
            phase,
            reason,
            remedy,
        } => Kind::from(msg!(pb::RemoteCacheDisabled {
            cache: Some(cache.clone()),
            credential: addr(credential)?,
            cause: match phase {
                CacheDisablePhase::Acquire => Some(pb::CacheDisabledCause::Acquire.into()),
                CacheDisablePhase::Kind => Some(pb::CacheDisabledCause::Kind.into()),
                CacheDisablePhase::Refresh => Some(pb::CacheDisabledCause::Refresh.into()),
                CacheDisablePhase::Closure => Some(pb::CacheDisabledCause::Closure.into()),
                CacheDisablePhase::Unknown => None,
            },
            reason: Some(reason.clone()),
            remedy: remedy.clone(),
        })),
        Event::RemoteCacheCredentialWaitStart {
            addr: a,
            credential,
        } => Kind::from(msg!(pb::CacheCredentialWaitStart {
            addr: addr(a)?,
            credential: addr(credential)?,
        })),
        Event::RemoteCacheCredentialWaitEnd {
            addr: a,
            credential,
            outcome: _,
        } => Kind::from(msg!(pb::CacheCredentialWaitEnd {
            addr: addr(a)?,
            credential: addr(credential)?,
        })),
        Event::ResultLockWaitStart {
            addr: a,
            holder_pid,
            in_use_by_readers,
        } => Kind::from(msg!(pb::ResultLockWaitStart {
            addr: addr(a)?,
            holder_pid: *holder_pid,
            in_use_by_readers: in_use_by_readers.then_some(true),
        })),
        Event::ResultLockWaitEnd { addr: a } => {
            Kind::from(msg!(pb::ResultLockWaitEnd { addr: addr(a)? }))
        }
        Event::AdmissionWaitStart {
            addr: a,
            pool,
            need,
            free,
            ahead,
            removals_pending,
            yielding_to,
        } => Kind::from(msg!(pb::AdmissionWaitStart {
            addr: addr(a)?,
            pool: Some(pool.clone()),
            need: Some(*need),
            free: Some(*free),
            ahead: Some(*ahead),
            removals_pending: *removals_pending,
            yielding_to: yielding_to
                .as_ref()
                .map(|YieldingToData { pool, need }| {
                    msg!(pb::admission_wait_start::YieldingTo {
                        pool: Some(pool.clone()),
                        need: Some(*need),
                    })
                })
                .into(),
        })),
        Event::AdmissionWaitEnd { addr: a } => {
            Kind::from(msg!(pb::AdmissionWaitEnd { addr: addr(a)? }))
        }
        Event::PoolUsage {
            pool,
            held,
            // `BuildConfig` has it.
            capacity: _,
            waiting,
            removals_pending: _,
        } => Kind::from(msg!(pb::PoolUsage {
            pool: Some(pool.clone()),
            held: Some(*held),
            waiting: Some(*waiting),
        })),
        Event::ScratchLockWaitStart {
            addr: a,
            scratch,
            access,
            holder_pid,
        } => Kind::from(msg!(pb::ScratchLockWaitStart {
            addr: addr(a)?,
            scratch: addr(scratch)?,
            access: named(ACCESS, access).map(Into::into),
            holder_pid: *holder_pid,
        })),
        Event::ScratchLockWaitEnd { addr: a, scratch } => {
            Kind::from(msg!(pb::ScratchLockWaitEnd {
                addr: addr(a)?,
                scratch: addr(scratch)?,
            }))
        }
        Event::ScratchPrepareStart { addr: a, scratch } => {
            Kind::from(msg!(pb::ScratchPrepareStart {
                addr: addr(a)?,
                scratch: addr(scratch)?,
            }))
        }
        Event::ScratchPrepareEnd {
            addr: a,
            scratch,
            outcome,
            bytes,
            path_mismatch,
            // The end of the target reports it.
            error: _,
        } => Kind::from(msg!(pb::ScratchPrepareEnd {
            addr: addr(a)?,
            scratch: addr(scratch)?,
            outcome: named(OUTCOMES, outcome).map(Into::into),
            pulled_bytes: (*bytes > 0).then_some(*bytes),
            path_mismatch: path_mismatch.then_some(true),
        })),
        // Only heph's own displays show the progress of an on-demand plugin download.
        Event::PluginAssetDownloadStart { .. }
        | Event::PluginAssetDownloadProgress { .. }
        | Event::PluginAssetDownloadRetry { .. }
        | Event::PluginAssetDownloadEnd { .. }
        | Event::PluginAssetWaitStart { .. }
        | Event::PluginAssetWaitEnd { .. } => return None,
        // `..` is right here, because a hook gets none of these events.
        Event::StaleOutputChanged { .. }
        | Event::GcTargetSwept { .. }
        | Event::GcFailureLogsSwept { .. }
        | Event::GcReplacedBlobsSwept { .. }
        | Event::GcCacheDb { .. }
        | Event::CodegenExcluded { .. }
        | Event::CodegenImported { .. }
        | Event::InvocationStart { .. }
        | Event::RemoteCacheSkips { .. }
        | Event::RemoteCacheSkipped { .. }
        | Event::CredentialRefresh(_)
        | Event::Unknown => return None,
    })
}

fn kind_from_pb(kind: Kind) -> Option<Event> {
    Some(match kind {
        Kind::BuildConfig(m) => {
            let fields!(pb::BuildConfig {
                fail_fast,
                scratch_disabled,
                pools
            }) = *m;
            let mut resources = BTreeMap::new();
            let mut units = BTreeMap::new();
            for (name, fields!(pb::Pool { capacity, unit })) in pools {
                if let Some(unit) = word(unit).and_then(unit_from_pb) {
                    units.insert(name.clone(), unit.name().to_owned());
                }
                resources.insert(name, capacity);
            }
            let cpus = resources.get(CPU).copied().flatten();
            Event::RequestConfig {
                max_workers: count_from_pb(cpus.unwrap_or_default().div_ceil(MICROS_PER_CPU)),
                fail_fast: fail_fast?,
                scratch_disabled: scratch_disabled?,
                resources,
                units,
            }
        }
        Kind::TargetsMatched(m) => {
            let fields!(pb::TargetsMatched { targets, complete }) = *m;
            Event::Matched {
                addrs: texts(targets),
                complete: complete?,
            }
        }
        Kind::SelectionIncomplete(m) => {
            let fields!(pb::SelectionIncomplete { skipped, gaps }) = *m;
            Event::SelectionIncomplete {
                skipped: count_from_pb(skipped?),
                groups: gaps.into_iter().filter_map(gap_from_pb).collect(),
            }
        }
        Kind::FamiliesSkipped(m) => {
            let fields!(pb::FamiliesSkipped { count }) = *m;
            Event::FamiliesSkipped {
                count: count_from_pb(count?),
            }
        }
        Kind::TargetStart(m) => {
            let fields!(pb::TargetStart { addr }) = *m;
            Event::ResultStart { addr: text(addr)? }
        }
        Kind::TargetEnd(m) => end::target_end_from_pb(*m)?,
        Kind::TargetOutputs(m) => {
            let fields!(pb::TargetOutputs { addr, groups }) = *m;
            Event::ResultOutputs {
                addr: text(addr)?,
                groups: groups.into_iter().map(group_from_pb).collect(),
            }
        }
        Kind::FileFailed(m) => end::file_failed_from_pb(*m)?,
        Kind::ExecuteStart(m) => {
            let fields!(pb::ExecuteStart {
                addr,
                driver,
                cacheable,
                reserved,
                queued_ms
            }) = *m;
            Event::ExecuteStart {
                addr: text(addr)?,
                driver: driver?,
                cache: cacheable?,
                declared: None,
                reserved: Some(reserved.into_iter().collect()),
                queued_ms,
                admitted: None,
                output_groups: Vec::new(),
                log_not_streamed: false,
            }
        }
        Kind::ExecuteEnd(m) => {
            let fields!(pb::ExecuteEnd { addr, succeeded }) = *m;
            Event::ExecuteEnd {
                addr: text(addr)?,
                error: step_error(succeeded?),
            }
        }
        Kind::CacheLookup(m) => {
            let fields!(pb::CacheLookup {
                addr,
                tier,
                cache,
                found
            }) = *m;
            let addr = text(addr)?;
            match (word(tier)?, found?) {
                (pb::CacheTier::Local, true) => Event::LocalCacheHit { addr },
                (pb::CacheTier::Local, false) => Event::LocalCacheMiss { addr },
                (pb::CacheTier::Remote, true) => Event::RemoteCacheHit { addr, cache },
                (pb::CacheTier::Remote, false) => Event::RemoteCacheMiss { addr },
                (pb::CacheTier::CACHE_TIER_UNSPECIFIED, _) => return None,
            }
        }
        Kind::CacheOutcome(m) => {
            use pb::cache_outcome::{self as m, Outcome};
            let fields!(pb::CacheOutcome { addr, outcome }) = *m;
            let (outcome, reason, stale_host_path) = match outcome? {
                Outcome::Hit(hit) => {
                    let fields!(m::Hit { tier }) = *hit;
                    let kind = match hit_from_pb(tier) {
                        CacheHitKind::Local => CacheOutcomeKind::LocalHit,
                        CacheHitKind::Remote => CacheOutcomeKind::RemoteHit,
                        CacheHitKind::Unknown => CacheOutcomeKind::Unknown,
                    };
                    (kind, None, None)
                }
                Outcome::Miss(miss) => {
                    let fields!(m::Miss {
                        reason,
                        gone_host_path
                    }) = *miss;
                    (CacheOutcomeKind::Miss, reason, gone_host_path)
                }
            };
            Event::CacheOutcome {
                addr: text(addr)?,
                outcome,
                reason,
                stale_host_path,
            }
        }
        Kind::CacheHitRebuilt(m) => {
            let fields!(pb::CacheHitRebuilt { addr, tier }) = *m;
            Event::CacheHitRebuilt {
                addr: text(addr)?,
                was: hit_from_pb(tier),
            }
        }
        Kind::LocalCacheWriteStart(m) => {
            let fields!(pb::LocalCacheWriteStart { addr }) = *m;
            Event::LocalCacheWriteStart { addr: text(addr)? }
        }
        Kind::LocalCacheWriteEnd(m) => {
            let fields!(pb::LocalCacheWriteEnd { addr, succeeded }) = *m;
            Event::LocalCacheWriteEnd {
                addr: text(addr)?,
                error: step_error(succeeded?),
            }
        }
        Kind::RemoteCacheReadStart(m) => {
            let fields!(pb::RemoteCacheReadStart { addr }) = *m;
            Event::RemoteCacheReadStart { addr: text(addr)? }
        }
        Kind::RemoteCacheReadEnd(m) => {
            let fields!(pb::RemoteCacheReadEnd { addr, succeeded }) = *m;
            Event::RemoteCacheReadEnd {
                addr: text(addr)?,
                error: step_error(succeeded?),
            }
        }
        Kind::RemoteCacheWriteStart(m) => {
            let fields!(pb::RemoteCacheWriteStart { addr }) = *m;
            Event::RemoteCacheWriteStart { addr: text(addr)? }
        }
        Kind::RemoteCacheWriteEnd(m) => {
            let fields!(pb::RemoteCacheWriteEnd { addr, succeeded }) = *m;
            Event::RemoteCacheWriteEnd {
                addr: text(addr)?,
                error: step_error(succeeded?),
            }
        }
        Kind::RemoteCacheDisabled(m) => {
            let fields!(pb::RemoteCacheDisabled {
                cache,
                credential,
                cause,
                reason,
                remedy
            }) = *m;
            Event::RemoteCacheDisabled {
                cache: cache?,
                credential: text(credential)?,
                phase: match word(cause) {
                    Some(pb::CacheDisabledCause::Acquire) => CacheDisablePhase::Acquire,
                    Some(pb::CacheDisabledCause::Kind) => CacheDisablePhase::Kind,
                    Some(pb::CacheDisabledCause::Refresh) => CacheDisablePhase::Refresh,
                    Some(pb::CacheDisabledCause::Closure) => CacheDisablePhase::Closure,
                    Some(pb::CacheDisabledCause::CACHE_DISABLED_CAUSE_UNSPECIFIED) | None => {
                        CacheDisablePhase::Unknown
                    }
                },
                reason: reason?,
                remedy,
            }
        }
        Kind::CacheCredentialWaitStart(m) => {
            let fields!(pb::CacheCredentialWaitStart { addr, credential }) = *m;
            Event::RemoteCacheCredentialWaitStart {
                addr: text(addr)?,
                credential: text(credential)?,
            }
        }
        Kind::CacheCredentialWaitEnd(m) => {
            let fields!(pb::CacheCredentialWaitEnd { addr, credential }) = *m;
            Event::RemoteCacheCredentialWaitEnd {
                addr: text(addr)?,
                credential: text(credential)?,
                outcome: CredentialWaitOutcome::Unknown,
            }
        }
        Kind::ResultLockWaitStart(m) => {
            let fields!(pb::ResultLockWaitStart {
                addr,
                holder_pid,
                in_use_by_readers
            }) = *m;
            Event::ResultLockWaitStart {
                addr: text(addr)?,
                holder_pid,
                in_use_by_readers: in_use_by_readers.unwrap_or_default(),
            }
        }
        Kind::ResultLockWaitEnd(m) => {
            let fields!(pb::ResultLockWaitEnd { addr }) = *m;
            Event::ResultLockWaitEnd { addr: text(addr)? }
        }
        Kind::AdmissionWaitStart(m) => {
            let fields!(pb::AdmissionWaitStart {
                addr,
                pool,
                need,
                free,
                ahead,
                removals_pending,
                yielding_to
            }) = *m;
            Event::AdmissionWaitStart {
                addr: text(addr)?,
                pool: pool?,
                need: need?,
                free: free?,
                ahead: ahead?,
                removals_pending,
                yielding_to: yielding_to.into_option().and_then(|to| {
                    let fields!(pb::admission_wait_start::YieldingTo { pool, need }) = to;
                    Some(YieldingToData {
                        pool: pool?,
                        need: need?,
                    })
                }),
            }
        }
        Kind::AdmissionWaitEnd(m) => {
            let fields!(pb::AdmissionWaitEnd { addr }) = *m;
            Event::AdmissionWaitEnd { addr: text(addr)? }
        }
        Kind::PoolUsage(m) => {
            let fields!(pb::PoolUsage {
                pool,
                held,
                waiting
            }) = *m;
            Event::PoolUsage {
                pool: pool?,
                held: held?,
                capacity: 0,
                waiting: waiting?,
                removals_pending: 0,
            }
        }
        Kind::ScratchLockWaitStart(m) => {
            let fields!(pb::ScratchLockWaitStart {
                addr,
                scratch,
                access,
                holder_pid
            }) = *m;
            Event::ScratchLockWaitStart {
                addr: text(addr)?,
                scratch: text(scratch)?,
                access: name_of(ACCESS, access),
                holder_pid,
            }
        }
        Kind::ScratchLockWaitEnd(m) => {
            let fields!(pb::ScratchLockWaitEnd { addr, scratch }) = *m;
            Event::ScratchLockWaitEnd {
                addr: text(addr)?,
                scratch: text(scratch)?,
            }
        }
        Kind::ScratchPrepareStart(m) => {
            let fields!(pb::ScratchPrepareStart { addr, scratch }) = *m;
            Event::ScratchPrepareStart {
                addr: text(addr)?,
                scratch: text(scratch)?,
            }
        }
        Kind::ScratchPrepareEnd(m) => {
            let fields!(pb::ScratchPrepareEnd {
                addr,
                scratch,
                outcome,
                pulled_bytes,
                path_mismatch
            }) = *m;
            Event::ScratchPrepareEnd {
                addr: text(addr)?,
                scratch: text(scratch)?,
                outcome: name_of(OUTCOMES, outcome),
                bytes: pulled_bytes.unwrap_or_default(),
                path_mismatch: path_mismatch.unwrap_or_default(),
                error: None,
            }
        }
    })
}

/// `ScratchLockWaitStart.access`, as a BUILD file writes it.
const ACCESS: &[(&str, pb::ScratchAccess)] = &[
    ("exclusive", pb::ScratchAccess::Exclusive),
    ("shared", pb::ScratchAccess::Shared),
];

/// `ScratchPrepareEnd.outcome`, as the engine writes it.
const OUTCOMES: &[(&str, pb::ScratchOutcome)] = &[
    ("warm", pb::ScratchOutcome::Warm),
    ("seeded", pb::ScratchOutcome::Seeded),
    ("pulled", pb::ScratchOutcome::Pulled),
    ("cold", pb::ScratchOutcome::Cold),
    ("dropped_over_max", pb::ScratchOutcome::DroppedOverMax),
    ("audit", pb::ScratchOutcome::Withheld),
    ("interrupted", pb::ScratchOutcome::Interrupted),
];

fn named<E: Copy>(names: &[(&str, E)], name: &str) -> Option<E> {
    let found = names.iter().find(|(n, _)| *n == name);
    found.map(|(_, value)| *value)
}

/// Empty for a value that this build has no name for.
fn name_of<E: Enumeration>(names: &[(&str, E)], value: Option<EnumValue<E>>) -> String {
    let value = word(value);
    let found = names.iter().find(|(_, v)| Some(v) == value.as_ref());
    found.map(|(name, _)| *name).unwrap_or_default().to_owned()
}

/// The value, if this build knows it.
fn word<E: Enumeration>(v: Option<EnumValue<E>>) -> Option<E> {
    match v? {
        EnumValue::Known(e) => Some(e),
        EnumValue::Unknown(_) => None,
    }
}

fn unit_to_pb(unit: Unit) -> pb::PoolUnit {
    match unit {
        Unit::Count => pb::PoolUnit::Count,
        Unit::Cpu => pb::PoolUnit::MicroCpu,
        Unit::Bytes => pb::PoolUnit::Byte,
    }
}

fn unit_from_pb(unit: pb::PoolUnit) -> Option<Unit> {
    Some(match unit {
        pb::PoolUnit::Count => Unit::Count,
        pb::PoolUnit::MicroCpu => Unit::Cpu,
        pb::PoolUnit::Byte => Unit::Bytes,
        pb::PoolUnit::POOL_UNIT_UNSPECIFIED => return None,
    })
}

fn hit_from_pb(tier: Option<EnumValue<pb::CacheTier>>) -> CacheHitKind {
    match word(tier) {
        Some(pb::CacheTier::Local) => CacheHitKind::Local,
        Some(pb::CacheTier::Remote) => CacheHitKind::Remote,
        Some(pb::CacheTier::CACHE_TIER_UNSPECIFIED) | None => CacheHitKind::Unknown,
    }
}

fn lookup_to_pb(a: &str, tier: pb::CacheTier, cache: Option<String>, found: bool) -> Option<Kind> {
    Some(Kind::from(msg!(pb::CacheLookup {
        addr: addr(a)?,
        tier: Some(tier.into()),
        cache,
        found: Some(found),
    })))
}

fn gap_to_pb(g: &SelectionGap) -> pb::selection_incomplete::Gap {
    let SelectionGap {
        stage: _,
        provider,
        count,
        examples,
    } = g;
    msg!(pb::selection_incomplete::Gap {
        provider: super::unless_empty(provider),
        count: Some(count_to_pb(*count)),
        examples: examples
            .iter()
            .map(|SelectionGapExample { scope, cause }| {
                msg!(pb::selection_incomplete::Example {
                    scope: Some(scope.clone()),
                    cause: super::unless_empty(cause),
                })
            })
            .collect(),
    })
}

fn gap_from_pb(g: pb::selection_incomplete::Gap) -> Option<SelectionGap> {
    let fields!(pb::selection_incomplete::Gap {
        provider,
        count,
        examples
    }) = g;
    Some(SelectionGap {
        stage: String::new(),
        provider: provider.unwrap_or_default(),
        count: count_from_pb(count?),
        examples: examples
            .into_iter()
            .filter_map(|example| {
                let fields!(pb::selection_incomplete::Example { scope, cause }) = example;
                Some(SelectionGapExample {
                    scope: scope?,
                    cause: cause.unwrap_or_default(),
                })
            })
            .collect(),
    })
}

fn group_to_pb(g: &OutputGroupSummary) -> pb::target_outputs::Group {
    let OutputGroupSummary {
        group,
        size,
        hash: _,
        artifacts: _,
    } = g;
    msg!(pb::target_outputs::Group {
        name: super::unless_empty(group),
        size: *size,
    })
}

fn group_from_pb(g: pb::target_outputs::Group) -> OutputGroupSummary {
    let fields!(pb::target_outputs::Group { name, size }) = g;
    OutputGroupSummary {
        group: name.unwrap_or_default(),
        size,
        hash: None,
        artifacts: 0,
    }
}

/// An address that heph holds as text. A text that is no address is not logged,
/// because nobody knows what it is.
fn read_addr(text: &str) -> Option<pb::Addr> {
    let a = parse_addr(text).ok();
    if a.is_none() {
        tracing::debug!("a text in an event is not an address and is not sent");
    }
    sent_addr(&a?)
}

/// `None` for an address that can't be sent. It is no error, because telling a
/// hook about a build must never fail the build.
fn sent_addr(a: &Addr) -> Option<pb::Addr> {
    addr_to_pb(a)
        .inspect_err(|error| tracing::debug!(%error, "an address in an event is not sent"))
        .ok()
}

/// [`read_addr`] for a field that the schema requires.
fn addr<P: ProtoBox<pb::Addr>>(text: &str) -> Option<MessageField<pb::Addr, P>> {
    read_addr(text).map(MessageField::some)
}

fn typed<P: ProtoBox<pb::Addr>>(a: MessageField<pb::Addr, P>) -> Option<Addr> {
    addr_from_pb(a.into_option()?).ok()
}

fn text<P: ProtoBox<pb::Addr>>(a: MessageField<pb::Addr, P>) -> Option<String> {
    typed(a).map(|a| a.format())
}

fn texts(addrs: Vec<pb::Addr>) -> Vec<String> {
    let addrs = addrs.into_iter().filter_map(|a| addr_from_pb(a).ok());
    addrs.map(|a| a.format()).collect()
}

fn step_error(succeeded: bool) -> Option<String> {
    (!succeeded).then(|| STEP_FAILED.to_owned())
}

fn count_to_pb(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn count_from_pb(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests;
