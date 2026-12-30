//! Build-progress event stream types emitted by the engine core and consumed by
//! the TUI + telemetry. Shared here (the lowest crate) so neither consumer needs
//! to depend on the engine.
//!
//! Events are serde-serializable. Most carry the target address as a `String`
//! (`//pkg:name`). A failure's end ([`BuildEventKind::ResultEnd`]'s `addr`,
//! [`BuildEventKind::FileFailed`]'s `entry`) carries the typed [`Addr`]
//! instead, so a consumer keying failures by target (the line backend's
//! printed set, `run --json`) never parses the address back: it is the same
//! canonical string on the wire, written and read by `Addr`'s own serde, so
//! the JSON is unchanged and a frame from any host decodes. The server (engine)
//! stamps every event with a wall-clock timestamp at emit time (`at_unix_ms`).
//! The `emit_scope` helper that pairs Start/End events lives in the engine (it
//! needs the engine's `RequestState`).
//!
//! # This is an on-disk format
//!
//! Every heph process records its session to `~/.heph/sessions/<id>/events.ndjson`
//! (`crates/tui/src/tui/session/`), and a viewer from a **different heph version**
//! reads it back: `heph session show|attach` of a run started by an older or newer
//! binary. Each line is a record envelope `{at_unix_ms, kind?, session?}` whose
//! `kind` is a [`BuildEventKind`] as serde has it. Session-only
//! records (log lines, the final exit, truncation) live under the envelope's
//! `session` key, never as `BuildEventKind` variants: they are not build events,
//! and a plugin hook must never receive one. The reader skips a line it cannot
//! decode and carries on, counting it.
//!
//! A loaded plugin's hook gets each event as a message of the plugin protocol
//! instead (`crates/plugin-abi/src/convert/event.rs`), which has rules of its own.
//!
//! So, when changing anything here:
//!
//! - **Never change an existing field's type or remove one.** Add new fields
//!   alongside, each `#[serde(default)]` — a bare `Option<T>` is *not*
//!   absent-tolerant under `serde_derive`; a missing key is an error without it.
//!   Unknown fields are already ignored on the way in (no
//!   `deny_unknown_fields`), so an older heph reads a newer one's session.
//! - **New variants are safe** only because of [`BuildEventKind::Unknown`]'s
//!   `#[serde(other)]`. Do not remove it.
//! - **Renaming a variant is a break**, not a refactor: the name *is* the `type`
//!   tag in the file. An old reader decodes the renamed variant as `Unknown`
//!   and silently loses that event. `RequestConfig` was renamed
//!   from `MaxWorkers` deliberately, pre-1.0, with that cost accepted.
//!
//! # Counting cache hits
//!
//! The four tier events — [`LocalCacheHit`](BuildEventKind::LocalCacheHit),
//! [`LocalCacheMiss`](BuildEventKind::LocalCacheMiss),
//! [`RemoteCacheHit`](BuildEventKind::RemoteCacheHit),
//! [`RemoteCacheMiss`](BuildEventKind::RemoteCacheMiss) — say what each cache
//! *tier* answered, and one target produces several of them: a remote hit is a
//! `LocalCacheMiss` then a `RemoteCacheHit`, a full miss is a `LocalCacheMiss`
//! then a `RemoteCacheMiss`. They are for timelines and tier statistics.
//! **Never fold them into a hit count or a hit rate**: doing so counts every
//! remote hit as a miss and every full miss twice.
//! [`RemoteCacheSkipped`](BuildEventKind::RemoteCacheSkipped) (a tier that was
//! not asked) and the
//! [`RemoteCacheCredentialWaitStart`](BuildEventKind::RemoteCacheCredentialWaitStart)
//! / `End` pair do not count as hits or misses either: the target's own
//! outcome is still its `CacheOutcome`.
//!
//! Per-target numbers come from [`CacheOutcome`](BuildEventKind::CacheOutcome)
//! (at most one per cacheable addr per request; none when the resolution fails
//! before it settles — cancellation, a lock or local mirror error) and
//! [`CacheHitRebuilt`](BuildEventKind::CacheHitRebuilt) (a hit taken back), and
//! nothing else. [`CacheCounts`] is that fold; every surface heph ships (the
//! TUI, the CI report, telemetry) uses it, and a hook should too.
//! Local hits + remote hits + misses is the number of cacheable targets the
//! request resolved.
//!
//! A hook sees every request on its engine, so a process that runs two
//! requests sees an outcome for the same addr in each.
//!
//! ## Stale misses
//!
//! A local entry whose declared host path is gone (a collected
//! `/nix/store` path) is a [`Miss`](CacheOutcomeKind::Miss), counted like any
//! other, and the target re-runs. Its `CacheOutcome` carries
//! `stale_host_path`, the path found gone: **that field is the stable machine
//! signal** for a stale miss. `reason` says the same for a human, and its
//! wording may change; match on the field, not the text.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::capacity::Unit;
pub use hmodel::htaddr::Addr;

/// The compact failure record that rides failing events (see
/// [`crate::failure`]).
pub use crate::failure::{
    CAUSE_CAP, CAUSES_CAP, ExitData, FailedIn, FailureRecord, LogRef, RECORD_CAP, TookDownData,
};

/// An amount of a pool, as a person reads it, by the pool's unit: `cpu` in
/// CPUs (`4`, `0.5`), `bytes` in binary units (`2.0 GiB`), `count` as the
/// integer. Shared by every renderer of the admission events.
pub fn display_amount(unit: Unit, amount: u64) -> String {
    match unit {
        Unit::Cpu => unit.canonical(amount),
        Unit::Bytes => crate::units::human_bytes(amount),
        Unit::Count => amount.to_string(),
    }
}

/// The unit of `pool` as a `RequestConfig`'s `units` names it; a pool it
/// does not name (a host that predates `units`) has its default unit: a builtin's own, else `count`.
pub fn unit_of(units: &BTreeMap<String, String>, pool: &str) -> Unit {
    units
        .get(pool)
        .and_then(|u| Unit::from_name(u))
        .unwrap_or_else(|| Unit::default_for(pool))
}

/// What an `ExecuteStart` was clamped by, as `cpu 16→4` (pools joined by
/// `, `), or `None` when every declared pool was granted in full. Only the
/// declared keys count: an undeclared pool was never asked for. `unit`
/// names each pool's unit.
pub fn clamp_text(
    declared: Option<&BTreeMap<String, u64>>,
    reserved: Option<&BTreeMap<String, u64>>,
    unit: impl Fn(&str) -> Unit,
) -> Option<String> {
    let (declared, reserved) = (declared?, reserved?);
    let parts: Vec<String> = declared
        .iter()
        .filter_map(|(pool, &want)| {
            let got = reserved.get(pool).copied().unwrap_or(0);
            (got < want).then(|| {
                let u = unit(pool);
                format!(
                    "{pool} {}→{}",
                    display_amount(u, want),
                    display_amount(u, got)
                )
            })
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(", "))
}

/// The text of an admission-wait row, after its `⧗`:
/// `//a:b waits for cpu 4 (2 free, 41s)`. `waited` is the elapsed time as the
/// renderer spells it; `unit` is `pool`'s. A waiter that fits what is free and
/// is held back for the oldest one (`yielding_to`, with the unit of *its*
/// pool, which need not be `pool`) says so:
/// `//a:b waits for cpu 1 (3 free, yielding to a cpu 8 run, 41s)`.
///
/// The event's `ahead` is not shown: admission is not FIFO, so a count of
/// older waiters frozen when the notice fired is no queue position, and it
/// is never updated.
/// With removals pending (`removals_pending` above 0, only ever set on a
/// `sandbox` wait), the cause is named:
/// `… — cleanup is behind: 3 removals pending`.
#[expect(
    clippy::too_many_arguments,
    reason = "one per field of the row; a struct for them would be built at each call site only \
              to be taken apart here"
)]
pub fn admission_wait_text(
    addr: &str,
    pool: &str,
    unit: Unit,
    need: u64,
    free: u64,
    yielding_to: Option<(&YieldingToData, Unit)>,
    removals_pending: Option<u64>,
    waited: &str,
) -> String {
    let words = AdmissionWaitWords {
        pool,
        unit,
        need,
        free,
        yielding_to,
        removals_pending,
    };
    format!(
        "{addr} waits for {} {}",
        words.wants(),
        words.detail(Some(waited))
    )
}

/// The pieces [`admission_wait_text`] joins, for a renderer that lays them
/// out apart (the TUI's PHASE and LAST LINE columns) instead of reparsing
/// the joined text.
#[derive(Debug, Clone, Copy)]
pub struct AdmissionWaitWords<'a> {
    pub pool: &'a str,
    /// `pool`'s unit.
    pub unit: Unit,
    pub need: u64,
    pub free: u64,
    /// The oldest waiter this one is held back for, with the unit of its
    /// pool.
    pub yielding_to: Option<(&'a YieldingToData, Unit)>,
    pub removals_pending: Option<u64>,
}

impl AdmissionWaitWords<'_> {
    /// What the row waits for: `cpu 4`.
    pub fn wants(&self) -> impl std::fmt::Display + '_ {
        std::fmt::from_fn(|f| write!(f, "{} {}", self.pool, display_amount(self.unit, self.need)))
    }

    /// The rest of the row: `(3 free, yielding to a cpu 8 run, 41s)`, then
    /// `— cleanup is behind: 3 removals pending` when removals are pending.
    /// Without `waited`, the time is left out: `(3 free, yielding to a cpu
    /// 8 run)`.
    pub fn detail<'s>(&'s self, waited: Option<&'s str>) -> impl std::fmt::Display + 's {
        std::fmt::from_fn(move |f| {
            write!(f, "({} free", display_amount(self.unit, self.free))?;
            if let Some((to, to_unit)) = self.yielding_to {
                write!(
                    f,
                    ", yielding to a {} {} run",
                    to.pool,
                    display_amount(to_unit, to.need)
                )?;
            }
            if let Some(waited) = waited {
                write!(f, ", {waited}")?;
            }
            f.write_str(")")?;
            match self.removals_pending {
                Some(n @ 1..) => {
                    let noun = if n == 1 { "removal" } else { "removals" };
                    write!(f, " — cleanup is behind: {n} {noun} pending")
                }
                _ => Ok(()),
            }
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildEvent {
    /// Server-stamped at emit time (`SystemTime::now()` since epoch, milliseconds).
    pub at_unix_ms: u64,
    pub kind: BuildEventKind,
    /// Set on every event emitted under a remote cache credential's first
    /// fetch (the build of its tools, D30): the work belongs to the fetch,
    /// not to the targets the user asked for. A target that fails there and
    /// fails the run is announced again without it, as the run's own failure.
    /// `None` for everything else, and from a host that predates it; left off
    /// the wire when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fetch: Option<FetchScope>,
}

/// The fetch an event's work ran under: see [`BuildEvent::fetch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FetchScope {
    /// The credential being fetched (`//auth:cache`).
    pub credential: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum BuildEventKind {
    /// Declares how this request is configured. Emitted once at the start of a
    /// `result` batch.
    ///
    /// This is the one-shot "here is how the build is set up" announcement, and
    /// the home for anything a consumer would otherwise have to *discover* about
    /// the run. It was `MaxWorkers { count }` until it grew a second field and
    /// the name started lying; further request-level configuration (which caches
    /// are wired up, whether they are read-only) belongs here rather than in new
    /// variants.
    RequestConfig {
        /// The cpu capacity, in CPUs (rounded up): how many CPUs the running
        /// targets may reserve at once. Lets a client render a fixed
        /// worker-slot indicator. Equal to `resources["cpu"]` in whole CPUs.
        max_workers: usize,
        /// Whether this request stops at the first target failure.
        ///
        /// On the stream because a consumer must not have to guess it. The GHA
        /// hook previously scanned `std::env::args()` for `--fail-fast`, which is
        /// wrong twice over: a plugin is handed what it needs rather than reading
        /// the ambient environment — it may not even share the host's process —
        /// and a naive argv scan false-positives on a flag *value* that happens
        /// to look like the flag (`--define X=--ff`).
        ///
        /// It matters to a report because a one-failure summary under fail-fast
        /// reads as "one thing is broken" when the truth is "we stopped looking".
        fail_fast: bool,
        /// Whether this run was asked to ignore carried-over scratch state
        /// (`--no-scratch`). Scratch caches are still resolved, locked, created
        /// and announced through their environment variables — only the stored
        /// contents are withheld, so every target that uses one runs cold.
        ///
        /// On the stream because it explains *two* anomalies a consumer would
        /// otherwise have to guess at: a build that is inexplicably slow, and a
        /// report showing no cache reuse. A summary saying "0 cached" with no
        /// cause reads like a cache outage rather than a deliberate audit.
        ///
        /// Phrased negatively on purpose. `#[serde(default)]` fills a missing
        /// key with `false`, and for a frame from a host older than this field
        /// the true answer *is* "not disabled" — scratch was on. The positive
        /// spelling (`scratch_enabled`) would default those same frames to
        /// "scratch was off", which is both wrong and alarming.
        #[serde(default)]
        scratch_disabled: bool,
        /// Every admission pool and its capacity, in the base of the pool's
        /// unit (micro-CPUs for `cpu`, bytes, a count). `None` (`null` on the
        /// wire) is an **unbounded** pool: a custom pool declared with no
        /// value, or `memory` when the host's could not be read — every
        /// request is granted at once. Empty from a host that predates
        /// resources.
        #[serde(default)]
        resources: BTreeMap<String, Option<u64>>,
        /// Every pool in `resources` and its unit's name (`count`, `cpu`,
        /// `bytes`), so a renderer shows an amount the way it was written.
        /// Read through [`unit_of`]: a pool missing here (a host that
        /// predates the field) has its default unit.
        #[serde(default)]
        units: BTreeMap<String, String>,
    },
    /// Incremental notice of matched top-level targets. `addrs` are newly
    /// matched addresses to add to the set; `complete` is false while the
    /// matcher is still resolving (client renders a provisional `X / ~N`) and
    /// true on the final event once the full set is known (drops the `~`).
    Matched {
        addrs: Vec<String>,
        complete: bool,
    },
    /// The selector walk could not resolve part of the workspace and carried on
    /// without it, so the matched set may be missing targets. Emitted once, at
    /// the end of a command whose walk skipped something.
    ///
    /// Every field defaults, so a frame from a host that trims this down still
    /// decodes; a consumer older than the variant decodes it as `Unknown`.
    SelectionIncomplete {
        /// Exact number of distinct things skipped: targets, packages and
        /// provider listings, across every group.
        #[serde(default)]
        skipped: usize,
        #[serde(default)]
        groups: Vec<SelectionGap>,
    },
    /// The selection matched families (targets with a required param and
    /// no value for it) and skipped them, unbuilt: the summary's `N families
    /// skipped`. Emitted once, after the matched set is final, only when
    /// some were. An older consumer decodes it as `Unknown`.
    FamiliesSkipped {
        #[serde(default)]
        count: usize,
    },
    ResultStart {
        addr: String,
    },
    /// What a finished target produced, by output group: sent right before
    /// the successful `ResultEnd` of a target that ran. Every output group
    /// the run produced, not only the ones this request asked for; log and
    /// support files are not outputs and are left out. Not sent for a cache
    /// hit (a warm build pays nothing for it; a consumer reads a hit's
    /// groups from `Engine::output_listing`), for a failure, nor to a request
    /// nobody listens to.
    ///
    /// Per-file rows are not here: an artifact is a group's packed tree, and
    /// listing it reads the cache entry, which a consumer asks for off its
    /// render path (`Engine::output_listing`). An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    ResultOutputs {
        addr: String,
        #[serde(default)]
        groups: Vec<OutputGroupSummary>,
    },
    ResultEnd {
        /// The target, typed: the canonical `//pkg:name@args` string on the
        /// wire, as every host has written it, decoded by `Addr`'s own
        /// `Deserialize` (see the module docs).
        addr: Addr,
        /// The failure, flattened by `format!("{e:#}")` — the whole cause chain
        /// on one line. Unchanged in type and meaning; the fields below add
        /// structure alongside it rather than replacing it, because retyping
        /// this field would break a version-skewed plugin (see the module docs).
        error: Option<String>,
        /// Set when this target failed *only* because a dependency did, naming
        /// the root. Lets a consumer separate the one thing a human has to fix
        /// from the collateral cone — which at 20k targets can be thousands of
        /// targets reporting the same underlying failure.
        ///
        /// On a `cancelled` end, the target it waited for when the stop came.
        #[serde(default)]
        upstream_of: Option<String>,
        /// The workspace-relative source file a provider reported as not
        /// evaluating (e.g. `d/BUILD`), when it is why this target failed. A
        /// path never goes in an address field. Two shapes carry it:
        /// - beside `upstream_of`, which stays the address that led into the
        ///   file: a target the file took down;
        /// - on a `duplicate` end with no `upstream_of`: a target in that
        ///   file, whose `FileFailed` was announced through another address
        ///   (or through this one). The target was skipped because of its
        ///   own file; it is neither a root nor a second box.
        ///
        /// `None` from a host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upstream_file: Option<String>,
        /// On a culprit's own failure: the shortest path from a requested
        /// target to it, inclusive (`[addr]` when it was itself requested),
        /// ties broken by address byte order. A skipped end never carries
        /// one (it names its root in `upstream_of`): a path per skipped
        /// target would grow the stream by skipped × depth. Empty from a host
        /// that predates it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        path: Vec<String>,
        /// The process's exit status as the OS reported it (e.g. `exit status:
        /// 1`), when the failure was a subprocess.
        ///
        /// A string, not an `i32`, because a string is what the engine actually
        /// has: `ProcessFailed::status` is already formatted. Parsing an integer
        /// back out of it in a consumer would be the same guesswork this field
        /// exists to remove.
        #[serde(default)]
        exit_status: Option<String>,
        /// The code the process exited with, when the driver reported its
        /// status structured: what `heph run --json` reports as `exit_code`,
        /// read here rather than parsed out of `exit_status`. `None` for a
        /// signal, for a status only known as text, and from a host that
        /// predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// The last lines of the target's process log, from a host that
        /// predates [`failure`](Self::ResultEnd::failure). This host always
        /// sends `None`: the log is referenced from `failure.log`
        /// ([`LogRef`]), and its tail is read from the file it names.
        #[serde(default)]
        log_tail: Option<LogTailData>,
        /// Set when the target failed because its run outlasted its `timeout`,
        /// so a consumer can tell a timeout from any other failure without
        /// reading `error`. `None` from a host that predates timeouts.
        #[serde(default)]
        timed_out: Option<TimedOutData>,
        /// Set when `error` is a stop, not a failure: the request was
        /// cancelled (Ctrl-C) while this target ran, or it failed only
        /// because a cancelled one did. A consumer counts it in neither the
        /// failed nor the roots. Absent (false) from a host that predates it,
        /// which reported a stop as a root failure.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancelled: bool,
        /// Set on a culprit's own failed end when another end (or a
        /// [`BuildEventKind::FileFailed`]) already announced the same
        /// culprit: this scope lost the claim. It still closes the target's
        /// row, but a consumer neither boxes it nor counts it as a failure
        /// (one box per culprit). Absent (false) from a host that predates
        /// it, and on every skipped, cancelled or successful end.
        ///
        /// Set together with `cancelled` on the end of a target that was
        /// started and never built: only for a query to look at what needs
        /// it, or for something that was dropped before it was done, and
        /// nobody built it after that. It closes the row, and a consumer
        /// counts it as nothing, not even as stopped.
        ///
        /// Not skew-safe in the other direction: a consumer that predates
        /// it reads a duplicate end as one more failure and double-counts
        /// the culprit. The CI-report plugin therefore ships with the host it reads
        /// (`docs/GHA_REPORTING.md`, §7.1).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        duplicate: bool,
        /// What the failed run left behind and where to read it: the rows the
        /// failure box ends with, so a consumer printing the failure as it
        /// happens prints them too. Only on a failure; `None` from a host that
        /// predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left_behind: Option<Box<LeftBehindData>>,
        /// The culprit's compacted record (D5): what every renderer draws
        /// its box from, scrubbed and within its caps, the log by reference
        /// ([`LogRef`]). Only on a culprit's own announcing end; a skipped,
        /// duplicate, cancelled or successful end carries none. The fields
        /// above stay filled beside it, for a consumer that predates it.
        /// `None` from a host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<Box<FailureRecord>>,
    },
    ExecuteStart {
        addr: String,
        driver: String,
        cache: bool,
        /// What the target declared (`resources` on its def), per pool in the
        /// pool's unit; only the declared keys. `None` from a host that
        /// predates resources.
        #[serde(default)]
        declared: Option<BTreeMap<String, u64>>,
        /// What the engine granted, after clamping to each pool's capacity.
        /// Always carries `cpu` (0 for a zero-cost target, which reserves
        /// nothing and is admitted at once). `None` from a host that predates
        /// resources: such a target counts as one CPU.
        #[serde(default)]
        reserved: Option<BTreeMap<String, u64>>,
        /// How long the target waited for admission, in milliseconds — set
        /// for every admitted run, so a wait under the `AdmissionWait*`
        /// notice threshold is still answerable from the stream. `None`
        /// from a host that predates it, and for a run that reserved nothing
        /// (an entrypoint).
        #[serde(default)]
        queued_ms: Option<u64>,
        /// How the run was admitted: on arrival, as the oldest waiter, or
        /// ahead of an older one. It answers "why did this start before
        /// that". `None` from a host that predates it, and for a run that
        /// reserved nothing (an entrypoint): absent never means `arrival`.
        /// Treat [`AdmittedKind::Unknown`] like `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        admitted: Option<AdmittedKind>,
        /// The output group names the target declares, in declaration order:
        /// what it will write, before it has. Empty from a host that predates
        /// it, and for a target that declares no output.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        output_groups: Vec<String>,
        /// The driver does not stream its log (`Driver::streams_log`): it
        /// returns its log when the run ends, and may write nothing to the
        /// run's writers before. A reader says "this target's driver does
        /// not stream its log" while no byte has arrived.
        /// Diagnostics only; false from a host that predates it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        log_not_streamed: bool,
    },
    /// `None` in `error` means that it succeeded, here and in the `*End` of
    /// every cache step: a run that was stopped has one.
    ExecuteEnd {
        addr: String,
        error: Option<String>,
    },
    /// The local tier had the revision's manifest. A **tier event, not a target
    /// outcome**: count targets with [`CacheOutcome`](Self::CacheOutcome).
    LocalCacheHit {
        addr: String,
    },
    /// The local tier did not have the revision. A **tier event, not a target
    /// outcome**: the target may still hit the remote tier right after, so a
    /// hit rate folded from this counts every remote hit as a miss. Count
    /// targets with [`CacheOutcome`](Self::CacheOutcome).
    LocalCacheMiss {
        addr: String,
    },
    /// The final cache outcome of one cacheable target: at most one per
    /// cacheable addr per request, whatever output variants of it the request
    /// resolved — none when the resolution fails before it settles
    /// (cancellation, a lock or local mirror error). Not emitted
    /// for a target that could not hit — caching off, `--force`,
    /// `--no-scratch`, a shell — nor for the engine's hash-only nested
    /// recomputes. See the module docs ("Counting cache hits").
    CacheOutcome {
        addr: String,
        outcome: CacheOutcomeKind,
        /// Why the outcome is what it is, when that is not the obvious
        /// "nothing was cached". Today a [`Miss`](CacheOutcomeKind::Miss) on
        /// a local entry that was stale carries one: its declared host path
        /// is gone ("stale: host path … is gone"), or it is older than its
        /// target's `max_age_local` ("expired: max_age_local … exceeded").
        /// A reason, not a kind: a reader that predates it still counts the
        /// miss. Prose for a human: match on
        /// [`stale_host_path`](Self::CacheOutcome::stale_host_path), not on
        /// this text; an expiry has no typed field yet.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// On a [`Miss`](CacheOutcomeKind::Miss) because the local entry was
        /// stale, the declared host path found gone, exactly as the entry
        /// stored it. The stable machine signal for a stale miss: `None` on
        /// every other outcome, and on a frame from a host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stale_host_path: Option<String>,
    },
    /// A target whose [`CacheOutcome`](Self::CacheOutcome) was a hit is being
    /// rebuilt after all: the revision's manifest outlived its blobs. At most
    /// once per addr per request, and only after a hit outcome. Move one count
    /// from `was` to misses.
    CacheHitRebuilt {
        addr: String,
        was: CacheHitKind,
    },
    /// A target rebuilt because its local entry was stale (its
    /// [`CacheOutcome`](Self::CacheOutcome) carried the reason) produced
    /// different outputs than the entry it replaced, so its dependents
    /// rebuild too. At most once per addr per request, after the run. Counts
    /// nothing. An older consumer reads it as [`BuildEventKind::Unknown`].
    StaleOutputChanged {
        addr: String,
    },
    /// Start of writing a target's artifacts to the local cache. Paired with
    /// `LocalCacheWriteEnd` via `emit_scope` (fires on completion, `?`, or
    /// cancellation). The client groups this span under the target alongside
    /// `Execute*` as one entry in the per-target operation timeline.
    LocalCacheWriteStart {
        addr: String,
    },
    LocalCacheWriteEnd {
        addr: String,
        error: Option<String>,
    },
    /// Acquiring the per-addr result lock has been blocked past the notice
    /// threshold. `holder_pid` is a process that stamped the lock and still held
    /// it when it was probed — a snapshot, and `None` whenever the holder cannot
    /// be named. Paired one-to-one with
    /// `ResultLockWaitEnd` (which fires on acquire **or** cancellation), so a
    /// consumer can show the notice for exactly the duration of the wait.
    ResultLockWaitStart {
        addr: String,
        holder_pid: Option<u32>,
        /// With no `holder_pid`: the wait is on *readers* of the cached revision
        /// being rebuilt or deleted — another command still using that output,
        /// which releases it once done with it. Readers are not stamped, so they can
        /// be detected but not named. `false` from a host that predates it.
        #[serde(default)]
        in_use_by_readers: bool,
    },
    /// The execute-lock wait ended (lock acquired or the wait was cancelled).
    ResultLockWaitEnd {
        addr: String,
    },
    /// A target's admission has waited past the notice threshold for what it
    /// reserves to fit. Names the first pool it does not fit in (or, when it
    /// fits everywhere but waits behind others, the first it needs), as of the
    /// moment the notice fired. Paired one-to-one with `AdmissionWaitEnd`
    /// (granted or cancelled). Nothing is emitted for a wait shorter than the
    /// threshold.
    AdmissionWaitStart {
        addr: String,
        /// The pool waited on (`cpu`, `memory`, or a custom pool).
        pool: String,
        /// What the target needs of `pool`, in the pool's unit.
        need: u64,
        /// What `pool` had free when the notice fired.
        free: u64,
        /// How many requests were queued ahead of it.
        ahead: u64,
        /// Set only when `pool` is `sandbox`: how many finished runs' sandboxes
        /// were still waiting to be removed (each holding its slot until then)
        /// when the notice fired. Above 0, the wait is on cleanup, not on runs.
        /// `None` from a host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        removals_pending: Option<u64>,
        /// Set when the target fits what is free and still waits: the oldest
        /// waiter has been overtaken as far as it may be, and starting this
        /// one would take what that one needs. `None` otherwise, and from a
        /// host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        yielding_to: Option<YieldingToData>,
    },
    /// The admission wait ended (granted, or the wait was cancelled).
    AdmissionWaitEnd {
        addr: String,
    },
    /// One bounded pool's use, as the pool itself counts it: what a gauge
    /// draws. Sent by a per-request sampler on a 250 ms tick only when the
    /// pool changed since its last send, and once more before the request
    /// ends if it changed since; never from inside the pool. A request that
    /// admits nothing (an all-hit build) sends none. A consumer keeps the
    /// latest per `pool`.
    ///
    /// `held` counts every grant still outstanding, so a `sandbox` slot shows
    /// held from its run's admission until its sandbox has been removed, not
    /// until the run ends; summing `ExecuteStart.reserved` cannot see that.
    /// Amounts are in the base of the pool's unit (`RequestConfig.units`).
    /// An older consumer reads it as [`BuildEventKind::Unknown`].
    PoolUsage {
        pool: String,
        /// Granted and not yet returned.
        #[serde(default)]
        held: u64,
        #[serde(default)]
        capacity: u64,
        /// Queued requests that need some of this pool.
        #[serde(default)]
        waiting: u64,
        /// Finished runs whose sandbox removal has not returned, each holding
        /// one `sandbox` slot: set on the `sandbox` pool only, 0 elsewhere.
        #[serde(default)]
        removals_pending: u64,
    },
    /// Acquiring a scratch slot has been blocked past the notice threshold.
    ///
    /// Deliberately *not* folded into `ResultLockWait*`, because the two name
    /// different problems with different fixes. A blocked result lock means
    /// another process is building this exact target — wait for it, or kill it.
    /// A blocked scratch slot means targets are serialized on a shared cache,
    /// which is a declaration-level choice (`access`) the user can change.
    ///
    /// Emitted per *consumer*, so nothing is lost for a machine reader. A
    /// renderer must collapse them by `scratch` before display: one `exclusive`
    /// cache with hundreds of consumers produces that many simultaneous
    /// waiters, and that many identical rows is not a diagnostic.
    ///
    /// Paired one-to-one with `ScratchLockWaitEnd` (which fires on acquire
    /// **or** cancellation).
    ScratchLockWaitStart {
        /// The consumer waiting for the slot.
        addr: String,
        /// The scratch *declaration* being waited on (`//build:gocache`). The
        /// subject of the diagnostic — the slot hash stays off the wire, being
        /// internal and already resolvable via `heph tool scratch path`.
        scratch: String,
        /// `"exclusive"` or `"shared"`, echoing the word used in the BUILD file
        /// rather than a bool the user would have to translate back.
        access: String,
        /// A process holding the slot when it was probed, when one can be named.
        ///
        /// Only an *exclusive* holder in **another** process stamps a nameable
        /// pid, so this is `None` whenever the wait is on shared readers
        /// draining, or on this build serializing against itself — the same
        /// limitation, for the same reason, as `ResultLockWaitStart::holder_pid`.
        holder_pid: Option<u32>,
    },
    /// The scratch-slot wait ended (slot acquired or the wait was cancelled).
    ScratchLockWaitEnd {
        addr: String,
        scratch: String,
    },
    /// Start of preparing a scratch directory for a consumer: everything done
    /// under the slot guard — resolving the lineage, seeding a new scope from a
    /// fallback, creating the directory, and pulling from the remote when the
    /// lineage is cold.
    ///
    /// One span rather than one per step: they share a guard, run in fixed
    /// order, and a user cannot act on them separately. What they *can* act on
    /// is the outcome, which is why the detail rides on the `End`.
    ///
    /// Only ever emitted on an execute (i.e. after a cache miss), so a fully
    /// cached run emits none of these.
    ScratchPrepareStart {
        addr: String,
        scratch: String,
    },
    ScratchPrepareEnd {
        addr: String,
        scratch: String,
        /// What preparing the directory actually did — `"warm"`, `"seeded"`,
        /// `"pulled"`, `"cold"`, `"audit"`, or `"interrupted"`.
        ///
        /// A string, not an enum, and for a wire reason: an enum variant a
        /// skewed plugin has never heard of fails to deserialize, and the SDK
        /// treats a decode failure as end-of-stream. An unrecognised string just
        /// prints. Same call, for the same reason, as `ResultEnd::exit_status`.
        #[serde(default)]
        outcome: String,
        /// Bytes pulled from the remote, when the outcome was `"pulled"`.
        #[serde(default)]
        bytes: u64,
        /// The snapshot was restored at a different path than it was produced
        /// at.
        ///
        /// Worth its own field rather than a log line: a cache whose entries
        /// embed absolute paths restores perfectly and is then *inert* — the
        /// pull reports success, the bytes are spent, and every future build
        /// still runs cold. It looks exactly like a hit, so nothing else in the
        /// stream can distinguish it.
        #[serde(default)]
        path_mismatch: bool,
        error: Option<String>,
    },
    /// A remote tier had the revision. A **tier event, not a target outcome**:
    /// count targets with [`CacheOutcome`](Self::CacheOutcome).
    RemoteCacheHit {
        addr: String,
        /// The configured name of the remote cache that had it (`caches:` in
        /// `.hephconfig`): `heph run --json` reports it. `None` from a host
        /// that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache: Option<String>,
    },
    /// A remote tier was consulted and did not have the revision. A **tier
    /// event, not a target outcome**: it follows a [`LocalCacheMiss`]
    /// (Self::LocalCacheMiss) for the same target, so adding the two counts a
    /// full miss twice. Count targets with [`CacheOutcome`](Self::CacheOutcome).
    RemoteCacheMiss {
        addr: String,
    },
    /// Start of pulling a target's revision from the remote cache(s) into the
    /// local cache (one span per target, covering all of its blobs from the one
    /// cache that had the manifest). Surfaced as one `↓` op in the per-target
    /// timeline, marked slow if it runs long. Paired with `RemoteCacheReadEnd`.
    RemoteCacheReadStart {
        addr: String,
    },
    RemoteCacheReadEnd {
        addr: String,
        error: Option<String>,
    },
    /// Start of pushing a target's artifacts to the remote cache(s). Runs on a
    /// background task after the build's critical path, so it appears in the
    /// per-target op timeline (and is surfaced as "slow" if it runs long).
    /// Paired with `RemoteCacheWriteEnd`.
    RemoteCacheWriteStart {
        addr: String,
    },
    RemoteCacheWriteEnd {
        addr: String,
        error: Option<String>,
    },
    /// One target finished a cache sweep: how many cache revisions it dropped
    /// and how many bytes those revisions freed (summed from manifest artifact
    /// sizes). Emitted once per target visited by `heph tool gc` or by
    /// `heph tool clean` — including targets that dropped nothing — so a consumer can
    /// show both the count of targets explored and the total data reclaimed.
    GcTargetSwept {
        revisions_removed: usize,
        bytes_removed: u64,
    },
    /// `heph tool gc` swept `<home>/failures/`: how many last-failure slots it
    /// removed and the bytes they held. Emitted once per sweep. An older
    /// consumer reads it as [`BuildEventKind::Unknown`].
    GcFailureLogsSwept {
        #[serde(default)]
        removed: usize,
        #[serde(default)]
        bytes_removed: u64,
    },
    /// `heph tool gc` went over the blobs that rebuilds replaced in revisions
    /// that stay: how many it deleted, the bytes they held, and in how many
    /// revisions it left some, which are in use, or were replaced under a day
    /// ago while another heph runs. Emitted once per sweep that found any. An older
    /// consumer reads it as [`BuildEventKind::Unknown`].
    GcReplacedBlobsSwept {
        #[serde(default)]
        removed: usize,
        #[serde(default)]
        bytes_removed: u64,
        #[serde(default)]
        revisions_left: usize,
    },
    /// `heph tool gc`'s pass over the local cache database (`cache.db`): its
    /// size once the pass is done and what the pass did. Emitted once per
    /// sweep. An older consumer reads it as [`BuildEventKind::Unknown`].
    GcCacheDb {
        /// The database file's size on disk.
        #[serde(default)]
        file_bytes: u64,
        /// Its `-wal` file's size on disk.
        #[serde(default)]
        wal_bytes: u64,
        /// Bytes in pages holding data.
        #[serde(default)]
        live_bytes: u64,
        /// Bytes in free pages, which only a vacuum returns to the disk.
        #[serde(default)]
        free_bytes: u64,
        /// `PRAGMA auto_vacuum`: `none`, `incremental` or `full`.
        #[serde(default)]
        mode: String,
        /// `converted`, `vacuumed`, `skipped`, `unchanged` or `failed`.
        #[serde(default)]
        action: String,
        /// Bytes the file (and its WAL) shrank by.
        #[serde(default)]
        freed_bytes: u64,
        /// `skipped` for want of space: the free bytes the conversion needs on
        /// the filesystem that is shortest, and what it has.
        #[serde(default)]
        needed_bytes: u64,
        #[serde(default)]
        available_bytes: u64,
        /// Why it was skipped or failed, for a person.
        #[serde(default)]
        detail: Option<String>,
    },
    /// A path the codegen index excluded from a lookup (an fs `file` target,
    /// a glob) and that the user may have expected to see: `status` is the
    /// index's verdict (`generated`, `modified`), `reason` why (`recorded`,
    /// `pending`, `section`, `edited`, …), `addr` the target its row names,
    /// if any. An older consumer reads it as [`BuildEventKind::Unknown`].
    CodegenExcluded {
        path: String,
        status: String,
        #[serde(default)]
        reason: Option<String>,
        #[serde(default)]
        addr: Option<String>,
    },
    /// A source file a provider reported as not evaluating (e.g. the
    /// buildfile provider's `d/BUILD`), announced once per
    /// file however many targets reached it: the file's own failure box. A
    /// file has no target scope, so it rides this kind rather than a
    /// `ResultEnd` (a path never goes in an address field, where
    /// `package_of` would misread it). Targets it took down end with
    /// `upstream_of` = `entry` and `upstream_file` = `file`; a target in the
    /// file itself ends `duplicate` with `upstream_file` = `file` and no
    /// `upstream_of`. An older
    /// consumer reads it as [`BuildEventKind::Unknown`].
    FileFailed {
        /// The workspace-relative file.
        #[serde(default)]
        file: String,
        /// The address that led into the file: a requested target in it, or
        /// the innermost input that lives in it. Typed as `ResultEnd::addr`
        /// is: the line backend keys its printed set by it.
        #[serde(default)]
        entry: Addr,
        /// The failure, flattened like `ResultEnd::error`.
        #[serde(default)]
        error: String,
        /// The shortest path from a requested target to `entry`, inclusive.
        #[serde(default)]
        path: Vec<String>,
        /// The file's compacted record, as on [`BuildEventKind::ResultEnd`].
        /// `None` from a host that predates it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure: Option<Box<FailureRecord>>,
    },
    /// `heph tool codegen import` recorded `files` stamped files and skipped
    /// `skipped` whose stamp it could not read.
    CodegenImported {
        #[serde(default)]
        files: usize,
        #[serde(default)]
        skipped: usize,
    },
    /// An entrypoint's run is about to start its tool: what it bound for the
    /// client. Emitted once per invocation, after its closure is built and
    /// its sandbox created, right before the driver runs. For people and for
    /// the session's record, never a parsing contract (EP8). Nothing here
    /// reaches a hash or the target (EP1). An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    InvocationStart {
        #[serde(default)]
        addr: String,
        /// Every endpoint the target declares, in name order, at the port
        /// this run bound it to: `--endpoint`'s, else the declared default.
        #[serde(default)]
        endpoints: Vec<BoundEndpoint>,
        /// `heph run --invocation <ID>`'s ID; `None` for a random sandbox.
        #[serde(default)]
        invocation: Option<String>,
        /// The invocation's sandbox directory, a plain `<home>/sandbox/…`
        /// path: an invocation never goes through FUSE. Set for every
        /// invocation; only with `invocation` is it known to a client before
        /// the run.
        #[serde(default)]
        sandbox: Option<String>,
    },
    /// A remote cache that names a credential (`caches.<name>.credential`)
    /// was turned off: its credential could not be acquired or refreshed,
    /// its material does not fit the cache's scheme, or the credential's
    /// closure needs the credential itself. Emitted once per turn-off, on
    /// the request that made it (a refresh that failed inside the cache
    /// client is reported at the end of the next batch). Builds go on
    /// without the cache. An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    RemoteCacheDisabled {
        /// The cache's configured name (`caches:` in `.hephconfig`).
        #[serde(default)]
        cache: String,
        /// The credential's address.
        #[serde(default)]
        credential: String,
        #[serde(default)]
        phase: CacheDisablePhase,
        /// One line, for a person; never material. Branch on `phase`.
        #[serde(default)]
        reason: String,
        /// The command that signs in again, as argv; empty when signing in
        /// would not help (`kind`, `closure`).
        #[serde(default)]
        remedy: Vec<String>,
    },
    /// The lookups and operations a remote cache that names a credential
    /// sat out, by reason, over the engine's life: sent at the end of each
    /// batch, for each such cache that skipped any, so the latest one per
    /// cache is the total. Keys are the skip reasons (`closure`,
    /// `closure_pending`, `closure_failed`, `lapsed_under_lock`,
    /// `credential_busy`, `disabled`); a reason with no skip is left out.
    /// An older consumer reads it as [`BuildEventKind::Unknown`].
    RemoteCacheSkips {
        #[serde(default)]
        cache: String,
        #[serde(default)]
        credential: String,
        #[serde(default)]
        skips: BTreeMap<String, u64>,
    },
    /// A target that missed locally started waiting for the credential of a
    /// remote cache before its lookup: for heph to work out which targets the
    /// credential needs, then for the credential's fetch. Emitted as the wait
    /// starts, with no threshold, and only for a real wait: a lookup that
    /// goes on, or skips the cache, at once emits none. At most one per
    /// lookup and credential, paired one-to-one with
    /// [`RemoteCacheCredentialWaitEnd`](Self::RemoteCacheCredentialWaitEnd).
    /// An older consumer reads it as [`BuildEventKind::Unknown`].
    RemoteCacheCredentialWaitStart {
        #[serde(default)]
        addr: String,
        /// The credential's address.
        #[serde(default)]
        credential: String,
    },
    /// The wait ended, also when it was cancelled or dropped. A `released`
    /// wait is followed by a [`RemoteCacheSkipped`](Self::RemoteCacheSkipped)
    /// for each cache it was for. An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    RemoteCacheCredentialWaitEnd {
        #[serde(default)]
        addr: String,
        #[serde(default)]
        credential: String,
        #[serde(default)]
        outcome: CredentialWaitOutcome,
    },
    /// heph started to download a plugin's asset that this request needs. Not
    /// sent for an asset already in the plugin store, nor for one that loading
    /// the plugin fetches (that is before any request).
    ///
    /// `id` names the download in every event about it. It is unique in the
    /// process: a download that several targets or requests wait for has one,
    /// and the same asset fetched again after a failure has another. A hook,
    /// which sees every request, reads one `Start` and one `End` per request.
    /// Read a `Start` as "this is how it stands now": a request that joins a
    /// download under way gets one then, followed by where the download is.
    ///
    /// No event about a download holds a url. An older consumer reads each of
    /// the six as [`BuildEventKind::Unknown`].
    PluginAssetDownloadStart {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        plugin: String,
        /// As the plugin's manifest names it.
        #[serde(default)]
        asset: String,
    },
    /// How far a download is: at most one every
    /// [`PLUGIN_ASSET_PROGRESS_EVERY_MS`] while its bytes arrive, so a short
    /// one sends none, and one (`bytes` 0) as each retry begins, which is what
    /// ends the wait of a
    /// [`PluginAssetDownloadRetry`](Self::PluginAssetDownloadRetry).
    PluginAssetDownloadProgress {
        #[serde(default)]
        id: u64,
        /// Bytes so far, as they come from the server (compressed).
        #[serde(default)]
        bytes: u64,
        /// The size the server announced, if it did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total_bytes: Option<u64>,
    },
    /// A try failed in a way that can pass, and the next one starts after
    /// `wait_ms`.
    PluginAssetDownloadRetry {
        #[serde(default)]
        id: u64,
        /// The try that failed, from 1.
        #[serde(default)]
        attempt: u32,
        #[serde(default)]
        wait_ms: u64,
        /// Why, in a few words for a person: `HTTP 503`, `timed out`.
        #[serde(default)]
        reason: String,
    },
    /// The download ended. For [`Done`](DownloadOutcome::Done) the asset is
    /// verified, unpacked and in the plugin store, not only transferred.
    PluginAssetDownloadEnd {
        #[serde(default)]
        id: u64,
        #[serde(default)]
        outcome: DownloadOutcome,
        /// Bytes the last try got.
        #[serde(default)]
        bytes: u64,
        /// Why it failed, in a few words. The waiting target's own failure has
        /// the whole error.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// The target `addr` waits for download `id`, whose `Start` came before.
    /// One target can wait for several downloads at once. A download with no
    /// such event is one a plugin asked for itself: heph is not told for which
    /// target. Paired one-to-one with
    /// [`PluginAssetWaitEnd`](Self::PluginAssetWaitEnd).
    PluginAssetWaitStart {
        #[serde(default)]
        addr: String,
        #[serde(default)]
        id: u64,
    },
    /// The wait ended, also when it was cancelled. It can come before or after
    /// the download's own end.
    PluginAssetWaitEnd {
        #[serde(default)]
        addr: String,
        #[serde(default)]
        id: u64,
    },
    /// A target's lookup sat out one remote cache that names a credential,
    /// for a reason of this target's own: once per target and cache in a
    /// resolution, however the target then ends. Never for a skip a
    /// cancellation caused, and never for a cache that is off for the whole
    /// run: [`RemoteCacheDisabled`](Self::RemoteCacheDisabled) says that
    /// once, and [`RemoteCacheSkips`](Self::RemoteCacheSkips) has the total.
    /// It does not count as a hit or a miss: count targets with
    /// [`CacheOutcome`](Self::CacheOutcome). An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    RemoteCacheSkipped {
        #[serde(default)]
        addr: String,
        /// The cache's configured name (`caches:` in `.hephconfig`).
        #[serde(default)]
        cache: String,
        /// The credential's address.
        #[serde(default)]
        credential: String,
        /// A stable key a program may branch on: `closure` (the credential
        /// needs this target) or `closure_pending` (the lookup went on before
        /// the credential was there; `cause` says why). The other keys of
        /// [`RemoteCacheSkips`](Self::RemoteCacheSkips) appear only there.
        #[serde(default)]
        reason: String,
        /// For `closure_pending`, why the lookup did not wait to the end.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<CacheSkipCause>,
        /// The target a provider asked for that needs this one (or is this
        /// one). Set with cause `needed_by_provider`, and with `under_walk`
        /// when it is known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        needed_by: Option<String>,
    },
    /// What a run's refresh-ahead timer did with one credential it holds
    /// (R-D12): armed, refreshed a presented file before the material in it
    /// expired, failed, stopped. Carries no material. Repeated identical
    /// outcomes of one (run, credential) collapse into the first; `stopped`
    /// carries the counts. An older consumer reads it as
    /// [`BuildEventKind::Unknown`].
    CredentialRefresh(Box<CredentialRefreshData>),
    /// An event kind this build of the consumer does not know.
    ///
    /// **Load-bearing for cross-version safety, not a placeholder.** Events ride
    /// to out-of-process hooks as serde-JSON, and a plugin cdylib ships as its
    /// own release artifact pinned independently of the `heph` binary — so a
    /// consumer meeting an event kind newer than itself is a reachable state.
    ///
    /// Without this catch-all, that event fails to deserialize, and the plugin
    /// SDK's pull loop treats a decode failure as end-of-stream
    /// (`crates/plugin-sdk/src/serve.rs`: `decode_event_frame(..)` → `None` →
    /// `break`) and then calls `on_close()`. One unknown event would silently
    /// truncate that hook's **entire** stream while the hook believed the build
    /// had ended normally — no error surfaced anywhere.
    ///
    /// `#[serde(other)]` makes the unknown kind decode to this variant instead,
    /// so consumers skip it and keep receiving everything after it.
    #[serde(other)]
    Unknown,
}

/// One endpoint of [`BuildEventKind::InvocationStart`]: its name, the
/// protocol label it declares (carried unread), and the address
/// `${endpoint:<name>}` rendered in this run.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BoundEndpoint {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub protocol: String,
    #[serde(default)]
    pub address: String,
}

/// One group of [`BuildEventKind::SelectionIncomplete`]: what one stage of the
/// walk could not resolve for one provider.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelectionGap {
    /// `packages`, `probe`, `list`, `spec` or `def`.
    #[serde(default)]
    pub stage: String,
    /// Empty when the failure did not say which provider it came from.
    #[serde(default)]
    pub provider: String,
    /// Exact number of distinct things skipped in this group.
    #[serde(default)]
    pub count: usize,
    /// Up to five of them, the smallest by name, each with one line of cause.
    #[serde(default)]
    pub examples: Vec<SelectionGapExample>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SelectionGapExample {
    /// The addr, package (`//pkg`) or provider listing that was skipped.
    #[serde(default)]
    pub scope: String,
    #[serde(default)]
    pub cause: String,
}

/// A bounded slice of a target's process log, carried on the event stream.
///
/// A mirror of `hplugin::error::LogTail` rather than that type itself: it has no
/// serde derives, and `crates/plugin` depends on this crate, not the reverse.
/// `hcore` is deliberately the lowest crate so the TUI and telemetry need no
/// engine or plugin dependency to read events.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LogTailData {
    pub text: String,
    /// 1-based line number of `text`'s first line within the full log, so a
    /// renderer can show true file positions rather than renumbering from 1.
    pub start_line: usize,
    /// The target's output reached a terminal while it ran, so the user saw
    /// it there: a renderer leaves `text` out of the box and points at the
    /// log. The tail is carried all the same. Absent on the wire when false,
    /// so an older reader and an older stream both mean "not streamed".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub streamed: bool,
}

/// One output group of a finished target, carried on `ResultOutputs`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OutputGroupSummary {
    /// The group's name; empty for the target's unnamed group.
    pub group: String,
    /// The group's bytes as stored (an artifact's packed size, summed over
    /// the group's artifacts). `None` when any of them does not know its
    /// size (an uncached passthrough file).
    #[serde(default)]
    pub size: Option<u64>,
    /// The group's content hash (`hashout`), when the group is one artifact,
    /// which it is unless a driver splits one.
    #[serde(default)]
    pub hash: Option<String>,
    /// How many artifacts the group is: 1 unless a driver splits one.
    #[serde(default)]
    pub artifacts: u32,
}

/// What a failed run left behind, carried on `ResultEnd`: the failure box's
/// last rows (`full log:`, `sandbox:`, `outputs:`, the write-back, `log:`).
///
/// A mirror of what `hplugin::error::TargetFailure` holds, in strings, for the
/// reason [`LogTailData`] is one.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LeftBehindData {
    /// The failure slot's copy of the log, when it is on disk.
    #[serde(default)]
    pub log_path: Option<String>,
    /// What became of the sandbox, when out of the ordinary (kept, removed in
    /// spite of the flag, left behind an abandoned run). A removal, the
    /// default, is `None`.
    #[serde(default)]
    pub sandbox: Option<String>,
    /// The slot's `out/`, when the run kept `failure_out` matches there.
    #[serde(default)]
    pub outputs: Option<String>,
    /// Why the run's `failure_out` matches were not kept, when keeping them
    /// failed (I7): what a streamed run's line of its own says (U43). The
    /// keep's error chain, a frame per error, outermost first; a renderer
    /// joins them only to print ([`JoinedFrames`]). Empty is no such fact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub outputs_not_kept: Vec<String>,
    /// What a failed `in_place` run's write-back did.
    #[serde(default)]
    pub fixes: Option<FixesData>,
    /// Whether the engine can open a log for the target (what `heph log`
    /// would find), asked when it failed. `None` when nobody asked: a reader
    /// then goes by whether `log_path` is set.
    #[serde(default)]
    pub log_readable: Option<bool>,
    /// What `outputs` holds at the target's package, grouped by first path
    /// component (`report/` and its file count, or a top-level file alone),
    /// sorted by name: the first [`KEPT_GROUPS_CAP`]. Counted when the slot
    /// is filled, so no renderer walks it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub kept: Vec<KeptGroup>,
    /// How many groups past `kept` were left out (`+N more`).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub kept_more: u32,
    /// The fill id of the slot `log_path` is in, as this failure filled it:
    /// what a reader of an end with no record checks the slot against, so a
    /// newer run's log is never read as this one's (U26). `None` from an
    /// older host, and in a record, whose `log` carries its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_fill_id: Option<String>,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

/// An error chain's frames as one line, the way `{e:#}` prints a chain:
/// each frame's text, outermost first, joined by `": "`. For printing
/// only: the frames are the fact, and nothing reads the joined text back.
#[derive(Debug, Clone, Copy)]
pub struct JoinedFrames<'a>(pub &'a [String]);

impl std::fmt::Display for JoinedFrames<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, frame) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(": ")?;
            }
            f.write_str(frame)?;
        }
        Ok(())
    }
}

/// How many [`KeptGroup`]s a [`LeftBehindData`] names.
pub const KEPT_GROUPS_CAP: usize = 5;

/// One group of a failed run's kept `failure_out` files.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeptGroup {
    /// The directory's or the top-level file's name, as the filesystem
    /// names it: no `/` added.
    pub name: String,
    /// Whether it is a directory; a renderer reads this, never the name.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub dir: bool,
    /// How many files are under it; 1 for a file.
    pub files: u64,
}

/// How many written paths a failure record's [`FixesData::Written`] names
/// when the slot's `fixes.txt` lists them all.
pub const FIXES_PATHS_CAP: usize = 32;

/// What a failed `in_place` run's write-back did, on [`LeftBehindData`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FixesData {
    /// Fixes written over the tree while the target still failed.
    Written {
        /// The workspace root the paths are relative to.
        root: String,
        /// Every path written, sorted; empty when the fixes matched the tree.
        /// In a failure record, with `list` kept, the first
        /// [`FIXES_PATHS_CAP`] only: `list` names them all (I8).
        paths: Vec<String>,
        /// The slot's `fixes.txt` listing `paths`, when kept.
        #[serde(default)]
        list: Option<String>,
        /// How many paths past `paths` were written: in `list`, not here.
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        paths_more: u32,
    },
    /// Nothing was written, and why, in words.
    NotWritten {
        reason: String,
        /// The line the refusal or the failed write joined to the run's
        /// error (I5, I7), when it joined one: the box shows it as part of
        /// the message, a streamed run's line of its own under the reason
        /// (U43). Its error chain, a frame per error, outermost first,
        /// joined only to print ([`JoinedFrames`]); empty when it joined
        /// none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        detail: Vec<String>,
        /// Why, typed: what a renderer matches on, never `reason`'s words
        /// (U44). Absent in a record from before it, which every renderer
        /// tells by its `reason` alone.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause: Option<NotWrittenCause>,
    },
}

/// Why a failed `in_place` run wrote nothing back, on
/// [`FixesData::NotWritten`]: the host's `FixesNotWritten`, without its
/// numbers (`reason` says them).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotWrittenCause {
    /// The run was killed by a signal.
    Signal,
    /// The run exited 128 or above, read as a signal.
    HighExit,
    /// An `in_place` source moved while the run read it (I5).
    MovedSource,
    /// `--frozen`: the run never writes the tree.
    Frozen,
    /// The write-back itself failed (I7): `detail` is its error.
    WriteFailed,
    /// A cause this build does not know, from a newer host: told by
    /// `reason` alone, like an absent one. Without it, one such value would
    /// fail the whole frame (see the module docs).
    #[serde(other)]
    Unknown,
}

impl NotWrittenCause {
    /// Its name, as its JSON says it (`write_failed`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Signal => "signal",
            Self::HighExit => "high_exit",
            Self::MovedSource => "moved_source",
            Self::Frozen => "frozen",
            Self::WriteFailed => "write_failed",
            Self::Unknown => "unknown",
        }
    }
}

/// [`FixesData::NotWritten`]'s reason when the write-back itself failed, as
/// the box says it: the box's message says why. A streamed run's line of
/// its own says `the write failed: <the error>` instead, the error being
/// the `detail` (U43), when its `cause` is
/// [`WriteFailed`](NotWrittenCause::WriteFailed).
pub const WRITE_FAILED_REASON: &str = "the write failed: the error says why";

/// A run stopped at its target's `timeout`, carried on `ResultEnd`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimedOutData {
    /// The target's `timeout`, in milliseconds.
    pub timeout_ms: u64,
    /// The run did not stop within the grace after it was cancelled, and heph
    /// stopped waiting for it: its process may still be running.
    #[serde(default)]
    pub abandoned: bool,
}

/// How a run was admitted, carried on [`BuildEventKind::ExecuteStart`].
/// Diagnostic: it explains the order runs started in, and decides nothing.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum AdmittedKind {
    /// On arrival, with nobody waiting (a zero-cost run always is).
    Arrival,
    /// As the oldest waiter.
    Head,
    /// Ahead of an older waiter, in the slot a run of its own shape just
    /// released.
    Handoff,
    /// Ahead of an older waiter, in capacity that was free.
    Pass,
    /// A way this build does not know, from a newer host. A consumer treats
    /// it like an absent `admitted`. Without it, one such value would fail
    /// the whole frame and end a hook's stream (see the module docs).
    #[serde(other)]
    Unknown,
}

impl AdmittedKind {
    /// The value as it is spelled on the wire.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Arrival => "arrival",
            Self::Head => "head",
            Self::Handoff => "handoff",
            Self::Pass => "pass",
            Self::Unknown => "unknown",
        }
    }
}

/// What a waiter that fits is held back for, carried on
/// [`BuildEventKind::AdmissionWaitStart`]: the oldest waiter's need of the
/// first pool where both cannot fit.
///
/// `pool` and `need` are permanent: no later host drops or renames them. A
/// field added here later must be `#[serde(default)]`, because a frame that
/// fails to decode ends a hook's stream. An inner field this build does not
/// know is ignored.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct YieldingToData {
    /// The pool the oldest waiter needs. Not always the pool the event
    /// names as waited on.
    pub pool: String,
    /// What the oldest waiter needs of `pool`, in that pool's unit.
    pub need: u64,
}

/// One [`BuildEventKind::CredentialRefresh`]: what a run's refresh-ahead
/// timer did with one credential (R-D12). Times are Unix seconds. Never
/// material.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CredentialRefreshData {
    /// The credential's address.
    #[serde(default)]
    pub credential: String,
    /// The target whose run holds it.
    #[serde(default)]
    pub consumer: String,
    /// The names of its presented files the timer rewrites.
    #[serde(default)]
    pub files: Vec<String>,
    /// Who asked for the refresh.
    #[serde(default)]
    pub via: RefreshVia,
    /// Where refreshed material came from; `None` unless it refreshed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<RefreshFrom>,
    /// When the material held after this outcome was acquired.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acquired_at: Option<u64>,
    /// The held material's expiry before this outcome.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_expires_at: Option<u64>,
    /// The held material's expiry after it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_expires_at: Option<u64>,
    /// The attempt this outcome is of, from 1; 0 before the first.
    #[serde(default)]
    pub attempt: u32,
    /// When the timer tries next, as it plans now; `None` when it waits on
    /// something else (the store entry changing) or stops.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attempt_at: Option<u64>,
    #[serde(default)]
    pub outcome: RefreshOutcome,
}

/// Who asked for a [`CredentialRefreshData`]'s refresh.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RefreshVia {
    /// The run's timer, for its presented files.
    File,
    /// The run's helper socket, for a tool that called back.
    Helper,
    /// An environment variable of the run: reported, never refreshed
    /// (`snapshot_only{env}`).
    Env,
    /// A value this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Where refreshed material came from.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum RefreshFrom {
    /// A run of the credential's source.
    Source,
    /// The credential store: another process refreshed first.
    Store,
    /// A value this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// What one refresh-ahead step came to (R-D12).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefreshOutcome {
    /// The timer is armed for this credential: once per run. `first_point`
    /// is the first refresh point, `lead_secs` how far ahead of the expiry
    /// it is, `floor_secs` the least time between two attempts.
    Armed {
        #[serde(default)]
        first_point: u64,
        #[serde(default)]
        lead_secs: u64,
        #[serde(default)]
        floor_secs: u64,
    },
    /// New material was adopted and the files rewritten.
    Refreshed,
    /// The source gave material expiring no later than what is held: the
    /// files are not rewritten.
    StillCurrent,
    /// The refresh failed: the old files stay until they expire, and the
    /// target is not failed for it (R-I8). `remedy` is the command that
    /// signs in again, as argv, when signing in would help (the source
    /// needs a sign-in, or its command failed and the source declares a
    /// `login`); empty otherwise.
    Failed {
        #[serde(default)]
        reason: RefreshFailReason,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        remedy: Vec<String>,
    },
    /// Another process held the credential's lock past its bound: retried.
    Busy,
    /// The source cannot be re-run mid-run: the timer stops for it.
    CannotRefresh {
        #[serde(default)]
        reason: CannotRefreshReason,
    },
    /// The material lives under four floors: refreshes are paced by the
    /// floor (R-D8).
    ShortLifetime,
    /// Material that cannot be refreshed in place: a pinned file, or an
    /// environment variable expiring within the run (R-I9).
    SnapshotOnly {
        #[serde(default)]
        reason: SnapshotOnlyReason,
    },
    /// The run ended: the timer stopped. Counts over the whole run.
    Stopped {
        #[serde(default)]
        attempts: u32,
        #[serde(default)]
        refreshed: u32,
        #[serde(default)]
        failed: u32,
    },
    /// An outcome this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Why a refresh failed (R-D12's typed reasons).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RefreshFailReason {
    /// The source's command did not succeed; `code` is `None` when a signal
    /// ended it or the source is not a command.
    SourceExit {
        #[serde(default)]
        code: Option<i32>,
    },
    /// A failure is remembered and the store entry has not changed since.
    StoreStampUnchanged,
    /// The refresh was stopped.
    Cancelled,
    /// The source needs a sign-in: `command` is it.
    LoginRequired {
        #[serde(default)]
        command: String,
    },
    /// The source, or the whole refresh, ran past its bound.
    TimedOut,
    /// A presenter could not render the files from the new material.
    RenderFailed,
    /// The new material was rendered, but writing the files failed (a full
    /// disk, a permission). Retried after the floor.
    WriteFailed,
    /// The file cannot be replaced (a bind-mounted single file).
    FilePinned,
    /// The declaration no longer declares the source the run read.
    ///
    /// No longer produced since review round 5 (a refresh re-runs the kept
    /// resolution and reads no declaration); kept so older session
    /// recordings and `--json` consumers (`credential_refresh[]`'s
    /// `reason.kind`) still read.
    DeclarationChanged,
    /// A failure with no kind of its own (the declaration failing to
    /// resolve, the material failing its kind check, the store refusing the
    /// write): the log's message says which.
    Other,
    /// A reason this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Why a source cannot be re-run mid-run.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CannotRefreshReason {
    /// It resolves a target, which a refresh under the run's lock never does.
    TargetSource,
    /// Its tools' sandbox was not kept, and a refresh never builds one.
    NoSandbox,
    /// The source the host chose is no longer declared.
    NoSource,
    /// Nothing held records how the material was acquired: no kept
    /// resolution to re-run.
    NotHeld,
    /// The hold is a sign-in's own command's (`heph auth login`): it is
    /// served only what was acquired before the sign-in took its state's
    /// lock, and never waits on a refresh under it.
    DuringSignIn,
    /// A reason this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Why material stays the snapshot the run started with.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotOnlyReason {
    /// The rename over a presented file was refused: a runner bind-mounted
    /// it, so its reader keeps the old one.
    FilePinned,
    /// An environment variable holds the material, which expires within
    /// the run's window (15 minutes, or the target's timeout if longer).
    Env,
    /// The files were rewritten, but the target runs through an exec runner
    /// that keeps the files it started with (a copy, or one file
    /// bind-mounted), or one that did not say it does not: the target keeps
    /// the old ones.
    RunnerPinned,
    /// A reason this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// What turned a credentialed remote cache off, in
/// [`BuildEventKind::RemoteCacheDisabled`].
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CacheDisablePhase {
    /// The credential's first fetch failed.
    Acquire,
    /// The credential's material does not fit the cache's scheme.
    Kind,
    /// Re-running the credential's source on a lapse failed.
    Refresh,
    /// The credential's closure needs the credential itself, or could not
    /// be resolved: the cache is off for the request.
    Closure,
    /// A phase this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

impl CacheDisablePhase {
    /// Its name, as its JSON says it (`acquire`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acquire => "acquire",
            Self::Kind => "kind",
            Self::Refresh => "refresh",
            Self::Closure => "closure",
            Self::Unknown => "unknown",
        }
    }

    /// Whether signing in again can bring the cache back.
    pub fn sign_in_helps(self) -> bool {
        matches!(self, Self::Acquire | Self::Refresh)
    }
}

/// The least time between two
/// [`BuildEventKind::PluginAssetDownloadProgress`] of one try of a download.
pub const PLUGIN_ASSET_PROGRESS_EVERY_MS: u64 = 250;

/// How a [`BuildEventKind::PluginAssetDownloadStart`] download ended.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum DownloadOutcome {
    Done,
    Failed,
    /// Nothing in this request waits for it any more. The transfer stops,
    /// unless another request still waits for it.
    Cancelled,
    /// An outcome this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// How a [`BuildEventKind::RemoteCacheCredentialWaitStart`] wait ended.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CredentialWaitOutcome {
    /// The wait got an answer: use the cache or skip it, see
    /// [`RemoteCacheSkipped`](BuildEventKind::RemoteCacheSkipped). Also when
    /// the credential could not be acquired, which turns the cache off
    /// ([`RemoteCacheDisabled`](BuildEventKind::RemoteCacheDisabled)).
    Answered,
    /// The lookup stopped waiting before there was an answer: a provider
    /// needs the target, a target a provider needs is blocked, or the work
    /// waited on was abandoned.
    Released,
    /// The request was cancelled, or the wait dropped.
    Cancelled,
    /// An outcome this build does not know, from a newer host.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Why a lookup skipped a cache rather than wait for its credential, in
/// [`BuildEventKind::RemoteCacheSkipped`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CacheSkipCause {
    /// A provider built the target while heph was working out what the
    /// credential needs.
    UnderWalk,
    /// A provider is waiting for the target, or for one that needs it.
    NeededByProvider,
    /// A target a provider is waiting for is blocked by a lock, or by a
    /// credential fetch another request makes.
    NeededTargetBlocked,
    /// Working out what the credential needs, or fetching it, was abandoned.
    Abandoned,
    /// A cause this build does not know, from a newer host.
    #[serde(other)]
    Unknown,
}

/// Which cache tier a hit came from.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CacheHitKind {
    Local,
    Remote,
    /// A tier this build does not know, from a newer host. Ignored by
    /// [`CacheCounts`]. Without it, one such value would fail the whole frame
    /// and end a hook's stream (see the module docs).
    #[serde(other)]
    Unknown,
}

/// A cacheable target's final cache outcome — see
/// [`BuildEventKind::CacheOutcome`].
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CacheOutcomeKind {
    LocalHit,
    RemoteHit,
    Miss,
    /// An outcome this build does not know, from a newer host. Ignored by
    /// [`CacheCounts`].
    #[serde(other)]
    Unknown,
}

/// The change one event makes to [`CacheCounts`], so a consumer that keeps
/// its counters elsewhere (telemetry's atomics) applies exactly the same
/// mapping. Each field is `-1`, `0` or `1`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheDelta {
    pub local_hits: i64,
    pub remote_hits: i64,
    pub misses: i64,
    pub rebuilt: i64,
}

/// Per-target cache accounting, folded from
/// [`CacheOutcome`](BuildEventKind::CacheOutcome) and
/// [`CacheHitRebuilt`](BuildEventKind::CacheHitRebuilt) only. The tier events
/// are ignored on purpose (module docs, "Counting cache hits").
///
/// Four integers and no per-addr state: the engine already guarantees one
/// outcome per addr per request, so the fold needs no set to dedupe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheCounts {
    local_hits: u64,
    remote_hits: u64,
    misses: u64,
    rebuilt: u64,
}

impl CacheCounts {
    /// What `kind` changes, or `None` for an event that is not cache
    /// accounting. A rebuilt hit moves one count from its tier to misses and
    /// counts itself in `rebuilt`, which is a subset of misses.
    pub fn delta(kind: &BuildEventKind) -> Option<CacheDelta> {
        let d = match kind {
            BuildEventKind::CacheOutcome { outcome, .. } => match outcome {
                CacheOutcomeKind::LocalHit => CacheDelta {
                    local_hits: 1,
                    ..CacheDelta::default()
                },
                CacheOutcomeKind::RemoteHit => CacheDelta {
                    remote_hits: 1,
                    ..CacheDelta::default()
                },
                CacheOutcomeKind::Miss => CacheDelta {
                    misses: 1,
                    ..CacheDelta::default()
                },
                CacheOutcomeKind::Unknown => return None,
            },
            BuildEventKind::CacheHitRebuilt { was, .. } => {
                let mut d = CacheDelta {
                    misses: 1,
                    rebuilt: 1,
                    ..CacheDelta::default()
                };
                match was {
                    CacheHitKind::Local => d.local_hits = -1,
                    CacheHitKind::Remote => d.remote_hits = -1,
                    CacheHitKind::Unknown => return None,
                }
                d
            }
            _ => return None,
        };
        Some(d)
    }

    /// Fold one event. Saturating, so a stream joined mid-way (a rebuild whose
    /// hit was never seen) cannot underflow.
    pub fn apply(&mut self, kind: &BuildEventKind) {
        if let Some(d) = Self::delta(kind) {
            self.local_hits = self.local_hits.saturating_add_signed(d.local_hits);
            self.remote_hits = self.remote_hits.saturating_add_signed(d.remote_hits);
            self.misses = self.misses.saturating_add_signed(d.misses);
            self.rebuilt = self.rebuilt.saturating_add_signed(d.rebuilt);
        }
    }

    /// Counts kept elsewhere, read back for display (telemetry's snapshot).
    pub fn from_parts(local_hits: u64, remote_hits: u64, misses: u64, rebuilt: u64) -> Self {
        Self {
            local_hits,
            remote_hits,
            misses,
            rebuilt,
        }
    }

    pub fn local_hits(&self) -> u64 {
        self.local_hits
    }

    pub fn remote_hits(&self) -> u64 {
        self.remote_hits
    }

    pub fn hits(&self) -> u64 {
        self.local_hits.saturating_add(self.remote_hits)
    }

    /// Targets that had to be built, rebuilt hits included.
    pub fn misses(&self) -> u64 {
        self.misses
    }

    /// The part of [`misses`](Self::misses) that was announced as a hit and
    /// then rebuilt because its blobs were gone — cache health, not input
    /// changes.
    pub fn rebuilt(&self) -> u64 {
        self.rebuilt
    }

    /// Cacheable targets the cache was consulted for.
    pub fn consulted(&self) -> u64 {
        self.hits().saturating_add(self.misses)
    }

    /// Hits over consulted targets, or `None` when nothing was consulted —
    /// `0%` there would be a lie.
    pub fn hit_rate(&self) -> Option<f64> {
        let consulted = self.consulted();
        (consulted > 0).then(|| self.hits() as f64 / consulted as f64)
    }
}

/// Fixtures shared by every consumer's tests, so they are all checked against
/// one event stream and one expected answer.
#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use super::{BuildEvent, BuildEventKind, CacheHitKind, CacheOutcomeKind};

    /// What [`cache_stream`] must fold to: `(local_hits, remote_hits, misses,
    /// rebuilt)`. Seven cacheable targets: two local hits (one with a rebuild
    /// of unknown `was`, which moves nothing), two remote hits (one of them
    /// rebuilt), a rebuilt local hit, a full miss with a remote, and a miss
    /// with no remote consulted.
    pub const CACHE_STREAM_EXPECTED: (u64, u64, u64, u64) = (2, 1, 4, 2);

    /// A test's address literal, for the typed fields
    /// (`ResultEnd::addr`, `FileFailed::entry`).
    pub fn addr(s: &str) -> super::Addr {
        hmodel::htaddr::parse_addr(s).expect("test addr")
    }

    /// `//<package>:<name>` built without the parser, so `name` can carry
    /// what the parser refuses (control bytes, `://`): for the tests that
    /// check a renderer escapes what an event names.
    pub fn addr_unparsed(package: &str, name: &str) -> super::Addr {
        super::Addr::new(
            hmodel::htpkg::PkgBuf::from(package),
            name.to_owned(),
            std::collections::BTreeMap::new(),
        )
    }

    /// The events one request emits for the targets above, in the engine's
    /// order: tier events, the outcome, `ExecuteStart` for whatever builds,
    /// and an outcome kind from a newer host that must be ignored.
    pub fn cache_stream() -> Vec<BuildEvent> {
        fn ev(at_unix_ms: u64, kind: BuildEventKind) -> BuildEvent {
            BuildEvent {
                fetch: None,
                at_unix_ms,
                kind,
            }
        }
        let a = |s: &str| s.to_string();
        let outcome = |addr: &str, outcome| BuildEventKind::CacheOutcome {
            addr: addr.to_string(),
            outcome,
            reason: None,
            stale_host_path: None,
        };
        let start = |addr: &str| BuildEventKind::ResultStart {
            addr: addr.to_string(),
        };
        let exec = |addr: &str| BuildEventKind::ExecuteStart {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            cache: true,
            declared: None,
            reserved: None,
            queued_ms: None,
            admitted: None,
            output_groups: Vec::new(),
            log_not_streamed: false,
        };
        let end = |addr: &str| BuildEventKind::ResultEnd {
            left_behind: None,
            failure: None,
            addr: self::addr(addr),
            error: None,
            upstream_of: None,
            upstream_file: None,
            path: Vec::new(),
            exit_status: None,
            exit_code: None,
            log_tail: None,
            timed_out: None,
            cancelled: false,
            duplicate: false,
        };
        vec![
            // Local hit.
            ev(1, start("//p:local")),
            ev(
                2,
                BuildEventKind::LocalCacheHit {
                    addr: a("//p:local"),
                },
            ),
            ev(2, outcome("//p:local", CacheOutcomeKind::LocalHit)),
            ev(3, end("//p:local")),
            // Remote hit: a local tier miss first — the CI bug.
            ev(4, start("//q:remote")),
            ev(
                5,
                BuildEventKind::LocalCacheMiss {
                    addr: a("//q:remote"),
                },
            ),
            ev(
                6,
                BuildEventKind::RemoteCacheHit {
                    addr: a("//q:remote"),
                    cache: None,
                },
            ),
            ev(6, outcome("//q:remote", CacheOutcomeKind::RemoteHit)),
            ev(7, end("//q:remote")),
            // Full miss, remote consulted: two tier misses, one target.
            ev(8, start("//q:cold")),
            ev(
                9,
                BuildEventKind::LocalCacheMiss {
                    addr: a("//q:cold"),
                },
            ),
            ev(
                10,
                BuildEventKind::RemoteCacheMiss {
                    addr: a("//q:cold"),
                },
            ),
            ev(10, outcome("//q:cold", CacheOutcomeKind::Miss)),
            ev(11, exec("//q:cold")),
            ev(12, end("//q:cold")),
            // Miss with no remote consulted.
            ev(13, start("//r:solo")),
            ev(
                14,
                BuildEventKind::LocalCacheMiss {
                    addr: a("//r:solo"),
                },
            ),
            ev(14, outcome("//r:solo", CacheOutcomeKind::Miss)),
            ev(15, exec("//r:solo")),
            ev(16, end("//r:solo")),
            // Local hit whose blobs are gone: rebuilt.
            ev(17, start("//r:gone")),
            ev(
                18,
                BuildEventKind::LocalCacheHit {
                    addr: a("//r:gone"),
                },
            ),
            ev(18, outcome("//r:gone", CacheOutcomeKind::LocalHit)),
            ev(
                19,
                BuildEventKind::CacheHitRebuilt {
                    addr: a("//r:gone"),
                    was: CacheHitKind::Local,
                },
            ),
            ev(19, exec("//r:gone")),
            ev(20, end("//r:gone")),
            // Remote hit whose blobs are gone: rebuilt.
            ev(21, start("//s:gone")),
            ev(
                22,
                BuildEventKind::LocalCacheMiss {
                    addr: a("//s:gone"),
                },
            ),
            ev(
                23,
                BuildEventKind::RemoteCacheHit {
                    addr: a("//s:gone"),
                    cache: None,
                },
            ),
            ev(23, outcome("//s:gone", CacheOutcomeKind::RemoteHit)),
            ev(
                24,
                BuildEventKind::CacheHitRebuilt {
                    addr: a("//s:gone"),
                    was: CacheHitKind::Remote,
                },
            ),
            ev(24, exec("//s:gone")),
            ev(25, end("//s:gone")),
            // From a newer host: ignored by every fold.
            ev(26, outcome("//s:future", CacheOutcomeKind::Unknown)),
            // A local hit whose rebuild names a hit kind this build does not
            // know: the rebuild moves nothing, so the hit stays a hit in every
            // fold, the package rollup and the TUI's cached set alike.
            ev(27, start("//t:odd")),
            ev(28, outcome("//t:odd", CacheOutcomeKind::LocalHit)),
            ev(
                29,
                BuildEventKind::CacheHitRebuilt {
                    addr: a("//t:odd"),
                    was: CacheHitKind::Unknown,
                },
            ),
            ev(30, end("//t:odd")),
        ]
    }
}

pub type EventSender = tokio::sync::mpsc::UnboundedSender<BuildEvent>;
pub type EventReceiver = tokio::sync::mpsc::UnboundedReceiver<BuildEvent>;

pub fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Wall-clock milliseconds since the Unix epoch. Stamped once at emit time.
#[cfg(test)]
mod tests {
    use super::*;

    /// A test's address literal.
    fn addr_of(s: &str) -> Addr {
        hmodel::htaddr::parse_addr(s).expect("test addr")
    }

    /// A frame from a host *older* than this build: the sibling fields are absent
    /// from the JSON entirely.
    ///
    /// This must decode. Without `#[serde(default)]` on each new field, a missing
    /// key is a hard error — a bare `Option<T>` is not absent-tolerant under
    /// `serde_derive` — and the plugin SDK treats a decode error as end-of-stream,
    /// silently truncating everything after it.
    #[test]
    fn old_host_frame_decodes_against_new_fields() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"ResultEnd","addr":"//a:x","error":"boom"}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match ev.kind {
            BuildEventKind::ResultEnd {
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
            } => {
                assert_eq!(addr, addr_of("//a:x"));
                assert!(failure.is_none(), "an older host sends no record");
                assert!(!cancelled, "an older host's stop reads as a failure");
                assert!(!duplicate, "an older host's end is the one announcing it");
                assert_eq!(error.as_deref(), Some("boom"));
                assert_eq!(upstream_of, None);
                assert_eq!(upstream_file, None);
                assert!(path.is_empty());
                assert_eq!(exit_status, None);
                assert_eq!(exit_code, None);
                assert_eq!(log_tail, None);
                assert_eq!(timed_out, None);
                assert_eq!(left_behind, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `ResultEnd::addr` and `FileFailed::entry` are typed, and spelled on
    /// the wire as the string fields they replaced were: the canonical
    /// address, args included. A frame those fields wrote decodes to the
    /// typed address, and encoding it writes the same bytes back, so an old
    /// `events.ndjson` and a version-skewed plugin read and write as before.
    #[test]
    fn a_typed_addr_keeps_the_string_wire() {
        let frames = [
            (
                r#"{"at_unix_ms":1,"kind":{"type":"FileFailed","file":"d/BUILD","entry":"//d:t@arch=arm64,os=linux","error":"boom","path":["//a:a","//d:t@arch=arm64,os=linux"]}}"#,
                "//d:t@arch=arm64,os=linux",
            ),
            (
                r#"{"at_unix_ms":1,"kind":{"type":"FileFailed","file":"d/BUILD","entry":"//d:t@msg=\"a b\"","error":"boom","path":[]}}"#,
                "//d:t@msg=\"a b\"",
            ),
        ];
        for (old, want) in frames {
            let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
            let BuildEventKind::FileFailed { entry, .. } = &ev.kind else {
                panic!("wrong variant: {ev:?}");
            };
            assert_eq!(*entry, addr_of(want));
            assert_eq!(serde_json::to_string(&ev).expect("encode"), old);
        }

        // An end with args: decodes, and the field encodes as the string.
        let old = r#"{"at_unix_ms":1,"kind":{"type":"ResultEnd","addr":"//p:t@os=linux","error":"boom"}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        let BuildEventKind::ResultEnd { addr, .. } = &ev.kind else {
            panic!("wrong variant: {ev:?}");
        };
        assert_eq!(*addr, addr_of("//p:t@os=linux"));
        assert_ne!(*addr, addr_of("//p:t"), "the args are kept");
        let json: serde_json::Value = serde_json::to_value(&ev).expect("encode");
        assert_eq!(json["kind"]["addr"], "//p:t@os=linux");
        let again: BuildEvent =
            serde_json::from_str(&serde_json::to_string(&ev).expect("encode")).expect("decode");
        assert_eq!(serde_json::to_value(&again).expect("encode"), json);
    }

    /// The end of a workspace file whose name holds a quote or a backslash
    /// decodes to the same address. Such a frame was undecodable, and a
    /// frame that fails to decode ends a plugin hook's whole stream (see the
    /// module docs).
    #[test]
    fn an_end_naming_a_file_with_a_quote_decodes() {
        for path in [r#"dir/a"b.txt"#, r#"a "quoted" name"#, r"back\slash \ end\"] {
            let addr = Addr::new(
                hmodel::htpkg::PkgBuf::from("@heph/fs"),
                "file".to_owned(),
                std::collections::BTreeMap::from([("f".to_owned(), path.to_owned())]),
            );
            let ev = BuildEvent {
                fetch: None,
                at_unix_ms: 1,
                kind: BuildEventKind::ResultEnd {
                    left_behind: None,
                    addr: addr.clone(),
                    error: Some("boom".to_owned()),
                    upstream_of: None,
                    upstream_file: None,
                    path: Vec::new(),
                    exit_status: None,
                    exit_code: None,
                    log_tail: None,
                    timed_out: None,
                    cancelled: false,
                    duplicate: false,
                    failure: None,
                },
            };
            let json = serde_json::to_string(&ev).expect("encode");
            let back: BuildEvent =
                serde_json::from_str(&json).unwrap_or_else(|e| panic!("{path:?} as {json}: {e}"));
            let BuildEventKind::ResultEnd { addr: got, .. } = back.kind else {
                panic!("wrong variant: {back:?}");
            };
            assert_eq!(got, addr, "{json}");
        }
    }

    /// The wait row names cleanup as the cause only when removals are
    /// pending: not for a non-`sandbox` wait (`None`), nor for a `sandbox`
    /// wait with none pending (`Some(0)`).
    #[test]
    fn admission_wait_text_names_pending_removals_only_when_there_are_some() {
        let text = |pending| {
            admission_wait_text("//a:b", "sandbox", Unit::Count, 1, 0, None, pending, "41s")
        };
        let plain = "//a:b waits for sandbox 1 (0 free, 41s)";
        assert_eq!(text(None), plain);
        assert_eq!(text(Some(0)), plain);
        assert_eq!(
            text(Some(1)),
            format!("{plain} — cleanup is behind: 1 removal pending")
        );
        assert_eq!(
            text(Some(3)),
            format!("{plain} — cleanup is behind: 3 removals pending")
        );
    }

    /// `AdmissionWaitStart` from a host predating `removals_pending` decodes
    /// as `None`, and a frame without it serializes without the key.
    #[test]
    fn an_old_admission_wait_has_no_removals_pending() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"AdmissionWaitStart","addr":"//a:x",
            "pool":"cpu","need":1,"free":0,"ahead":0}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match &ev.kind {
            BuildEventKind::AdmissionWaitStart {
                removals_pending, ..
            } => assert_eq!(*removals_pending, None),
            other => panic!("wrong variant: {other:?}"),
        }
        let json = serde_json::to_string(&ev).expect("encode");
        assert!(!json.contains("removals_pending"), "{json}");
    }

    /// A waiter held back for the oldest one names it, each amount in its own
    /// pool's unit; the cleanup cause still follows.
    #[test]
    fn the_wait_text_names_what_it_yields_to() {
        let to = |pool: &str, need| YieldingToData {
            pool: pool.into(),
            need,
        };
        let cpu = 1_000_000;
        assert_eq!(
            admission_wait_text(
                "//a:b",
                "cpu",
                Unit::Cpu,
                4 * cpu,
                2 * cpu,
                None,
                None,
                "41s"
            ),
            "//a:b waits for cpu 4 (2 free, 41s)",
            "unchanged without it"
        );
        assert_eq!(
            admission_wait_text(
                "//a:b",
                "cpu",
                Unit::Cpu,
                cpu,
                3 * cpu,
                Some((&to("cpu", 8 * cpu), Unit::Cpu)),
                None,
                "41s"
            ),
            "//a:b waits for cpu 1 (3 free, yielding to a cpu 8 run, 41s)"
        );
        // The pool yielded for is not the one the row waits on.
        assert_eq!(
            admission_wait_text(
                "//a:b",
                "cpu",
                Unit::Cpu,
                cpu,
                3 * cpu,
                Some((&to("memory", 2 << 30), Unit::Bytes)),
                None,
                "41s"
            ),
            "//a:b waits for cpu 1 (3 free, yielding to a memory 2.0 GiB run, 41s)"
        );
        assert_eq!(
            admission_wait_text(
                "//a:b",
                "sandbox",
                Unit::Count,
                1,
                2,
                Some((&to("cpu", 8 * cpu), Unit::Cpu)),
                Some(3),
                "41s"
            ),
            "//a:b waits for sandbox 1 (2 free, yielding to a cpu 8 run, 41s) — cleanup is \
             behind: 3 removals pending"
        );
    }

    /// `ExecuteStart.admitted` and `AdmissionWaitStart.yielding_to` are
    /// additive in both directions: a frame from a host that predates them
    /// reads as absent, a value from a newer host reads as `unknown`, a
    /// consumer that predates them still reads a frame that carries them,
    /// and a frame without them is spelled as it was before.
    #[test]
    fn an_old_frame_without_the_new_fields_still_parses() {
        let old_start = r#"{"at_unix_ms":1,"kind":{"type":"ExecuteStart","addr":"//a:x",
            "driver":"exec","cache":true,"declared":{"cpu":1000000},
            "reserved":{"cpu":1000000},"queued_ms":3}}"#;
        let start: BuildEvent = serde_json::from_str(old_start).expect("old frame must decode");
        match &start.kind {
            BuildEventKind::ExecuteStart { admitted, .. } => {
                assert_eq!(*admitted, None, "absent, never `arrival`");
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let old_wait = r#"{"at_unix_ms":1,"kind":{"type":"AdmissionWaitStart","addr":"//a:x",
            "pool":"cpu","need":1,"free":0,"ahead":0}}"#;
        let wait: BuildEvent = serde_json::from_str(old_wait).expect("old frame must decode");
        match &wait.kind {
            BuildEventKind::AdmissionWaitStart { yielding_to, .. } => {
                assert_eq!(*yielding_to, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        // Absent stays absent on the wire.
        for ev in [&start, &wait] {
            let json = serde_json::to_string(ev).expect("encode");
            assert!(
                !json.contains("admitted") && !json.contains("yielding_to"),
                "{json}"
            );
        }

        // A way of being admitted this build does not know.
        let future = r#"{"at_unix_ms":1,"kind":{"type":"ExecuteStart","addr":"//a:x",
            "driver":"exec","cache":true,"admitted":"future"}}"#;
        let ev: BuildEvent = serde_json::from_str(future).expect("unknown value must decode");
        match ev.kind {
            BuildEventKind::ExecuteStart { admitted, .. } => {
                assert_eq!(admitted, Some(AdmittedKind::Unknown));
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // What a new host puts on the wire.
        let new_start = serde_json::to_string(&BuildEvent {
            fetch: None,
            at_unix_ms: 2,
            kind: BuildEventKind::ExecuteStart {
                addr: "//a:x".into(),
                driver: "exec".into(),
                cache: true,
                declared: None,
                reserved: None,
                queued_ms: Some(3),
                admitted: Some(AdmittedKind::Handoff),
                output_groups: vec!["out".into()],
                log_not_streamed: false,
            },
        })
        .expect("encode");
        assert!(new_start.contains(r#""admitted":"handoff""#), "{new_start}");
        let new_wait = serde_json::to_string(&BuildEvent {
            fetch: None,
            at_unix_ms: 2,
            kind: BuildEventKind::AdmissionWaitStart {
                addr: "//a:x".into(),
                pool: "cpu".into(),
                need: 1_000_000,
                free: 3_000_000,
                ahead: 2,
                removals_pending: None,
                yielding_to: Some(YieldingToData {
                    pool: "cpu".into(),
                    need: 8_000_000,
                }),
            },
        })
        .expect("encode");
        assert!(
            new_wait.contains(r#""yielding_to":{"pool":"cpu","need":8000000}"#),
            "{new_wait}"
        );
        for kind in [
            AdmittedKind::Arrival,
            AdmittedKind::Head,
            AdmittedKind::Handoff,
            AdmittedKind::Pass,
            AdmittedKind::Unknown,
        ] {
            assert_eq!(
                serde_json::to_string(&kind).expect("encode"),
                format!("\"{}\"", kind.as_str())
            );
        }

        // An older consumer: these events as they were before the fields
        // existed, with the same serde attributes as `BuildEventKind`.
        #[derive(Debug, Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(Debug, Deserialize)]
        #[serde(tag = "type")]
        enum OldKind {
            ExecuteStart {
                addr: String,
                #[serde(default)]
                queued_ms: Option<u64>,
            },
            AdmissionWaitStart {
                addr: String,
                pool: String,
                need: u64,
                free: u64,
                ahead: u64,
                #[serde(default)]
                removals_pending: Option<u64>,
            },
            #[serde(other)]
            Unknown,
        }
        let old: OldEvent = serde_json::from_str(&new_start).expect("an old consumer must decode");
        match old.kind {
            OldKind::ExecuteStart { addr, queued_ms } => {
                assert_eq!((addr.as_str(), queued_ms), ("//a:x", Some(3)));
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let old: OldEvent = serde_json::from_str(&new_wait).expect("an old consumer must decode");
        match old.kind {
            OldKind::AdmissionWaitStart {
                addr,
                pool,
                need,
                free,
                ahead,
                removals_pending,
            } => {
                assert_eq!((addr.as_str(), pool.as_str()), ("//a:x", "cpu"));
                assert_eq!((need, free, ahead), (1_000_000, 3_000_000, 2));
                assert_eq!(removals_pending, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// A newer host may add a field inside `yielding_to`. This build ignores
    /// it and keeps the two it knows, so the frame decodes and a hook's
    /// stream goes on.
    #[test]
    fn an_unknown_field_inside_yielding_to_is_ignored() {
        let newer = r#"{"at_unix_ms":1,"kind":{"type":"AdmissionWaitStart","addr":"//a:x",
            "pool":"cpu","need":1,"free":3,"ahead":2,
            "yielding_to":{"pool":"cpu","need":1,"extra":2}}}"#;
        let ev: BuildEvent = serde_json::from_str(newer).expect("unknown inner fields are ignored");
        match ev.kind {
            BuildEventKind::AdmissionWaitStart { yielding_to, .. } => {
                assert_eq!(
                    yielding_to,
                    Some(YieldingToData {
                        pool: "cpu".into(),
                        need: 1,
                    })
                );
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `ResultLockWaitStart` from a host predating `in_use_by_readers` decodes,
    /// and reads as "not known to be readers" — the only thing it could say.
    #[test]
    fn an_old_lock_wait_defaults_to_not_readers() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"ResultLockWaitStart","addr":"//a:x",
            "holder_pid":null}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match ev.kind {
            BuildEventKind::ResultLockWaitStart {
                holder_pid,
                in_use_by_readers,
                ..
            } => {
                assert_eq!(holder_pid, None);
                assert!(!in_use_by_readers);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `CacheOutcome` from a host predating `reason` and `stale_host_path`
    /// decodes with neither, and an outcome without them encodes as it always
    /// did, so an older reader sees the same frame.
    #[test]
    fn an_old_cache_outcome_has_no_reason() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"CacheOutcome","addr":"//a:x",
            "outcome":"miss"}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match &ev.kind {
            BuildEventKind::CacheOutcome {
                reason,
                stale_host_path,
                ..
            } => {
                assert_eq!(*reason, None);
                assert_eq!(*stale_host_path, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }
        let back = serde_json::to_string(&ev).expect("encode");
        assert!(!back.contains("reason"), "{back}");
        assert!(!back.contains("stale_host_path"), "{back}");

        // A frame with `reason` but from before `stale_host_path`.
        let reasoned = r#"{"at_unix_ms":1,"kind":{"type":"CacheOutcome","addr":"//a:x",
            "outcome":"miss","reason":"stale: host path /nix/store/x is gone"}}"#;
        let ev: BuildEvent = serde_json::from_str(reasoned).expect("frame must decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::CacheOutcome {
                reason: Some(_),
                stale_host_path: None,
                ..
            }
        ));

        let stale = BuildEventKind::CacheOutcome {
            addr: "//a:x".into(),
            outcome: CacheOutcomeKind::Miss,
            reason: Some("stale".into()),
            stale_host_path: Some("/nix/store/x".into()),
        };
        let json = serde_json::to_string(&stale).expect("encode");
        let again: BuildEventKind = serde_json::from_str(&json).expect("decode");
        assert!(matches!(
            again,
            BuildEventKind::CacheOutcome { reason: Some(r), stale_host_path: Some(p), .. }
                if r == "stale" && p == "/nix/store/x"
        ));
    }

    /// `RequestConfig` from a host predating `scratch_disabled`.
    ///
    /// The default must read as "scratch was on", which is the truth for every
    /// frame emitted before the field existed. The positive spelling would
    /// default these to "scratch was off" and have consumers report a
    /// deliberate-looking audit on runs that never asked for one.
    #[test]
    fn an_old_request_config_defaults_to_scratch_enabled() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"RequestConfig","max_workers":8,
            "fail_fast":false}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match ev.kind {
            BuildEventKind::RequestConfig {
                scratch_disabled, ..
            } => assert!(
                !scratch_disabled,
                "a host with no such field had scratch enabled",
            ),
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `RequestConfig` from a host predating resources announces no pools.
    #[test]
    fn an_old_request_config_has_no_pools() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"RequestConfig","max_workers":8,
            "fail_fast":false,"scratch_disabled":false}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match ev.kind {
            BuildEventKind::RequestConfig {
                max_workers,
                resources,
                ..
            } => {
                assert_eq!(max_workers, 8);
                assert!(resources.is_empty(), "{resources:?}");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `ExecuteStart` from a host predating resources declared and reserved
    /// nothing — `None`, which a consumer counts as one CPU — and a new frame
    /// round-trips both maps.
    #[test]
    fn an_old_execute_start_reserved_nothing() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"ExecuteStart","addr":"//a:x",
            "driver":"exec","cache":true}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        match ev.kind {
            BuildEventKind::ExecuteStart {
                declared,
                reserved,
                queued_ms,
                ..
            } => {
                assert_eq!(declared, None);
                assert_eq!(reserved, None);
                assert_eq!(queued_ms, None, "an old frame says nothing of a wait");
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let new = BuildEvent {
            fetch: None,
            at_unix_ms: 2,
            kind: BuildEventKind::ExecuteStart {
                addr: "//a:x".into(),
                driver: "exec".into(),
                cache: true,
                declared: Some(BTreeMap::from([("cpu".into(), 16_000_000)])),
                reserved: Some(BTreeMap::from([("cpu".into(), 4_000_000)])),
                queued_ms: Some(1500),
                admitted: None,
                output_groups: Vec::new(),
                log_not_streamed: false,
            },
        };
        let back: BuildEvent =
            serde_json::from_str(&serde_json::to_string(&new).expect("encode")).expect("decode");
        match back.kind {
            BuildEventKind::ExecuteStart {
                reserved,
                queued_ms,
                ..
            } => {
                assert_eq!(reserved, Some(BTreeMap::from([("cpu".into(), 4_000_000)])));
                assert_eq!(queued_ms, Some(1500));
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn amounts_display_in_the_pools_unit() {
        assert_eq!(display_amount(Unit::Cpu, 4_000_000), "4");
        assert_eq!(display_amount(Unit::Cpu, 500_000), "0.5");
        assert_eq!(display_amount(Unit::Cpu, 10), "0.00001");
        assert_eq!(display_amount(Unit::Bytes, 2 << 30), "2.0 GiB");
        assert_eq!(display_amount(Unit::Count, 2), "2");
    }

    /// A pool's unit comes from `units`; a pool missing there has its
    /// default, and an unknown unit name reads as the default too.
    #[test]
    fn unit_of_reads_the_announced_unit_else_the_default() {
        let units = BTreeMap::from([
            ("scratch_disk".to_owned(), "bytes".to_owned()),
            ("odd".to_owned(), "furlongs".to_owned()),
        ]);
        assert_eq!(unit_of(&units, "scratch_disk"), Unit::Bytes);
        assert_eq!(unit_of(&units, "memory"), Unit::Bytes);
        assert_eq!(unit_of(&units, "cpu"), Unit::Cpu);
        assert_eq!(unit_of(&units, "gpu"), Unit::Count);
        assert_eq!(unit_of(&units, "odd"), Unit::Count);
        assert_eq!(
            clamp_text(
                Some(&BTreeMap::from([("scratch_disk".into(), 8 << 30)])),
                Some(&BTreeMap::from([("scratch_disk".into(), 4 << 30)])),
                |p| unit_of(&units, p),
            )
            .as_deref(),
            Some("scratch_disk 8.0 GiB→4.0 GiB")
        );
    }

    /// The scratch spans decode with their detail fields absent — the shape an
    /// older host, or one that emits only the `Start` half, produces.
    #[test]
    fn scratch_prepare_end_decodes_without_its_detail_fields() {
        let frame = r#"{"at_unix_ms":1,"kind":{"type":"ScratchPrepareEnd",
            "addr":"//a:x","scratch":"//b:cache","error":null}}"#;
        let ev: BuildEvent = serde_json::from_str(frame).expect("must decode");
        match ev.kind {
            BuildEventKind::ScratchPrepareEnd {
                outcome,
                bytes,
                path_mismatch,
                ..
            } => {
                assert_eq!(outcome, "");
                assert_eq!(bytes, 0);
                assert!(!path_mismatch);
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `GcTargetSwept` keeps its shape, and `GcFailureLogsSwept` decodes with
    /// its fields absent.
    #[test]
    fn gc_event_old_frame_decodes() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"GcTargetSwept",
            "revisions_removed":2,"bytes_removed":8}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("old frame must decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::GcTargetSwept {
                revisions_removed: 2,
                bytes_removed: 8
            }
        ));
        let bare = r#"{"at_unix_ms":1,"kind":{"type":"GcFailureLogsSwept"}}"#;
        let ev: BuildEvent = serde_json::from_str(bare).expect("bare frame must decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::GcFailureLogsSwept {
                removed: 0,
                bytes_removed: 0
            }
        ));
    }

    /// `GcReplacedBlobsSwept` decodes with its fields absent.
    #[test]
    fn gc_replaced_blobs_frame_decodes_with_fields_absent() {
        let bare = r#"{"at_unix_ms":1,"kind":{"type":"GcReplacedBlobsSwept"}}"#;
        let ev: BuildEvent = serde_json::from_str(bare).expect("bare frame must decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::GcReplacedBlobsSwept {
                removed: 0,
                bytes_removed: 0,
                revisions_left: 0
            }
        ));
    }

    /// `GcCacheDb` decodes with every field absent (each is defaulted), and a
    /// full frame round-trips.
    #[test]
    fn gc_cache_db_frame_decodes_with_fields_absent() {
        let bare = r#"{"at_unix_ms":1,"kind":{"type":"GcCacheDb"}}"#;
        let ev: BuildEvent = serde_json::from_str(bare).expect("bare frame must decode");
        match ev.kind {
            BuildEventKind::GcCacheDb {
                file_bytes,
                wal_bytes,
                live_bytes,
                free_bytes,
                mode,
                action,
                freed_bytes,
                needed_bytes,
                available_bytes,
                detail,
            } => {
                assert_eq!(
                    (file_bytes, wal_bytes, live_bytes, free_bytes),
                    (0, 0, 0, 0)
                );
                assert_eq!((freed_bytes, needed_bytes, available_bytes), (0, 0, 0));
                assert_eq!((mode.as_str(), action.as_str()), ("", ""));
                assert_eq!(detail, None);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        let full = r#"{"at_unix_ms":1,"kind":{"type":"GcCacheDb","file_bytes":10,
            "wal_bytes":1,"live_bytes":7,"free_bytes":3,"mode":"none",
            "action":"skipped","freed_bytes":0,"needed_bytes":9,
            "available_bytes":4,"detail":"short"}}"#;
        let ev: BuildEvent = serde_json::from_str(full).expect("full frame must decode");
        let back = serde_json::to_string(&ev).expect("encode");
        let again: BuildEvent = serde_json::from_str(&back).expect("re-decode");
        assert!(matches!(
            again.kind,
            BuildEventKind::GcCacheDb {
                file_bytes: 10,
                needed_bytes: 9,
                available_bytes: 4,
                ..
            }
        ));
    }

    /// A frame from a host *newer* than this build: it carries fields this build
    /// has never heard of. Serde ignores unknown fields by default, and nothing
    /// here sets `deny_unknown_fields` — adding it would break this.
    #[test]
    fn newer_host_frame_with_unknown_fields_decodes() {
        let newer = r#"{"at_unix_ms":1,"kind":{"type":"ResultEnd","addr":"//a:x",
            "error":null,"upstream_of":null,"exit_status":null,"log_tail":null,
            "some_field_from_the_future":{"nested":true}}}"#;
        let ev: BuildEvent = serde_json::from_str(newer).expect("unknown fields are ignored");
        assert!(matches!(ev.kind, BuildEventKind::ResultEnd { .. }));
    }

    /// An event *kind* from a newer host. Without `Unknown`'s `#[serde(other)]`
    /// this fails to deserialize, and one such event silently ends the whole
    /// stream for an out-of-process hook while it believes the build finished.
    #[test]
    fn unknown_event_kind_decodes_instead_of_ending_the_stream() {
        let future = r#"{"at_unix_ms":1,"kind":{"type":"SomethingInventedLater","x":1}}"#;
        let ev: BuildEvent = serde_json::from_str(future).expect("unknown kind must not be fatal");
        assert!(matches!(ev.kind, BuildEventKind::Unknown));
    }

    /// A whole stream survives an unknown kind in the middle — the property that
    /// actually matters, since the failure mode is truncation, not one lost event.
    #[test]
    fn a_stream_continues_past_an_unknown_kind() {
        let frames = [
            r#"{"at_unix_ms":1,"kind":{"type":"RequestConfig","max_workers":8,"fail_fast":false}}"#,
            r#"{"at_unix_ms":2,"kind":{"type":"FutureKind","whatever":true}}"#,
            r#"{"at_unix_ms":3,"kind":{"type":"ResultEnd","addr":"//a:x","error":null}}"#,
        ];
        let decoded: Vec<BuildEvent> = frames
            .iter()
            .map(|f| serde_json::from_str(f).expect("every frame decodes"))
            .collect();
        assert_eq!(decoded.len(), 3);
        assert!(matches!(decoded[1].kind, BuildEventKind::Unknown));
        assert!(matches!(decoded[2].kind, BuildEventKind::ResultEnd { .. }));
    }

    /// New fields round-trip when both sides know them.
    #[test]
    fn structured_failure_detail_round_trips() {
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 7,
            kind: BuildEventKind::ResultEnd {
                left_behind: None,
                failure: None,
                duplicate: false,
                addr: addr_of("//a:x"),
                error: Some("target failed".into()),
                upstream_of: Some("//base:proto".into()),
                upstream_file: Some("base/BUILD".into()),
                path: vec!["//a:top".into(), "//a:x".into()],
                exit_status: Some("exit status: 1".into()),
                exit_code: Some(1),
                log_tail: Some(LogTailData {
                    text: "FAIL".into(),
                    start_line: 88,
                    streamed: false,
                }),
                timed_out: Some(TimedOutData {
                    timeout_ms: 600_000,
                    abandoned: true,
                }),
                cancelled: false,
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        // False is the default an older reader assumes: never written.
        assert!(!json.contains("cancelled"), "{json}");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        match back.kind {
            BuildEventKind::ResultEnd {
                upstream_of,
                exit_status,
                exit_code,
                log_tail,
                timed_out,
                ..
            } => {
                assert_eq!(upstream_of.as_deref(), Some("//base:proto"));
                assert_eq!(exit_status.as_deref(), Some("exit status: 1"));
                assert_eq!(exit_code, Some(1));
                assert_eq!(log_tail.map(|l| l.start_line), Some(88));
                assert_eq!(
                    timed_out,
                    Some(TimedOutData {
                        timeout_ms: 600_000,
                        abandoned: true
                    })
                );
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// A duplicate end naming its own broken file, with no `upstream_of`,
    /// keeps that shape across the wire (a session records and replays it):
    /// the file is not paired with an address on the way back.
    #[test]
    fn duplicate_end_with_file_round_trips() {
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 7,
            kind: BuildEventKind::ResultEnd {
                left_behind: None,
                failure: None,
                duplicate: true,
                addr: addr_of("//d:t2"),
                error: Some("evaluating d/BUILD: boom".into()),
                upstream_of: None,
                upstream_file: Some("d/BUILD".into()),
                path: Vec::new(),
                exit_status: None,
                exit_code: None,
                log_tail: None,
                timed_out: None,
                cancelled: false,
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        match back.kind {
            BuildEventKind::ResultEnd {
                duplicate,
                upstream_of,
                upstream_file,
                ..
            } => {
                assert!(duplicate, "{json}");
                assert_eq!(upstream_of, None, "{json}");
                assert_eq!(upstream_file.as_deref(), Some("d/BUILD"), "{json}");
            }
            other => panic!("wrong variant: {other:?}"),
        }
    }

    /// `ResultOutputs` round-trips, a frame missing its groups decodes, a
    /// consumer built before it skips it as `Unknown` and reads on, and
    /// `ExecuteStart.output_groups` is absent from the wire when empty and
    /// read back when not, by a decoder that predates it too.
    #[test]
    fn result_outputs_round_trips_and_old_decoders_see_unknown() {
        let groups = vec![
            OutputGroupSummary {
                group: String::new(),
                size: Some(12),
                hash: Some("ab12".into()),
                artifacts: 1,
            },
            OutputGroupSummary {
                group: "rust".into(),
                size: None,
                hash: None,
                artifacts: 2,
            },
        ];
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 4,
            kind: BuildEventKind::ResultOutputs {
                addr: "//a:x".into(),
                groups: groups.clone(),
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        assert!(
            matches!(
                &back.kind,
                BuildEventKind::ResultOutputs { addr, groups: g } if addr == "//a:x" && *g == groups
            ),
            "{back:?}"
        );
        let sparse = r#"{"at_unix_ms":1,"kind":{"type":"ResultOutputs","addr":"//a:x"}}"#;
        let ev: BuildEvent = serde_json::from_str(sparse).expect("sparse frame decodes");
        assert!(
            matches!(ev.kind, BuildEventKind::ResultOutputs { ref groups, .. } if groups.is_empty())
        );

        let start = |output_groups: Vec<String>| {
            serde_json::to_string(&BuildEvent {
                fetch: None,
                at_unix_ms: 2,
                kind: BuildEventKind::ExecuteStart {
                    addr: "//a:x".into(),
                    driver: "exec".into(),
                    cache: true,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                    output_groups,
                    log_not_streamed: false,
                },
            })
            .expect("encode")
        };
        assert!(!start(Vec::new()).contains("output_groups"));
        let named = start(vec!["out".into(), "gen".into()]);
        let back: BuildEvent = serde_json::from_str(&named).expect("decode");
        assert!(
            matches!(
                &back.kind,
                BuildEventKind::ExecuteStart { output_groups, .. } if output_groups == &["out", "gen"]
            ),
            "{back:?}"
        );

        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ResultStart {
                #[expect(dead_code, reason = "decoded only to prove the shape")]
                addr: String,
            },
            ExecuteStart {
                #[expect(dead_code, reason = "decoded only to prove the shape")]
                addr: String,
            },
            #[serde(other)]
            Unknown,
        }
        let stream = [
            json,
            named,
            r#"{"at_unix_ms":5,"kind":{"type":"ResultStart","addr":"//a:x"}}"#.into(),
        ];
        let old: Vec<OldKind> = stream
            .iter()
            .map(|l| {
                serde_json::from_str::<OldEvent>(l)
                    .expect("old decoder")
                    .kind
            })
            .collect();
        assert!(
            matches!(
                old.as_slice(),
                [
                    OldKind::Unknown,
                    OldKind::ExecuteStart { .. },
                    OldKind::ResultStart { .. }
                ]
            ),
            "{old:?}"
        );
    }

    /// `LogTailData.streamed` is absent from the wire when false (a tail that
    /// did not stream encodes as before it existed), read back when true, and
    /// false in a tail from a host that predates it.
    #[test]
    fn log_tail_streamed_is_additive() {
        let tail = |streamed: bool| {
            serde_json::to_string(&LogTailData {
                text: "boom\n".into(),
                start_line: 3,
                streamed,
            })
            .expect("encode")
        };
        assert_eq!(tail(false), r#"{"text":"boom\n","start_line":3}"#);
        let set = tail(true);
        assert_eq!(set, r#"{"text":"boom\n","start_line":3,"streamed":true}"#);
        let read = |s: &str| serde_json::from_str::<LogTailData>(s).expect("decode");
        assert!(read(&set).streamed);
        let older = read(r#"{"text":"boom\n","start_line":3}"#);
        assert_eq!(
            older,
            LogTailData {
                text: "boom\n".into(),
                start_line: 3,
                streamed: false,
            }
        );
    }

    /// `ExecuteStart.log_not_streamed` is absent from the wire when false,
    /// read back when true, defaults to false in a frame from a host that
    /// predates it, and a decoder that predates it reads the start anyway.
    #[test]
    fn execute_start_log_not_streamed_is_additive() {
        let start = |log_not_streamed: bool| {
            serde_json::to_string(&BuildEvent {
                fetch: None,
                at_unix_ms: 2,
                kind: BuildEventKind::ExecuteStart {
                    addr: "//a:x".into(),
                    driver: "exec".into(),
                    cache: true,
                    declared: None,
                    reserved: None,
                    queued_ms: None,
                    admitted: None,
                    output_groups: Vec::new(),
                    log_not_streamed,
                },
            })
            .expect("encode")
        };
        assert!(!start(false).contains("log_not_streamed"));
        let set = start(true);
        assert!(set.contains(r#""log_not_streamed":true"#), "{set}");
        let read = |line: &str| match serde_json::from_str::<BuildEvent>(line)
            .expect("decode")
            .kind
        {
            BuildEventKind::ExecuteStart {
                log_not_streamed, ..
            } => log_not_streamed,
            other => panic!("{other:?}"),
        };
        assert!(read(&set));
        let older = r#"{"at_unix_ms":1,"kind":{"type":"ExecuteStart","addr":"//a:x","driver":"exec","cache":true}}"#;
        assert!(!read(older));

        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ExecuteStart {
                addr: String,
            },
            #[serde(other)]
            Unknown,
        }
        let old: OldEvent = serde_json::from_str(&set).expect("old decoder");
        assert!(
            matches!(&old.kind, OldKind::ExecuteStart { addr } if addr == "//a:x"),
            "{:?}",
            old.kind
        );
    }

    /// The plugin asset events' wire form is fixed, each decodes with every
    /// field missing, an outcome from the future reads as unknown, and a
    /// consumer built before them reads on.
    #[test]
    fn plugin_asset_events_round_trip_and_old_decoders_see_unknown() {
        let cases = [
            r#"{"type":"PluginAssetDownloadStart","id":7,"plugin":"go","asset":"sdk"}"#,
            r#"{"type":"PluginAssetDownloadProgress","id":7,"bytes":5}"#,
            r#"{"type":"PluginAssetDownloadProgress","id":7,"bytes":5,"total_bytes":9}"#,
            r#"{"type":"PluginAssetDownloadRetry","id":7,"attempt":1,"wait_ms":1000,"reason":"HTTP 503"}"#,
            r#"{"type":"PluginAssetDownloadEnd","id":7,"outcome":"done","bytes":9}"#,
            r#"{"type":"PluginAssetDownloadEnd","id":7,"outcome":"failed","bytes":9,"error":"HTTP 404"}"#,
            r#"{"type":"PluginAssetDownloadEnd","id":7,"outcome":"cancelled","bytes":9}"#,
            r#"{"type":"PluginAssetWaitStart","addr":"//a:x","id":7}"#,
            r#"{"type":"PluginAssetWaitEnd","addr":"//a:x","id":7}"#,
        ];
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            #[serde(other)]
            Unknown,
        }
        for json in cases {
            let kind: BuildEventKind = serde_json::from_str(json).expect("decode");
            assert_eq!(serde_json::to_string(&kind).expect("encode"), json);
            let OldKind::Unknown = serde_json::from_str(json).expect("old decoder");
            let tag = json.split(',').next().expect("a tag");
            let bare: BuildEventKind =
                serde_json::from_str(&format!("{tag}}}")).expect("no fields");
            assert!(!matches!(bare, BuildEventKind::Unknown), "{tag}");
        }
        assert!(matches!(
            serde_json::from_str(r#"{"type":"PluginAssetDownloadEnd","outcome":"paused"}"#)
                .expect("decode"),
            BuildEventKind::PluginAssetDownloadEnd {
                outcome: DownloadOutcome::Unknown,
                ..
            }
        ));
    }

    /// The credential wait and the per-target skip round-trip, a frame
    /// missing their fields or carrying a newer value decodes, and a consumer
    /// built before them skips them as `Unknown` and reads on.
    #[test]
    fn credential_waits_and_skips_round_trip_and_old_decoders_see_unknown() {
        let wait = |outcome| BuildEventKind::RemoteCacheCredentialWaitEnd {
            addr: "//a:x".into(),
            credential: "//auth:c".into(),
            outcome,
        };
        let skip = |cause, needed_by: Option<&str>| BuildEventKind::RemoteCacheSkipped {
            addr: "//a:x".into(),
            cache: "shared".into(),
            credential: "//auth:c".into(),
            reason: "closure_pending".into(),
            cause,
            needed_by: needed_by.map(str::to_owned),
        };
        let cases = [
            (
                BuildEventKind::RemoteCacheCredentialWaitStart {
                    addr: "//a:x".into(),
                    credential: "//auth:c".into(),
                },
                r#"{"type":"RemoteCacheCredentialWaitStart","addr":"//a:x","credential":"//auth:c"}"#,
            ),
            (
                wait(CredentialWaitOutcome::Answered),
                r#"{"type":"RemoteCacheCredentialWaitEnd","addr":"//a:x","credential":"//auth:c","outcome":"answered"}"#,
            ),
            (
                wait(CredentialWaitOutcome::Released),
                r#"{"type":"RemoteCacheCredentialWaitEnd","addr":"//a:x","credential":"//auth:c","outcome":"released"}"#,
            ),
            (
                wait(CredentialWaitOutcome::Cancelled),
                r#"{"type":"RemoteCacheCredentialWaitEnd","addr":"//a:x","credential":"//auth:c","outcome":"cancelled"}"#,
            ),
            (
                skip(Some(CacheSkipCause::NeededByProvider), Some("//gen:b")),
                r#"{"type":"RemoteCacheSkipped","addr":"//a:x","cache":"shared","credential":"//auth:c","reason":"closure_pending","cause":"needed_by_provider","needed_by":"//gen:b"}"#,
            ),
            (
                skip(Some(CacheSkipCause::NeededTargetBlocked), None),
                r#"{"type":"RemoteCacheSkipped","addr":"//a:x","cache":"shared","credential":"//auth:c","reason":"closure_pending","cause":"needed_target_blocked"}"#,
            ),
            (
                skip(None, None),
                r#"{"type":"RemoteCacheSkipped","addr":"//a:x","cache":"shared","credential":"//auth:c","reason":"closure_pending"}"#,
            ),
        ];

        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            #[serde(other)]
            Unknown,
        }
        for (kind, want) in &cases {
            let json = serde_json::to_string(kind).expect("encode");
            assert_eq!(json, *want);
            let back: BuildEventKind = serde_json::from_str(&json).expect("decode");
            assert_eq!(serde_json::to_string(&back).expect("encode"), *want);
            let OldKind::Unknown = serde_json::from_str(&json).expect("old decoder");
        }

        let decode = |json: &str| serde_json::from_str::<BuildEventKind>(json).expect("decodes");
        for json in [
            r#"{"type":"RemoteCacheCredentialWaitEnd"}"#,
            r#"{"type":"RemoteCacheCredentialWaitEnd","outcome":"from_the_future"}"#,
        ] {
            assert!(
                matches!(
                    decode(json),
                    BuildEventKind::RemoteCacheCredentialWaitEnd {
                        outcome: CredentialWaitOutcome::Unknown,
                        ..
                    }
                ),
                "{json}"
            );
        }
        assert!(matches!(
            decode(r#"{"type":"RemoteCacheSkipped","addr":"//a:x"}"#),
            BuildEventKind::RemoteCacheSkipped {
                cause: None,
                needed_by: None,
                ..
            }
        ));
        assert!(matches!(
            decode(r#"{"type":"RemoteCacheSkipped","cause":"from_the_future"}"#),
            BuildEventKind::RemoteCacheSkipped {
                cause: Some(CacheSkipCause::Unknown),
                ..
            }
        ));
    }

    /// `PoolUsage` round-trips, a frame missing its later fields decodes,
    /// and a consumer built before it skips it as `Unknown` and reads on.
    #[test]
    fn pool_usage_round_trips_and_old_decoders_see_unknown() {
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 4,
            kind: BuildEventKind::PoolUsage {
                pool: "sandbox".into(),
                held: 9,
                capacity: 48,
                waiting: 2,
                removals_pending: 3,
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        assert!(
            matches!(
                back.kind,
                BuildEventKind::PoolUsage {
                    ref pool,
                    held: 9,
                    capacity: 48,
                    waiting: 2,
                    removals_pending: 3,
                } if pool == "sandbox"
            ),
            "{back:?}"
        );
        let sparse = r#"{"at_unix_ms":1,"kind":{"type":"PoolUsage","pool":"cpu"}}"#;
        let ev: BuildEvent = serde_json::from_str(sparse).expect("sparse frame decodes");
        assert!(matches!(
            ev.kind,
            BuildEventKind::PoolUsage {
                held: 0,
                waiting: 0,
                ..
            }
        ));

        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ResultStart {
                #[expect(dead_code, reason = "decoded only to prove the shape")]
                addr: String,
            },
            #[serde(other)]
            Unknown,
        }
        let stream = [
            json,
            r#"{"at_unix_ms":5,"kind":{"type":"ResultStart","addr":"//a:x"}}"#.into(),
        ];
        let old: Vec<OldKind> = stream
            .iter()
            .map(|l| {
                serde_json::from_str::<OldEvent>(l)
                    .expect("old decoder")
                    .kind
            })
            .collect();
        assert!(
            matches!(
                old.as_slice(),
                [OldKind::Unknown, OldKind::ResultStart { .. }]
            ),
            "{old:?}"
        );
    }

    /// A file culprit's `FileFailed` survives the wire, and a consumer built
    /// before it existed decodes it as `Unknown` and keeps reading; a
    /// non-announcing `ResultEnd` reads, to that consumer, as the failed end
    /// it was before the flag existed.
    #[test]
    fn older_consumer_decodes_file_culprit_as_unknown() {
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 4,
            kind: BuildEventKind::FileFailed {
                file: "d/BUILD".into(),
                entry: addr_of("//d:t"),
                error: "evaluating d/BUILD: boom".into(),
                path: vec!["//a:a".into(), "//d:t".into()],
                failure: None,
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        assert!(
            matches!(
                &back.kind,
                BuildEventKind::FileFailed { file, entry, path, .. }
                    if file == "d/BUILD" && *entry == addr_of("//d:t") && path.len() == 2
            ),
            "{back:?}"
        );
        let sparse = r#"{"at_unix_ms":1,"kind":{"type":"FileFailed"}}"#;
        let ev: BuildEvent = serde_json::from_str(sparse).expect("sparse frame decodes");
        assert!(matches!(ev.kind, BuildEventKind::FileFailed { ref file, .. } if file.is_empty()));

        let dup = r#"{"at_unix_ms":6,"kind":{"type":"ResultEnd","addr":"//a:x","error":"boom","duplicate":true}}"#;
        let new: BuildEvent = serde_json::from_str(dup).expect("new decoder");
        assert!(matches!(
            new.kind,
            BuildEventKind::ResultEnd {
                duplicate: true,
                ..
            }
        ));

        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ResultStart {
                #[expect(dead_code, reason = "decoded only to prove the shape")]
                addr: String,
            },
            ResultEnd {
                addr: String,
                error: Option<String>,
            },
            #[serde(other)]
            Unknown,
        }
        let stream = [
            json,
            r#"{"at_unix_ms":5,"kind":{"type":"ResultStart","addr":"//a:x"}}"#.into(),
            dup.into(),
        ];
        let old: Vec<OldKind> = stream
            .iter()
            .map(|l| {
                serde_json::from_str::<OldEvent>(l)
                    .expect("old decoder")
                    .kind
            })
            .collect();
        assert!(
            matches!(
                old.as_slice(),
                [
                    OldKind::Unknown,
                    OldKind::ResultStart { .. },
                    OldKind::ResultEnd { addr, error: Some(_) }
                ] if addr == "//a:x"
            ),
            "{old:?}"
        );
    }

    /// The culprit's record rides `ResultEnd` and `FileFailed` (D5, PR 4)
    /// and round-trips; an end without one leaves the key off the wire. A
    /// consumer that predates it, or ignores it, decodes the same frames and
    /// still reads every older field, which the host keeps filled.
    #[test]
    fn failure_record_rides_the_end_and_older_decoders_ignore_it() {
        use crate::diagnostic::{Diagnostic, Stage};
        let mut rec = FailureRecord::new(Diagnostic::new(Stage::Run, "boom"));
        rec.addr = Some("//a:x".into());
        rec.log = Some(LogRef {
            path: Some("/h/failures/a_x/log.txt".into()),
            fill_id: Some("f1".into()),
            lines: 3,
            memory_tail: None,
        });
        let end = BuildEvent {
            fetch: None,
            at_unix_ms: 7,
            kind: BuildEventKind::ResultEnd {
                left_behind: None,
                duplicate: false,
                addr: addr_of("//a:x"),
                error: Some("boom".into()),
                upstream_of: None,
                upstream_file: None,
                path: vec!["//a:x".into()],
                exit_status: Some("exit status: 1".into()),
                exit_code: Some(1),
                log_tail: Some(LogTailData {
                    text: "FAIL\n".into(),
                    start_line: 1,
                    streamed: false,
                }),
                timed_out: None,
                cancelled: false,
                failure: Some(Box::new(rec.clone())),
            },
        };
        let mut file_rec = FailureRecord::new(Diagnostic::new(Stage::Eval, "bad"));
        file_rec.file = Some("d/BUILD".into());
        let file = BuildEvent {
            fetch: None,
            at_unix_ms: 8,
            kind: BuildEventKind::FileFailed {
                file: "d/BUILD".into(),
                entry: addr_of("//d:t"),
                error: "bad".into(),
                path: vec!["//d:t".into()],
                failure: Some(Box::new(file_rec.clone())),
            },
        };
        let frames: Vec<String> = [&end, &file]
            .iter()
            .map(|e| serde_json::to_string(e).expect("encode"))
            .collect();
        for frame in &frames {
            assert!(frame.contains(r#""failure":{"#), "{frame}");
        }
        let back: Vec<BuildEvent> = frames
            .iter()
            .map(|f| serde_json::from_str(f).expect("decode"))
            .collect();
        assert!(
            matches!(&back[0].kind, BuildEventKind::ResultEnd { failure: Some(r), .. } if **r == rec),
            "{:?}",
            back[0]
        );
        assert!(
            matches!(&back[1].kind, BuildEventKind::FileFailed { failure: Some(r), .. } if **r == file_rec),
            "{:?}",
            back[1]
        );
        let bare = r#"{"at_unix_ms":1,"kind":{"type":"ResultEnd","addr":"//a:x","error":null}}"#;
        let ev: BuildEvent = serde_json::from_str(bare).expect("an older host's end");
        assert!(matches!(
            ev.kind,
            BuildEventKind::ResultEnd { failure: None, .. }
        ));
        let mut none = end.clone();
        if let BuildEventKind::ResultEnd { failure, .. } = &mut none.kind {
            *failure = None;
        }
        let json = serde_json::to_string(&none).expect("encode");
        assert!(!json.contains("\"failure\""), "{json}");

        // A consumer built before the field: the kinds it knows, with the
        // fields it knows, and nothing else.
        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ResultEnd {
                addr: String,
                error: Option<String>,
                #[serde(default)]
                exit_code: Option<i32>,
                #[serde(default)]
                log_tail: Option<LogTailData>,
            },
            FileFailed {
                file: String,
                error: String,
            },
            #[serde(other)]
            Unknown,
        }
        let old: Vec<OldKind> = frames
            .iter()
            .map(|f| {
                serde_json::from_str::<OldEvent>(f)
                    .expect("old decoder")
                    .kind
            })
            .collect();
        assert!(
            matches!(
                old.as_slice(),
                [
                    OldKind::ResultEnd { addr, error: Some(e), exit_code: Some(1), log_tail: Some(t) },
                    OldKind::FileFailed { file, error: fe },
                ] if addr == "//a:x" && e == "boom" && t.text == "FAIL\n"
                    && file == "d/BUILD" && fe == "bad"
            ),
            "{old:?}"
        );
    }

    /// `SelectionIncomplete` survives the wire, and a consumer built before it
    /// existed skips it as `Unknown` instead of ending its stream.
    #[test]
    fn selection_incomplete_round_trips_and_old_decoders_see_unknown() {
        let groups = vec![SelectionGap {
            stage: "spec".into(),
            provider: "go".into(),
            count: 412,
            examples: vec![SelectionGapExample {
                scope: "//svc/api:build".into(),
                cause: "go list: exit status 1".into(),
            }],
        }];
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 9,
            kind: BuildEventKind::SelectionIncomplete {
                skipped: 412,
                groups: groups.clone(),
            },
        };
        let json = serde_json::to_string(&ev).expect("encode");
        let back: BuildEvent = serde_json::from_str(&json).expect("decode");
        match back.kind {
            BuildEventKind::SelectionIncomplete {
                skipped,
                groups: got,
            } => {
                assert_eq!(skipped, 412);
                assert_eq!(got, groups);
            }
            other => panic!("wrong variant: {other:?}"),
        }

        // The shape of this enum before the variant existed: tagged the same
        // way, with the same catch-all.
        #[derive(Debug, Deserialize)]
        #[serde(tag = "type")]
        enum OlderKind {
            #[expect(dead_code, reason = "only the variant tag is under test")]
            Matched { addrs: Vec<String>, complete: bool },
            #[serde(other)]
            Unknown,
        }
        #[derive(Debug, Deserialize)]
        struct OlderEvent {
            kind: OlderKind,
        }
        let old: OlderEvent =
            serde_json::from_str(&json).expect("an older consumer must decode it");
        assert!(matches!(old.kind, OlderKind::Unknown), "{old:?}");

        // And a trimmed frame decodes with every field defaulted.
        let bare = r#"{"at_unix_ms":1,"kind":{"type":"SelectionIncomplete"}}"#;
        let ev: BuildEvent = serde_json::from_str(bare).expect("must decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::SelectionIncomplete { skipped: 0, ref groups } if groups.is_empty()
        ));
    }

    fn fold(kinds: &[BuildEventKind]) -> CacheCounts {
        let mut c = CacheCounts::default();
        for k in kinds {
            c.apply(k);
        }
        c
    }

    fn outcome(o: CacheOutcomeKind) -> BuildEventKind {
        BuildEventKind::CacheOutcome {
            addr: "//a:x".into(),
            outcome: o,
            reason: None,
            stale_host_path: None,
        }
    }

    fn rebuilt(was: CacheHitKind) -> BuildEventKind {
        BuildEventKind::CacheHitRebuilt {
            addr: "//a:x".into(),
            was,
        }
    }

    #[test]
    fn cache_counts_fold_the_shared_stream() {
        let kinds: Vec<_> = test_support::cache_stream()
            .into_iter()
            .map(|e| e.kind)
            .collect();
        let c = fold(&kinds);
        assert_eq!(
            (c.local_hits(), c.remote_hits(), c.misses(), c.rebuilt()),
            test_support::CACHE_STREAM_EXPECTED
        );
        assert_eq!(c.consulted(), 7, "one count per cacheable target");
    }

    #[test]
    fn cache_counts_ignore_tier_events() {
        let c = fold(&[
            BuildEventKind::LocalCacheMiss {
                addr: "//a:x".into(),
            },
            BuildEventKind::RemoteCacheMiss {
                addr: "//a:x".into(),
            },
            BuildEventKind::LocalCacheHit {
                addr: "//a:y".into(),
            },
            BuildEventKind::RemoteCacheHit {
                addr: "//a:z".into(),
                cache: None,
            },
            BuildEventKind::RemoteCacheSkipped {
                addr: "//a:w".into(),
                cache: "shared".into(),
                credential: "//auth:c".into(),
                reason: "closure".into(),
                cause: None,
                needed_by: None,
            },
        ]);
        assert_eq!(c, CacheCounts::default());
        assert_eq!(c.hit_rate(), None, "nothing consulted is not 0%");
    }

    #[test]
    fn cache_counts_rebuilt_moves_one_from_its_was_kind_to_misses() {
        let c = fold(&[
            outcome(CacheOutcomeKind::LocalHit),
            outcome(CacheOutcomeKind::RemoteHit),
            rebuilt(CacheHitKind::Remote),
        ]);
        assert_eq!(
            (c.local_hits(), c.remote_hits(), c.misses(), c.rebuilt()),
            (1, 0, 1, 1)
        );
        assert_eq!(c.hit_rate(), Some(0.5));

        let c = fold(&[
            outcome(CacheOutcomeKind::LocalHit),
            rebuilt(CacheHitKind::Local),
        ]);
        assert_eq!(
            (c.local_hits(), c.remote_hits(), c.misses(), c.rebuilt()),
            (0, 0, 1, 1)
        );
        assert_eq!(c.hit_rate(), Some(0.0));
    }

    /// A stream joined after the hit was emitted cannot underflow.
    #[test]
    fn cache_counts_saturate() {
        let c = fold(&[rebuilt(CacheHitKind::Local)]);
        assert_eq!((c.local_hits(), c.misses(), c.rebuilt()), (0, 1, 1));
    }

    #[test]
    fn cache_counts_ignore_unknown_kinds() {
        let c = fold(&[
            outcome(CacheOutcomeKind::Unknown),
            rebuilt(CacheHitKind::Unknown),
        ]);
        assert_eq!(c, CacheCounts::default());
    }

    /// Both new variants round-trip, a consumer that predates them skips them
    /// as `Unknown`, and an outcome value from a newer host decodes rather
    /// than ending the stream.
    #[test]
    fn new_cache_events_decode_as_unknown_in_old_shape() {
        for kind in [
            outcome(CacheOutcomeKind::RemoteHit),
            rebuilt(CacheHitKind::Local),
        ] {
            let ev = BuildEvent {
                fetch: None,
                at_unix_ms: 3,
                kind,
            };
            let json = serde_json::to_string(&ev).expect("encode");
            let back: BuildEvent = serde_json::from_str(&json).expect("decode");
            assert_eq!(
                serde_json::to_string(&back).expect("re-encode"),
                json,
                "round trip is stable"
            );

            #[derive(Debug, Deserialize)]
            #[serde(tag = "type")]
            enum OlderKind {
                #[expect(dead_code, reason = "only the variant tag is under test")]
                LocalCacheMiss { addr: String },
                #[serde(other)]
                Unknown,
            }
            #[derive(Debug, Deserialize)]
            struct OlderEvent {
                kind: OlderKind,
            }
            let old: OlderEvent = serde_json::from_str(&json).expect("older consumer decodes");
            assert!(matches!(old.kind, OlderKind::Unknown), "{old:?}");
        }

        let wire = r#"{"at_unix_ms":1,"kind":{"type":"CacheOutcome","addr":"//a:x","outcome":"remote_hit"}}"#;
        let ev: BuildEvent = serde_json::from_str(wire).expect("decode");
        assert!(matches!(
            ev.kind,
            BuildEventKind::CacheOutcome {
                outcome: CacheOutcomeKind::RemoteHit,
                ..
            }
        ));

        let future = r#"{"at_unix_ms":1,"kind":{"type":"CacheOutcome","addr":"//a:x","outcome":"peer_hit"}}"#;
        let ev: BuildEvent = serde_json::from_str(future).expect("an unknown outcome decodes");
        assert!(matches!(
            ev.kind,
            BuildEventKind::CacheOutcome {
                outcome: CacheOutcomeKind::Unknown,
                ..
            }
        ));
        let future =
            r#"{"at_unix_ms":1,"kind":{"type":"CacheHitRebuilt","addr":"//a:x","was":"peer"}}"#;
        let ev: BuildEvent = serde_json::from_str(future).expect("an unknown tier decodes");
        assert!(matches!(
            ev.kind,
            BuildEventKind::CacheHitRebuilt {
                was: CacheHitKind::Unknown,
                ..
            }
        ));
    }

    /// A `RemoteCacheHit` from a host that predates the cache's name decodes
    /// with none, and a named one is written only when there is a name.
    #[test]
    fn remote_cache_hit_without_a_cache_name_decodes() {
        let old = r#"{"at_unix_ms":1,"kind":{"type":"RemoteCacheHit","addr":"//a:x"}}"#;
        let ev: BuildEvent = serde_json::from_str(old).expect("an older frame decodes");
        let BuildEventKind::RemoteCacheHit { addr, cache } = ev.kind else {
            panic!("not a RemoteCacheHit: {:?}", ev.kind);
        };
        assert_eq!(addr, "//a:x");
        assert_eq!(cache, None);
        let json = serde_json::to_string(&BuildEvent {
            fetch: None,
            at_unix_ms: 1,
            kind: BuildEventKind::RemoteCacheHit {
                addr: "//a:x".into(),
                cache: None,
            },
        })
        .expect("encode");
        assert!(!json.contains("cache"), "{json}");
    }

    /// U43's three fields are additive both ways: a frame from before them
    /// decodes with all `None`; a `None` is left out of what this build
    /// writes, so an older reader sees the frame it always did; and a frame
    /// that sets them decodes into the older shape, which lacks them. A
    /// cause from a newer host decodes as `Unknown`, not as a failed frame.
    #[test]
    fn after_exit_fields_are_additive() {
        let old =
            r#"{"outputs":"/h/out","fixes":{"kind":"not_written","reason":"killed by signal 9"}}"#;
        let left: LeftBehindData = serde_json::from_str(old).expect("old frame must decode");
        assert!(left.outputs_not_kept.is_empty());
        assert_eq!(
            left.fixes,
            Some(FixesData::NotWritten {
                reason: "killed by signal 9".into(),
                detail: Vec::new(),
                cause: None,
            })
        );
        let json = serde_json::to_string(&left).expect("encode");
        assert!(!json.contains("outputs_not_kept"), "{json}");
        assert!(!json.contains("detail"), "{json}");
        assert!(!json.contains("cause"), "{json}");

        let newer = r#"{"fixes":{"kind":"not_written","reason":"r","cause":"from_the_future"}}"#;
        let left: LeftBehindData = serde_json::from_str(newer).expect("newer frame must decode");
        assert!(
            matches!(
                left.fixes,
                Some(FixesData::NotWritten {
                    cause: Some(NotWrittenCause::Unknown),
                    ..
                })
            ),
            "{left:?}"
        );

        /// [`LeftBehindData`] and [`FixesData`] as a reader before U43
        /// declares them.
        #[derive(Debug, Deserialize, PartialEq)]
        struct OldLeft {
            #[serde(default)]
            outputs: Option<String>,
            #[serde(default)]
            fixes: Option<OldFixes>,
        }
        #[derive(Debug, Deserialize, PartialEq)]
        #[serde(tag = "kind", rename_all = "snake_case")]
        enum OldFixes {
            NotWritten { reason: String },
        }
        let new = LeftBehindData {
            outputs: Some("/h/out".into()),
            outputs_not_kept: vec!["create output tar".into(), "Not a directory".into()],
            fixes: Some(FixesData::NotWritten {
                reason: "the write failed".into(),
                detail: vec!["permission denied".into()],
                cause: Some(NotWrittenCause::WriteFailed),
            }),
            ..LeftBehindData::default()
        };
        let json = serde_json::to_string(&new).expect("encode");
        assert!(
            json.contains("outputs_not_kept")
                && json.contains("detail")
                && json.contains(r#""cause":"write_failed""#),
            "{json}"
        );
        let old: OldLeft = serde_json::from_str(&json).expect("an older reader decodes it");
        assert_eq!(
            old,
            OldLeft {
                outputs: Some("/h/out".into()),
                fixes: Some(OldFixes::NotWritten {
                    reason: "the write failed".into()
                }),
            }
        );
    }

    /// A fact's frames print as `{e:#}` prints a chain, and only print: the
    /// record keeps each frame as itself.
    #[test]
    fn joined_frames_print_as_a_chain_does() {
        let chain = anyhow::anyhow!("Not a directory").context("create output tar");
        let frames: Vec<String> = chain.chain().map(ToString::to_string).collect();
        assert_eq!(JoinedFrames(&frames).to_string(), format!("{chain:#}"));
        assert_eq!(JoinedFrames(&[]).to_string(), "");
        assert_eq!(JoinedFrames(&["".into(), "b".into()]).to_string(), ": b");
    }

    /// A cause's text name is its JSON name.
    #[test]
    fn not_written_cause_names_are_its_json() {
        use NotWrittenCause::*;
        for cause in [Signal, HighExit, MovedSource, Frozen, WriteFailed, Unknown] {
            assert_eq!(
                serde_json::to_value(cause).expect("encode"),
                cause.as_str(),
                "{cause:?}"
            );
        }
    }

    /// COMPAT NIT (U43): fixes that matched the tree, which a streamed run's
    /// line tells in full, still write `paths` as an empty list, never leave
    /// it out: `paths` has no serde default, so a reader requires it.
    #[test]
    fn fixes_written_with_no_paths_writes_an_empty_list() {
        let matched = FixesData::Written {
            root: "/w".into(),
            paths: Vec::new(),
            list: None,
            paths_more: 0,
        };
        let value = serde_json::to_value(&matched).expect("encode");
        assert_eq!(value.get("paths"), Some(&serde_json::json!([])), "{value}");
        let back: FixesData = serde_json::from_value(value).expect("decode");
        assert_eq!(back, matched);
    }

    /// `CredentialRefresh` round-trips under its wire tag, a failure with
    /// no remedy writes none, and a consumer built before it skips it as
    /// `Unknown` and reads on.
    #[test]
    fn credential_refresh_round_trips_and_old_decoders_see_unknown() {
        let failed = |reason, remedy: &[&str]| {
            BuildEventKind::CredentialRefresh(Box::new(CredentialRefreshData {
                credential: "//auth:cloud".into(),
                consumer: "//d:deploy".into(),
                files: vec!["toolconfig".into()],
                via: RefreshVia::File,
                old_expires_at: Some(100),
                new_expires_at: Some(100),
                attempt: 2,
                next_attempt_at: Some(115),
                outcome: RefreshOutcome::Failed {
                    reason,
                    remedy: remedy.iter().map(|s| (*s).to_owned()).collect(),
                },
                ..CredentialRefreshData::default()
            }))
        };
        for kind in [
            failed(
                RefreshFailReason::LoginRequired {
                    command: "heph auth login //auth:cloud".into(),
                },
                &["heph", "auth", "login", "//auth:cloud"],
            ),
            failed(RefreshFailReason::TimedOut, &[]),
            BuildEventKind::CredentialRefresh(Box::new(CredentialRefreshData {
                from: Some(RefreshFrom::Store),
                outcome: RefreshOutcome::Stopped {
                    attempts: 3,
                    refreshed: 1,
                    failed: 2,
                },
                ..CredentialRefreshData::default()
            })),
        ] {
            let ev = BuildEvent {
                fetch: None,
                at_unix_ms: 4,
                kind,
            };
            let json = serde_json::to_string(&ev).expect("encode");
            assert!(json.contains(r#""type":"CredentialRefresh""#), "{json}");
            let back: BuildEvent = serde_json::from_str(&json).expect("decode");
            match (back.kind, ev.kind) {
                (BuildEventKind::CredentialRefresh(b), BuildEventKind::CredentialRefresh(e)) => {
                    assert_eq!(b, e, "{json}");
                }
                (b, _) => panic!("{b:?}"),
            }
        }
        let json =
            serde_json::to_string(&failed(RefreshFailReason::TimedOut, &[])).expect("encode");
        assert!(
            !json.contains("remedy"),
            "an empty remedy is left out: {json}"
        );

        #[derive(serde::Deserialize)]
        struct OldEvent {
            kind: OldKind,
        }
        #[derive(serde::Deserialize, Debug)]
        #[serde(tag = "type")]
        enum OldKind {
            ResultStart {
                #[expect(dead_code, reason = "decoded only to prove the shape")]
                addr: String,
            },
            #[serde(other)]
            Unknown,
        }
        let ev = BuildEvent {
            fetch: None,
            at_unix_ms: 4,
            kind: failed(RefreshFailReason::RenderFailed, &[]),
        };
        let stream = [
            serde_json::to_string(&ev).expect("encode"),
            r#"{"at_unix_ms":5,"kind":{"type":"ResultStart","addr":"//a:x"}}"#.into(),
        ];
        let old: Vec<OldKind> = stream
            .iter()
            .map(|l| {
                serde_json::from_str::<OldEvent>(l)
                    .expect("old decoder")
                    .kind
            })
            .collect();
        assert!(
            matches!(
                old.as_slice(),
                [OldKind::Unknown, OldKind::ResultStart { .. }]
            ),
            "{old:?}"
        );
    }

    /// A newer host's outcome, reason, `via` or `from` decodes as
    /// `unknown`, and an outcome missing its `reason` (or any field) decodes
    /// with the default rather than ending a hook's stream.
    #[test]
    fn credential_refresh_unknown_values_and_missing_fields_decode() {
        let decode = |kind: &str| -> CredentialRefreshData {
            let line =
                format!(r#"{{"at_unix_ms":1,"kind":{{"type":"CredentialRefresh",{kind}}}}}"#);
            let ev: BuildEvent =
                serde_json::from_str(&line).unwrap_or_else(|e| panic!("{line}: {e}"));
            match ev.kind {
                BuildEventKind::CredentialRefresh(d) => *d,
                other => panic!("{other:?}"),
            }
        };
        let d = decode(r#""via":"socket","from":"peer","outcome":{"kind":"rewound"}"#);
        assert_eq!(d.via, RefreshVia::Unknown);
        assert_eq!(d.from, Some(RefreshFrom::Unknown));
        assert_eq!(d.outcome, RefreshOutcome::Unknown);
        let d = decode(r#""outcome":{"kind":"failed","reason":{"kind":"quota"},"later":1}"#);
        assert_eq!(
            d.outcome,
            RefreshOutcome::Failed {
                reason: RefreshFailReason::Unknown,
                remedy: Vec::new(),
            }
        );
        let d = decode(r#""outcome":{"kind":"cannot_refresh","reason":"remote"}"#);
        assert_eq!(
            d.outcome,
            RefreshOutcome::CannotRefresh {
                reason: CannotRefreshReason::Unknown
            }
        );
        let d = decode(r#""outcome":{"kind":"snapshot_only","reason":"fuse"}"#);
        assert_eq!(
            d.outcome,
            RefreshOutcome::SnapshotOnly {
                reason: SnapshotOnlyReason::Unknown
            }
        );
        let d = decode(r#""outcome":{"kind":"snapshot_only","reason":"runner_pinned"}"#);
        assert_eq!(
            d.outcome,
            RefreshOutcome::SnapshotOnly {
                reason: SnapshotOnlyReason::RunnerPinned
            }
        );
        // Every reason left out: the defaults, never a decode error.
        for (kind, want) in [
            (
                "failed",
                RefreshOutcome::Failed {
                    reason: RefreshFailReason::Unknown,
                    remedy: Vec::new(),
                },
            ),
            (
                "cannot_refresh",
                RefreshOutcome::CannotRefresh {
                    reason: CannotRefreshReason::Unknown,
                },
            ),
            (
                "snapshot_only",
                RefreshOutcome::SnapshotOnly {
                    reason: SnapshotOnlyReason::Unknown,
                },
            ),
        ] {
            let d = decode(&format!(r#""outcome":{{"kind":"{kind}"}}"#));
            assert_eq!(d.outcome, want, "{kind}");
        }
        let d = decode(r#""outcome":{"kind":"busy"}"#);
        assert_eq!(
            d,
            CredentialRefreshData {
                outcome: RefreshOutcome::Busy,
                ..CredentialRefreshData::default()
            }
        );
    }
}
