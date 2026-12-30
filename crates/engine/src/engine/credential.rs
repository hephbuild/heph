//! Host-side handling of credential references: the chain walk, acquisition, and
//! presentation.
//!
//! A credential is declared as a target (`driver = "auth.credential"`) and referenced
//! by addr from the targets that use it. The reference arrives as an [`Input`]
//! with `hashed: false, runtime: false`, marked by
//! [`CREDENTIAL_ANNOTATION`](hdriver_support::credential::CREDENTIAL_ANNOTATION).
//!
//! # The load-bearing claim
//!
//! **Nothing about a credential enters `hashin`** — not the material, not the
//! chosen source, not the declaration, not even the names of the variables it
//! presents. That is structural rather than conventional: `hashin` is computed
//! over `hashed: true` inputs only, so an edge with both flags false has no path
//! to it. The test that proves it is the same shape as scratch's.
//!
//! **A credential is acquired only on a miss.** Everything in this module hangs
//! off `execute`, which a cache hit never reaches. A fully cached build probes
//! nothing, spawns nothing and prompts nobody.
//!
//! # Where a run's credential files live, and why the path is load-bearing
//!
//! Presentation files are written at `<sandbox_dir>/.heph/auth/<addr>/<name>` — a
//! sibling of the workspace directory, **never inside it**. This is not tidiness.
//! Output collection is rooted at the workspace directory and packs every regular
//! file it walks, and unlike a scratch mount (a symlink to an absolute path, which
//! the artifact packer refuses) a token file is an ordinary file that would pack
//! silently, land in the local cache, and be pushed to the shared remote
//! automatically.
//!
//! Two more rules fall out of the same reasoning. The directory is named by the
//! full sanitized *address* rather than the target name, so two credentials called
//! `cloud` in different packages cannot collide. And it is deleted at run end
//! regardless of outcome — a failed target's sandbox can be kept for
//! inspection (`--keep-failed-sandboxes`), and its log is what makes it
//! useful, not the token.

use crate::engine::Engine;
use crate::engine::credential_claims::{PresentationClaims, check_consumer, check_uniform};
use crate::engine::credential_flight::{
    Attached, FlightCancelled, FlightFuture, FlightKind, FlightOutcome, FlightPanicked,
    InputsLapsed, NestedSourceChanged, Phase, RemoveOnExit, Role, Seed, SourceTimedOut,
};
use crate::engine::credential_presenter::{
    PresenterPluginMissing, PresenterRegistry, RegisteredPresenter,
};
use crate::engine::credential_sandbox::command_program;
use crate::engine::credential_store::unix_secs;
use crate::engine::driver::targetdef::Input;
use crate::engine::live_credential::{LiveCredential, LiveRun};
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use futures::FutureExt as _;
use hbuiltins::plugincredential::{
    CredentialDef, DRIVER_NAME, Presentation, SourceDecl, parse_declaration, sources::parse_expiry,
};
use hdriver_support::credential::is_credential;
use hmodel::htaddr::Addr;
use hplugin::credential::source::{
    Acquired as SourceAcquired, CommandOutput, CommandRequest, CredentialSource, EnvLookup,
    KindMismatch, ProbeOutcome, SourceContext, Yield, accepted_kinds, check_kind,
};
use hplugin::credential::{
    ConfigSection, HelperCall, MergePart, MergeRequest, PresentRequest, Reservations,
    TEMPLATE_PRESENTER, UnknownPresentRef, guarded_source,
};
use hplugin::driver::CredentialMount;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

pub use crate::engine::credential_store::{CredentialStore, Material};

#[path = "credential_sign_in.rs"]
mod sign_in;
pub(crate) use sign_in::DeclaredSignIns;
pub use sign_in::{
    CredentialSignInStatus, SignInGenerations, SignInRecheckRaced, SignedInAndStillFails,
    SourceLogin, SourceSignIn,
};

#[path = "credential_lapse.rs"]
mod lapse;
pub use lapse::{CredentialLapsed, LapseCause};

/// A reference resolved against its declaration.
#[derive(Debug, Clone)]
pub struct ResolvedCredential {
    pub addr: Addr,
    pub def: CredentialDef,
    /// Deferred references in this declaration's own config.
    ///
    /// A role ARN, a workload-identity audience: values whose owner is the
    /// Terraform that created them rather than this BUILD file.
    ///
    /// These become inputs on the **consumer**, not on the credential — and that
    /// is the load-bearing part. A credential target's `get_def` is never called
    /// on a build path (a reference resolves through `get_spec` +
    /// `parse_declaration`), so an edge appended to the credential's own def is
    /// never resolved and never reaches any key. A deferred value that shapes a
    /// run and moves no cache key is the silently-wrong-build direction this
    /// whole mechanism exists to forbid — one build reads `registry.dev`, the
    /// next reads `registry.prod` under an identical `hashin`, and the second is
    /// served the first's artifact.
    ///
    /// So the producer rides to the consumer as an ordinary `hashed: true,
    /// runtime: false` input, exactly as a driver-option reference does. The cost
    /// is over-invalidation — changing a role ARN rebuilds the targets that use
    /// it — which is the direction that errs toward a spurious miss rather than a
    /// wrong build, and is why *material* stays on the other side of the line: it
    /// is unhashed because a target's output must be identical whichever identity
    /// produced it, which is not true of an ARN that selects an account.
    pub deferred: Vec<crate::engine::deferred::DeferredRef>,
}

/// A target's credentials with their material acquired and not yet presented:
/// what [`Engine::acquire_credentials`] hands to
/// [`Engine::present_credentials`] across the wait for the run's pools.
///
/// Held in memory only. The material is the same the process cache holds;
/// nothing here writes it anywhere.
pub(crate) struct HeldCredentials {
    held: Vec<HeldCredential>,
}

/// One credential of a [`HeldCredentials`].
struct HeldCredential {
    rc: ResolvedCredential,
    acquired: Acquired,
    /// When its acquisition returned, on the engine's wall clock: where the
    /// wait for the run starts. Not `acquired.acquired_at`, which is when
    /// the source started (a command takes seconds) or, for material the
    /// store or the process cache served, when it was first acquired.
    got_at: SystemTime,
}

impl HeldCredentials {
    /// Each held credential's resolution key and the values of its
    /// material a log scrubs: what the run is handed at spawn.
    pub(crate) fn spawn_values(
        &self,
    ) -> impl Iterator<Item = (&str, impl Iterator<Item = &str> + '_)> + '_ {
        self.held
            .iter()
            .map(|h| (h.acquired.key.as_str(), h.acquired.material.secrets()))
    }

    /// Which identity of each credential the run holds: what a producer's
    /// credential is derived from, read from the run rather than from a cell
    /// another request may have dropped or refilled meanwhile.
    pub(crate) fn identities(&self) -> Vec<HeldIdentity> {
        self.held
            .iter()
            .map(|h| HeldIdentity {
                addr: h.rc.addr.format(),
                key: h.acquired.key.clone(),
                derived_from: Arc::clone(&h.acquired.derived_from),
            })
            .collect()
    }

    /// Hold each credential's spawn values in the plugin log set's history
    /// (HE2): a refresh of another credential handed the same value then
    /// leaves it scrubbed while this one still holds it.
    pub(crate) fn seed_plugin_logs(&self) {
        for (key, values) in self.spawn_values() {
            hplugin_runtime::logs::seed_log_redaction(key, values);
        }
    }

    /// A run with no credentials, for a test that calls `run_in_sandbox`.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self { held: Vec::new() }
    }

    /// Credentials already acquired, for a test that presents them: each
    /// got when its source started.
    #[cfg(test)]
    pub(crate) fn for_tests(held: Vec<(ResolvedCredential, Acquired)>) -> Self {
        Self::got_at_for_tests(
            held.into_iter()
                .map(|(rc, acquired)| {
                    let got_at = acquired.acquired_at;
                    (rc, acquired, got_at)
                })
                .collect(),
        )
    }

    /// Credentials already acquired, each got at the time given.
    #[cfg(test)]
    pub(crate) fn got_at_for_tests(held: Vec<(ResolvedCredential, Acquired, SystemTime)>) -> Self {
        Self {
            held: held
                .into_iter()
                .map(|(rc, acquired, got_at)| HeldCredential {
                    rc,
                    acquired,
                    got_at,
                })
                .collect(),
        }
    }

    /// Back to the resolved references, to acquire again.
    pub(crate) fn into_resolved(self) -> Vec<ResolvedCredential> {
        self.held.into_iter().map(|h| h.rc).collect()
    }
}

/// One credential a run held: its address, the key its material was
/// acquired under, and what that material was derived under
/// ([`Acquired::derived_from`]).
#[derive(Debug, Clone)]
pub(crate) struct HeldIdentity {
    pub addr: String,
    pub key: String,
    pub derived_from: Arc<[String]>,
}

/// What led to a credential: the addresses already being acquired, and the
/// resolution keys of the parents whose identity this one is derived under.
///
/// The two halves are deliberately separate because they answer different
/// questions. `visited` is the **recursion guard** — a credential that names
/// itself, directly or through another, must fail rather than deadlock, and it
/// has to be checked in address space. `keys` is the **identity** — material
/// minted under one root must never be served to a run holding another, which is
/// checked in key space, both in the process cache and in the disk store.
///
/// Conflating them is how the guard came to compare a 16-hex resolution key
/// against `"//auth:x"` and therefore never fire.
///
/// `consumer` is the target the whole chain is acquired for, when there is
/// one: every material acquired along the chain, a source's own credentials
/// included, is added to that target's failure scrub (U20). It is neither
/// identity nor guard, so it reaches no cell and no key.
///
/// **Every store entry is written under a key some presentation reads.** The
/// store is written in one place, `acquire_source`, under the key derived from
/// the chain it was handed, and every chain is built the same way from the
/// declarations alone: empty for a consumer's credential (and `heph auth`'s),
/// `descend` plus the keys of the credentials before it for a source's
/// credential and a delegation, and for a presentation or a helper refresh
/// the chain the material was first fetched under
/// ([`for_source_credential`](Self::for_source_credential), the helper slot's
/// chain). So the next run with the same declarations asks for every key this
/// one wrote. A chain built any other way — a source's credential presented
/// under the chain that already holds its own key, as before
/// `for_source_credential` — runs its source a second time and files an entry
/// no run asks for again, which then holds live material until it lapses and
/// the store's sweep takes it.
#[derive(Debug, Clone, Default)]
pub struct Chain {
    visited: Vec<Addr>,
    keys: Vec<String>,
    consumer: Option<Addr>,
}

impl Chain {
    /// The empty chain: a credential named directly, with no consumer whose
    /// failure its material must be scrubbed from.
    pub fn root() -> Self {
        Self::default()
    }

    /// The empty chain of a credential `consumer` named.
    pub fn for_consumer(consumer: &Addr) -> Self {
        Self {
            consumer: Some(consumer.clone()),
            ..Self::default()
        }
    }

    /// The loop entering `addr` would close, when `addr` is already being
    /// acquired further up: from `addr` to the credential whose source names
    /// it (the last one entered, the loop's closing credential), then `addr`
    /// again. The credentials before `addr` led into the loop and are not
    /// part of it.
    fn loop_through(&self, addr: &Addr) -> Option<(Vec<Addr>, &Addr)> {
        let start = self.visited.iter().position(|a| a == addr)?;
        let closing = self.visited.last()?;
        let mut path: Vec<Addr> = self.visited.get(start..)?.to_vec();
        path.push(addr.clone());
        Some((path, closing))
    }

    /// The chain as seen by the sources *of* `addr`.
    fn descend(&self, addr: &Addr) -> Self {
        let mut visited = self.visited.clone();
        visited.push(addr.clone());
        Self {
            visited,
            keys: self.keys.clone(),
            consumer: self.consumer.clone(),
        }
    }

    pub(crate) fn with_key(&self, key: String) -> Self {
        let mut keys = self.keys.clone();
        keys.push(key);
        Self {
            visited: self.visited.clone(),
            keys,
            consumer: self.consumer.clone(),
        }
    }

    pub(crate) fn keys(&self) -> &[String] {
        &self.keys
    }

    /// The chain a producer target's dependency closure acquires its
    /// credentials under before the producer's key is computed. No keys: the
    /// cell the producer's run, and each of its deps' runs, acquire them from
    /// as consumers, so what keys the material is what those runs are
    /// handed. The visited path is kept, so a producer whose closure uses the
    /// credential it produces is a [`CredentialLoop`] rather than a wait on
    /// that credential's own cell; the consumer is kept, so its failure is
    /// scrubbed of these too.
    pub(crate) fn for_producer(&self) -> Self {
        Self {
            visited: self.visited.clone(),
            keys: Vec::new(),
            consumer: self.consumer.clone(),
        }
    }

    /// The target the chain is acquired for, when there is one.
    pub(crate) fn consumer(&self) -> Option<&Addr> {
        self.consumer.as_ref()
    }
}

/// Scrub `acquired`'s material out of the failure of the chain's consumer,
/// if it has one, from the moment it is held: a failure presenting it, or
/// acquiring anything after it, a later source's command quoting it
/// included, is recorded scrubbed. Every field, as `present_material`'s
/// `redact`, whose floor `add_scrub` applies.
///
/// Also adds it to the plugins' live redaction set, which a value already in
/// it costs a read lock.
fn scrub_for_consumer(rs: &RequestState, chain: &Chain, acquired: &Acquired) {
    redact_plugin_logs(&acquired.key, &acquired.material);
    if let Some(consumer) = &chain.consumer {
        rs.add_scrub(consumer, acquired.material.secrets().map(str::to_owned));
    }
}

/// Whom the material a refresh obtains is scrubbed for: what a first fetch
/// does through `chain.consumer` (U20), for refresh mode, which has no walk
/// to carry the consumer down. [`Engine::refresh_from`] applies it to every
/// nested credential it refreshes, at any depth; its caller, to what it
/// returns.
#[derive(Clone, Copy)]
pub(crate) enum RefreshScrub<'a> {
    /// The consumer `chain` names, on its request.
    Consumer(&'a RequestState, &'a Chain),
    /// No consumer at hand: a command flight's helper refresh, which serves
    /// the process. The plugins' log redaction only.
    LogsOnly,
}

impl RefreshScrub<'_> {
    fn scrub(self, acquired: &Acquired) {
        match self {
            Self::Consumer(rs, chain) => scrub_for_consumer(rs, chain, acquired),
            Self::LogsOnly => redact_plugin_logs(&acquired.key, &acquired.material),
        }
    }
}

/// A consumer's acquisition error, typed as a stop when its request was
/// stopped. A stop while a source ran reaches the consumer as that source's
/// own error (a spawn's "cancelled", a command killed): the request's token
/// decides, and the error says so by type, as an execute's does, so nothing
/// records it as the consumer's failure.
fn stop_reads_as_one(rs: &RequestState, e: anyhow::Error) -> anyhow::Error {
    if !hplugin::error::is_cancelled(&e) && hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) {
        e.context(hplugin::error::CancelledError)
    } else {
        e
    }
}

/// What a mount scrubs from its run's log: every material field, and the
/// secret of the listener the presentation was handed, which a presenter may
/// render into a file the tool reads and the run could print; each at least
/// [`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN) long.
fn mount_redact(
    material: &Material,
    listener: Option<&hplugin::credential::ListenerHandle>,
) -> Vec<String> {
    material
        .secrets()
        .chain(listener.map(|h| h.secret.as_str()))
        .filter(|s| s.len() >= hplugin::driver::REDACT_MIN_LEN)
        .map(str::to_string)
        .collect()
}

/// Scrub `material`'s secrets out of every line a plugin logs from now on
/// (D14): a cdylib's tracing reaches the host unredacted. Called wherever
/// material comes into this process, before any plugin is handed it: read
/// from the store, freshly acquired (a chain walk's winner and a helper's
/// refresh both), and on every hand-out (`scrub_for_consumer`). The floor
/// (`REDACT_MIN_LEN`) applies there as it does to the run log.
///
/// `key` is the credential's resolution key: the material counts as that
/// credential's, so its values stay scrubbed until every credential that
/// holds them has refreshed past them (R-E7), not just the first to. A
/// fresh acquisition records it under the key it was acquired under, before
/// any environment digest (D22) moves it; the hand-out records it under the
/// final key too, and its values leave once both have let them go.
fn redact_plugin_logs(key: &str, material: &Material) {
    hplugin_runtime::logs::add_log_redaction(key, material.secrets());
}

/// A run's own redaction sets, which [`redact_adopted`] adds a refreshed
/// material to: the failure scrub of the run's consumer and its live log
/// (`None` for a run without log capture, R-E6).
#[derive(Debug, Clone, Copy)]
pub struct RunRedaction<'a> {
    pub(crate) consumer: Option<&'a Addr>,
    pub(crate) log: Option<&'a crate::engine::run_log::RunLog>,
}

/// The redaction steps of adopting `new`, which replaces `held` as the
/// material of the credential resolved under `key` mid-run (R-I16 steps 1 to
/// 3, in that order), done before the material is held, served or written:
///
/// 1. every plugin log line, process-wide (D14);
/// 2. the consumer's recorded failure ([`RequestState::rotate_scrub`]);
/// 3. the run's live log, from its next byte ([`RunLog::add_needles`]).
///
/// `run` is `None` once the run is closed: steps 2 and 3 are skipped, as
/// R-I16 asks. Each set keeps the credential's current material and the 4
/// before it, `held` (the material the run started with) among them; an
/// older value leaves every set (R-E7).
///
/// [`RunLog::add_needles`]: crate::engine::run_log::RunLog::add_needles
pub fn redact_adopted(
    rs: &RequestState,
    key: &str,
    held: &Material,
    new: &Material,
    run: Option<RunRedaction<'_>>,
) {
    hplugin_runtime::logs::rotate_log_redaction(key, held.secrets(), new.secrets());
    let Some(run) = run else {
        return;
    };
    if let Some(consumer) = run.consumer {
        rs.rotate_scrub(consumer, key, held.secrets(), new.secrets());
    }
    if let Some(log) = run.log {
        log.add_needles(key, held.secrets(), new.secrets());
    }
}

/// Material plus everything a human needs to know about how it got here.
#[derive(Debug, Clone)]
pub struct Acquired {
    pub material: Material,
    /// The winning source's label, e.g. `exec(cloud)`.
    pub source: String,
    /// Index of the winning source in the chain.
    pub source_index: usize,
    pub acquired_at: SystemTime,
    /// The store key this was cached under. A child credential folds its
    /// parents' keys into its own.
    pub key: String,
    /// The resolution key before any `env_digest` is folded in (cq 9): what
    /// the command flight and the credential lock that produced it are keyed
    /// by, which a refresh joins. Equal to `key` for material whose source
    /// derives nothing from the host environment, the only material the
    /// store keeps.
    pub(crate) flight_key: String,
    /// Whether it came from the disk tier rather than being freshly acquired.
    pub from_disk: bool,
    /// Whether the material was derived from host environment values a
    /// declaration names (D22): its own source's (`key` folds the digest),
    /// or those of the credential it delegated to (`key` folds that one's
    /// key). Such material is never written to disk. A store hit is never
    /// env-derived.
    pub env_derived: bool,
    /// The resolution that produced it, which a refresh starts from: a
    /// refresh re-runs this source, under these nested credentials, and walks
    /// nothing. `None` only for material built outside a fetch (a test's).
    pub(crate) kept: Option<Arc<Resolution>>,
    /// The addresses of every credential this material was derived under,
    /// transitively, sorted and without duplicates: those its source named,
    /// the one it delegated to, those its producer target's dependency
    /// closure used, and theirs. Forgetting any of them forgets this too, in
    /// both tiers. Shared: every run holding this material, and every
    /// credential derived from it, reads the same list.
    pub derived_from: Arc<[String]>,
    /// Whether the material is kept in this process's memory only: its
    /// credential declares `persist = False`, or one it was derived from is
    /// kept so (a credential its source names, the one it delegates to, one a
    /// producer's closure uses). Such material is never written to disk and
    /// never served from it. A store hit is never memory-only.
    pub memory_only: bool,
}

#[cfg(feature = "test-support")]
impl Acquired {
    /// `material` from source 0 under `key`, built outside a fetch: nothing
    /// kept, so a refresh of it has no resolution to re-run.
    pub fn outside_fetch(material: Material, source: &str, key: String) -> Self {
        Self {
            material,
            source: source.to_owned(),
            source_index: 0,
            acquired_at: SystemTime::UNIX_EPOCH,
            flight_key: key.clone(),
            key,
            from_disk: false,
            env_derived: false,
            kept: None,
            derived_from: Arc::from([]),
            memory_only: false,
        }
    }
}

/// Why material cannot be refreshed in place, without a walk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CannotRefresh {
    /// The source is a target (a producer, or another credential), or a
    /// command under a runner: re-running it would reach engine edges a
    /// refresh does not take.
    TargetSource,
    /// Nothing held says how the material was acquired: no kept resolution
    /// for it, nor for a credential its source needs.
    NotHeld,
    /// The source runs its command from `tools`, and this engine kept no
    /// fetch sandbox for them: a refresh never builds one (D29). Phase B
    /// builds it only when the command may run (the store had nothing) or
    /// a helper presents the material; stored material presented any other
    /// way builds nothing, so its refresh walks again.
    NoKeptSandbox,
    /// The declaration has no source at the position the first fetch
    /// chose: a run's refresh speaks for that source only.
    NoSource,
    /// The hold is a sign-in's own command's (`heph auth login`), which runs
    /// under its state's lock: it is served what was acquired before the
    /// lock was taken, and never waits on a refresh under it.
    DuringSignIn,
}

impl std::fmt::Display for CannotRefresh {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TargetSource => {
                "its source runs a target or a command under a runner, which only a new walk \
                 resolves"
            }
            Self::NotHeld => "nothing held records how it was acquired",
            Self::NoKeptSandbox => {
                "this engine kept no fetch sandbox for its source's tools, and a refresh never \
                 builds one"
            }
            Self::NoSource => "the source the host chose is no longer declared",
            Self::DuringSignIn => {
                "a sign-in's command is served only what was acquired before it took its \
                 state's lock"
            }
        })
    }
}

/// A refresh that cannot run in place. Typed, so a caller that can walk
/// again (a consumer's admission) tells it from a source that failed.
#[derive(Debug, thiserror::Error)]
#[error("credential {credential} cannot be refreshed in place: {why}")]
pub struct RefreshCannot {
    pub credential: Addr,
    pub why: CannotRefresh,
}

/// Who waits on a refresh from a kept resolution
/// ([`Engine::rerun_without_engine`]): what decides its bound and its
/// [`PermitClass`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshWaiter {
    /// A target's hold (its timer, its helper socket): D33's `W` over the
    /// time its flight waits on another process. `nested`: the hold is a
    /// credential command's, served through the helper socket its command
    /// flight handed it, and takes no permit (D-W10).
    Target { nested: bool },
    /// The remote cache client: one `W` over its whole wait, the permit
    /// included (D-W5).
    CacheClient,
}

/// One hashed input as one target reads it, the producer or an uncached
/// input under it: what it contributes to the producer's credential key. A
/// dep read in two places, or by two targets, is two of these.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct ProducerInputKey {
    /// The target that reads it.
    consumer: String,
    /// Its key record there ([`crate::engine::meta::key_record`]), the one
    /// the consumer's `hashin` holds: where it is read, how it is staged,
    /// what is selected of it and the hashouts of that. No hashouts for a
    /// [`ProducerInputFrom::Def`], whose output keys nothing.
    record: Vec<u8>,
    /// The dep's address, which a `hashin` leaves out where the run cannot
    /// see it. Kept here: minting again for nothing is safe, serving another
    /// arrangement's material is not.
    dep: String,
    from: ProducerInputFrom,
}

/// What a [`ProducerInputKey`] says the dep holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ProducerInputFrom {
    /// The hashouts in its record.
    Record,
    /// An uncached input with inputs of its own, not run: its driver and def
    /// hash. Neither says which dep is read where, so each of its inputs
    /// is keyed beside it, as this dep reads it.
    Def { driver: String, hash: Vec<u8> },
}

/// The key part over a producer's hashed inputs: where each is read and what
/// it holds. None when it has no hashed input, so such a producer keys as it
/// did before inputs were folded.
///
/// The def hash beside it holds the names the producer gives its deps, not
/// what is read under them, so two deps trading places must move this part. The entries
/// are hashed sorted, so the order they were met in does not reach the key,
/// and none is dropped as a duplicate. Every field is length-prefixed, so no
/// two lists of entries write the same bytes.
fn producer_inputs_part(mut keys: Vec<ProducerInputKey>) -> Option<String> {
    use std::hash::Hasher as _;
    if keys.is_empty() {
        return None;
    }
    keys.sort_unstable();
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    let mut field = |bytes: &[u8]| {
        h.write_u64(bytes.len() as u64);
        h.write(bytes);
    };
    for key in &keys {
        field(key.consumer.as_bytes());
        field(&key.record);
        field(key.dep.as_bytes());
        match &key.from {
            ProducerInputFrom::Record => field(b"out"),
            ProducerInputFrom::Def { driver, hash } => {
                field(b"def");
                field(driver.as_bytes());
                field(hash);
            }
        }
    }
    Some(format!("producer-inputs:{:016x}", h.finish()))
}

/// `rs` entered at `addr`, as [`Engine::meta`] enters it: the edge from the
/// current parent tracked (a cycle back fails rather than waits on its own
/// cell), and `addr` the parent of what is resolved under it.
fn entered(rs: &Arc<RequestState>, addr: &Addr) -> anyhow::Result<Arc<RequestState>> {
    if rs.parent() == Some(addr) {
        return Ok(Arc::clone(rs));
    }
    rs.track_dep(addr).map_err(anyhow::Error::new)?;
    Ok(rs.with_parent(addr.clone()))
}

/// What [`Engine::rerun_without_engine`] came to.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "one per refresh, moved straight into the holder's Fetched; \
              never stored or collected"
)]
pub(crate) enum Rerun {
    Acquired(Acquired),
    /// The source cannot re-run from what is kept ([`RefreshCannot`]), and
    /// why.
    Cannot(CannotRefresh),
    /// Its bound passed before the refresh had material: it detached, and the
    /// flight runs on and publishes (D-W12).
    Busy,
}

/// How long a waiter waits on a command flight before it detaches and
/// answers [`CredentialLockBusy`] (D33, D-W5). Whatever the bound, a wait
/// that ends on it detaches: the flight runs to its source's bound and
/// publishes, so the material is there for a later operation (D-W12).
#[derive(Debug, Clone, Copy)]
pub(crate) enum WaitBound {
    /// A first fetch: as long as the flight takes. Every source run is
    /// bounded by heph (D-W13), and another process's sign-in is what a first
    /// fetch is there to wait for (T31).
    None,
    /// A refresh (D33): at most `W` — and at most the source's own `timeout`
    /// — over the time its flight waits for another process's hold of the
    /// credential lock (`AwaitingOtherProcess`). A flight that is running
    /// its source is waited for with no clock.
    OtherProcess(std::time::Duration),
    /// The remote cache client's refresh (D-W5): one bound over its whole
    /// wait, whatever the flight is doing.
    Deadline(tokio::time::Instant),
}

impl WaitBound {
    fn passed(self) -> bool {
        matches!(self, Self::Deadline(d) if tokio::time::Instant::now() >= d)
    }
}

/// Whether a command flight a wait creates counts against
/// [`REFRESH_CLI_MAX`](crate::engine::live_credential::REFRESH_CLI_MAX)
/// (R-I13, D-W10).
///
/// The permit comes before the flight: a waiter of class
/// [`TopLevel`](Self::TopLevel) joins a flight already on its key with no
/// permit, and only when it would create one takes a permit and moves it
/// into the flight, which holds it until its command exits (through any
/// detach) or gives it back before it waits on another process's credential
/// lock (D-W11). So no flight ever waits on a permit: a permit holder waits
/// only on its own command, which heph bounds, on the lock, which it waits
/// for with no permit, and on nested flights, which take none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermitClass {
    /// A top-level refresh: a target's (its timer, its helper socket), the
    /// remote cache client's, or a first fetch that found the key's material
    /// lapsed (D-W20). The nested credentials it refreshes first (step 2 of
    /// refresh mode) are top-level too: each finishes before the caller
    /// takes its own permit, so none is held across another's wait (A1).
    TopLevel,
    /// Takes none: a refresh through the helper socket of a credential's own
    /// command, whose flight holds a permit already, at any depth below it
    /// (A1), and a first fetch with nothing lapsed.
    Exempt,
}

/// The path check of a refresh: only a source component's command, run
/// without a runner, re-runs from what is kept.
fn refreshable(addr: &Addr, source: &SourceDecl) -> anyhow::Result<()> {
    if source.component().is_some() && source.runner().is_none() {
        return Ok(());
    }
    Err(RefreshCannot {
        credential: addr.clone(),
        why: CannotRefresh::TargetSource,
    }
    .into())
}

/// One entry of an `exec` source's `tools`, relative to the credential's
/// package, as a target's tools are relative to the target's.
pub(crate) fn parse_tool(
    raw: &str,
    credential: &Addr,
) -> anyhow::Result<hplugin::driver::TargetAddr> {
    hplugin::driver::TargetAddr::parse(raw, &credential.package)
        .with_context(|| format!("credential {credential}: tool {raw:?} is not an address"))
}

/// `tools`, a source's, as the inputs of a target whose `tools` they were: what
/// they hand down is collected as such a target's would be.
pub(crate) fn tool_inputs(tools: &[hplugin::driver::TargetAddr]) -> Vec<Input> {
    tools
        .iter()
        .enumerate()
        .map(|(i, ta)| Input {
            r#ref: ta.clone(),
            mode: hplugin::driver::targetdef::InputMode::Tool,
            origin_id: format!("tool{i}"),
            annotations: BTreeMap::new(),
            hashed: true,
            runtime: true,
            origin: hplugin::driver::targetdef::InputOrigin::Unspecified,
            dep_name: String::new(),
        })
        .collect()
}

/// Whether `source` runs its command from `tools` rather than the host PATH.
fn has_tools(source: &SourceDecl) -> bool {
    !source.tools().is_empty()
}

/// One line of a chain walk: a source, and what happened to it.
#[derive(Debug, Clone)]
pub struct WalkStep {
    pub index: usize,
    pub label: String,
    /// `None` when this source was chosen.
    pub skipped: Option<String>,
    /// What to tell a human, when this source was skipped.
    pub hint: String,
    /// Skipped for a reason running its `login` repairs: what the probe
    /// looked for is what a sign-in writes. Never for a missing program, an
    /// unmet `when` or a probe that failed: no sign-in fixes those.
    pub sign_in_repairs: bool,
}

/// One source's side of the kind check (I14), as `heph auth explain` shows it.
#[derive(Debug, Clone)]
pub struct SourceKinds {
    /// What the source yields, known from its declaration or at acquire.
    pub yields: Yield,
    /// The registered kind `yields` is, if exactly one fits.
    pub kind: Option<String>,
    /// Each presenter call of its presentation, in order.
    pub presenters: Vec<PresenterKinds>,
}

/// One presenter call and the kinds it accepts.
#[derive(Debug, Clone)]
pub struct PresenterKinds {
    /// The presenter component, `<plugin>.<local>`.
    pub component: String,
    /// The registered kinds whose fields meet every field it requires, by
    /// name; `None` when it requires no material field, so any kind meets it.
    pub accepts: Option<Vec<String>>,
}

/// Why a probe skipped a source.
#[derive(Debug, Clone)]
struct Skip {
    reason: String,
    /// See [`WalkStep::sign_in_repairs`].
    sign_in_repairs: bool,
}

impl Skip {
    /// A skip no sign-in repairs.
    fn because(reason: String) -> Self {
        Self {
            reason,
            sign_in_repairs: false,
        }
    }
}

/// Every source was skipped. The commonest failure in CI, and today an
/// unreadable one — so the error prints the walk, with the fix attached to the
/// line that failed.
#[derive(Debug)]
pub struct NoApplicableSourceError {
    pub addr: Addr,
    pub walk: Vec<WalkStep>,
}

impl NoApplicableSourceError {
    /// What a failure record says of it: the sentence without the walk,
    /// which the record carries typed (`FailureRecord::credential_walk`)
    /// and every renderer draws from there.
    pub fn headline(&self) -> String {
        format!("credential {} — no source applies here", self.addr)
    }
}

impl std::fmt::Display for NoApplicableSourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        writeln!(f, "{}", self.headline())?;
        for step in &self.walk {
            let reason = step.skipped.as_deref().unwrap_or("skipped");
            writeln!(
                f,
                "  {}. {:<24} skipped: {reason}",
                step.index + 1,
                step.label
            )?;
            writeln!(f, "{:28}→ {}", "", step.hint)?;
        }
        Ok(())
    }
}

impl std::error::Error for NoApplicableSourceError {}

/// A credential exists here but needs a human to sign in.
///
/// A build never signs anyone in: it fails with the exact command to run, and a
/// human runs it. The command is a hint ([`AuthRequiredError::hint`]), not
/// part of the sentence, so no renderer glues the next cause onto the
/// address; the `login` argvs travel as structured data so `--json`
/// consumers and the TUI render the same instruction.
///
/// Raised only when a source with a `login` was skipped for a reason its
/// sign-in repairs ([`WalkStep::sign_in_repairs`]); `source` names that
/// source and `login` holds its sign-in commands.
#[derive(Debug)]
pub struct AuthRequiredError {
    pub addr: Addr,
    pub source: String,
    /// Empty for a source that signs in itself: `heph auth login <addr>`
    /// drives it.
    pub login: Vec<Vec<String>>,
    /// I-W6's marker, as on [`AcquireFailed::remember`]: `addr`'s own source
    /// answered that it needs a sign-in, in a flight a refresh started.
    pub remember: bool,
    /// Why, when the source said ("not signed in", "no role chosen …").
    pub reason: Option<String>,
}

impl std::fmt::Display for AuthRequiredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "credential {} needs a sign-in ({})",
            self.addr, self.source
        )?;
        match &self.reason {
            Some(reason) => write!(f, ": {reason}"),
            None => Ok(()),
        }
    }
}

impl std::error::Error for AuthRequiredError {}

/// A run refused before its command starts: a credential is presented
/// through an endpoint on this host (a listener, the helper socket) that the
/// run's process has to reach, and the run's runner says it cannot
/// (`HostRoute::route_to_client`). Nothing ran and nothing is cached.
#[derive(Debug, Clone)]
pub struct ClientUnreachable {
    /// The target refused.
    pub target: Addr,
    /// The credential presented through the endpoint.
    pub credential: Addr,
    /// The presenter component that serves it.
    pub component: String,
    pub endpoint: hexecrunner::client::ClientEndpoint,
    /// The runner target the run goes through.
    pub runner: Addr,
    /// The runner's reason.
    pub reason: String,
    /// The presenter's remedy, when it declared one.
    pub hint: String,
}

impl std::fmt::Display for ClientUnreachable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            target,
            credential,
            component,
            endpoint,
            runner,
            reason,
            hint,
        } = self;
        write!(
            f,
            "{target} cannot run: credential {credential} is presented through `{component}` \
             at {endpoint}, and the runner {runner} gives the command no route to it: {reason}"
        )?;
        if !hint.is_empty() {
            write!(f, ". {hint}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ClientUnreachable {}

/// How a credential command ended, when it did not succeed. The plugin
/// SDK's, so a signing-in source can tell a signal from an exit.
pub use hplugin::credential::source::CommandExit;

/// A source's command ran and did not succeed: `program` as the source
/// names it, how it ended, and what it said on stderr (never stdout, which
/// is the credential).
#[derive(Debug)]
pub struct CommandFailedError {
    pub program: String,
    pub exit: CommandExit,
    pub stderr: StderrTail,
}

impl std::fmt::Display for CommandFailedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let program = &self.program;
        match self.exit {
            CommandExit::Code(code) => write!(f, "`{program}` exited with code {code}")?,
            CommandExit::Signal(sig) => write!(f, "`{program}` was killed by signal {sig}")?,
            CommandExit::TimedOut(after) => write!(
                f,
                "`{program}` timed out after {}",
                hcore::units::format_duration(after)
            )?,
        }
        let StderrTail { text, omitted } = &self.stderr;
        match (*omitted, text.is_empty()) {
            (0, true) => Ok(()),
            (0, false) => write!(f, ": {text}"),
            (n, _) => write!(f, ": ({n} earlier lines of stderr not shown)\n{text}"),
        }
    }
}

/// The lines of a source's stderr that a failure keeps.
const STDERR_LINES: usize = 20;
/// The bytes of a source's stderr that a failure keeps, so twenty long
/// lines cannot fill a message, a record and a session's events.
const STDERR_BYTES: usize = 4096;

/// The end of a source's stderr, as a failure records it: its last
/// [`STDERR_LINES`] lines within [`STDERR_BYTES`], and how many earlier
/// lines were left out. Whatever is kept is recorded wherever the failure
/// goes (the message, `diagnostic.json`, the session's events).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StderrTail {
    pub text: String,
    /// Lines before `text` not shown.
    pub omitted: usize,
}

impl StderrTail {
    fn of(raw: &[u8]) -> Self {
        let all = String::from_utf8_lossy(raw);
        let lines: Vec<&str> = all.trim().lines().collect();
        let mut kept = 0usize;
        let mut bytes = 0usize;
        for line in lines.iter().rev().take(STDERR_LINES) {
            // The newline joining it to the line after it.
            let len = line.len() + usize::from(kept > 0);
            if kept > 0 && bytes + len > STDERR_BYTES {
                break;
            }
            bytes += len;
            kept += 1;
        }
        let omitted = lines.len() - kept;
        let mut text = lines.get(omitted..).unwrap_or_default().join("\n");
        // One last line over the cap on its own: its end, which is where a
        // command says what went wrong.
        if text.len() > STDERR_BYTES {
            let mut cut = text.len() - STDERR_BYTES;
            while !text.is_char_boundary(cut) {
                cut += 1;
            }
            text = format!("…{}", text.get(cut..).unwrap_or_default());
        }
        Self { text, omitted }
    }
}

impl std::error::Error for CommandFailedError {}

/// The context on a source's failure to acquire: which credential, through
/// which source, and whether its sign-in may repair it — typed, so the
/// record offers `heph auth login` from the fact rather than from the words.
#[derive(Debug)]
pub struct AcquireFailed {
    pub addr: Addr,
    pub source: String,
    /// The source declares a `login` and its command ran and failed: what
    /// a lapsed sign-in looks like from here.
    pub sign_in: bool,
    /// I-W6's marker: this is `addr`'s own source failing, in a command
    /// flight a refresh started, not stopped by its own token unless heph's
    /// bound on the source stopped it. Only then does the D37 memory (the
    /// helper socket's, the remote cache client's) keep the failure. Set by
    /// the flight, typed; see [`remembered_failure`].
    pub remember: bool,
}

impl std::fmt::Display for AcquireFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "credential {} via {}", self.addr, self.source)
    }
}

impl std::error::Error for AcquireFailed {}

/// Context over a credential producer's own process failing: `producer`'s
/// `execute` failed with a process that ended (it exited non-zero, was
/// killed, timed out). Not over any other failure of its run (its own
/// credential lapsing before its process started keeps its consumer the
/// culprit, as the lapse diagnosis words it), nor over reading its outputs
/// into the store afterwards, nor over anything before the run (its approval,
/// its lock). The classifier blames the producer, as it blames a failing
/// dependency, so the consumer that never ran is not headed by the
/// producer's exit (`✗ //app:use · exit status 1`).
///
/// Says nothing (an empty frame is no row). With the producer the culprit,
/// its record's message also leaves out every frame above this one (the
/// `AcquireFailed` frame, `credential K via target(<producer>)`): that is the
/// way its consumer reached it, which the record's path already says
/// (`reached by: //app:use → K → <producer>`), as a failing dependency's
/// box says nothing of the frames above its run.
#[derive(Debug, Clone)]
pub struct ProducerRunFailed {
    pub producer: Addr,
}

impl std::fmt::Display for ProducerRunFailed {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for ProducerRunFailed {}

/// A bounded refresh ([`WaitBound`]) left its command flight at its bound:
/// under D33, another process held the cross-process credential lock past
/// `W` (likely a sign-in waiting on a browser); under the cache client's
/// deadline, the flight had no material within `W`. The waiter detached, and
/// the flight runs on and publishes. Never remembered: it does not say the
/// source fails (I-W6).
#[derive(Debug)]
pub struct CredentialLockBusy {
    pub addr: Addr,
    pub waited: std::time::Duration,
}

impl std::fmt::Display for CredentialLockBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "another process held credential {}'s lock for more than {}s (a sign-in in progress?)",
            self.addr,
            self.waited.as_secs()
        )
    }
}

impl std::error::Error for CredentialLockBusy {}

/// Which credential-store entry a source acquisition takes instead of
/// running the source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StoreHit {
    /// Any entry still usable: a fetch's, before it creates a flight.
    Usable,
    /// Only an entry before its own refresh point (R-I3, R-D5) that expires
    /// later than the material a run holds, expiring at the given time (R-D6):
    /// a usable entry is the very material the run is replacing, and so is
    /// one still before its point, which the held entry is whenever the
    /// run's timer fires inside its jitter. A fresher one is another
    /// process's refresh (R-I13).
    FresherThan(Option<u64>),
}

impl StoreHit {
    /// Whether usable material in the cell expiring at `expires_at` is an
    /// answer: any, for a fetch; for a refresh, only material expiring later
    /// than what it replaces, which a refresh ahead finds still usable.
    pub(crate) fn accepts(self, expires_at: Option<u64>) -> bool {
        match self {
            Self::Usable => true,
            Self::FresherThan(held) => expires_later(expires_at, held),
        }
    }

    /// The entry under `key` this hit takes, read at `now`.
    pub(crate) fn get(
        self,
        store: &CredentialStore,
        key: &str,
        now: SystemTime,
    ) -> Option<crate::engine::credential_store::Hit> {
        match self {
            Self::Usable => store.get(key, now),
            Self::FresherThan(held) => store
                .get_fresher(key, now)
                .filter(|hit| expires_later(hit.material.expires_at, held)),
        }
    }
}

impl AcquireFailed {
    /// What to run about it, when a sign-in may repair it.
    pub fn hint(&self) -> Option<hcore::diagnostic::Hint> {
        self.sign_in.then(|| sign_in_hint(&self.addr))
    }
}

/// A source's probe did not answer within [`PROBE_BOUND`] (I8).
///
/// A failure of the walk, not a skip: a slow probe is not an answer to "is
/// this source applicable here?", and skipping it would hand the chain to the
/// next source, a different identity chosen because a tool was slow. So the
/// walk stops here, and the acquisition, `heph auth explain` and a refresh
/// fail naming the source and the bound.
#[derive(Debug)]
pub struct ProbeTimedOut {
    pub credential: Addr,
    /// The source's label, as the chain is read.
    pub source: String,
    /// The registered component whose probe it was.
    pub component: String,
    pub bound: std::time::Duration,
}

impl std::fmt::Display for ProbeTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "credential {}: the probe of source {} (`{}`) did not answer within {}; a source \
             whose probe hangs fails the credential rather than falling through to the next \
             source",
            self.credential,
            self.source,
            self.component,
            hcore::units::format_duration(self.bound)
        )
    }
}

impl std::error::Error for ProbeTimedOut {}

/// A source's command asked for a runner its walk never resolved: neither
/// the source's own `runner` nor one its probe named in `resolves`.
///
/// Every runner a credential's command runs under is resolved by the walk,
/// on the credential's own request state, so its build is an edge of the
/// dependency graph (a runner that depends on the credential's consumer is a
/// cycle error) and never runs under the probe bound or inside a command. A
/// runner first named at acquire would be built there, so it is refused.
#[derive(Debug)]
pub struct RunnerNotResolved {
    pub credential: Addr,
    /// The source's label, as the chain is read.
    pub source: String,
    pub runner: Addr,
}

impl std::fmt::Display for RunnerNotResolved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "credential {}: source {} runs a command under runner {}, which its walk did not \
             resolve; a source's command runs only under its own `runner` or one its probe \
             asked about",
            self.credential, self.source, self.runner
        )
    }
}

impl std::error::Error for RunnerNotResolved {}

/// The runners one credential walk resolved, held as parsed configs.
///
/// Resolved on the credential's own request state (`rs.with_parent(C)`), so
/// `C → runner` is an edge of the request's dependency graph, outside any
/// probe bound. Holds [`hexecrunner::PreparedRunner`]s, never the runner
/// targets' results, so nothing is pinned for the walk's length. Lives for
/// one walk (or one refresh) and the acquire that follows it.
#[derive(Default)]
struct WalkRunners(parking_lot::Mutex<Vec<Arc<hexecrunner::PreparedRunner>>>);

impl WalkRunners {
    fn get(&self, addr: &Addr) -> Option<Arc<hexecrunner::PreparedRunner>> {
        self.0.lock().iter().find(|p| p.addr() == addr).cloned()
    }

    /// `addr`, resolved on `rs` the first time this walk names it.
    async fn prepare(
        &self,
        engine: &Arc<Engine>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<hexecrunner::PreparedRunner>> {
        if let Some(p) = self.get(addr) {
            return Ok(p);
        }
        let prepared = Arc::new(engine.prepare_runner(Arc::clone(rs), addr).await?);
        let mut held = self.0.lock();
        if let Some(p) = held.iter().find(|p| p.addr() == addr) {
            return Ok(Arc::clone(p));
        }
        held.push(Arc::clone(&prepared));
        Ok(prepared)
    }
}

/// Whether `e` is, or wraps, a dependency cycle: a walk fails on one rather
/// than skipping the source it was resolving for. Found through the walker,
/// as the engine finds one: a cycle riding one member of an aggregate counts.
fn is_cycle(e: &anyhow::Error) -> bool {
    hcore::hmemoizer::find::<hplugin::error::CycleError>(e).is_some()
}

/// `producer`'s resolution, failed on a dependency cycle whose closing edge
/// runs from `producer` itself into a credential `chain` is acquiring, is
/// that credential's [`CredentialLoop`]: the producer uses the credential it
/// produces, directly (`a → a`) or through another credential's producer
/// (`a → b → a`). Phase B resolves the producer on the credential's own
/// edges, so the producer's `get_def`, whose `resolve_credentials` names the
/// credential, meets the cycle before `producer_closure` could name the loop
/// as `acquire_credential` does; this names it the same way.
///
/// Read from the cycle's typed path, never its text: the path starts at the
/// member the rejected edge re-entered and its next-to-last member is where
/// that edge came from. When the producer's own edges were recorded first, by
/// the cycle check before the consumer's build (`Engine::refuse_build_cycle`),
/// it is the credential's edge to the producer that is rejected: the path then
/// starts at the producer, and its second member is what the producer uses. A
/// cycle closed anywhere else stays the dependency
/// cycle it is: one re-entering the consumer, or a credential reached
/// through a target in the producer's closure (that target's own credential
/// edge closes it, as `a_plain_run_of_the_producer_racing_a_consumer_is_two_cycle_errors`
/// asserts).
async fn cycle_into_loop(
    rs: &Arc<RequestState>,
    producer: &Addr,
    chain: &Chain,
    e: anyhow::Error,
) -> anyhow::Error {
    let Some((path, closing)) = hcore::hmemoizer::find::<hplugin::error::CycleError>(&e)
        .and_then(|c| match c.path.as_slice() {
            [entered, .., from, _] if from == producer => Some(entered),
            [first, used, .., _] if first == producer => Some(used),
            _ => None,
        })
        .and_then(|used| chain.loop_through(used))
    else {
        return e;
    };
    let at = rs.decl_field_loc(closing, Some("sources")).await;
    CredentialLoop {
        path,
        closing: closing.clone(),
        at,
    }
    .into()
}

/// A credential whose source needs a credential already being acquired
/// further up, under the source's `credentials` or as the source itself (a
/// delegation): a loop, which no acquisition can finish. Its failure is the
/// closing credential's, the one whose source names the earlier member
/// (`blame`), located at that credential's `sources`, the option both
/// spellings sit in; a consumer that led into it is skipped behind it. A target
/// dependency cycle is the requested target's instead: it has no one site
/// that closes it, where a loop is caught at the edge that does.
#[derive(Debug)]
pub struct CredentialLoop {
    /// The loop in walk order, from the member the walk reached first back
    /// to it: `a → b → a`, `a → a` for a source that needs its own
    /// credential. The credentials that led into it are not in it.
    pub path: Vec<Addr>,
    /// The credential whose source names the first member of `path`.
    pub closing: Addr,
    /// `closing`'s `sources` option, when its provider reports a source.
    pub at: Option<hplugin::provider::DeclAt>,
}

impl CredentialLoop {
    /// How to break it.
    pub fn hint(&self) -> hcore::diagnostic::Hint {
        hcore::diagnostic::Hint::new(
            hcore::diagnostic::HintKind::Other,
            format!(
                "a credential cannot need itself, directly or through another: give {}'s source \
                 a bootstrap credential that reads no state of its own",
                self.closing
            ),
        )
    }
}

impl std::fmt::Display for CredentialLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("credential loop")?;
        for (i, addr) in self.path.iter().enumerate() {
            f.write_str(if i == 0 { ": " } else { " → " })?;
            f.write_str(&addr.format())?;
        }
        Ok(())
    }
}

impl std::error::Error for CredentialLoop {}

/// A target that is no credential, listed under a consumer's `credentials`.
/// Typed so the record is located at the option that lists it, not at the
/// start of the consumer's call.
#[derive(Debug)]
pub struct NotACredential {
    pub consumer: Addr,
    pub addr: Addr,
    /// The listed target's driver.
    pub driver: String,
    /// The consumer's option that lists it (the input's origin), when its
    /// provider reports a source.
    pub at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for NotACredential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            consumer,
            addr,
            driver,
            ..
        } = self;
        write!(
            f,
            "{consumer} lists {addr} under `credentials`, but {addr} is a `{driver}` target — \
             `credentials` takes addresses of `{DRIVER_NAME}` targets. Did you mean to put it \
             in `deps`?"
        )
    }
}

impl std::error::Error for NotACredential {}

/// A credential listed as an ordinary input (`deps`, `tools`, …): the
/// inverse of [`NotACredential`]. Refused rather than given nothing: an input
/// of an `auth.credential` target has no outputs, so the consumer ran without
/// the identity it named, with nothing to say so. Decided by the input's
/// driver, never by its name.
#[derive(Debug)]
pub struct CredentialAsInput {
    pub consumer: Addr,
    pub credential: Addr,
    /// The option that lists it, as the consumer's call spells it (`deps`,
    /// `transitive.tools`); `None` when its builder did not say.
    pub option: Option<&'static str>,
    /// That option located, when the consumer's provider reports a source.
    pub at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for CredentialAsInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            credential, option, ..
        } = self;
        match option {
            Some(option) => write!(
                f,
                "{credential} is a credential: name it in `credentials = [...]`, not `{option}`"
            ),
            None => write!(
                f,
                "{credential} is a credential: name it in `credentials = [...]`, not as an input"
            ),
        }
    }
}

impl std::error::Error for CredentialAsInput {}

/// `heph run <credential>`: a credential is acquired for the targets that
/// name it, never run on its own.
#[derive(Debug, thiserror::Error)]
#[error(
    "{addr} is a credential: it is acquired for the targets that name it in `credentials = \
     [...]`, never run on its own. `heph auth explain {addr}` shows which source it would use"
)]
pub struct CredentialNotRunnable {
    pub addr: Addr,
}

impl Engine {
    /// Refuse `addr` when it is a credential, for a command that would run
    /// it directly. Decided by its spec's driver; a spec that does not
    /// resolve is left for the run to report.
    pub async fn refuse_credential_run(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<()> {
        match Arc::clone(self).get_spec(rs.clone(), addr).await {
            Ok(spec) if spec.driver == DRIVER_NAME => {
                Err(CredentialNotRunnable { addr: addr.clone() }.into())
            }
            Ok(_) | Err(_) => Ok(()),
        }
    }
}

/// The context on a presentation that failed because the credential's
/// `present` names what it does not have ([`UnknownPresentRef`]): a defect
/// of the credential's declaration, as a missing dep is its declarer's. Its
/// failure is the credential's (`blame`), located at its `present`, and the
/// consumer is skipped behind it.
#[derive(Debug)]
pub struct PresentDefect {
    pub credential: Addr,
    pub consumer: Addr,
    /// The credential's `present` option, when its provider reports a
    /// source.
    pub at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for PresentDefect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "present credential {} to {}",
            self.credential, self.consumer
        )
    }
}

impl std::error::Error for PresentDefect {}

/// Why the program at `path` cannot be run, if it cannot: it is not there,
/// or it is not an executable file.
fn program_path_unusable(path: &Path) -> Option<String> {
    use std::os::unix::fs::PermissionsExt as _;
    match std::fs::metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Some(format!("{} does not exist", path.display()))
        }
        Err(e) => Some(format!("{} cannot be read: {e}", path.display())),
        Ok(m) if !m.is_file() || m.permissions().mode() & 0o111 == 0 => {
            Some(format!("{} is not executable", path.display()))
        }
        Ok(_) => None,
    }
}

/// The hint that runs `addr`'s sign-in.
pub(crate) fn sign_in_hint(addr: &Addr) -> hcore::diagnostic::Hint {
    hcore::diagnostic::Hint::new(
        hcore::diagnostic::HintKind::Other,
        format!("run `heph auth login {addr}`"),
    )
}

impl AuthRequiredError {
    /// What to run about it.
    pub fn hint(&self) -> hcore::diagnostic::Hint {
        sign_in_hint(&self.addr)
    }

    /// This error, with the chain walk that produced it as its cause.
    ///
    /// Both, deliberately: the walk says *why nothing applied*, and this says
    /// *what to run about it*. A `--json` consumer downcasts to this; a human
    /// reads both paragraphs.
    fn context(self, walk: NoApplicableSourceError) -> anyhow::Error {
        anyhow::Error::new(walk).context(self)
    }
}

/// The sign-in commands a source declares, if any.
///
/// Only `exec` and `passthrough` have one: nothing a human can run repairs a
/// missing OIDC endpoint or an unset environment variable.
pub fn source_login(src: &SourceDecl) -> &[Vec<String>] {
    src.login()
}

/// True when this input is a credential reference rather than an ordinary dep.
///
/// Both flags false *and* the annotation. The flags alone are the scratch shape
/// too, so the annotation is what tells them apart.
pub fn is_credential_input(i: &Input) -> bool {
    !i.hashed && !i.runtime && is_credential(&i.annotations)
}

/// The per-process acquisition cache.
///
/// Not the engine's [`Memoizer`](hcore::hmemoizer::Memoizer): a memoized cell is
/// computed once and kept forever, and material expires. A three-hour build with
/// a one-hour token would otherwise hand a target starting at hour two material
/// that lapsed an hour earlier. So each key gets a [`CredentialCell`], which
/// gives single-flighting *and* re-acquisition on expiry from the same
/// structure.
#[derive(Default)]
pub struct CredentialCache {
    cells: parking_lot::Mutex<std::collections::HashMap<String, Arc<CredentialCell>>>,
    /// The kept fetch sandboxes of sources with `tools` (D29). Apart from the
    /// cells: neither `clear` nor `forget` touches them, since material lapses
    /// and a sandbox stays until engine exit.
    sandboxes: crate::engine::credential_sandbox::KeptSandboxes,
}

/// One credential's slot in the [`CredentialCache`].
///
/// Two halves, so a reader never waits on a fetch (D26): `current` is what a
/// reader takes — the helper socket serving a running target, a consumer that
/// finds usable material — and `flights` single-flights every source run that
/// replaces it, one per resolution key in the process, a first fetch and a
/// helper refresh alike (phase C, [`credential_flight`]). Nothing waits on the
/// cell while it walks: a walk (phase B) is the request's own, on its own
/// edges, and only the source run is shared. A flight in the air leaves the
/// previous material readable until it publishes the new.
///
///
/// It is also the identity a refresh mid-run is remembered on (R-I7,
/// R-I13): `live` holds the failure memory and the source the first fetch
/// chose, shared by every run and helper holding this credential.
///
/// [`credential_flight`]: crate::engine::credential_flight
#[derive(Default)]
pub(crate) struct CredentialCell {
    pub(crate) flights: crate::engine::credential_flight::FlightMap,
    current: parking_lot::RwLock<Option<Acquired>>,
    pub(crate) live: crate::engine::live_credential::CellLive,
}

/// `v` as an [`Acquired::derived_from`] is kept: sorted, without
/// duplicates, so an entry re-put with the same parents is the same entry.
fn settled(mut v: Vec<String>) -> Arc<[String]> {
    v.sort_unstable();
    v.dedup();
    v.into()
}

/// Whether material expiring at `new` expires later than material expiring
/// at `old`. No expiry counts as the latest (R-D6).
pub(crate) fn expires_later(new: Option<u64>, old: Option<u64>) -> bool {
    match (new, old) {
        (_, None) => false,
        (None, Some(_)) => true,
        (Some(new), Some(old)) => new > old,
    }
}

impl CredentialCell {
    /// The current material, usable or not. Never waits on a fetch.
    pub(crate) fn current(&self) -> Option<Acquired> {
        self.current.read().clone()
    }

    /// Whether the current material, usable or not, is a flight's on
    /// `flight_key` ([`Acquired::flight_key`]). Clones nothing.
    fn current_under(&self, flight_key: &str) -> bool {
        self.current
            .read()
            .as_ref()
            .is_some_and(|a| a.flight_key == flight_key)
    }

    /// The resolution key of the current material, usable or not.
    fn current_key(&self) -> Option<String> {
        self.current.read().as_ref().map(|a| a.key.clone())
    }

    /// D37: the failure of `addr`'s own source this cell remembers for its
    /// current material's key (a refresh's), while that key's store entry
    /// is as the failure left it. A consumer's first fetch takes it as its
    /// answer, typed and worded as a fetch of its own would fail, rather
    /// than running the source again. Costs no stat when none is remembered.
    async fn remembered_source_failure(
        &self,
        addr: &Addr,
        store: CredentialStore,
    ) -> Option<anyhow::Error> {
        let key = self.current_key()?;
        self.remembered_source_failure_under(addr, key, store).await
    }

    /// The failure of `addr`'s own source this cell remembers under `key`,
    /// while `key`'s store entry is as the failure left it (R-I7). Costs no
    /// stat when none is remembered.
    async fn remembered_source_failure_under(
        &self,
        addr: &Addr,
        key: String,
        store: impl std::borrow::Borrow<CredentialStore> + Send + 'static,
    ) -> Option<anyhow::Error> {
        // Noted before the stamp is read (see `Seen`).
        let seen = self.live.seen_source_failure(addr, &key)?;
        let (stamp, key) =
            hcore::blocking::run(move || (store.borrow().entry_stamp(&key), key)).await;
        self.live
            .source_failure(addr, &key, seen, stamp)
            .map(hcore::hmemoizer::unwrap_arc_err)
    }

    /// Publish a refresh's `acquired` as [`set`](Self::set) does (only a
    /// later expiry replaces the current material), and only over material
    /// from the same source: a refresh speaks for the source the first fetch
    /// chose, and a consumer's walk chooses for itself.
    pub(crate) fn publish(&self, acquired: Acquired) -> bool {
        let mut current = self.current.write();
        let replaces = current.as_ref().is_none_or(|c| {
            c.source_index == acquired.source_index
                && expires_later(acquired.material.expires_at, c.material.expires_at)
        });
        if replaces {
            *current = Some(acquired);
        }
        replaces
    }

    /// The current material, when it is usable at `now`. Never waits on a
    /// fetch.
    pub(crate) fn usable(&self, now: SystemTime) -> Option<Acquired> {
        self.current
            .read()
            .as_ref()
            .filter(|a| a.material.usable_at(now, a.acquired_at))
            .cloned()
    }

    /// The current material when it is usable at `now` and came from the
    /// source at `index`: what a refresh of that source may answer with.
    pub(crate) fn usable_from(&self, now: SystemTime, index: usize) -> Option<Acquired> {
        self.usable(now).filter(|a| a.source_index == index)
    }

    /// Publish `acquired`, only if it expires later than what the cell holds
    /// (R-D6). No expiry counts as the latest. A publish that loses changes
    /// nothing, so a consumer starting after a refresh presents the token that
    /// refresh published, never an older one a slower fetch finished with.
    /// Returns whether it replaced the current material.
    fn set(&self, acquired: Acquired) -> bool {
        let mut current = self.current.write();
        let later = current
            .as_ref()
            .is_none_or(|c| expires_later(acquired.material.expires_at, c.material.expires_at));
        if later {
            *current = Some(acquired);
        }
        later
    }

    /// The current material when it is usable at `now` and came from the
    /// flight on `flight_key` ([`Acquired::flight_key`]): what a flight's
    /// re-check may answer with.
    fn usable_under(&self, now: SystemTime, flight_key: &str) -> Option<Acquired> {
        self.usable(now).filter(|a| a.flight_key == flight_key)
    }

    /// [`usable_under`](Self::usable_under), when `want` accepts it: what a
    /// refresh (`want` = [`StoreHit::FresherThan`]) may answer with.
    fn answer_under(&self, now: SystemTime, flight_key: &str, want: StoreHit) -> Option<Acquired> {
        self.usable_under(now, flight_key)
            .filter(|a| want.accepts(a.material.expires_at))
    }

    /// The resolution that produced the current material, usable or not,
    /// when it is what resolution key `key` stored: what a nested refresh
    /// starts from.
    fn kept_under(&self, key: &str) -> Option<Arc<Resolution>> {
        self.current
            .read()
            .as_ref()
            .filter(|a| a.key == key)
            .and_then(|a| a.kept.clone())
    }

    /// The resolution that produced the current material, usable or not,
    /// when it came from the source at `index`.
    fn kept_from(&self, index: usize) -> Option<Arc<Resolution>> {
        self.current
            .read()
            .as_ref()
            .filter(|a| a.source_index == index)
            .and_then(|a| a.kept.clone())
    }

    /// Store material, as a finished fetch does.
    #[cfg(test)]
    pub(crate) fn store(&self, acquired: Acquired) {
        self.set(acquired);
    }
}

impl CredentialCache {
    /// The kept fetch sandbox of `addr`'s source whose `source_config_key` is
    /// `source_key`, if this engine installed one.
    pub(crate) fn kept_sandbox(
        &self,
        addr: &str,
        source_key: &str,
    ) -> Option<Arc<crate::engine::credential_sandbox::KeptSandbox>> {
        self.sandboxes.get(addr, source_key)
    }

    /// Install `sb` as the kept sandbox unless one is installed already, and
    /// return the installed one; a losing `sb` is removed before this returns.
    pub(crate) fn install_sandbox(
        &self,
        addr: &str,
        source_key: &str,
        sb: crate::engine::credential_sandbox::KeptSandbox,
    ) -> Arc<crate::engine::credential_sandbox::KeptSandbox> {
        self.sandboxes.install(addr, source_key, sb)
    }

    /// The engine's hold on its fetch-sandbox pid directory under `home`,
    /// which [`crate::engine::credential_sandbox::prepare`] makes a sandbox in.
    pub(crate) fn sandbox_pid_dir(
        &self,
        home: &std::path::Path,
    ) -> anyhow::Result<Arc<crate::engine::credential_sandbox::PidDirHold>> {
        self.sandboxes.pid_dir(home)
    }

    /// The cell for one credential *under one root identity*.
    ///
    /// Keyed on the address **and** the parents' resolution keys, not the address
    /// alone. That is the same invariant the disk store's key enforces, and
    /// dropping it here would reintroduce one tier up exactly what the disk key
    /// exists to prevent: a derived credential is reachable both directly from a
    /// consumer and as a source-credential under some parent, and whichever
    /// material landed in the cell first would then serve both for the rest of
    /// the process.
    pub(crate) fn cell(&self, addr: &str, parents: &[String]) -> Arc<CredentialCell> {
        let key = Self::cell_key(addr, parents);
        Arc::clone(self.cells.lock().entry(key).or_default())
    }

    /// The current material of [`cell`](Self::cell)`(addr, parents)`, without
    /// creating the cell.
    pub(crate) fn peek(&self, addr: &str, parents: &[String]) -> Option<Acquired> {
        let key = Self::cell_key(addr, parents);
        let cell = self.cells.lock().get(&key).map(Arc::clone)?;
        cell.current()
    }

    fn cell_key(addr: &str, parents: &[String]) -> String {
        let mut key = String::with_capacity(addr.len() + parents.len() * 17);
        key.push_str(addr);
        for p in parents {
            key.push('\u{1f}');
            key.push_str(p);
        }
        key
    }

    fn clear(&self) {
        self.cells.lock().clear();
    }

    /// The cells of `addr` under every parent identity.
    #[cfg(any(test, feature = "test-support"))]
    fn cells_of(&self, addr: &str) -> Vec<Arc<CredentialCell>> {
        self.cells
            .lock()
            .iter()
            .filter(|(key, _)| {
                key.strip_prefix(addr)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('\u{1f}'))
            })
            .map(|(_, cell)| Arc::clone(cell))
            .collect()
    }

    /// Drop the cells for `addr` under every parent identity, and every cell
    /// whose material was derived under it.
    fn forget(&self, addr: &str) {
        self.cells.lock().retain(|key, cell| {
            let own = key
                .strip_prefix(addr)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\u{1f}'));
            !own && !cell
                .current
                .read()
                .as_ref()
                .is_some_and(|a| a.derived_from.iter().any(|p| p == addr))
        });
    }
}

impl Engine {
    /// Resolve every credential reference on a def against its declaration, and
    /// reject an incoherent set.
    ///
    /// Done on the finalized def, like `resolve_scratch`, so every driver gets the
    /// checks and a BUILD-file mistake surfaces at `get_def` — where the author is
    /// still looking at the file — rather than as an identity that quietly does
    /// nothing much later.
    ///
    /// Returns immediately for a target with no references, which is nearly all
    /// of them.
    pub(crate) async fn resolve_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        inputs: &[Input],
    ) -> anyhow::Result<Vec<ResolvedCredential>> {
        let refs: Vec<&Input> = inputs.iter().filter(|i| is_credential_input(i)).collect();
        if refs.is_empty() {
            return Ok(Vec::new());
        }

        let mut resolved = Vec::with_capacity(refs.len());
        for input in refs {
            let addr = input.r#ref.r#ref.clone();
            let spec = match Arc::clone(self).get_spec(rs.clone(), &addr).await {
                Ok(spec) => spec,
                Err(e) => {
                    return Err(rs
                        .missing_dep_or(
                            e,
                            &addr,
                            consumer,
                            crate::engine::expand::DeclaredIn::Own(input.origin),
                            || crate::engine::deferred::declared_origin(input),
                            |e| {
                                e.context(format!(
                                    "{consumer} references credential {addr}, which does not resolve"
                                ))
                            },
                        )
                        .await);
                }
            };

            if spec.driver != DRIVER_NAME {
                let at = rs.decl_field_loc(consumer, input.origin.field()).await;
                return Err(NotACredential {
                    consumer: consumer.clone(),
                    addr,
                    driver: spec.driver.clone(),
                    at,
                }
                .into());
            }

            let def = parse_for_fetch(&spec)
                .with_context(|| format!("{consumer} references credential {addr}"))?;
            // I14: what each source yields against what its presentation
            // reads, before anything is acquired. A defect of the
            // credential's declaration, located at its `present`.
            let checked = self.check_declared_kinds(&addr, &def);
            if let Err(e) = unless_cancelled(rs.ctoken(), checked).await {
                let at = rs.decl_field_loc(&addr, Some("present")).await;
                return Err(e.context(PresentDefect {
                    credential: addr.clone(),
                    consumer: consumer.clone(),
                    at,
                }));
            }
            let deferred = self.deferred_refs(&spec, &spec.driver)?;
            crate::engine::deferred::refuse_in_credential(&deferred, &addr)?;
            resolved.push(ResolvedCredential {
                addr,
                def,
                deferred,
            });
        }

        unless_cancelled(
            rs.ctoken(),
            check_presentation_collisions(&self.presenters, consumer, &resolved),
        )
        .await?;
        Ok(resolved)
    }

    /// Acquire a credential's material, or return the material already held.
    ///
    /// Single-flighted per address across the process, expiry-aware, and backed by
    /// the disk tier. `parents` carries the store keys of the credentials that
    /// *led* here, so a derived credential minted under one root identity is never
    /// served to a run holding another; it is also the recursion guard.
    #[async_recursion::async_recursion]
    pub async fn acquire_credential<'a>(
        self: &'a Arc<Self>,
        rs: &'a Arc<RequestState>,
        addr: &'a Addr,
        chain: &'a Chain,
    ) -> anyhow::Result<Acquired> {
        // Before anything takes a lock. A credential that names itself would
        // otherwise park on its own cell forever — a one-line BUILD typo turning
        // into a wedged build with no diagnostic, no timeout and no error.
        if let Some((path, closing)) = chain.loop_through(addr) {
            let at = rs.decl_field_loc(closing, Some("sources")).await;
            return Err(CredentialLoop {
                path,
                closing: closing.clone(),
                at,
            }
            .into());
        }
        // Its tools' and its producer's closure are resolved here and staged
        // later, with no consumer's resolution around them under `heph auth`.
        let _resolving = self.resolving(rs).await?;
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        if spec.driver != DRIVER_NAME {
            anyhow::bail!("{addr} is a `{}` target, not a credential", spec.driver);
        }
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        // A nested or delegated credential, or a sign-in, reaches here without
        // a consumer's `resolve_credentials`: the same check, before any lock.
        unless_cancelled(rs.ctoken(), self.check_declared_kinds(addr, &def)).await?;
        self.acquire_declared(rs, addr, &def, chain).await
    }

    async fn acquire_declared(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
        chain: &Chain,
    ) -> anyhow::Result<Acquired> {
        let addr_s = addr.format();
        let cell = self.credential_cache.cell(&addr_s, chain.keys());
        // Built on the first miss, so a warm hit pays for neither. On the
        // credential's own state: everything the walk resolves (a runner, a
        // nested credential, a producer) is an edge from `addr`, so a
        // dependency back to its consumer is a cycle error, not a wait.
        let mut walk: Option<(Arc<RequestState>, Arc<CredentialDef>)> = None;
        let mut lapses = 0usize;
        loop {
            // A: the cell, with nothing allocated (the credential's state
            // and the def's copy wait for a miss) and nothing held.
            if let Some(a) = cell.usable(self.wall_clock.now()) {
                scrub_for_consumer(rs, chain, &a);
                return Ok(a);
            }
            // D37: a refresh of this credential's own source failed, and
            // its entry has not moved since: that failure is the answer,
            // with no source run (I-W6 decided what was remembered).
            if let Some(e) = cell
                .remembered_source_failure(addr, self.credential_store())
                .await
            {
                return Err(e);
            }
            let (crs, def) =
                &*walk.get_or_insert_with(|| (rs.with_parent(addr.clone()), Arc::new(def.clone())));
            // B: this request's walk, once per `(addr, chain keys)`. No
            // context naming `addr` here: every error it returns names it
            // already, and a consumer's failure names the credential once.
            let res = self.resolve_walk(crs, addr, def, chain).await?;
            // C: the process's flight on the resolution key.
            match self
                .run_resolution(crs, &cell, addr, &res, Origin::Fetch)
                .await
            {
                Ok(acquired) => {
                    scrub_for_consumer(rs, chain, &acquired);
                    cell.set(acquired.clone());
                    return Ok(acquired);
                }
                // A cancelled flight (`FlightCancelled` says by what), seen
                // by a waiter whose own request was not (§10 A5): from
                // phase A again.
                Err(e) if hcore::hmemoizer::find::<FlightCancelled>(&e).is_some() => {}
                // A nested credential lapsed before the source ran: its own
                // A/B/C fetches it again, as the admission lapse rule does.
                Err(e) if hcore::hmemoizer::find::<InputsLapsed>(&e).is_some() => {
                    lapses += 1;
                    if lapses >= LAPSE_ROUNDS {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// The kept fetch sandbox of `addr`'s `source`, prepared on the first call.
    ///
    /// A first fetch resolves each tool on the edge credential → tool, so a
    /// tool that needs this credential itself is a [`CycleError`] naming the
    /// cycle (D19, I13), builds it, stages it into a sandbox of its own and
    /// installs that for the engine's life (D29). Concurrent first fetches in
    /// one request share one memo cell; another request stages on its own
    /// edges, and the first to install wins (D34).
    ///
    /// `crs` is the credential's own state (`rs.with_parent(addr)`), as phase
    /// B's: the builds are edges from `addr`. Called from B and before a
    /// command flight is created, never from inside one or from a refresh.
    ///
    /// [`CycleError`]: hplugin::error::CycleError
    pub(crate) async fn kept_fetch_sandbox(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<Arc<crate::engine::credential_sandbox::KeptSandbox>> {
        let tools = source.tools();
        if tools.is_empty() {
            anyhow::bail!(
                "credential {addr}: source {} has no tools to stage",
                source.label()
            );
        }
        let source_key = source_config_key(source, &self.cfg.root)
            .with_context(|| format!("credential {addr} via {}", source.label()))?;
        let addr_s = addr.format();
        if let Some(sb) = self.credential_cache.kept_sandbox(&addr_s, &source_key) {
            return Ok(sb);
        }
        let memo_key = format!("{addr_s}\u{1f}{source_key}");
        let tools = tools.to_vec();
        crs.memoized(
            &crs.data.mem_credential_sandbox,
            memo_key,
            || {
                enclose::enclose!((self => engine, crs => rs_cred, addr, tools, source_key) move || async move {
                    let parsed = tools
                        .iter()
                        .map(|t| parse_tool(t, &addr))
                        .collect::<anyhow::Result<Vec<_>>>()?;
                    let mut results = Vec::with_capacity(tools.len());
                    for (tool, ta) in tools.into_iter().zip(&parsed) {
                        // On the edge credential → tool, as what the tools
                        // hand down is below.
                        let result = engine
                            .result_realized(&rs_cred, ta)
                            .await
                            .with_context(|| format!("build credential {addr}'s tool {tool}"))?;
                        results.push(crate::engine::credential_sandbox::ToolResult {
                            addr: tool,
                            result,
                        });
                    }
                    let transitive = engine
                        .credential_tools_transitive(&rs_cred, &addr, &parsed)
                        .await?;
                    let addr_s = addr.format();
                    let sb = crate::engine::credential_sandbox::prepare(
                        &engine.home,
                        engine.credential_cache.sandbox_pid_dir(&engine.home)?,
                        &addr_s,
                        results,
                        transitive,
                        rs_cred.ctoken(),
                    )
                    .await?;
                    Ok(engine.credential_cache.install_sandbox(&addr_s, &source_key, sb))
                })
            },
        )
        .await
            .map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    /// What `tools` hand down through their `transitive`, merged as for a
    /// target whose `tools` they were (the same walk), then built and
    /// resolved for the credential's fetch sandbox: the tools and runtime
    /// deps built on the credential's edge, the env resolved.
    ///
    /// A tool the source also declares is not staged twice. A hash-only dep
    /// is left out, as a target leaves it out of its sandbox. An env literal
    /// holding a deferred reference is refused as the exec driver refuses
    /// it, and `PATH` is refused as a source's own `env` refuses it: the
    /// tools' `bin/` is what goes first on it. A passed variable is read
    /// from this process's environment; nothing about any of it reaches a
    /// key.
    async fn credential_tools_transitive(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        credential: &Addr,
        tools: &[hplugin::driver::TargetAddr],
    ) -> anyhow::Result<crate::engine::credential_sandbox::Transitive> {
        use crate::engine::credential_sandbox::{ToolResult, Transitive};
        use hplugin::driver::sandbox::EnvValue;
        let (merged, _) = Arc::clone(self)
            .collect_transitive_deps(rs.clone(), credential, &tool_inputs(tools))
            .await
            .with_context(|| format!("credential {credential}: what its tools hand down"))?;
        if merged.empty() {
            return Ok(Transitive::default());
        }
        let mut out = Transitive::default();
        for t in merged.tools() {
            if tools.contains(&t.r#ref) {
                continue;
            }
            let shown = t.r#ref.to_string();
            let result = self.result_realized(rs, &t.r#ref).await.with_context(|| {
                format!("build {shown}, a tool credential {credential}'s tools hand down")
            })?;
            out.tools.push(ToolResult {
                addr: shown,
                result,
            });
        }
        for d in merged.deps().iter().filter(|d| d.runtime) {
            let shown = d.r#ref.to_string();
            let result = self.result_realized(rs, &d.r#ref).await.with_context(|| {
                format!("build {shown}, a runtime dep credential {credential}'s tools hand down")
            })?;
            out.deps.push((
                ToolResult {
                    addr: shown,
                    result,
                },
                d.r#ref.filters.clone(),
            ));
        }
        // By name: the merge is a map, and its order must not reach the
        // command's environment.
        let mut env: Vec<_> = merged.env.iter().collect();
        env.sort_unstable_by(|a, b| a.0.cmp(b.0));
        for (name, e) in env {
            anyhow::ensure!(
                name != "PATH",
                "credential {credential}: its tools hand down `PATH` in their `transitive` env; \
                 the tools' `bin/` goes first on the command's PATH, so a tool may not replace it"
            );
            match &e.value {
                EnvValue::Literal(v) => {
                    hplugin::htspec::reject_deferred_reference(v).with_context(|| {
                        format!("credential {credential}: its tools' transitive `env.{name}`")
                    })?;
                    out.env.push((name.into(), v.into()));
                }
                EnvValue::Pass => {
                    if let Some(v) = std::env::var_os(name) {
                        out.env.push((name.into(), v));
                    }
                }
            }
        }
        Ok(out)
    }

    /// Phase B, memoized on the request: walk the chain, and resolve the
    /// winning source on `crs`'s edges, holding no credential lock.
    async fn resolve_walk(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        chain: &Chain,
    ) -> anyhow::Result<Arc<Resolution>> {
        crs.memoized(
            &crs.data.mem_credential_walk,
            (addr.format(), chain.keys().to_vec()),
            || {
                enclose::enclose!((self => engine, crs, addr, def, chain) move || async move {
                    #[cfg(any(test, feature = "test-support"))]
                    engine
                        .credential_walks
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    engine
                        .walk_and_resolve(&crs, &addr, &def, &chain)
                        .await
                        .map(Arc::new)
                })
            },
        )
        .await
        .map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    /// Walk the chain and acquire from the first applicable source.
    ///
    /// > A probe answers "is this source applicable here?", not "will it
    /// > succeed?". The first applicable source *is* the source; an acquire
    /// > failure is terminal, not a fallthrough.
    ///
    /// If a chain fell through on failure, a misconfigured role in CI would
    /// silently fall back to whatever ambient identity the runner happened to
    /// have — which is precisely the class of accident this feature prevents.
    async fn walk_and_resolve(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        chain: &Chain,
    ) -> anyhow::Result<Resolution> {
        let runners = Arc::new(WalkRunners::default());
        let walk = self.walk_chain_on(rs, addr, def, &runners).await?;
        let Some(step) = walk.iter().find(|s| s.skipped.is_none()) else {
            // A chain that applies nowhere but *could* be repaired by signing in
            // is a different failure from one that could not, and the difference
            // is the whole value of the message: one is a command to run, the
            // other is a configuration bug. The login argvs travel as structured
            // data so `--json` consumers and the terminal render the same
            // instruction. Only a skip a sign-in repairs counts: a source whose
            // program is not installed declares a `login` too, and running it
            // would fail the same way.
            // A source that signs in itself has no command to show: its
            // hint is `heph auth login <addr>`, and its skip says why. Known:
            // the probe that said so asked for its sign-in first.
            let repairable: Vec<(&WalkStep, &SourceDecl)> = walk
                .iter()
                .filter(|s| s.sign_in_repairs)
                .filter_map(|s| def.sources.get(s.index).map(|src| (s, src)))
                .filter(|(_, src)| self.known_sign_in(src))
                .collect();
            let login: Vec<Vec<String>> = repairable
                .iter()
                .flat_map(|(_, src)| source_login(src))
                .cloned()
                .collect();
            if let Some((first, first_src)) = repairable.first() {
                return Err(AuthRequiredError {
                    addr: addr.clone(),
                    source: first.label.clone(),
                    login,
                    remember: false,
                    reason: source_login(first_src)
                        .is_empty()
                        .then(|| first.skipped.clone())
                        .flatten(),
                }
                .context(NoApplicableSourceError {
                    addr: addr.clone(),
                    walk,
                }));
            }
            return Err(NoApplicableSourceError {
                addr: addr.clone(),
                walk,
            }
            .into());
        };
        let res = self
            .resolve_source(rs, addr, def, step.index, chain, runners)
            .await?;
        self.walk_sandboxes(rs, addr, &res).await?;
        Ok(res)
    }

    /// Phase B's tool step, on `crs`'s edges and holding nothing: the kept
    /// fetch sandbox of the winner's tools, when its command may run (the
    /// store has nothing under its key), so phase C runs it in a sandbox
    /// already kept and builds nothing (I-W1, D19).
    ///
    /// Under a helper presentation, the one a target refreshes mid-run
    /// (D29), the source and every credential under it are prepared
    /// whatever is stored: a refresh never builds one, and it refreshes
    /// the credentials under it in place.
    ///
    /// Stored material that lapses before C is prepared by
    /// [`run_resolution`](Self::run_resolution) on its store miss, before
    /// it creates the flight; nothing loops back here.
    async fn walk_sandboxes(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        res: &Resolution,
    ) -> anyhow::Result<()> {
        let source = res.source(addr)?;
        if res
            .def
            .presentation_for(source)
            .is_ok_and(|p| p.helper.is_some())
        {
            return self.sandboxes_under(crs, addr, res).await;
        }
        let stored = || {
            self.credential_store()
                .get(&res.key, self.wall_clock.now())
                .inspect(|hit| redact_plugin_logs(&res.key, &hit.material))
                .is_some()
        };
        // A memory-only credential's command runs whatever is stored (C
        // does not read the store for it).
        if has_tools(source) && (res.memory_only || !stored()) {
            self.source_sandbox(crs, addr, source).await?;
        }
        Ok(())
    }

    /// The kept sandbox of `res`'s source and of every credential under it
    /// that runs from tools, each on its own credential's edges.
    #[async_recursion::async_recursion]
    async fn sandboxes_under<'a>(
        self: &'a Arc<Self>,
        crs: &'a Arc<RequestState>,
        addr: &'a Addr,
        res: &'a Resolution,
    ) -> anyhow::Result<()> {
        let source = res.source(addr)?;
        if has_tools(source) {
            self.source_sandbox(crs, addr, source).await?;
        }
        for n in &res.nested {
            if let Some(kept) = &n.kept {
                self.sandboxes_under(&crs.with_parent(n.addr.clone()), &n.addr, kept)
                    .await?;
            }
        }
        Ok(())
    }

    /// [`kept_fetch_sandbox`](Self::kept_fetch_sandbox), failing as the
    /// source's acquire.
    async fn source_sandbox(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<()> {
        self.kept_fetch_sandbox(crs, addr, source)
            .await
            .map(drop)
            .map_err(|e| {
                e.context(AcquireFailed {
                    addr: addr.clone(),
                    source: source.label(),
                    sign_in: false,
                    remember: false,
                })
            })
    }

    /// Resolve the source at `index` in `def`'s chain, under `chain`: phase
    /// B's half of what a chain walk's winner and a helper refresh share, so
    /// the two key the material alike. The source's own credentials first,
    /// whose keys make this one's identity-specific; then what the source run
    /// needs, resolved on `rs`'s edges, so the run reaches no engine edge.
    ///
    /// `rs` is the credential's own state, and `runners` what its walk (or
    /// the refresh's probe) resolved: a command runs only under those.
    async fn resolve_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        index: usize,
        chain: &Chain,
        runners: Arc<WalkRunners>,
    ) -> anyhow::Result<Resolution> {
        self.resolve_source_keyed(rs, addr, def, index, chain, runners, GenerationKey::Read)
            .await
    }

    /// [`resolve_source`](Self::resolve_source), with `generation` saying
    /// whether a source that signs in itself reads its state's generation
    /// into the key (and fails signed out). Only a sign-in's own commands
    /// resolve with [`GenerationKey::NotRead`]: they sign the state in, and
    /// their resolution keys nothing.
    #[expect(
        clippy::too_many_arguments,
        reason = "resolve_source's arguments and how it keys a sign-in"
    )]
    async fn resolve_source_keyed(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        index: usize,
        chain: &Chain,
        runners: Arc<WalkRunners>,
        generation: GenerationKey,
    ) -> anyhow::Result<Resolution> {
        let source = def.sources.get(index).ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: chain walk named a source that is not in the chain")
        })?;
        let label = source.label();
        let label = label.as_str();

        // The parents this source itself needs, acquired first — their keys are
        // what makes this credential's key identity-specific. `descend` is what
        // arms the recursion guard for everything below.
        let mut inner = chain.descend(addr);
        let mut nested = Vec::with_capacity(source.credentials.len());
        // What forgetting forgets this with: each credential this source
        // named and what that one was derived under; a target source adds its
        // own below.
        let mut derived_from = Vec::new();
        // `persist = False` on this credential, or on any it is derived from:
        // the disk tier is neither read nor written for it.
        let mut memory_only = !def.persist;
        for cred in &source.credentials {
            let cred_addr = self.parse_credential_addr(cred, addr)?;
            let got = self
                .acquire_credential(rs, &cred_addr, &inner)
                .await
                .map_err(|e| {
                    // A loop is the closing credential's failure, and its
                    // path names each hop of it: no hop restates one, and
                    // none that led into it (a consumer's route is the
                    // record's path, as a dependency cycle's is). Found
                    // through the walk memo's sharing wrapper.
                    if hcore::hmemoizer::find::<CredentialLoop>(&e).is_some() {
                        e
                    } else {
                        e.context(format!("{addr} source {label} needs {cred_addr}"))
                    }
                })?;
            // What presenting it to the source's command needs, resolved
            // here so the command flight reaches no engine edge (I-W1).
            let cred_spec = Arc::clone(self).get_spec(rs.clone(), &cred_addr).await?;
            let cred_def = Arc::new(parse_declaration(&cred_spec)?);
            // A source credential's own declaration may name deferred values too.
            // Only a component's command presents it.
            let deferred = if source.component().is_some() {
                let cred_refs = self.deferred_refs(&cred_spec, &cred_spec.driver)?;
                crate::engine::deferred::refuse_in_credential(&cred_refs, &cred_addr)?;
                self.deferred_values(rs, &cred_refs, &cred_addr).await?
            } else {
                BTreeMap::new()
            };
            derived_from.push(cred_addr.format());
            derived_from.extend(got.derived_from.iter().cloned());
            nested.push(NestedDecl {
                addr: cred_addr,
                under: inner.clone(),
                key: got.key.clone(),
                flight_key: got.flight_key.clone(),
                index: got.source_index,
                kept: got.kept.clone(),
                def: cred_def,
                deferred,
                memory_only: got.memory_only,
            });
            memory_only |= got.memory_only;
            inner = inner.with_key(got.key);
        }

        let config = source_config_key(source, &self.cfg.root)
            .with_context(|| format!("credential {addr} via {label}"))?;

        // A source that signs in itself keys its material under the
        // generation this run read, beside the parents (I-S7): a re-login
        // re-keys it and everything derived from it. Read before the store,
        // the choice and the command; signed out fails here. Every other
        // source's key is what it always was.
        let sign_in = self.source_sign_in(rs, source).await?;
        let generation = match generation {
            GenerationKey::Read => {
                self.signed_in_generation(rs, addr, source, sign_in.as_ref())
                    .await?
            }
            GenerationKey::NotRead => None,
        };

        let run = match self.source_component(source)? {
            Some((_, kind)) => SourceRun::Component {
                kind: Arc::clone(kind),
                config: source.config()?,
                sign_in: sign_in.map(Arc::new),
            },
            None => {
                // No component is a target; one that is neither is a
                // declaration the parser let through, never an empty address.
                let Some(target) = source.target() else {
                    anyhow::bail!(
                        "credential {addr}: source {} names neither a source kind nor a target",
                        source.label()
                    );
                };
                let target_addr = self.parse_credential_addr(target, addr)?;
                self.resolve_target_source(rs, &target_addr, &inner, &mut derived_from)
                    .await
                    .map_err(|e| acquire_failed(e, addr, source))?
            }
        };
        // `persist = False` up what a target source was derived from: the
        // credential it delegates to, or one its producer's closure uses.
        memory_only |= match &run {
            SourceRun::Delegated { memory_only, .. } => *memory_only,
            SourceRun::Producer { closure, .. } => closure.memory_only,
            SourceRun::Component { .. } => false,
        };
        // A producer's definition is part of what decides its material, as an
        // `exec` source's command is; the def is in hand from `resolve_producer`.
        let config = match &run {
            SourceRun::Producer { spec, linked, .. } => {
                producer_config_key(config, &spec.driver, &linked.target.hash)
            }
            SourceRun::Component { .. } | SourceRun::Delegated { .. } => config,
        };
        // A delegation's material is its delegate's: the delegate's key, which
        // folds its parents and any `env_digest` of its own, keys it apart
        // (D22). The chain's keys alone would hand job 2 what job 1's
        // environment derived.
        let key = match &run {
            SourceRun::Delegated { delegate, .. } => {
                let mut parents = Vec::with_capacity(inner.keys().len().saturating_add(1));
                parents.extend_from_slice(inner.keys());
                parents.push(format!("delegate:{delegate}"));
                crate::engine::credential_store::resolution_key(&addr.format(), &config, &parents)
            }
            // A producer's material is minted with the credentials its run
            // and its deps' runs hold: their keys, digest-folded for env
            // material, key it apart (D22), as a delegate's key does a
            // delegation's, and so does which of those runs holds which
            // ([`producer_credential_parent`]). What its hashed inputs hold,
            // and where each is read, follows as `producer-inputs:<digest>`:
            // the def hash leaves out what reaches only `hashin` (a source
            // file's content, a dep's outputs, which dep is read where). A
            // producer whose closure uses none and that has no hashed input
            // keys as the chain alone.
            SourceRun::Producer {
                closure, inputs, ..
            } if !closure.parents.is_empty() || inputs.is_some() => {
                let mut parents = Vec::with_capacity(
                    inner
                        .keys()
                        .len()
                        .saturating_add(closure.parents.len())
                        .saturating_add(1),
                );
                parents.extend_from_slice(inner.keys());
                parents.extend_from_slice(&closure.parents);
                parents.extend(inputs.iter().cloned());
                crate::engine::credential_store::resolution_key(&addr.format(), &config, &parents)
            }
            // The parents' keys, then the generation of a source that signs
            // in itself, then the values an `exec` source passes through:
            // a source with neither keys exactly as it always has.
            SourceRun::Component { .. } => chain_key(
                addr,
                &config,
                inner.keys(),
                generation,
                self.pass_env_parent(source),
            ),
            SourceRun::Producer { .. } => chain_key(addr, &config, inner.keys(), None, None),
        };
        Ok(Resolution {
            def: Arc::clone(def),
            index,
            key,
            nested,
            runners,
            run,
            derived_from: settled(derived_from),
            memory_only,
        })
    }

    /// Check, bound by `ttl` and store what a source yielded: what every
    /// source run does with its material, a flight's and a delegation's alike.
    /// The material keeps `res`, which a refresh starts from. `derived` says
    /// whether a delegation's material came from the host environment, or a
    /// producer's run held another identity than its key names;
    /// `derived_from` is what it was derived under, `res`'s unless a
    /// producer's run held more. `accepted` is what the source's
    /// presentation reads, asked before the credential's lock was taken
    /// ([`accepted_by_calls`]): a flight calls this under that lock, and
    /// waits on no presenter there. Synchronous, so what it stores is
    /// stored whole or not at all.
    #[expect(
        clippy::too_many_arguments,
        reason = "one yield of one resolution, as its flight ended"
    )]
    fn finish_acquired(
        &self,
        addr: &Addr,
        res: &Arc<Resolution>,
        source: &SourceDecl,
        mut material: Material,
        acquired_at: SystemTime,
        derived: Derived,
        derived_from: Arc<[String]>,
        accepted: AcceptedByCalls,
    ) -> anyhow::Result<Acquired> {
        let def = &*res.def;
        let index = res.index;
        let store = self.credential_store();
        let label = source.label();
        let label = label.as_str();
        let key = res.key.clone();
        // Before anything else can log it: a presenter will be handed it.
        redact_plugin_logs(&key, &material);
        // D22: material derived from host environment values the declaration
        // names is never persisted, and the key it is handed out under moves
        // with those values, so a credential acquired through it keys apart
        // on a machine whose next job brings another identity. Taken off
        // here: nothing past this point (store, presenters) sees it. What the
        // key folds in is the digest keyed with this home's secret: the key is
        // stored and printed, and a plain digest of a secret there would let
        // a reader confirm a guess at it.
        let env_digest = material.env_digest.take();
        let key = match &env_digest {
            Some(digest) => crate::engine::credential_store::resolution_key(
                &addr.format(),
                &key,
                &[self.keyed_env_digest(digest)],
            ),
            None => key,
        };
        // E2: a target's or a deferred kind's yield is known only now. Checked
        // before anything is stored or presented; a producer's staged files go
        // with the refusal.
        self.check_acquired_kind(addr, index, source, &material, &key, accepted)?;

        // A declared `ttl` fills in for material whose source reports no expiry —
        // and is also what makes such material cacheable at all.
        if material.expires_at.is_none()
            && let Some(ttl) = def.ttl
        {
            material.expires_at = Some(
                acquired_at
                    .checked_add(ttl)
                    .map(unix_secs)
                    .unwrap_or_default(),
            );
            material.expiry_note = Some(hplugin::credential::ExpiryNote::Ttl);
        }

        // The no-expiry rule covers *files* too, and it cannot be applied inside
        // `put`: a producer's outputs are written before anything knows whether
        // the material has an expiry. So they are staged under a per-process
        // directory — swept of dead pids by the next `heph` — and promoted into
        // their durable home only once the material has earned the right to
        // outlive this process. An unbounded producer credential still works for
        // the whole run; what it does not do is leave a `0600` secret behind
        // that only `heph auth logout` would ever collect.
        let staged = !material.files.is_empty()
            && material
                .files
                .values()
                .any(|p| p.starts_with(store.staged_files_dir(&key)));
        // A delegation to env-derived material, or a producer whose closure
        // used some, is env-derived itself (D22): its key already moves with
        // that material's, through `delegate:<key>` or
        // `producer-credential:<addr>:<key>:<digest>`, and it is not written
        // either.
        let env_derived = env_digest.is_some() || matches!(derived, Derived::Env);
        // Nor is what a producer minted holding another identity of one of
        // its credentials than the key names (one forgotten and acquired
        // again under another source or sign-in meanwhile): that key would
        // serve it to a later run holding the identity the key does name.
        // This run still holds it, as its own process's cell does. Nor, last,
        // is memory-only material (`persist = False` here or up what it was
        // derived from): a producer's files stay staged under this pid, which
        // the next `heph` sweeps once this one has exited.
        let memory_only = res.memory_only;
        let persist = !env_derived && !matches!(derived, Derived::Diverged) && !memory_only;
        if persist && material.expires_at.is_some() && staged {
            let durable = store
                .promote_staged(&key)
                .with_context(|| format!("keep credential {addr}'s files"))?;
            for path in material.files.values_mut() {
                if let Some(name) = path.file_name() {
                    *path = durable.join(name);
                }
            }
        }
        if persist {
            store
                .put(
                    &key,
                    &addr.format(),
                    label,
                    &derived_from,
                    &material,
                    acquired_at,
                )
                .with_context(|| format!("cache credential {addr}"))?;
        }

        Ok(Acquired {
            material,
            source: label.to_owned(),
            source_index: index,
            acquired_at,
            key,
            flight_key: res.key.clone(),
            from_disk: false,
            env_derived,
            kept: Some(Arc::clone(res)),
            derived_from,
            memory_only,
        })
    }

    /// Re-acquire from **one named source**, for the helper socket when the
    /// material it presented has lapsed.
    ///
    /// Deliberately not a chain walk. The host already chose, and a refresh
    /// must not choose differently, so this either acquires from that source or
    /// fails saying why it cannot — never silently from another. It runs in the
    /// main heph process, in the host's environment, never in the target's
    /// sandbox.
    ///
    /// Otherwise it is refresh mode ([`refresh_from`](Self::refresh_from)),
    /// from the resolution the cell's material from that source keeps: the
    /// same key and the same nested credentials, so it reads and writes the
    /// store entry the first acquire did, joining the command flight on that
    /// key rather than starting a second run. Only a source component's
    /// command without a runner refreshes; any other source is
    /// [`RefreshCannot`], before anything is resolved.
    ///
    /// When the cell keeps nothing from that source (a test's entry point,
    /// after [`forget_credentials`](Self::forget_credentials)), it resolves
    /// the source once on `rs` (phase B, with no probe: the host already
    /// chose), then refreshes from that.
    pub async fn refresh_credential_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source_index: usize,
        chain: &Chain,
    ) -> anyhow::Result<Material> {
        // The cell the socket read before asking: the material's address
        // under the chain it was acquired under.
        let cell = self.credential_cache.cell(&addr.format(), chain.keys());
        if let Some(a) = cell.usable_from(self.wall_clock.now(), source_index) {
            return Ok(a.material);
        }
        let res = match cell.kept_from(source_index) {
            Some(res) => res,
            None => {
                let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
                let def = Arc::new(
                    parse_declaration(&spec).with_context(|| format!("credential {addr}"))?,
                );
                let source = def.sources.get(source_index).ok_or_else(|| {
                    anyhow::anyhow!(
                        "credential {addr} no longer has a source at position {source_index} — \
                         the declaration changed while a target was running"
                    )
                })?;
                refreshable(addr, source)?;
                self.resolve_for_refresh(rs, addr, &def, source_index, chain)
                    .await?
            }
        };
        let scrub = RefreshScrub::Consumer(rs, chain);
        let fresh = self
            .refresh_from(
                addr,
                &cell,
                &res,
                rs.ctoken(),
                scrub,
                PermitClass::TopLevel,
                self.refresh_bound(),
                StoreHit::Usable,
            )
            .await?;
        scrub.scrub(&fresh);
        Ok(fresh.material)
    }

    /// Resolve `def`'s source `source_index` once on `rs` (phase B with no
    /// probe: the host already chose), for a refresh of material that kept
    /// no resolution.
    async fn resolve_for_refresh(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        source_index: usize,
        chain: &Chain,
    ) -> anyhow::Result<Arc<Resolution>> {
        let label = def
            .sources
            .get(source_index)
            .map(SourceDecl::label)
            .unwrap_or_default();
        // On the credential's own state, as a walk is: what it resolves are
        // edges from `addr`.
        let crs = rs.with_parent(addr.clone());
        let runners = Arc::new(WalkRunners::default());
        Ok(Arc::new(
            self.resolve_source(&crs, addr, def, source_index, chain, runners)
                .await
                .with_context(|| format!("refresh credential {addr} via {label}"))?,
        ))
    }

    /// A live hold on `addr`'s material `held`, as a helper would have it
    /// (no run): what tests drive the refresh path through. Resolves the
    /// declaration now; `held` names the chosen source and the key. Material
    /// that kept no resolution (built outside a fetch) gets one resolved
    /// once here, as [`refresh_credential_source`] does, when its source
    /// refreshes at all.
    ///
    /// [`refresh_credential_source`]: Self::refresh_credential_source
    #[cfg(any(test, feature = "test-support"))]
    pub async fn live_credential(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        mut held: Acquired,
    ) -> anyhow::Result<Arc<crate::engine::live_credential::LiveCredential>> {
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        // A run's hold follows the declaration's check, which asks this.
        if let Some(source) = def.sources.get(held.source_index) {
            self.sign_in_decl(rs, source).await?;
        }
        if held.kept.is_none()
            && def
                .sources
                .get(held.source_index)
                .is_some_and(|s| refreshable(addr, s).is_ok())
        {
            let def = Arc::new(def.clone());
            let res = self
                .resolve_for_refresh(rs, addr, &def, held.source_index, &Chain::root())
                .await?;
            held.flight_key.clone_from(&res.key);
            held.kept = Some(res);
        }
        Ok(crate::engine::live_credential::LiveCredential::new(
            self,
            addr,
            &def,
            held,
            &Chain::root(),
            crate::engine::credential_refresh::Clock::new(self.wall_clock.clone()),
            crate::engine::live_credential::LiveRun::detached(),
        ))
    }

    /// Re-run the source a holder's material came from, for a holder outside
    /// any request whose material lapsed: a target's live hold (its timer,
    /// its helper socket) or a cache client mid-operation (D11, D29, D33).
    ///
    /// Refresh mode from the kept resolution `res` (the one the first fetch
    /// produced the material with) into `cell`, the one the holder's chain
    /// names (a nested credential's own, for a credential command's hold): no
    /// request state, no spec, no tool, no result lock, no edge (D-W18). It
    /// joins the command flight on `res`'s key, which every holder of the
    /// credential and a first fetch share, or creates it. A source that
    /// cannot re-run in place ([`RefreshCannot`]: a target source, one under
    /// a runner, tools with no kept sandbox here, a nested credential with
    /// nothing held) is [`Rerun::Cannot`].
    ///
    /// `waiter` bounds the wait: a target's by D33's `W`, the cache client's
    /// whole wait by `W` ([`WaitBound::Deadline`]). Past it, the refresh
    /// **detaches** from the flight it waits on and answers [`Rerun::Busy`].
    /// The flight runs on to its source's bound and publishes, so a later
    /// refresh finds the material (D-W12). A timeout around the wait would
    /// instead drop its attachment as a cancel, and kill a flight this was
    /// the only waiter of. Dropping this future leaves as a cancel.
    pub(crate) async fn rerun_without_engine(
        self: &Arc<Self>,
        addr: &Addr,
        cell: &Arc<CredentialCell>,
        res: &Arc<Resolution>,
        waiter: RefreshWaiter,
        want: StoreHit,
    ) -> anyhow::Result<Rerun> {
        // No request: nothing cancels this wait but its bound, or its drop.
        let token = hcore::hasync::StdCancellationToken::new();
        let (class, bound) = match waiter {
            RefreshWaiter::Target { nested: true } => (PermitClass::Exempt, self.refresh_bound()),
            RefreshWaiter::Target { nested: false } => {
                (PermitClass::TopLevel, self.refresh_bound())
            }
            RefreshWaiter::CacheClient => (
                PermitClass::TopLevel,
                WaitBound::Deadline(tokio::time::Instant::now() + self.lapse_lock_wait()),
            ),
        };
        rerun_of(
            self.refresh_from(
                addr,
                cell,
                res,
                &token,
                RefreshScrub::LogsOnly,
                class,
                bound,
                want,
            )
            .await,
        )
    }

    /// D33's bound on a refresh: `W`, over the time its flight waits on
    /// another process.
    fn refresh_bound(&self) -> WaitBound {
        WaitBound::OtherProcess(self.lapse_lock_wait())
    }

    /// Run one sign-in command, in the environment its source runs in.
    ///
    /// Through `hexecrunner`, not `std::process::Command`, and for the same reason
    /// the *probe* goes through it: if a source names a runner because its tool
    /// lives in a devenv shell, then the login for that tool lives there too. A
    /// probe that correctly asks the runner, followed by a login that runs on the
    /// bare host, is two halves of one feature disagreeing about where the tool
    /// is — and the user is left being told to run a command that cannot work.
    ///
    /// Stdio is **inherited**, deliberately. A browser flow needs the terminal
    /// when there is one, and an agent needs to *see* the URL and code on its own
    /// output when there is not; capturing would strand the second case with no
    /// path forward.
    pub async fn run_login(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        argv: &[String],
    ) -> anyhow::Result<std::process::ExitStatus> {
        self.run_login_with(rs, addr, source, argv, false).await
    }

    /// [`run_login`](Self::run_login), with the command's stdout sent to
    /// heph's stderr when `stdout_to_stderr`: heph's own stdout then carries
    /// a document (`heph auth login --json`), and the URL and code still
    /// reach whoever reads stderr.
    pub async fn run_login_with(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        argv: &[String],
        stdout_to_stderr: bool,
    ) -> anyhow::Result<std::process::ExitStatus> {
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty login command"))?;
        let runner_addr = source
            .runner()
            .map(|r| self.parse_credential_addr(r, addr))
            .transpose()?;
        // A source with tools signs in with its tools, so the tools are built
        // and staged first (D13), into the sandbox its fetches run in, and
        // argv[0] is looked up among them as run[0] is.
        let sandbox = if has_tools(source) {
            Some(
                self.kept_fetch_sandbox(&rs.with_parent(addr.clone()), addr, source)
                    .await
                    .with_context(|| format!("prepare the tools of {addr}'s sign-in"))?,
            )
        } else {
            None
        };
        let program_path = command_program(sandbox.as_deref(), runner_addr.is_some(), program)
            .with_context(|| format!("credential {addr} via {}", source.label()))?;
        // A login is interactive and belongs to the user, not to a build, so it
        // gets the user's own environment rather than the acquire allowlist: a
        // browser flow reads `BROWSER`, `DISPLAY`, proxy settings and whatever
        // else the vendor CLI needs to open a page. The source's own `env` goes
        // on top: a login that read a different `TOOL_CONFIG` from the one
        // its command reads would sign in to a session the command never sees.
        // With tools, the tools' `transitive` env goes between the two, as for
        // the command, and the tools go first on the user's PATH.
        let own_env = source_env(source, &self.cfg.root)?;
        let mut env = layer_env(std::env::vars_os().collect(), sandbox.as_deref(), &own_env);
        if let Some(sb) = &sandbox {
            set_tools_path(&mut env, sb)?;
        }
        let stdout = if stdout_to_stderr {
            use std::os::fd::AsFd as _;
            hproc::proc_exec::StdioSpec::Fd(
                std::io::stderr()
                    .as_fd()
                    .try_clone_to_owned()
                    .context("duplicating stderr for a sign-in command")?,
            )
        } else {
            hproc::proc_exec::StdioSpec::Inherit
        };
        let spec = hproc::proc_exec::Spec {
            program: program_path,
            args: args.iter().map(std::ffi::OsString::from).collect(),
            env,
            cwd: self.cfg.root.clone(),
            stdin: hproc::proc_exec::StdioSpec::Inherit,
            stdout,
            stderr: hproc::proc_exec::StdioSpec::Inherit,
            setsid: false,
            ctty: false,
        };
        // Never stopped by heph: the user's Ctrl-C is for the command.
        self.spawn_login(
            rs,
            program,
            spec,
            runner_addr.as_ref(),
            Arc::new(hcore::hasync::StdCancellationToken::new()),
        )
        .await
    }

    /// Probe every source in order, recording why each was skipped.
    ///
    /// The whole walk is computed rather than stopping at the winner, because
    /// `heph auth explain` and the "no source applies" error print the same
    /// structure — so the diagnostic and the failure can never drift apart.
    ///
    /// Fails only on a probe that does not answer within [`PROBE_BOUND`]
    /// ([`ProbeTimedOut`]): no source after it is probed, since choosing one
    /// would switch identity because a tool was slow. And on a source's runner
    /// that closes a dependency cycle ([`CycleError`]), which no source below
    /// it repairs.
    ///
    /// [`CycleError`]: hplugin::error::CycleError
    pub async fn walk_chain(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
    ) -> anyhow::Result<Vec<WalkStep>> {
        let crs = rs.with_parent(addr.clone());
        self.walk_chain_on(&crs, addr, def, &WalkRunners::default())
            .await
    }

    /// [`walk_chain`](Self::walk_chain) on the credential's own state `rs`,
    /// resolving each probed source's runner into `runners`.
    async fn walk_chain_on(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
        runners: &WalkRunners,
    ) -> anyhow::Result<Vec<WalkStep>> {
        let mut out = Vec::with_capacity(def.sources.len());
        let mut chosen = false;
        for (index, source) in def.sources.iter().enumerate() {
            // The default hint offers a sign-in only when the skip's typed
            // `sign_in_repairs` says one repairs it.
            let hint = |sign_in_repairs: bool| {
                source
                    .hint
                    .clone()
                    .unwrap_or_else(|| source.default_hint(sign_in_repairs))
            };
            if chosen {
                out.push(WalkStep {
                    index,
                    label: source.label(),
                    skipped: Some("not reached: an earlier source applied".to_string()),
                    hint: hint(false),
                    sign_in_repairs: false,
                });
                continue;
            }
            let skip = match self
                .probe_source(rs, addr, source, runners)
                .await
                .map_err(|e| stop_reads_as_one(rs, e))
            {
                Ok(skip) => skip,
                // A probe that did not answer said nothing about whether its
                // source applies: the walk fails rather than fall through.
                // A runner that closes a cycle is a broken graph, which the
                // next source down would only hide. A stop (the request's,
                // typed by `stop_reads_as_one` whatever the probe or the
                // runner's build returned) is the request's end, not this
                // source's answer: falling through would run the next
                // source for a request that is gone, and publish its
                // identity to the cell for every later one.
                Err(e)
                    if e.is::<ProbeTimedOut>()
                        || is_cycle(&e)
                        || hplugin::error::is_cancelled(&e) =>
                {
                    return Err(e);
                }
                // A probe that *errors* is a skip with the error as the reason:
                // it answers "not applicable here" just as well as a clean miss,
                // and turning it into a build failure would make an unrelated
                // broken tool on PATH fatal to a chain that has a working
                // alternative below it.
                Err(e) => Some(Skip::because(format!("{e:#}"))),
            };
            chosen |= skip.is_none();
            let sign_in_repairs = skip.as_ref().is_some_and(|s| s.sign_in_repairs);
            out.push(WalkStep {
                index,
                label: source.label(),
                skipped: skip.map(|s| s.reason),
                hint: hint(sign_in_repairs),
                sign_in_repairs,
            });
        }
        Ok(out)
    }

    /// The sources of `def` a walk of its chain could choose here, in order,
    /// without probing any: not one whose `when` is unmet, nor one below a
    /// target source whose `when` holds, which always applies.
    pub(crate) fn candidate_sources<'d>(
        &self,
        def: &'d CredentialDef,
    ) -> impl Iterator<Item = &'d SourceDecl> {
        let detectors = self.presenters.reservations().ci_detectors();
        let mut settled = false;
        def.sources
            .iter()
            .filter(move |source| {
                let when = source.when.as_ref();
                when.is_none_or(|when| when.unmet(&host_env, detectors).is_none())
            })
            .take_while(move |source| {
                !std::mem::replace(&mut settled, source.component().is_none())
            })
    }

    /// `Ok(None)` = applicable. `Ok(Some(skip))` = skipped, with the reason.
    ///
    /// A source whose `when` holds has its own `runner` resolved into
    /// `runners` first, on `rs` and outside the probe's bound: a runner's
    /// build is a build, which waits for its pools like any other, not a
    /// probe that hangs. A cancel of `rs` ends the wait for the probe and
    /// drops it.
    async fn probe_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        runners: &WalkRunners,
    ) -> anyhow::Result<Option<Skip>> {
        if let Some(when) = &source.when
            && let Some(reason) =
                when.unmet(&host_env, self.presenters.reservations().ci_detectors())
        {
            return Ok(Some(Skip::because(reason)));
        }
        if let Some(runner) = source.runner() {
            let runner_addr = self.parse_credential_addr(runner, addr)?;
            runners
                .prepare(self, rs, &runner_addr)
                .await
                .with_context(|| format!("resolve runner {runner_addr}"))?;
        }
        // A target has no cheap probe — you cannot ask "is this applicable
        // here?" of a target without running it — so it is selected by `when`
        // alone, which is exactly right for the case it serves: "am I in CI"
        // is a `when`, "is the cloud CLI installed" is a probe.
        let Some((component, kind)) = self.source_component(source)? else {
            return Ok(None);
        };
        let config = source.config()?;
        // A source that signs in itself and finds no generation is signed
        // out, whatever its state holds (I-S8): `heph auth login` repairs it.
        let sign_in = self.source_sign_in(rs, source).await?;
        if let Some(skip) = self.signed_out_skip(rs, sign_in.as_ref()).await? {
            return Ok(Some(skip));
        }
        let ctx = EngineSourceCtx {
            engine: self,
            rs,
            addr,
            source,
            runners,
            sign_in: sign_in.as_ref(),
        };
        let probe = guarded_source(component, || kind.probe(&ctx, &config));
        let probe = bounded_probe(addr, source, component, probe, PROBE_BOUND);
        Ok(match unless_cancelled(rs.ctoken(), probe).await? {
            ProbeOutcome::Applies => None,
            ProbeOutcome::Skip {
                reason,
                sign_in_repairs,
            } => Some(Skip {
                reason,
                sign_in_repairs,
            }),
        })
    }

    /// The registered source component a declared source names, or `None`
    /// for a target, which core resolves.
    fn source_component<'s>(
        &'s self,
        source: &'s SourceDecl,
    ) -> anyhow::Result<Option<(&'s str, &'s Arc<dyn CredentialSource>)>> {
        let Some(component) = source.component() else {
            return Ok(None);
        };
        let kind = self
            .credential_sources
            .get(component)
            .ok_or_else(|| self.no_source(component))?;
        Ok(Some((component, kind)))
    }

    /// The parse-time half of the kind check (I14): every source whose yield
    /// is known from its declaration, against every presenter call of the
    /// presentation it uses. A target source, and any source whose kind
    /// defers its yield, is checked at acquire instead (E2).
    ///
    /// Then each presenter call of every presentation is checked by its
    /// presenter (G2), and every source makes the same claims of each
    /// presenter that asks for it ([`check_uniform`]).
    pub async fn check_declared_kinds(
        &self,
        addr: &Addr,
        def: &CredentialDef,
    ) -> anyhow::Result<()> {
        self.check_presenter_plugins(addr, def)?;
        for (index, entry) in def.sources.iter().enumerate() {
            if let Some(when) = &entry.when {
                hbuiltins::plugincredential::source::check_when(
                    when,
                    self.presenters.reservations().ci_detectors(),
                )
                .with_context(|| format!("credential {addr}: source {}", index + 1))?;
            }
            let Some((component, kind)) = self.source_component(entry)? else {
                continue;
            };
            let config = entry.config()?;
            let yields =
                guarded_source(component, || kind.yields(&config, self.presenters.kinds()))
                    .await
                    .with_context(|| format!("credential {addr}: source `{component}`"))?;
            // A sign-in its declaration gets wrong fails here, before any
            // run, not at the first acquire or login.
            self.ask_sign_in(entry)
                .await
                .with_context(|| format!("credential {addr}: source `{component}`"))?;
            self.check_source_kind(addr, def, index, entry, &yields)
                .await?;
        }

        let credential = addr.format();
        let claims_of = async |p: Option<&Presentation>| match p {
            Some(p) => PresentationClaims::of(&self.presenters, &credential, p)
                .await
                .map(Some),
            None => Ok(None),
        };
        let own = claims_of(def.present.as_ref()).await?;
        let all = || def.sources.iter();
        let mut overrides = Vec::with_capacity(def.sources.len());
        for source in all() {
            overrides.push(claims_of(source.present.as_ref()).await?);
        }
        let mut sources = Vec::with_capacity(overrides.len());
        for (source, over) in all().zip(&overrides) {
            // A source with neither is refused by `presentation_for` below.
            let Some(claims) = over.as_ref().or(own.as_ref()) else {
                def.presentation_for(source)?;
                continue;
            };
            sources.push((source.label(), claims));
        }
        check_uniform(&self.presenters, &sources).with_context(|| format!("credential {addr}"))
    }

    /// D7: every presenter a presentation of `def` calls (the credential's
    /// own and each source's) belongs to a configured plugin. A presenter's
    /// plugin is its component's prefix; one that is not configured is a
    /// [`PresenterPluginMissing`] naming the entry to add. A configured plugin
    /// that lacks the component is the kind check's [`UnknownPresenter`].
    pub fn check_presenter_plugins(&self, addr: &Addr, def: &CredentialDef) -> anyhow::Result<()> {
        let presentations = def
            .present
            .iter()
            .chain(def.sources.iter().filter_map(|s| s.present.as_ref()));
        for present in presentations {
            for call in present.calls()? {
                if self.presenter(call.component).is_ok() {
                    continue;
                }
                let plugin = crate::engine::engine::plugin_of(call.component);
                if !self.plugins.contains_key(plugin) {
                    return Err(PresenterPluginMissing {
                        credential: addr.format(),
                        component: call.component.to_string(),
                        plugin: plugin.to_string(),
                    }
                    .into());
                }
            }
        }
        Ok(())
    }

    /// What the kind check (I14) sees of one source, for `heph auth explain`:
    /// what it yields ([`Yield::Deferred`] for a target, and for a kind that
    /// knows only at acquire), and each presenter call of the presentation it
    /// uses with the kinds that presenter accepts, in call order.
    ///
    /// A presenter of an unconfigured plugin is D7's
    /// [`PresenterPluginMissing`], as on every other path, never the
    /// registry's bare [`UnknownPresenter`]: the user is told which
    /// `.hephconfig` entry to add.
    ///
    /// A cancel of `rs` ends the wait on the source and on its presenters.
    ///
    /// [`UnknownPresenter`]: crate::engine::credential_presenter::UnknownPresenter
    pub async fn source_kinds(
        &self,
        rs: &RequestState,
        addr: &Addr,
        def: &CredentialDef,
        source: &SourceDecl,
    ) -> anyhow::Result<SourceKinds> {
        self.check_presenter_plugins(addr, def)?;
        let kinds = self.presenters.kinds();
        let yields = match self.source_component(source)? {
            Some((component, kind)) => {
                let config = source.config()?;
                let asked = guarded_source(component, || kind.yields(&config, kinds));
                unless_cancelled(rs.ctoken(), asked).await?
            }
            None => Yield::Deferred,
        };
        let kind = yields.kind(kinds).map(str::to_string);
        let mut presenters = Vec::new();
        let accepted = accepted_by_calls(&self.presenters, def, source);
        for (component, needs) in unless_cancelled(rs.ctoken(), accepted).await? {
            let needs = needs?;
            let required = needs.iter().any(|f| f.required);
            presenters.push(PresenterKinds {
                component,
                accepts: required.then(|| accepted_kinds(&needs, kinds)),
            });
        }
        Ok(SourceKinds {
            yields,
            kind,
            presenters,
        })
    }

    /// The one kind check parse and acquire share (I14, E2): `yields` against
    /// the fields each presenter call of `source`'s presentation reads.
    /// Fails with a typed [`KindMismatch`] naming the source; holds no
    /// material.
    async fn check_source_kind(
        &self,
        addr: &Addr,
        def: &CredentialDef,
        index: usize,
        source: &SourceDecl,
        yields: &Yield,
    ) -> anyhow::Result<()> {
        if matches!(yields, Yield::Deferred) {
            return Ok(());
        }
        let accepted = accepted_by_calls(&self.presenters, def, source).await;
        self.check_accepted(addr, index, source, yields, accepted)
    }

    /// [`check_source_kind`](Self::check_source_kind) once each presenter
    /// call was asked what it reads: `yields` against `accepted`, in call
    /// order.
    fn check_accepted(
        &self,
        addr: &Addr,
        index: usize,
        source: &SourceDecl,
        yields: &Yield,
        accepted: AcceptedByCalls,
    ) -> anyhow::Result<()> {
        for (component, needs) in accepted? {
            let needs = needs?;
            if let Err(missing) = check_kind(yields, &needs) {
                let kinds = self.presenters.kinds();
                return Err(KindMismatch {
                    credential: addr.format(),
                    index: index + 1,
                    label: source.label(),
                    yields: yields.clone(),
                    yields_kind: yields.kind(kinds).map(str::to_string),
                    presenter: component,
                    missing,
                    accepted: accepted_kinds(&needs, kinds),
                }
                .into());
            }
        }
        Ok(())
    }

    /// The acquire-time half (E2): what was acquired, before it is stored
    /// or presented. A refusal takes a producer's staged files under `key`
    /// with it, whether the chain or a helper's refresh acquired them.
    fn check_acquired_kind(
        &self,
        addr: &Addr,
        index: usize,
        source: &SourceDecl,
        material: &Material,
        key: &str,
        accepted: AcceptedByCalls,
    ) -> anyhow::Result<()> {
        let refused = self.check_accepted(addr, index, source, &Yield::of(material), accepted);
        if refused.is_err() {
            let staged = self.credential_store().staged_files_dir(key);
            if staged.exists()
                && let Err(rm) = std::fs::remove_dir_all(&staged)
            {
                tracing::warn!(dir = %staged.display(), error = %rm, "remove refused credential files");
            }
        }
        refused
    }

    /// Whether every tool of a source resolves, building none of them (I8).
    ///
    /// Each tool's def is resolved on the edge credential → tool, so `heph
    /// auth status` and a walk stay as cheap as a def lookup. A tool that does
    /// not resolve skips the source, naming the tool. A cycle through the
    /// credential does not: it is a configuration error, not "not applicable
    /// here", so the source applies and its first fetch fails hard, naming the
    /// cycle (I13). run[0] is not checked: it is looked up in the staged tools,
    /// and a miss there is the fetch's failure.
    ///
    /// Part of phase B: `crs` is the credential's own state, as the walk's.
    /// A stop of the request is an error, never a skip, so the walk ends
    /// rather than fall through to the next source.
    async fn probe_tools(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        tools: &[String],
    ) -> anyhow::Result<Option<String>> {
        for tool in tools {
            let ta = parse_tool(tool, addr)?;
            if let Err(e) = Arc::clone(self).get_def(crs.clone(), &ta.r#ref).await {
                if hcore::hmemoizer::downcast_chain_ref::<hplugin::error::CycleError>(&e).is_some()
                {
                    return Ok(None);
                }
                let e = stop_reads_as_one(crs, e);
                if hplugin::error::is_cancelled(&e) {
                    return Err(e);
                }
                return Ok(Some(format!("tool {tool} does not resolve: {e:#}")));
            }
        }
        Ok(None)
    }

    /// Whether `program` resolves where this source would run it.
    ///
    /// Under a runner the question is about the *runner's* environment, not this
    /// host's: probing the host for a program that lives in a devenv shell answers
    /// the wrong question, and answering it wrongly is how a chain silently picks
    /// the next source down.
    ///
    /// The runner is resolved into the walk's `runners` (on `rs`, the
    /// credential's own state) when the source did not name it already, so a
    /// command the source runs later may run under it.
    async fn probe_program(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        program: &str,
        runner: Option<&str>,
        runners: &WalkRunners,
    ) -> anyhow::Result<Option<String>> {
        let Some(runner) = runner else {
            return Ok(probe_local(&self.cfg.root, program));
        };
        let runner_addr = self.parse_credential_addr(runner, addr)?;
        let prepared = runners
            .prepare(self, rs, &runner_addr)
            .await
            .with_context(|| format!("resolve runner {runner_addr}"))?;
        probe_under(
            &prepared,
            &self.cfg.root,
            program,
            &runner_addr,
            rs.ctoken(),
        )
        .await
    }
}

/// Whether `program` resolves on this host, from the workspace `root`.
fn probe_local(root: &Path, program: &str) -> Option<String> {
    // A name with a `/` is a path, as `execvp` reads it: never looked
    // up on PATH, so say what is wrong with the path itself. A
    // relative one is from the workspace root, where it is spawned.
    if program.contains('/') {
        return program_path_unusable(&root.join(program));
    }
    which::which(program)
        .is_err()
        .then(|| format!("`{program}` not found on PATH"))
}

/// Whether `program` resolves under a prepared runner.
async fn probe_under(
    prepared: &hexecrunner::PreparedRunner,
    root: &Path,
    program: &str,
    runner_addr: &Addr,
    token: &hcore::hasync::StdCancellationToken,
) -> anyhow::Result<Option<String>> {
    {
        // `command -v` through a POSIX shell is the portable "does this resolve
        // here" question, and it is the only one that can be asked *inside*
        // another environment without running the tool itself.
        let spec = hproc::proc_exec::Spec {
            program: PathBuf::from("sh"),
            args: vec![
                std::ffi::OsString::from("-c"),
                std::ffi::OsString::from("command -v -- \"$1\" >/dev/null"),
                std::ffi::OsString::from("sh"),
                std::ffi::OsString::from(program),
            ],
            env: vec![],
            cwd: root.to_path_buf(),
            stdin: hproc::proc_exec::StdioSpec::Null,
            stdout: hproc::proc_exec::StdioSpec::Piped,
            stderr: hproc::proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let out = hexecrunner::output(hexecrunner::RunnerRef::prepared(prepared), spec, token)
            .await
            .with_context(|| format!("probe `{program}` under runner {runner_addr}"))?;
        Ok((!out.status.success()).then(|| format!("`{program}` not found in {runner_addr}")))
    }
}

impl Engine {
    /// `res`'s own credentials, taken again through their own A (normally a
    /// hit), in order; one that now comes from another source than B saw is
    /// [`NestedSourceChanged`].
    async fn take_nested(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        res: &Resolution,
    ) -> anyhow::Result<Vec<Acquired>> {
        let source = res.source(addr)?;
        let mut nested = Vec::with_capacity(res.nested.len());
        for n in &res.nested {
            let got = self
                .acquire_credential(crs, &n.addr, &n.under)
                .await
                .with_context(|| format!("{addr} source {} needs {}", source.label(), n.addr))?;
            if got.key != n.key {
                return Err(NestedSourceChanged {
                    credential: n.addr.clone(),
                    consumer: addr.clone(),
                    expected: n.key.clone(),
                    got: got.key,
                }
                .into());
            }
            nested.push(got);
        }
        Ok(nested)
    }

    /// Phase C: run what B resolved, or take what the store holds.
    ///
    /// The source's own credentials are taken again first, through their own
    /// A (normally a hit): fresh, so the flight's re-check of them sees
    /// what is current. Then the store, then the flight on the resolution
    /// key: joined, or created.
    async fn run_resolution(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        cell: &Arc<CredentialCell>,
        addr: &Addr,
        res: &Arc<Resolution>,
        origin: Origin,
    ) -> anyhow::Result<Acquired> {
        let source = res.source(addr)?;
        let nested = self.take_nested(crs, addr, res).await?;

        let store = self.credential_store();
        // D-W20: material for this key that lapsed (in the cell, or an entry
        // the read below finds unusable) makes this fetch a refresh, which
        // counts against the process's cap if it creates the flight. Peeked
        // before the sweep, which would remove a lapsed entry unseen; the
        // entry's stat only when the cell has nothing, off the runtime's
        // workers.
        // A memory-only credential's entry is not its material (below), so it
        // does not make this fetch a refresh either.
        let lapsed = cell.current_under(&res.key)
            || (!res.memory_only && {
                let (store, key) = (self.credential_store(), res.key.clone());
                hcore::blocking::run(move || store.entry_stamp(&key).is_some()).await
            });
        self.sweep_credential_store_once();
        // The entry's own acquisition time rides back with it. Substituting `now`
        // would shrink the skew margin — which is `min(60s, lifetime/2)` — for
        // exactly the entries that have been sitting longest, so a one-hour token
        // read with seventy seconds left would be handed out with a 35-second
        // margin instead of the sixty it was written to have.
        // Memory-only material is not served from the disk tier either: an
        // entry written before `persist = False` was declared (the option is
        // not in the key) must not outlive that declaration.
        if !res.memory_only
            && let Some(hit) = StoreHit::Usable.get(&store, &res.key, self.wall_clock.now())
        {
            return Ok(from_store(hit, res));
        }

        match &res.run {
            SourceRun::Delegated {
                target,
                chain,
                delegate,
                ..
            } => {
                // The delegated credential's own flight is the single flight;
                // this one only stores under its own key.
                let accepted = unless_cancelled(
                    crs.ctoken(),
                    accepted_by_calls(&self.presenters, &res.def, source),
                )
                .await;
                let acquired_at = self.wall_clock.now();
                let got = self
                    .acquire_credential(crs, target, chain)
                    .await
                    .map_err(|e| acquire_failed(e, addr, source))?;
                // The key folds the delegate's key as the walk found it.
                if got.key != *delegate {
                    return Err(NestedSourceChanged {
                        credential: target.clone(),
                        consumer: addr.clone(),
                        expected: delegate.clone(),
                        got: got.key,
                    }
                    .into());
                }
                let derived = if got.env_derived {
                    Derived::Env
                } else {
                    Derived::Own
                };
                self.finish_acquired(
                    addr,
                    res,
                    source,
                    got.material,
                    acquired_at,
                    derived,
                    Arc::clone(&res.derived_from),
                    accepted,
                )
            }
            SourceRun::Component { .. } => {
                // B left the sandbox to a miss here when the store had the
                // material; it lapsed since. Prepared on `crs`'s edges
                // before the flight exists, so the flight builds nothing
                // (a hit when B prepared it).
                if has_tools(source) {
                    self.source_sandbox(crs, addr, source).await?;
                }
                // Phase C of a fetch: no clock on another process's sign-in,
                // which is what a first fetch waits for (T31).
                let class = if lapsed {
                    PermitClass::TopLevel
                } else {
                    PermitClass::Exempt
                };
                self.command_flight(
                    cell,
                    addr,
                    res,
                    nested,
                    origin,
                    class,
                    crs.ctoken(),
                    WaitBound::None,
                    StoreHit::Usable,
                )
                .await
            }
            SourceRun::Producer { target, .. } => {
                // P's `hashin` (its inputs built, its uncached deps run),
                // only now the store has nothing: a hit never reaches here,
                // so it runs none of them. On `crs`'s edges before the
                // flight exists, as a command's sandbox is, so the flight
                // resolves nothing but P's own execute (I-W1).
                let meta = Arc::clone(self)
                    .meta(crs.clone(), target)
                    .await
                    .with_context(|| format!("credential {addr} via {}", source.label()))?;
                // P is about to run (H3). For the same reason, before the
                // flight.
                if crs.unrealized(&meta.realize) {
                    self.realize(crs, &meta.realize)
                        .await
                        .with_context(|| format!("credential {addr} via {}", source.label()))?;
                }
                self.join_producer_flight(crs, cell, addr, res, meta.hashin)
                    .await
            }
        }
    }

    /// Join the command flight on `res`'s key, or create it with `nested`
    /// (what C took of the source's own credentials), and wait on it until
    /// `token` is cancelled or `bound` passes (then it detaches).
    ///
    /// A [`PermitClass::TopLevel`] waiter joins a flight in the air with no
    /// permit; only when it would create one does it take a permit first
    /// (holding nothing else), and move it into the flight. A flight created
    /// on its key while it waits for the permit is joined and the wait
    /// dropped ([`join_or_permit`]); one that appeared after it got the
    /// permit is joined, and the permit given back (D-W10).
    #[expect(
        clippy::too_many_arguments,
        reason = "a flight's identity (cell, addr, res), what it is seeded \
                  with (nested, origin, class, want) and how this waiter \
                  waits (token, bound)"
    )]
    async fn command_flight(
        self: &Arc<Self>,
        cell: &Arc<CredentialCell>,
        addr: &Addr,
        res: &Arc<Resolution>,
        nested: Vec<Acquired>,
        origin: Origin,
        class: PermitClass,
        token: &hcore::hasync::StdCancellationToken,
        bound: WaitBound,
        want: StoreHit,
    ) -> anyhow::Result<Acquired> {
        // D33: at most the source's own `timeout` too, so a short source
        // gives up on another process's sign-in sooner.
        let bound = match bound {
            WaitBound::OtherProcess(w) => {
                WaitBound::OtherProcess(w.min(source_timeout(res.source(addr)?)))
            }
            b => b,
        };
        let permit = match class {
            PermitClass::Exempt => None,
            PermitClass::TopLevel => {
                match join_or_permit(cell, &res.key, self.refresh_permits(), token, bound, addr)
                    .await?
                {
                    JoinOrPermit::Joined(id, done) => {
                        let attached = Attached::new(Arc::clone(cell), res.key.clone(), id, false);
                        return await_flight(token, attached, done, bound, addr).await;
                    }
                    JoinOrPermit::Permit(p) => Some(p),
                }
            }
        };
        let fe = FlightEngine::of(self);
        // `permit` moves into the flight this creates; when a flight is
        // joined instead, the closure drops it unrun: given back.
        let (id, owner, done) =
            cell.flights
                .join_or_create(&res.key, FlightKind::Command, |seed| {
                    let id = seed.id;
                    let flight = CommandFlight {
                        fe,
                        cell: Arc::clone(cell),
                        addr: addr.clone(),
                        res: Arc::clone(res),
                        nested,
                        answers: Arc::default(),
                        origin,
                        permit: parking_lot::Mutex::new(permit),
                        want,
                        seed,
                    };
                    let handle = tokio::spawn(flight.run());
                    flight_future(handle, Arc::clone(cell), res.key.clone(), id)
                });
        let attached = Attached::new(Arc::clone(cell), res.key.clone(), id, owner);
        await_flight(token, attached, done, bound, addr).await
    }

    /// Refresh mode: run `res` again, for material it produced that lapsed,
    /// and publish to `cell`.
    ///
    /// It walks nothing and resolves nothing (no phase B, no engine edge):
    /// the source's own credentials come from their kept resolutions
    /// ([`refresh_nested`](Self::refresh_nested)), then the store, then the
    /// command flight on `res`'s key, joined or created. Only a source
    /// component's command without a runner runs this way; anything else is
    /// [`RefreshCannot`]. It holds nothing while it waits but its attachment
    /// to a flight, which `token` ends as a cancel and `bound` ends as a
    /// detach ([`CredentialLockBusy`]), and, of class
    /// [`PermitClass::TopLevel`] only, the wait for a permit right before it
    /// creates a flight, when it holds nothing at all. Every wait in it,
    /// nested refreshes included, is under the same `bound` and `class`: a
    /// nested credential's refresh finishes before this one takes its own
    /// permit (A1).
    #[async_recursion::async_recursion]
    #[expect(
        clippy::too_many_arguments,
        reason = "what is refreshed (addr, cell, res), how this waiter \
                  waits (token, scrub, class, bound) and what answers it (want)"
    )]
    pub(crate) async fn refresh_from<'a>(
        self: &'a Arc<Self>,
        addr: &'a Addr,
        cell: &'a Arc<CredentialCell>,
        res: &'a Arc<Resolution>,
        token: &'a hcore::hasync::StdCancellationToken,
        scrub: RefreshScrub<'a>,
        class: PermitClass,
        bound: WaitBound,
        want: StoreHit,
    ) -> anyhow::Result<Acquired> {
        let source = res.source(addr)?;
        refreshable(addr, source)?;
        if !matches!(res.run, SourceRun::Component { .. }) {
            return Err(RefreshCannot {
                credential: addr.clone(),
                why: CannotRefresh::TargetSource,
            }
            .into());
        }
        // Part of the path check, so it is decided before any nested
        // refresh runs: a refresh never builds a sandbox (D29). Kept
        // sandboxes outlive every resolution, so one B prepared is here.
        if has_tools(source) {
            let source_key = source_config_key(source, &self.cfg.root)
                .with_context(|| format!("credential {addr} via {}", source.label()))?;
            if self
                .credential_cache
                .kept_sandbox(&addr.format(), &source_key)
                .is_none()
            {
                return Err(RefreshCannot {
                    credential: addr.clone(),
                    why: CannotRefresh::NoKeptSandbox,
                }
                .into());
            }
        }
        let mut lapses = 0usize;
        loop {
            // Not the material this refresh replaces (`want`): a refresh
            // ahead runs while it is still usable (R-D5).
            if let Some(a) = cell.answer_under(self.wall_clock.now(), &res.key, want) {
                return Ok(a);
            }
            // Going round again past the cache client's deadline: start no
            // flight that nobody would wait on.
            if bound.passed() {
                return Err(CredentialLockBusy {
                    addr: addr.clone(),
                    waited: std::time::Duration::ZERO,
                }
                .into());
            }
            let mut nested = Vec::with_capacity(res.nested.len());
            for n in &res.nested {
                let got = self
                    .refresh_nested(n, token, scrub, class, bound)
                    .await
                    .with_context(|| {
                        format!("{addr} source {} needs {}", source.label(), n.addr)
                    })?;
                // Before the source's command can quote it (U20).
                scrub.scrub(&got);
                nested.push(got);
            }
            self.sweep_credential_store_once();
            if !res.memory_only
                && let Some(hit) =
                    want.get(&self.credential_store(), &res.key, self.wall_clock.now())
            {
                let a = from_store(hit, res);
                cell.publish(a.clone());
                return Ok(a);
            }
            match self
                .command_flight(
                    cell,
                    addr,
                    res,
                    nested,
                    Origin::Refresh,
                    class,
                    token,
                    bound,
                    want,
                )
                .await
            {
                Ok(a) => {
                    cell.publish(a.clone());
                    return Ok(a);
                }
                // As a fetch does, and never back to a walk: a flight its
                // last waiter cancelled, or a nested credential that lapsed
                // before the source ran, goes round again from the kept
                // resolutions.
                Err(e) if hcore::hmemoizer::find::<FlightCancelled>(&e).is_some() => {}
                Err(e) if hcore::hmemoizer::find::<InputsLapsed>(&e).is_some() => {
                    lapses += 1;
                    if lapses >= LAPSE_ROUNDS {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// One of a refreshed source's own credentials, without a walk: its
    /// cell's material under the key the resolution recorded, else the
    /// store's, else the command flight already running on that key, else a
    /// refresh from its own kept resolution. A producer flight is never
    /// joined: it runs on its owner's request state, which a refresh has
    /// none of.
    async fn refresh_nested(
        self: &Arc<Self>,
        n: &NestedDecl,
        token: &hcore::hasync::StdCancellationToken,
        scrub: RefreshScrub<'_>,
        class: PermitClass,
        bound: WaitBound,
    ) -> anyhow::Result<Acquired> {
        let cell = self.credential_cache.cell(&n.addr.format(), n.under.keys());
        if let Some(a) = cell.usable_under(self.wall_clock.now(), &n.flight_key) {
            return Ok(a);
        }
        let kept = cell.kept_under(&n.key).or_else(|| n.kept.clone());
        // Memory-only material is never served from the store, whatever an
        // entry written before `persist = False` was declared holds.
        if !n.memory_only
            && let Some(hit) = self.credential_store().get(&n.key, self.wall_clock.now())
        {
            let a = stored(hit, n.index, &n.key, kept);
            cell.publish(a.clone());
            return Ok(a);
        }
        // Flights are keyed before the `env_digest` (cq 9).
        if let Some((id, done)) = cell.flights.join(&n.flight_key, FlightKind::Command) {
            let attached = Attached::new(Arc::clone(&cell), n.flight_key.clone(), id, false);
            // A4: a nested refresh applies D33's bound too.
            match await_flight(token, attached, done, bound, &n.addr).await {
                Ok(a) => return Ok(a),
                // Ended without material for anyone: refresh it here.
                Err(e)
                    if hcore::hmemoizer::find::<FlightCancelled>(&e).is_some()
                        || hcore::hmemoizer::find::<InputsLapsed>(&e).is_some() => {}
                Err(e) => return Err(e),
            }
        }
        let Some(res) = kept else {
            return Err(RefreshCannot {
                credential: n.addr.clone(),
                why: CannotRefresh::NotHeld,
            }
            .into());
        };
        // A nested credential's own material is not what the outer refresh
        // replaces: any usable material answers it.
        self.refresh_from(
            &n.addr,
            &cell,
            &res,
            token,
            scrub,
            class,
            bound,
            StoreHit::Usable,
        )
        .await
    }

    /// Resolve an address written in a credential declaration.
    ///
    /// Relative to the *declaring credential's* package, not the consumer's:
    /// a chain is written once and read from everywhere, so what `:secrets` means
    /// must not depend on who asked.
    pub(crate) fn parse_credential_addr(&self, raw: &str, from: &Addr) -> anyhow::Result<Addr> {
        parse_credential_addr(raw, from)
    }

    /// A source that is a target: either another credential (a delegation) or a
    /// producer whose outputs are the material.
    ///
    /// The driver of the referenced target decides which, so this needs no syntax
    /// of its own.
    ///
    /// Adds to `derived_from` the credential delegated to, or each credential
    /// the producer's dependency closure uses, with what each was derived
    /// under.
    async fn resolve_target_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        chain: &Chain,
        derived_from: &mut Vec<String>,
    ) -> anyhow::Result<SourceRun> {
        // A delegation back into the chain is a loop, and `acquire_credential`
        // says so before anything is resolved. Resolving the spec first would
        // commit `rs`'s credential → `target` to the graph, and the loop would
        // surface as a dependency cycle instead.
        let delegated = chain.loop_through(target).is_some()
            || match Arc::clone(self).get_spec(rs.clone(), target).await {
                Ok(spec) => spec.driver == DRIVER_NAME,
                Err(e) => return Err(cycle_into_loop(rs, target, chain, e).await),
            };
        if delegated {
            // Delegation: take that credential's material, apply this
            // credential's presentation. `chain` already includes the delegating
            // credential, so `a → a` and `a → b → a` are caught rather than
            // parking on a flight. Fetched here, in B, like a source's own
            // credentials: its key is part of this credential's (a delegation
            // to job 1's environment-derived token must not key as job 2's),
            // and C takes it again from its cell.
            let got = self.acquire_credential(rs, target, chain).await?;
            derived_from.push(target.format());
            derived_from.extend(got.derived_from.iter().cloned());
            return Ok(SourceRun::Delegated {
                target: target.clone(),
                chain: chain.clone(),
                delegate: got.key,
                memory_only: got.memory_only,
            });
        }
        let run = match self.resolve_producer(rs, target, chain).await {
            Ok(run) => run,
            Err(e) => return Err(cycle_into_loop(rs, target, chain, e).await),
        };
        if let SourceRun::Producer { closure, .. } = &run {
            derived_from.extend(closure.derived_from.iter().cloned());
        }
        Ok(run)
    }

    /// Each credential `producer`'s dependency closure uses, acquired under
    /// [`Chain::for_producer`] — the cell their runs read — before the
    /// producer's key is computed, as a delegate is: their keys are part of
    /// the producer's (a cluster config minted from job 1's environment-derived
    /// token must not key as job 2's).
    async fn producer_closure(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
        chain: &Chain,
    ) -> anyhow::Result<ProducerClosure> {
        let creds = self.closure_credentials(rs, producer).await?;
        let mut closure = ProducerClosure {
            parents: Vec::with_capacity(creds.len()),
            env_derived: false,
            memory_only: false,
            derived_from: Vec::new(),
            keyed: BTreeMap::new(),
        };
        if creds.is_empty() {
            return Ok(closure);
        }
        let producer_chain = chain.for_producer();
        for ClosureCredential { addr: cred, uses } in creds.iter() {
            if chain.loop_through(cred).is_some() {
                self.track_use(rs, producer, cred).await?;
            }
            let got = self
                .acquire_credential(rs, cred, &producer_chain)
                .await
                .map_err(|e| {
                    if hcore::hmemoizer::find::<CredentialLoop>(&e).is_some() {
                        e
                    } else {
                        e.context(format!("{producer} uses {cred}"))
                    }
                })?;
            closure.env_derived |= got.env_derived;
            closure.memory_only |= got.memory_only;
            // How the runs are handed it. A source's own `present` is in
            // `got.key`; the credential's, which most declare, is not, as it
            // changes no material.
            let spec = Arc::clone(self).get_spec(rs.clone(), cred).await?;
            let def = parse_for_fetch(&spec)?;
            // One with no presentation fails the run that names it, not the
            // key.
            let present = def
                .sources
                .get(got.source_index)
                .and_then(|source| def.presentation_for(source).ok());
            let present = serde_json::to_string(&present)
                .with_context(|| format!("serialize the presentation of {cred}"))?;
            closure
                .parents
                .push(producer_credential_parent(cred, &got.key, &present, uses));
            closure
                .derived_from
                .extend(got.derived_from.iter().cloned());
            let cred = cred.format();
            closure.derived_from.push(cred.clone());
            closure.keyed.insert(cred, got.key);
        }
        Ok(closure)
    }

    /// Track the edges from `rs`'s credential to `producer` and on to `cred`,
    /// which the producer's closure uses. If `cred` is being acquired further
    /// up, that is the `CycleError` resolving them fails with.
    ///
    /// Resolving them does not always meet it: a definition the request has
    /// already is handed out with no edge tracked, and the check before a build
    /// ([`Engine::refuse_build_cycle`]) resolves these under no credential. A
    /// query skips a candidate for a cycle and fails with a [`CredentialLoop`],
    /// so which one it is must not depend on who resolved them first.
    async fn track_use(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
        cred: &Addr,
    ) -> anyhow::Result<()> {
        // Each target met, with the one that led to it.
        let mut met: Vec<(Addr, Option<usize>)> = vec![(producer.clone(), None)];
        let mut seen = rustc_hash::FxHashSet::from_iter([producer.clone()]);
        let mut next = 0;
        while let Some((node, _)) = met.get(next).cloned() {
            let inputs = Arc::clone(self)
                .expanded_inputs_for(rs.with_parent(node.clone()), &node)
                .await
                .with_context(|| format!("resolve the inputs of {node}"))?;
            for (input, def) in inputs.with_defs() {
                if !is_credential_input(input) {
                    let to = &def.target_def.addr;
                    if seen.insert(to.clone()) {
                        met.push((to.clone(), Some(next)));
                    }
                } else if input.r#ref.r#ref == *cred {
                    let up = std::iter::successors(met.get(next), |(_, by)| {
                        by.and_then(|by| met.get(by))
                    });
                    let mut route: Vec<&Addr> = up.map(|(at, _)| at).collect();
                    route.reverse();
                    let mut at = Arc::clone(rs);
                    for to in route {
                        at.track_dep(to).map_err(anyhow::Error::new)?;
                        at = at.with_parent(to.clone());
                    }
                    return at.track_dep(cred).map_err(anyhow::Error::new);
                }
            }
            next += 1;
        }
        Ok(())
    }

    /// Every credential `producer`'s dependency closure uses — its own and
    /// those of each target it reaches through its inputs (deps, tools and
    /// runners alike), transitively — sorted by address, without
    /// duplicates. Credentials are not walked into: what one was derived
    /// from is folded into its own key.
    ///
    /// What `heph auth`'s walk from a producer reaches. A producer-sourced
    /// credential's key folds the same walk, with where each is used
    /// ([`producer_credential_parent`]).
    pub async fn producer_closure_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
    ) -> anyhow::Result<Vec<Addr>> {
        let found = self.closure_credentials(rs, producer).await?;
        Ok(found.iter().map(|c| c.addr.clone()).collect())
    }

    /// [`producer_closure_credentials`](Self::producer_closure_credentials),
    /// each with its uses. Walked once per producer per request, however many
    /// consumers acquire its credential.
    async fn closure_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
    ) -> anyhow::Result<Arc<[ClosureCredential]>> {
        rs.memoized(
            &rs.data.mem_producer_closure,
            crate::engine::request_state::AddrKey(producer.clone()),
            || {
                enclose::enclose!((self => engine, rs, producer) move || async move {
                    engine.walk_closure_credentials(&rs, &producer).await
                })
            },
        )
        .await
        .map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    /// [`closure_credentials`](Self::closure_credentials)' walk, breadth
    /// first, each level's targets resolved concurrently. The order the
    /// levels resolve in reaches nothing: the credentials found are sorted,
    /// and so are the uses of each where they are keyed.
    async fn walk_closure_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
    ) -> anyhow::Result<Arc<[ClosureCredential]>> {
        use futures::{StreamExt as _, TryStreamExt as _};
        let concurrency = crate::engine::fanout::discovery_concurrency();
        let mut found: BTreeMap<String, ClosureCredential> = BTreeMap::new();
        let mut visited: rustc_hash::FxHashSet<Addr> = rustc_hash::FxHashSet::default();
        visited.insert(producer.clone());
        let mut level = vec![producer.clone()];
        while !level.is_empty() {
            let resolved: Vec<_> = futures::stream::iter(std::mem::take(&mut level))
                .map(|node| {
                    enclose::enclose!((self => engine, rs) async move {
                        Arc::clone(&engine)
                            .expanded_inputs_for(rs.with_parent(node.clone()), &node)
                            .await
                            .with_context(|| format!("resolve the inputs of {node}"))
                            .map(|inputs| (node, inputs))
                    })
                })
                .buffer_unordered(concurrency)
                .try_collect()
                .await?;
            for (node, inputs) in &resolved {
                let mut position = 0_usize;
                for (input, def) in inputs.with_defs() {
                    if is_credential_input(input) {
                        let cred = &input.r#ref.r#ref;
                        found
                            .entry(cred.format())
                            .or_insert_with(|| ClosureCredential {
                                addr: cred.clone(),
                                uses: Vec::new(),
                            })
                            .uses
                            .push(CredentialUse {
                                consumer: node.format(),
                                position,
                                origin_id: input.origin_id.clone(),
                            });
                        position = position.saturating_add(1);
                    } else if visited.insert(def.target_def.addr.clone()) {
                        level.push(def.target_def.addr.clone());
                    }
                }
            }
        }
        Ok(found.into_values().collect())
    }

    /// Where each of `producer`'s hashed inputs is read and what it holds, as
    /// far as that is known without keying on the output of a target whose
    /// output need not be a function of its inputs: what its credential's key
    /// folds beside its def hash, in no order.
    ///
    /// Each dep is resolved once, and contributes once for every place in
    /// every target that reads it.
    ///
    /// An input that is cacheable, or has no hashed input of its own (a
    /// source file, a glob), is resolved as `hashin` resolves it — a cache
    /// hit, a build, or a run of an input-less leaf — and keys on its
    /// hashouts. An uncached input with hashed inputs of its own is not run
    /// here (the producer's `hashin` may run it; its output keys nothing):
    /// it keys on its driver and def hash, and its own inputs are walked the
    /// same way. No typed signal says a run is a function of its inputs, so
    /// an uncached input-less leaf that is not (`date > out`) keys the
    /// producer's credential apart in every process: over-keyed, the safe
    /// way. Runtime-only inputs and credentials reach no `hashin`, nor this.
    async fn producer_input_keys(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
    ) -> anyhow::Result<Vec<ProducerInputKey>> {
        use futures::{StreamExt as _, TryStreamExt as _};
        /// What a dep, resolved once, gives each of its uses.
        struct Held {
            meta: Arc<[hplugin::eresult::ArtifactMeta]>,
            from: ProducerInputFrom,
        }
        let concurrency = crate::engine::fanout::discovery_concurrency();
        let mut held: rustc_hash::FxHashMap<Addr, Held> = rustc_hash::FxHashMap::default();
        let mut consumers = Vec::new();
        let mut visited: rustc_hash::FxHashSet<Addr> = rustc_hash::FxHashSet::default();
        visited.insert(producer.clone());
        let mut level = vec![(entered(rs, producer)?, producer.clone())];
        while !level.is_empty() {
            let expanded: Vec<_> = futures::stream::iter(std::mem::take(&mut level))
                .map(|(nrs, node)| {
                    enclose::enclose!((self => engine) async move {
                        let inputs = Arc::clone(&engine)
                            .expanded_inputs_for(nrs.clone(), &node)
                            .await
                            .with_context(|| format!("resolve the inputs of {node}"))?;
                        anyhow::Ok((nrs, node, inputs))
                    })
                })
                .buffer_unordered(concurrency)
                .try_collect()
                .await?;
            let mut resolve = Vec::new();
            for (nrs, _, inputs) in &expanded {
                for (input, def) in inputs.with_defs() {
                    let dep = &input.r#ref.r#ref;
                    if !input.hashed || !visited.insert(dep.clone()) {
                        continue;
                    }
                    let own = &def.target_def;
                    if own.cache.enabled || !own.inputs.iter().any(|i| i.hashed) {
                        resolve.push((Arc::clone(nrs), Arc::clone(own)));
                    } else {
                        held.insert(
                            dep.clone(),
                            Held {
                                meta: Arc::from([]),
                                from: ProducerInputFrom::Def {
                                    driver: def.driver.clone(),
                                    hash: own.hash.clone(),
                                },
                            },
                        );
                        level.push((entered(nrs, dep)?, dep.clone()));
                    }
                }
            }
            let resolved: Vec<(Addr, Held)> = futures::stream::iter(resolve)
                .map(|(nrs, dep)| {
                    enclose::enclose!((self => engine) async move {
                        let key = Arc::clone(&engine)
                            .dep_key(nrs, &dep)
                            .await
                            .with_context(|| format!("resolve {}", dep.addr))?;
                        let (meta, from) = (key.entries, ProducerInputFrom::Record);
                        anyhow::Ok((dep.addr.clone(), Held { meta, from }))
                    })
                })
                .buffer_unordered(concurrency)
                .try_collect()
                .await?;
            held.extend(resolved);
            consumers.extend(
                expanded
                    .into_iter()
                    .map(|(_, consumer, inputs)| (consumer, inputs)),
            );
        }

        let mut keys = Vec::new();
        for (consumer, inputs) in &consumers {
            for (_, input) in inputs.key_inputs() {
                let dep = &input.r#ref.r#ref;
                let Held { meta, from } = held
                    .get(dep)
                    .with_context(|| format!("{consumer}: its input {dep} was not resolved"))?;
                keys.push(ProducerInputKey {
                    consumer: consumer.format(),
                    record: crate::engine::meta::key_record(input, meta)
                        .with_context(|| format!("key {dep}, an input of {consumer}"))?,
                    dep: dep.format(),
                    from: from.clone(),
                });
            }
        }
        Ok(keys)
    }

    /// Run a producer target and take its outputs into the credential store.
    ///
    /// **This is the interception the design prices as the one piece of real
    /// engine work.** A target's outputs normally land in the artifact store, and
    /// material in the build cache is the invariant this whole feature exists to
    /// preserve. So a producer is run through `execute` directly and its output
    /// bytes are copied into the credential store at `0600`; `cache_locally` is
    /// never reached and no artifact for it ever exists.
    ///
    /// `cache = False` is required and enforced here rather than documented,
    /// because a cacheable producer would be pushed to the shared remote before
    /// anything here could intervene.
    ///
    /// The producer's run is an ordinary one as far as the pools go — its
    /// deps, its admission for cpu and a `sandbox` slot — which is sound only
    /// because nothing up the stack holds any of them: a consumer acquires
    /// before its execute lock and admission (`Engine::acquire_credentials`).
    ///
    /// `rs` is the credential's own state, so the producer and everything it
    /// resolves are edges from the credential: a producer that depends on the
    /// credential's consumer is a cycle error.
    async fn resolve_producer(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        chain: &Chain,
    ) -> anyhow::Result<SourceRun> {
        let spec = Arc::clone(self).get_spec(rs.clone(), target).await?;
        let def = Arc::clone(self).get_def(rs.clone(), target).await?;
        if def.target_def.cache.enabled {
            anyhow::bail!(
                "{target} is used as a credential source, so it must set `cache = False` — its \
                 outputs are material, and a cacheable target's outputs are written to the local \
                 cache and pushed to the shared remote automatically"
            );
        }
        // Before P's closure is built: a closure that uses the credential P
        // produces is a `CredentialLoop` here, not a wait on its own cell.
        let closure = self.producer_closure(rs, target, chain).await?;
        let linked = Arc::clone(self)
            .link(rs.clone(), Arc::clone(&def.target_def))
            .await
            .with_context(|| format!("link credential source {target}"))?;
        // P's whole closure is already on the credential's edges: the
        // closure walk resolved every node's def, so a producer that reaches
        // its consumer is a cycle error here, before any wait (I-W0). P's
        // `hashin`, which runs P's uncached deps, waits for a store miss
        // (`run_resolution`).
        //
        // After the closure's credentials, so a loop through one fails as a
        // loop before any input is built.
        let inputs = self
            .producer_input_keys(rs, target)
            .await
            .with_context(|| format!("key {target}'s inputs"))?;
        Ok(SourceRun::Producer {
            target: target.clone(),
            spec,
            linked: Arc::new(linked),
            closure,
            inputs: producer_inputs_part(inputs),
        })
    }

    /// The producer flight's run: P's approval, its execute lock and its
    /// `execute`, on the owner's `rs`, then its outputs into the store.
    ///
    /// Approval is asked here rather than in B, so a producer whose material
    /// the store already holds never prompts.
    ///
    /// `stop` is the flight's token, P's run's own stop besides `rs`'s.
    ///
    /// With the material, the identity of each credential P's run held, read
    /// from the run itself: a cell another request dropped (`heph auth
    /// logout`) or refilled meanwhile would name another identity than the
    /// run's, or none. The runs of P's deps hold theirs out of sight; their
    /// keys are the ones the closure acquired unless one was forgotten and
    /// acquired again under another while they ran.
    async fn run_producer(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        res: &Resolution,
        hashin: &str,
        stop: &hcore::hasync::StdCancellationToken,
    ) -> anyhow::Result<(Material, Vec<HeldIdentity>)> {
        let SourceRun::Producer {
            target,
            spec,
            linked,
            ..
        } = &res.run
        else {
            anyhow::bail!("credential {addr}: a producer flight for a source with no producer");
        };
        let key = res.key.as_str();
        self.gate_approval(rs, spec, linked)
            .await
            .with_context(|| format!("approval {target}"))?;

        // The per-addr execute lock, taken by hand because this path deliberately
        // sidesteps `result_addr`. Without it two runs of one producer — this one
        // and an ordinary `heph run` of the same target — both claim
        // `<home>/sandbox/<pkg>/__target_<name>`, and the second claim's
        // `remove_stale` deletes the first's live tree. `credential_lock` does not
        // cover this: it is keyed on a resolution key, not on an address.
        let _w = self
            .acquire_with_notice(
                rs,
                target,
                None,
                self.announce_if_blocked(
                    rs,
                    target,
                    self.result_lock().lock_target(target, rs.ctoken()),
                ),
            )
            .await?;

        #[cfg(any(test, feature = "test-support"))]
        {
            let hook = self.producer_flight_hook.lock().clone();
            if let Some(hook) = hook {
                hook(Arc::clone(self), Arc::clone(rs)).await;
            }
        }

        let run =
            crate::engine::credential_flight::outside_producer_flight(Arc::clone(self).execute(
                rs.clone(),
                target,
                spec,
                linked,
                hashin,
                None,
                crate::engine::execute::ExecuteFlags {
                    // The outputs are material: a failure removes the sandbox
                    // even under `--keep-failed-sandboxes`.
                    outputs_are_material: true,
                    // The owner leaving stops P's process even while the run
                    // holds its thread (see `join_producer_flight`).
                    stop: Some(stop.clone()),
                    ..Default::default()
                },
            ))
            .await;

        // A credential source has no live log (its output is material), and
        // is never cached, so its host paths have no entry to ride. A failed
        // run adds no frame a renderer shows: the only caller's
        // `AcquireFailed` frame, `credential K via target(<target>)`, already
        // names the target, right above it. A run whose process ended adds
        // the silent marker that makes the target the failure's culprit.
        let crate::engine::execute::Executed {
            artifacts,
            teardown,
            sandbox_guards: guards,
            execute_guard: _execute_guard,
            credentials: held,
            ..
        } = run.map_err(|e| {
            if crate::engine::failure_record::process_ended(&e) {
                e.context(ProducerRunFailed {
                    producer: target.clone(),
                })
            } else {
                e
            }
        })?;

        let material = read_producer_outputs(&artifacts, self.credential_store(), key)
            .with_context(|| format!("read credential material from {target}"));

        drop(guards);
        teardown.complete(target.format());
        Ok((material?, held))
    }

    /// Run an inline `exec` source's command and return its stdout.
    ///
    /// Goes through `hexecrunner` like every other subprocess heph spawns, so a
    /// source can name a runner and its command runs inside that environment —
    /// and so a source that shells out to a secret manager can be handed the
    /// credentials it needs, presented exactly as they would be to a consumer.
    ///
    /// Still running at `timeout`, the command is stopped and the source fails
    /// with [`CommandExit::TimedOut`] — a failure, not a cancellation.
    ///
    /// It runs inside a command flight, which holds no request state and no
    /// engine (I-W1): the source's credentials are the ones B resolved and C
    /// took again, its runner one B prepared, and the engine is borrowed only
    /// for the synchronous presentation. A sign-in's command runs through
    /// here too ([`CommandRun`]), with what it resolved before its lock.
    async fn run_flight_command(
        run: CommandRun<'_>,
        source: &SourceDecl,
        req: CommandRequest,
    ) -> anyhow::Result<Vec<u8>> {
        let addr = run.addr;
        let fe = run.fe;
        let CommandRequest {
            argv,
            env: own_env,
            runner,
            timeout,
        } = req;
        let runner = runner.as_deref();
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty credential command"))?;

        // With tools, run[0] is the tools' and only theirs: looked up among
        // the kept sandbox's `bin/` entries, byte-exact (O17), and the tools go
        // first on PATH. The sandbox is the one phase B (or C's store miss,
        // before the flight) kept; a flight never prepares one, since that
        // builds targets and a flight reaches no engine edge (I-W1), and a
        // refresh is refused before its flight when none is kept. It is held
        // until the command exits.
        //
        // With tools the command also runs *in* the kept sandbox, in its
        // `ws/`: whatever it writes is owner-only and goes when the engine
        // exits, never into the checkout. A workspace file is named
        // `${workspace}/…` (rendered by the source) or by an absolute path.
        // Without tools it runs in the workspace root, as it always has.
        let sandbox = if has_tools(source) {
            let key = source_config_key(source, &fe.root)?;
            let sb = fe
                .with(|e| e.credential_cache.kept_sandbox(&addr.format(), &key))?
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "credential {addr}: no fetch sandbox is kept for the tools of {}",
                        source.label()
                    )
                })?;
            Some(sb)
        } else {
            None
        };

        // The source's own credentials, presented to its subprocess. The machinery
        // is the consumer's, unchanged: an acquire subprocess is just another
        // consumer of a presentation.
        //
        // The presented files ride an RAII guard rather than a deferred cleanup
        // list: this function can leave by `?` (a second credential's
        // presentation fails) or by being dropped (cancellation), and both used to
        // leave a 0600 token on disk with nothing to collect it.
        // The tools' `transitive` env over the allowlist, and the source's own
        // `env` over both: what the author wrote is what the command gets,
        // `HOME` included if they chose to set it.
        let mut env = layer_env(acquire_base_env(), sandbox.as_deref(), &own_env);
        // What is presented to the command is written under the store's root:
        // made private, and kept out of backups, before anything is.
        fe.store()
            .ensure_root()
            .context("prepare the credential store")?;
        let mut presented = CredentialTeardown::none();
        let mut source_mounts = Vec::with_capacity(source.credentials.len());
        let store_root = fe.store().root().to_path_buf();
        // What C took again: the fetch B made, presented under the chain it
        // was acquired under, so a refresh through the helper finds its cell.
        for (n, acquired) in run.res.nested.iter().zip(run.nested) {
            let cred_addr = &n.addr;
            let present = match n.def.sources.get(acquired.source_index) {
                Some(sd) => n.def.presentation_for(sd)?,
                None => anyhow::bail!("credential {cred_addr} chose a source that vanished"),
            };
            // Unique per acquisition, not per resolution key: two credentials
            // naming one source-credential resolve to the same key, and a shared
            // directory means one acquisition's teardown deletes the other's
            // files while its subprocess is still reading them.
            let dir = presented.add_under(&store_root)?;
            let slot = HelperSlot {
                owner: run.helper_owner(),
                teardown: &mut presented,
                chain: &n.under,
                def: &n.def,
                log: None,
                rewritable: false,
                snapshot_by: None,
            };
            // The engine for the synchronous half only: what waits on a
            // presenter waits on the flight's own registry.
            let to_render = fe.with(|e| {
                e.prepare_presentation(cred_addr, present, acquired, &dir, &n.deferred, slot)
            })?;
            let rendered = match to_render {
                Ok(p) => {
                    unless_cancelled(run.token, p.render(&fe.presenters, &mut presented)).await
                }
                Err(e) => Err(e),
            };
            source_mounts.push(
                rendered.with_context(|| format!("present {cred_addr} to a credential command"))?,
            );
        }
        let mounts = unless_cancelled(
            run.token,
            finish_presented(&fe.presenters, source_mounts, || {
                presented.add_under(&store_root)
            }),
        )
        .await
        .context("present the per-consumer documents to a credential command")?;
        for mount in mounts {
            for (k, v) in mount.env {
                // The source's `env` and a credential it names both setting
                // one variable is a conflict, refused as it is on a target.
                // The same value is already in `env`.
                if let Some((_, mine)) = own_env.iter().find(|(n, _)| *n == k) {
                    if *mine == v {
                        continue;
                    }
                    // Which of the source's two settings put it there, from
                    // the declaration: `pass_env` when its `env` does not
                    // set it.
                    if source.passes_env(&k) {
                        anyhow::bail!(
                            "credential {} presents `{k}`, but this source's `pass_env` passes it \
                             from the host. One would shadow the other — drop it from the \
                             source's `pass_env`, or change the variable on the credential's \
                             presentation",
                            mount.addr
                        );
                    }
                    anyhow::bail!(
                        "credential {} presents `{k}`, but this source's `env` already sets it. \
                         One would shadow the other — drop it from the source's `env`, or change \
                         the variable on the credential's presentation",
                        mount.addr
                    );
                }
                env.push((std::ffi::OsString::from(k), std::ffi::OsString::from(v)));
            }
        }

        // Only a runner the walk resolved: building one here would put a
        // build inside a command, off the credential's graph.
        let prepared = runner
            .map(|r| {
                let runner_addr = parse_credential_addr(r, addr)?;
                run.res.runners.get(&runner_addr).ok_or_else(|| {
                    anyhow::Error::new(RunnerNotResolved {
                        credential: addr.clone(),
                        source: source.label(),
                        runner: runner_addr,
                    })
                })
            })
            .transpose()?;
        // The probe answered with `which::which` against *this* PATH, so the
        // spawn has to ask the same question or the two disagree: a bare program
        // name spawned into a cleared environment resolves against `confstr(_CS_PATH)`,
        // which is `/usr/bin:/bin` — where no cloud or secrets-store CLI is
        // installed on any supported target. Under a runner the runner supplies
        // the PATH and resolves the name itself, so leave it alone there.
        if let Some(sb) = &sandbox {
            set_tools_path(&mut env, sb)?;
        }
        let program_path = command_program(sandbox.as_deref(), prepared.is_some(), program)?;
        let cwd = sandbox
            .as_ref()
            .map_or_else(|| fe.root.clone(), |sb| sb.cwd().to_path_buf());
        let spec = hproc::proc_exec::Spec {
            program: program_path,
            args: args.iter().map(std::ffi::OsString::from).collect(),
            env,
            cwd,
            stdin: hproc::proc_exec::StdioSpec::Null,
            stdout: hproc::proc_exec::StdioSpec::Piped,
            stderr: hproc::proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let runner_ref = match &prepared {
            Some(p) => hexecrunner::RunnerRef::prepared(p),
            None => hexecrunner::RunnerRef::local(),
        };
        // The command's own token: the request's cancel forwarded to it, and
        // cancelled as timed out at `timeout`. Watched from a task of its own
        // rather than raced against the wait, because the wait may hold its
        // thread (the output park on macOS) and a race would not be polled
        // until it let go; cancelling the token is what stops the process.
        // The clock covers the runner's preparation too (its session, not its
        // build: the walk resolved the runner already).
        let deadline = hcore::hasync::StdCancellationToken::new();
        let _watchdog = crate::engine::run_timeout::AbortOnDrop(tokio::spawn(enclose::enclose!(
            (run.token => parent, deadline => token) async move {
                tokio::select! {
                    biased;
                    () = hcore::hasync::Cancellable::cancelled(&parent) => token.cancel(),
                    () = tokio::time::sleep(timeout) => token.cancel_timed_out(),
                }
            }
        )));
        let out = hexecrunner::output(runner_ref, spec, &deadline).await;
        presented.close().await;
        // Only a wait that was stopped: a command that exited as the clock
        // ran out is reported as it ended.
        if out.is_err() && deadline.timed_out() {
            // What it printed before it was stopped is not kept by the wait.
            return Err(CommandFailedError {
                program: program.clone(),
                exit: CommandExit::TimedOut(timeout),
                stderr: StderrTail::of(b""),
            }
            .into());
        }
        // The wait's own error of a stop is a bare text: said by type here,
        // where it is known, since a source passes on what it is given.
        let cancelled = || {
            let e = anyhow::Error::new(hplugin::error::CancelledError);
            e.context(format!("run {program}"))
        };
        if out.is_err() && deadline.is_cancelled() {
            return Err(cancelled());
        }
        let out = out.with_context(|| format!("run {program}"))?;
        if let Some(exit) = CommandExit::of(out.status) {
            // The user's Ctrl-C reaches the command as it reaches heph, and
            // may have ended it first.
            if run.sign_in && sign_in::ended_by_ctrl_c(exit) {
                return Err(cancelled());
            }
            // stderr, never stdout: stdout is the credential. A command that
            // printed its material and then failed may have said it on
            // stderr too, so the tail is scrubbed of it, and of the source's
            // own credentials it was handed, before any sink sees it (D35).
            // A flight holds no request, so those are what it scrubs; each
            // consumer's failure record scrubs its own request's values too.
            let mut handed = crate::engine::failure_record::Scrub::default();
            handed.extend(
                run.nested
                    .iter()
                    .flat_map(|n| n.material.secrets().map(str::to_owned)),
            );
            let stderr = scrubbed_stderr(&out.stderr, &out.stdout, &handed);
            return Err(CommandFailedError {
                program: program.clone(),
                exit,
                stderr: StderrTail::of(stderr.as_bytes()),
            }
            .into());
        }
        Ok(out.stdout)
    }

    /// Acquire the material of every credential a target declared, without
    /// presenting any of it.
    ///
    /// Called before the target takes its execute lock or its admission (cpu
    /// and a `sandbox` slot): acquiring can *build* — a producer source is an
    /// `execute` of its own, with deps, the producer's build lock, and cpu
    /// and a sandbox slot of its own — and a consumer holding any of those
    /// while it waits on that build deadlocks once the pool is small enough
    /// (`-j 1`, `--resource sandbox=1`) or a plain
    /// run of the producer holds the producer's lock while it waits for the
    /// pool. [`present_credentials`](Self::present_credentials) writes the
    /// material into the sandbox once the run has its pools.
    ///
    /// Runs strictly *downstream* of runner preparation, which is the rule
    /// that keeps the devenv `wrap` runner's environment capture — a cached,
    /// remotely-shippable `runner.json` — from ever seeing material: the
    /// runner is a dep, and deps have resolved before this is called.
    pub(crate) async fn acquire_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        resolved: Vec<ResolvedCredential>,
    ) -> anyhow::Result<HeldCredentials> {
        let mut held = Vec::with_capacity(resolved.len());
        for rc in resolved {
            // The chain names the consumer, so `acquire_declared` scrubs the
            // consumer's failure, and its run's log, of every material it
            // holds, this one's and its sources' own credentials' (I7, H-M2,
            // U20). No context naming either: the failure is the consumer's,
            // which its record names, and the error names the credential.
            let acquired = self
                .acquire_declared(rs, &rc.addr, &rc.def, &Chain::for_consumer(consumer))
                .await
                .map_err(|e| stop_reads_as_one(rs, e))?;
            // On the clock the cell and the store age material by, and the
            // one `LapseWatch` reads.
            held.push(HeldCredential {
                rc,
                acquired,
                got_at: self.wall_clock.now(),
            });
        }
        Ok(HeldCredentials { held })
    }

    /// Refresh, in place, every credential in `held` whose material is no
    /// longer usable: the in-slot refresh of a consumer that lapsed while it
    /// held its scratch slots, its execute lock and its admission (D-W17).
    ///
    /// Each one re-runs from the resolution that produced it
    /// ([`refresh_from`](Self::refresh_from)): it walks nothing, builds
    /// nothing and takes no permit, so it waits on nothing that waits for
    /// what the consumer holds. A credential with no kept resolution, or
    /// whose source cannot re-run in place, fails with [`RefreshCannot`],
    /// which the caller answers by handing everything back and acquiring
    /// again. Any other error is the run's: the source failed.
    ///
    /// Material replaced here is scrubbed from the consumer's failure as
    /// [`acquire_credentials`](Self::acquire_credentials) scrubs it.
    pub(crate) async fn refresh_lapsed(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        held: &mut HeldCredentials,
    ) -> anyhow::Result<()> {
        let chain = Chain::for_consumer(consumer);
        let now = self.wall_clock.now();
        for HeldCredential {
            rc,
            acquired,
            got_at,
        } in &mut held.held
        {
            if acquired.material.usable_at(now, acquired.acquired_at) {
                continue;
            }
            let Some(res) = acquired.kept.clone() else {
                return Err(RefreshCannot {
                    credential: rc.addr.clone(),
                    why: CannotRefresh::NotHeld,
                }
                .into());
            };
            let cell = self.credential_cache.cell(&rc.addr.format(), chain.keys());
            let fresh = self
                .refresh_from(
                    &rc.addr,
                    &cell,
                    &res,
                    rs.ctoken(),
                    RefreshScrub::Consumer(rs, &chain),
                    PermitClass::TopLevel,
                    self.refresh_bound(),
                    StoreHit::Usable,
                )
                .await
                .map_err(|e| stop_reads_as_one(rs, e))?;
            scrub_for_consumer(rs, &chain, &fresh);
            *acquired = fresh;
            // Where the next wait starts, as for an acquisition.
            *got_at = self.wall_clock.now();
        }
        Ok(())
    }

    /// Present material [`acquire_credentials`](Self::acquire_credentials)
    /// returned into the sandbox `lease` holds.
    ///
    /// Returns the mounts the driver applies, plus a teardown that deletes the
    /// presented files. Acquires nothing: whatever builds happened before the
    /// run took its pools. `log` is the run's live log, which refreshed
    /// material is scrubbed from (`None` without log capture, R-E6).
    ///
    /// `timeout` is the target's: an environment variable holding material
    /// that expires within `max(SNAPSHOT_WARN, timeout)` is reported once
    /// per credential as a snapshot (R-I9).
    ///
    /// `inputs` are the consumer def's: when a file qualifies for a rewrite,
    /// its runner inputs decide whether the target ever sees one (R-E3,
    /// [`runner_pins_files`](Self::runner_pins_files)).
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one fact of the run the presentation is for; a struct would only rename them"
    )]
    pub(crate) async fn present_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        inputs: &[crate::engine::driver::targetdef::Input],
        lease: crate::engine::execute::SandboxLease<'_>,
        credentials: &HeldCredentials,
        log: Option<&Arc<crate::engine::run_log::RunLog>>,
        timeout: Option<std::time::Duration>,
    ) -> anyhow::Result<(Vec<CredentialMount>, CredentialTeardown)> {
        if credentials.held.is_empty() {
            return Ok((Vec::new(), CredentialTeardown::none()));
        }
        let now = self.wall_clock.now();
        let snapshot_by = Some(crate::engine::credential_refresh::snapshot_by(now, timeout));
        let sandbox_dir = lease.dir();
        let root = credential_dir(sandbox_dir);
        // Armed before the first file is written: a presentation failing
        // half-way (the second credential's template) returns by `?`, and the
        // first credential's files must not outlive it in a failed sandbox
        // kept by `--keep-failed-sandboxes`.
        let mut teardown = CredentialTeardown::at(root.clone());
        teardown.claim = lease.generation().map(|generation| SandboxClaim {
            dir: sandbox_dir.to_path_buf(),
            generation,
        });
        let chain = Chain::for_consumer(consumer);
        let mut presented = Vec::with_capacity(credentials.held.len());
        for HeldCredential { rc, acquired, .. } in &credentials.held {
            let source = rc.def.sources.get(acquired.source_index).ok_or_else(|| {
                anyhow::anyhow!("credential {} chose a source that vanished", rc.addr)
            })?;
            let present = rc.def.presentation_for(source)?;
            let dir = root.join(sanitize_addr(&rc.addr));
            // Deferred values this declaration named, resolved from the store.
            // The producers are already built: they are `hashed` inputs on the
            // credential's own def, so its `hashin` waited on them.
            let values = self
                .deferred_values(rs, &rc.deferred, &rc.addr)
                .await
                .with_context(|| format!("resolve deferred values for credential {}", rc.addr))?;
            let slot = HelperSlot {
                owner: HelperOwner::Consumer(Arc::clone(rs)),
                teardown: &mut teardown,
                chain: &chain,
                def: &rc.def,
                log,
                rewritable: true,
                snapshot_by,
            };
            let to_render =
                self.prepare_presentation(&rc.addr, present, acquired, &dir, &values, slot);
            let rendered = match to_render {
                Ok(p) => {
                    unless_cancelled(rs.ctoken(), p.render(&self.presenters, &mut teardown)).await
                }
                Err(e) => Err(e),
            };
            match rendered {
                Ok(p) => presented.push(p),
                Err(e) if hcore::hmemoizer::find::<UnknownPresentRef>(&e).is_some() => {
                    let at = rs.decl_field_loc(&rc.addr, Some("present")).await;
                    return Err(e.context(PresentDefect {
                        credential: rc.addr.clone(),
                        consumer: consumer.clone(),
                        at,
                    }));
                }
                Err(e) => {
                    return Err(e.context(format!("present credential {} to {consumer}", rc.addr)));
                }
            }
        }
        // R-I9: taken out before the merge consumes the rest, and reported
        // once it succeeded. Empty, and allocating nothing, unless an
        // environment variable holds a snapshot.
        let snapshots: Vec<(usize, BTreeSet<String>)> = presented
            .iter_mut()
            .enumerate()
            .filter(|(_, p)| !p.snapshot_env.is_empty())
            .map(|(i, p)| (i, std::mem::take(&mut p.snapshot_env)))
            .collect();
        // Taken out before the merge consumes the rest; collected only when
        // something qualified, so a run with nothing to rewrite allocates
        // nothing for it (R-I14).
        let qualifying: Option<Vec<(String, Option<Qualifying>)>> =
            presented.iter().any(|p| p.qualifying.is_some()).then(|| {
                presented
                    .iter_mut()
                    .map(|p| (p.mount.addr.format(), p.qualifying.take()))
                    .collect()
            });
        let finished = unless_cancelled(
            rs.ctoken(),
            finish_presented_keeping(&self.presenters, presented, || Ok(root.clone())),
        )
        .await
        .with_context(|| format!("present the per-consumer documents to {consumer}"))?;
        // Once per credential, at first present.
        crate::engine::credential_refresh::warn_env_snapshots(
            rs,
            consumer,
            snapshots.iter().filter_map(|(i, vars)| {
                let held = credentials.held.get(*i)?;
                Some(crate::engine::credential_refresh::EnvSnapshot {
                    addr: &held.rc.addr,
                    material: &held.acquired.material,
                    vars,
                })
            }),
            now,
        );
        if let Some(qualifying) = qualifying {
            // Asked only here: a run with nothing to rewrite resolves no
            // runner for it (R-I14).
            let runner_pins = self.runner_pins_files(rs, inputs).await;
            let kept = qualifying
                .into_iter()
                .zip(finished.sections)
                .map(|((credential, qualifying), sections)| KeptCredential {
                    credential,
                    sections,
                    qualifying,
                })
                .collect();
            teardown.files = RunFiles::keep(Kept {
                credentials: kept,
                merged: finished.merged,
                merge_dir: finished.merge_dir,
                res: self.presenters.reservations().clone(),
                runner_pins,
            })
            .map(Arc::new);
            // A live hold per qualifying credential, the timer's; one a
            // helper already made is shared (R-D2).
            if let Some(files) = teardown.files.clone() {
                for (_, credential) in files.rewritable() {
                    let Some(HeldCredential { rc, acquired, .. }) = credentials
                        .held
                        .iter()
                        .find(|h| h.rc.addr.format() == credential)
                    else {
                        continue;
                    };
                    teardown.live_credential(&rc.addr, || {
                        LiveCredential::new(
                            self,
                            &rc.addr,
                            &rc.def,
                            acquired.clone(),
                            &chain,
                            crate::engine::credential_refresh::Clock::new(self.wall_clock.clone()),
                            LiveRun::new(rs, Some(consumer), log, None),
                        )
                    });
                }
            }
            teardown.attach_files();
            teardown.arm(rs, consumer, self.refresh_timing);
        }
        Ok((finished.mounts, teardown))
    }

    /// The half of a presentation that needs the engine: open what the
    /// rendering names (the run's helper socket, a presenter's listener, the
    /// live hold both answer from), all owned by `slot.teardown`.
    /// Synchronous, writes no file and calls no presenter:
    /// [`ToRender::render`] does, holding no engine.
    fn prepare_presentation<'a>(
        self: &Arc<Self>,
        addr: &'a Addr,
        present: &'a Presentation,
        acquired: &'a Acquired,
        dir: &'a Path,
        deferred: &'a BTreeMap<String, String>,
        slot: HelperSlot<'_>,
    ) -> anyhow::Result<ToRender<'a>> {
        let qualify = slot.rewritable;
        let material = &acquired.material;
        let calls = present.calls()?;
        // R-I2: the expiry first. Material with none renders no dummy and
        // keeps nothing.
        let dummies = (qualify && material.expiry().is_some())
            .then(|| crate::engine::credential_presenter::dummy_materials(material));
        // R-I9: an environment variable whose value moves with material
        // expiring before `snapshot_by` is a snapshot the run reports. Found
        // by the same dummy renders, so a value derived from the material (a
        // `Basic` header, an escaped JSON blob) counts as well.
        let env_snapshot = slot
            .snapshot_by
            .zip(material.expiry())
            .is_some_and(|(by, expiry)| expiry < by);

        // Registered on the consumer's helper socket before anything that
        // might name it, because every helper document's argv points at it.
        // For every helper, a web-identity token file included: it calls nothing
        // back itself, but its presentation's templates may still name
        // `${helper:command}`/`${helper:args}`. Nothing is written to disk:
        // the socket answers from memory, for the run's life only (D6).
        // The helper's own presenter answers it: its component is the call's
        // and the argv's.
        let responder = calls.iter().find(|c| {
            c.helper == Some(c.component)
                && self
                    .presenter(c.component)
                    .is_ok_and(|p| p.declaration().responds)
        });
        // The run's one live hold, shared by its socket and its listener.
        // A consumer's run scrubs refreshed material from its log; a command
        // flight's own command holds no request (I-W1): served inside a
        // flight that holds a permit, its refreshes take none (D-W10).
        let make_live = || {
            let run = match &slot.owner {
                HelperOwner::Consumer(rs) => {
                    LiveRun::new(rs, slot.chain.consumer(), slot.log, None)
                }
                HelperOwner::Flight(_) => LiveRun::nested(),
                HelperOwner::SignIn(_) => LiveRun::sign_in(),
            };
            LiveCredential::new(
                self,
                addr,
                slot.def,
                acquired.clone(),
                slot.chain,
                crate::engine::credential_refresh::Clock::new(self.wall_clock.clone()),
                run,
            )
        };
        // With the socket's token for this credential and the component
        // that answers it, so a rendering that hands the target the helper
        // can be told apart from one that does not (`hands_helper`).
        let mut helper_token: Option<(String, &str)> = None;
        let helper = match (&present.helper, responder) {
            (Some(_), Some(call)) => {
                // A flight's refreshes are recorded on the flight (A4).
                let nested = match &slot.owner {
                    HelperOwner::Consumer(_) => None,
                    HelperOwner::Flight(answers) | HelperOwner::SignIn(answers) => {
                        Some(Arc::clone(answers))
                    }
                };
                let live = slot.teardown.live_credential(addr, make_live);
                let socket = slot.teardown.helper_socket(self)?;
                let token = socket.add(crate::engine::credential_socket::NewEntry {
                    addr: addr.clone(),
                    component: call.component.to_string(),
                    config: call.config.clone(),
                    live,
                    nested,
                });
                let call_helper = HelperCall {
                    command: helper_command()?,
                    args: vec![
                        AUTH_HELPER_SUBCOMMAND.to_string(),
                        call.component.to_string(),
                        "--socket".to_string(),
                        socket.path().to_string_lossy().into_owned(),
                        "--token".to_string(),
                        token.clone(),
                    ],
                };
                helper_token = Some((token, call.component));
                Some(call_helper)
            }
            _ => None,
        };
        // A presenter that serves a listener gets one for this credential,
        // opened before it renders, since its rendering names the address.
        // Like the socket, it answers from the run's live hold, for the
        // run's life only.
        let mut serving = Vec::new();
        for call in calls.iter().filter(|c| c.helper == Some(c.component)) {
            if let Some(decl) = self
                .presenter(call.component)?
                .declaration()
                .listener
                .clone()
            {
                serving.push((call, decl));
            }
        }
        let owner = crate::engine::credential_listener::listener_owner(
            addr,
            serving.iter().map(|(c, _)| c.component),
        )?;
        let listener: Option<(&str, hplugin::credential::ListenerHandle)> =
            match (owner, serving.pop()) {
                (Some(_), Some((call, decl))) => {
                    let live = slot.teardown.live_credential(addr, make_live);
                    let handle = slot.teardown.listen(
                        self,
                        crate::engine::credential_listener::NewListener {
                            addr: addr.clone(),
                            component: call.component.to_string(),
                            config: call.config.clone(),
                            headers: decl.headers,
                            body: decl.body,
                            unreachable_hint: decl.unreachable_hint,
                            live,
                        },
                    )?;
                    // Scrubbed like the material (I7): out of the consumer's
                    // failure record, failure slot and exec failure, not only
                    // its live log (the mount's `redact`, below).
                    if let (HelperOwner::Consumer(rs), Some(consumer)) =
                        (&slot.owner, slot.chain.consumer())
                    {
                        rs.add_scrub(consumer, [handle.secret.clone()]);
                    }
                    Some((call.component, handle))
                }
                _ => None,
            };
        Ok(ToRender {
            addr,
            material,
            present,
            dir,
            deferred,
            dummies,
            env_snapshot,
            helper,
            helper_token,
            listener,
        })
    }
}

/// `work`, or a cancel once `token` is one.
///
/// The token is asked first at every poll, so a presentation whose presenter
/// answers after its run was stopped is dropped there and writes nothing.
async fn unless_cancelled<T>(
    token: &hcore::hasync::StdCancellationToken,
    work: impl Future<Output = anyhow::Result<T>>,
) -> anyhow::Result<T> {
    tokio::select! {
        biased;
        () = hcore::hasync::Cancellable::cancelled(token) => {
            Err(hplugin::error::CancelledError.into())
        }
        out = work => out,
    }
}

/// A presentation ready to render ([`Engine::prepare_presentation`]): it
/// holds no engine, so a flight renders it without keeping one alive.
///
/// Its files go under `dir`, which the teardown it is rendered with already
/// owns: dropped at any await, what it wrote goes with that teardown.
struct ToRender<'a> {
    addr: &'a Addr,
    material: &'a Material,
    present: &'a Presentation,
    dir: &'a Path,
    deferred: &'a BTreeMap<String, String>,
    /// Set when the presentation is checked for what moves with its
    /// material (R-I2).
    dummies: Option<[Material; 2]>,
    env_snapshot: bool,
    helper: Option<HelperCall>,
    /// The helper socket's token for this credential, and the component
    /// that answers it.
    helper_token: Option<(String, &'a str)>,
    /// The component a listener was opened for, and what it is handed of it.
    listener: Option<(&'a str, hplugin::credential::ListenerHandle)>,
}

impl ToRender<'_> {
    /// Turn material plus a presentation into a mount, writing any files.
    ///
    /// Each of the presentation's presenter calls (`Presentation::calls`, in
    /// order) renders through its registered presenter, is checked against
    /// that presenter's declaration and is written by the host. Sections for
    /// a per-consumer document (a cloud CLI's profile, netrc machines) are
    /// kept on the result for [`finish_presented`] to merge with the
    /// consumer's other credentials.
    ///
    /// Each write follows a wait on a presenter, so a caller whose run can
    /// be stopped meanwhile awaits this through [`unless_cancelled`].
    async fn render(
        self,
        presenters: &PresenterRegistry,
        teardown: &mut CredentialTeardown,
    ) -> anyhow::Result<Presented> {
        let Self {
            addr,
            material,
            present,
            dir,
            deferred,
            dummies,
            env_snapshot,
            helper,
            helper_token,
            listener,
        } = self;
        let credential = addr.format();
        let mut snapshot_env: BTreeSet<String> = BTreeSet::new();
        let mut kept: Vec<RenderCall> = Vec::new();
        let mut first_bytes: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        // Files earlier presenters of this presentation wrote, for a kept
        // call's `earlier`.
        let mut presented_files: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut hands_the_helper = false;

        // Material files first; each presenter's own files join them, so a
        // later call (an `env` template, a web-identity token file) may name one.
        let mut files: BTreeMap<String, PathBuf> = material.files.clone();
        let mut written: BTreeMap<String, &str> = BTreeMap::new();
        let mut path_prefix: Vec<PathBuf> = Vec::new();
        let mut env: BTreeMap<String, String> = BTreeMap::new();
        let mut env_owner: BTreeMap<String, &str> = BTreeMap::new();
        let mut own_netrc = None;
        let mut sections = Vec::new();
        for call in present.calls()? {
            let component = call.component;
            let req = PresentRequest {
                credential: credential.clone(),
                package: addr.package.to_string(),
                material: material.clone(),
                config: call.config,
                deferred: deferred.clone(),
                dir: dir.to_path_buf(),
                files: files.clone(),
                helper: helper.clone(),
                listener: listener
                    .as_ref()
                    .filter(|(owner, _)| *owner == component)
                    .map(|(_, handle)| handle.clone()),
                credential_shims: BTreeMap::new(),
            };
            let presenter = presenters.get(component)?;
            let res = presenters.reservations();
            let rendered = presenter.render(res, &req).await?;
            hands_the_helper = hands_the_helper
                || helper_token
                    .as_ref()
                    .is_some_and(|(token, _)| hands_helper(&rendered, token));
            if let Some(dummies) = &dummies {
                let mut q = presenter
                    .qualify(res, &req, &rendered, dummies, env_snapshot)
                    .await;
                snapshot_env.append(&mut q.env);
                if !q.is_empty() {
                    let files_dir = presenter.files_dir(dir);
                    let mut files = Vec::with_capacity(q.files.len());
                    for name in q.files {
                        let path = files_dir.join(&name);
                        if let Some(body) = rendered.files.get(&name) {
                            first_bytes.push((path.clone(), body.clone()));
                        }
                        files.push((name, path));
                    }
                    kept.push(RenderCall {
                        presenter: Arc::clone(presenter),
                        config: req.config.clone(),
                        earlier: presented_files.clone(),
                        files,
                        sections: q.sections,
                        listener: req.listener.clone(),
                    });
                }
            }
            let out = presenter.write_rendered(&req, rendered)?;
            if dummies.is_some() {
                presented_files.extend(out.files.iter().map(|(n, p)| (n.clone(), p.clone())));
            }
            for (name, value) in out.env {
                // Two presenters of one credential must not silently shadow
                // each other: the same value is no conflict.
                if let Some(existing) = env.get(&name)
                    && *existing != value
                {
                    let other = env_owner.get(&name).copied().unwrap_or("?");
                    anyhow::bail!(
                        "credential {addr}: `{name}` is set both by {} and by {}. One would \
                         shadow the other — drop it from `env`, or use a different variable",
                        presenter_role(other),
                        presenter_role(component),
                    );
                }
                env_owner.insert(name.clone(), component);
                env.insert(name, value);
            }
            for (name, path) in out.files {
                if let Some(other) = written.insert(name.clone(), component) {
                    anyhow::bail!(
                        "credential {addr}: the file `{name}` is written both by {} and by {}",
                        presenter_role(other),
                        presenter_role(component),
                    );
                }
                files.insert(name, path);
            }
            if let Some(bin) = out.shim_dir
                && !path_prefix.contains(&bin)
            {
                path_prefix.push(bin);
            }
            if out.netrc.is_some() {
                own_netrc = out.netrc;
            }
            if !out.sections.is_empty() {
                sections.push((component.to_string(), out.sections));
            }
        }
        if hands_the_helper && let (Some((_, component)), Some(call)) = (&helper_token, &helper) {
            teardown.helper_uses.push(HelperUse {
                credential: addr.clone(),
                component: (*component).to_string(),
                command: call.command.clone(),
            });
        }

        let mount = CredentialMount {
            addr: addr.clone(),
            env,
            path_prefix,
            // Every material *field*, whether or not this presentation uses it —
            // so a credential that presents only `${access_key_id}` still scrubs
            // its session token, which is the value a build step is most likely
            // to echo.
            //
            // File-backed material is deliberately **not** here. A path is not a
            // secret and redacting it would mangle ordinary output; what is in
            // the file is the file's problem, and files are `0600` inside a
            // sandbox that is deleted at run end. The stated consequence is that
            // a target which `cat`s its own cluster config puts that token in
            // `log.txt` — see `docs/CREDENTIALS.md`, "Redaction".
            //
            // The floor is applied here so a driver receives only what it can
            // safely scrub.
            redact: mount_redact(material, listener.as_ref().map(|(_, h)| h)),
            netrc: own_netrc,
        };
        let qualifying = (!kept.is_empty()).then(|| Qualifying {
            inputs: RenderInputs {
                package: addr.package.to_string(),
                dir: dir.to_path_buf(),
                deferred: deferred.clone(),
                helper,
                calls: kept,
            },
            written: first_bytes,
        });
        Ok(Presented {
            mount,
            sections,
            qualifying,
            snapshot_env,
        })
    }
}

impl Engine {
    /// Drop every credential this process has acquired. `heph auth logout`.
    pub fn forget_credentials(&self) {
        self.credential_cache.clear();
    }

    /// Drop everything held for one credential, and everything derived under
    /// it, in this process and on disk. `heph auth login --force` and `heph
    /// auth logout <addr>`. Returns what the disk tier held: a fresh `heph`
    /// holds nothing in its process tier.
    pub fn forget_credential(
        &self,
        addr: &Addr,
    ) -> anyhow::Result<crate::engine::credential_store::Forgotten> {
        let addr = addr.format();
        self.credential_cache.forget(&addr);
        self.credential_store()
            .forget(&addr)
            .with_context(|| format!("forget credential {addr}"))
    }

    /// Test-only: every credential flight in the air in this process.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_flights_for_test(&self) -> usize {
        self.credential_cache
            .cells
            .lock()
            .values()
            .map(|c| c.flights.len())
            .sum()
    }

    /// Test-only: the waiters attached to `addr`'s flights, under every
    /// parent identity.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_waiters_for_test(&self, addr: &Addr) -> usize {
        self.credential_cache
            .cells_of(&addr.format())
            .iter()
            .map(|c| c.flights.waiters())
            .sum()
    }

    /// `W` (D-W19): what a refresh waits on another process's credential
    /// lock (D33), and the remote cache client's whole refresh wait.
    pub(crate) fn lapse_lock_wait(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.lapse_lock_wait
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Test-only: set this engine's `W` (D-W19), so a test shrinks the bound
    /// rather than sleeping through 20s.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_lapse_lock_wait_for_test(&self, w: std::time::Duration) {
        self.lapse_lock_wait.store(
            u64::try_from(w.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// The permits this engine's top-level refreshes take
    /// ([`PermitClass::TopLevel`]): the process's, unless a test set its own.
    pub(crate) fn refresh_permits(&self) -> Arc<tokio::sync::Semaphore> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(p) = &*self.refresh_permits.lock() {
            return Arc::clone(p);
        }
        crate::engine::live_credential::refresh_cli()
    }

    /// Test-only: give this engine `n` permits of its own in place of the
    /// process's [`REFRESH_CLI_MAX`], and return them, so a test holds
    /// every one and reads how many are free. A second call replaces them
    /// for every permit taken after it; a permit taken before goes back to
    /// the semaphore it came from.
    ///
    /// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_refresh_permits_for_test(&self, n: usize) -> Arc<tokio::sync::Semaphore> {
        let permits = Arc::new(tokio::sync::Semaphore::new(n));
        *self.refresh_permits.lock() = Some(Arc::clone(&permits));
        permits
    }

    /// Test-only: the furthest phase of `addr`'s flights, if any is in the air.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_phase_for_test(
        &self,
        addr: &Addr,
    ) -> Option<crate::engine::credential_flight::Phase> {
        self.credential_cache
            .cells_of(&addr.format())
            .iter()
            .filter_map(|c| c.flights.phase())
            .max_by_key(|p| *p as u8)
    }

    /// Test-only: how many phase-B walks this engine ran (T24).
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_walks_for_test(&self) -> usize {
        self.credential_walks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only: run `hook` inside every producer flight, after
    /// `lock_target(P)` and before `execute(P)`, on the flight's engine and
    /// owner state.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_producer_flight_hook_for_test(&self, hook: ProducerFlightHook) {
        *self.producer_flight_hook.lock() = Some(hook);
    }

    fn credential_store(&self) -> CredentialStore {
        CredentialStore::new(&self.home)
    }

    /// Start the store's sweep ([`CredentialStore::sweep`]) the first time
    /// this engine reaches the disk tier, and return at once.
    ///
    /// An entry nothing will ask for again (a key whose declaration changed,
    /// or one a since-fixed chain wrote) would otherwise stay on disk until
    /// `heph auth logout`. The sweep runs in a blocking task the build never
    /// awaits, so it costs the run nothing, and it cannot deadlock: it takes
    /// each key's acquisition lock with `try_write` and skips a key whose lock
    /// is held, so it never waits on anything, while an acquisition that finds
    /// a key's lock held by the sweep waits only for one entry's read and
    /// removal. It holds the lock and the store's path, not the engine.
    fn sweep_credential_store_once(&self) {
        self.credential_store_swept.call_once(|| {
            let store = self.credential_store();
            let lock = Arc::clone(&self.credential_lock);
            let now = self.wall_clock.now();
            drop(tokio::task::spawn_blocking(move || {
                let swept = store.sweep(now, |key| lock.try_write(key));
                tracing::debug!(
                    entries = swept.entries,
                    orphan_files = swept.orphan_files,
                    temps = swept.temps,
                    "swept the credential store"
                );
            }));
        });
    }

    /// A source's env digest (D22), keyed with this home's secret: what a
    /// resolution key folds in, so no key says anything about the values.
    pub(crate) fn keyed_env_digest(&self, digest: &str) -> String {
        use crate::engine::credential_env_key as k;
        let key = self
            .credential_env_key
            .get_or_init(|| k::load_or_create(&self.home));
        k::keyed_digest(key, digest)
    }

    /// What a source passing host variables to its command (`pass_env`)
    /// adds to its resolution key's parents: `pass-env:` and the digest of
    /// the values it passes, keyed as an env digest is. So an entry filed
    /// under one value (a profile, a config directory) is never served under
    /// another, and set and unset differ. Unlike an env digest's material,
    /// it is stored: the values select it, they are not it. `None` for a
    /// source that passes none, whose key is what it always was.
    pub(crate) fn pass_env_parent(&self, source: &SourceDecl) -> Option<String> {
        source
            .pass_env_digest(host_env)
            .map(|digest| format!("pass-env:{}", self.keyed_env_digest(&digest)))
    }

    /// The cross-process acquisition lock for one resolution key.
    ///
    /// Two concurrent `heph` invocations must not both drive an interactive
    /// vendor CLI for the same credential — that is two browser windows and two
    /// sessions where the user asked for one.
    async fn credential_lock_guard(
        self: &Arc<Self>,
        key: &str,
    ) -> anyhow::Result<Box<dyn std::any::Any + Send>> {
        self.credential_lock.write(key).await
    }
}

/// The cross-process acquisition lock, keyed by resolution key.
///
/// A [`KeyedFileLock`](crate::engine::keyed_file_lock::KeyedFileLock) taken only
/// for write, over `<home>/lock/auth/<key>.auth.lock`: acquisition is never a
/// shared operation, so the read half would buy nothing. Its whole job is to stop
/// two concurrent `heph` invocations both driving an interactive vendor CLI for
/// the same credential — which is two browser windows and two sessions where the
/// user asked for one.
pub struct CredentialLock(crate::engine::keyed_file_lock::KeyedFileLock);

impl CredentialLock {
    pub fn new(backend: crate::engine::result_lock::LockBackend, dir: PathBuf) -> Self {
        Self(crate::engine::keyed_file_lock::KeyedFileLock::new(
            backend,
            dir,
            ".auth.lock",
        ))
    }

    /// Take the exclusive guard for `key`. Type-erased: this code only ever holds
    /// and drops it.
    pub async fn write(&self, key: &str) -> anyhow::Result<Box<dyn std::any::Any + Send>> {
        // Deliberately not cancellable-scoped: an acquisition already in flight
        // in another process is what this waits on, and abandoning the wait would
        // just start a second one.
        let ct = hcore::hasync::StdCancellationToken::new();
        self.0.write(key.to_string(), &ct).await
    }

    /// Take the exclusive guard for `key` if it is free; `None`, without
    /// waiting, while an acquisition anywhere holds it. The store's sweep
    /// takes this, so it never waits on a build.
    pub fn try_write(&self, key: &str) -> anyhow::Result<Option<Box<dyn std::any::Any + Send>>> {
        self.0.try_write(key.to_string())
    }
}

/// Where a helper presentation registers itself: the consumer run's
/// teardown, which owns its helper socket, plus what a refresh and the cell
/// lookup need.
///
/// **Why the socket answers from the source the host chose.** A helper runs
/// inside the *target's* sandbox, where the environment is cleared, `PATH` is
/// the sandbox's, and there is no `HOME` — so a helper that re-walked the chain
/// would probe a different environment and could pick a *different source*,
/// silently acquiring a different identity than the one the host chose. On a
/// CI runner that is concretely: the host wins on
/// the CI provider's identity-token source, the callback finds no OIDC endpoint in the sandbox,
/// falls to `exec(cloud)`, and the build runs against whatever ambient identity
/// the runner happened to have. So the helper resolves nothing: it asks the
/// host, which answers from the material it presented and refreshes only from
/// the *index of the winning source*.
/// A credential whose rendering hands the target the helper: the run's
/// process calls back into the helper socket, by running `command`.
#[derive(Debug)]
struct HelperUse {
    credential: Addr,
    /// The presenter that answers it on the socket.
    component: String,
    command: PathBuf,
}

/// One endpoint on this host a run's process has to reach, and what it
/// serves ([`CredentialTeardown::client_endpoints`]).
#[derive(Debug)]
pub(crate) struct ClientNeed<'a> {
    pub(crate) credential: &'a Addr,
    pub(crate) component: &'a str,
    pub(crate) endpoint: hexecrunner::client::ClientEndpoint,
    /// The presenter's remedy for a consumer that cannot reach it; empty
    /// when it declared none.
    pub(crate) hint: &'a str,
}

/// Whether `rendered` hands the target the helper registered on the socket
/// under `token`: a shim (which calls the helper), or the token in an
/// environment value, a file's bytes or a merged section's entry. Every
/// rendering that names the helper's argv (`${helper:args}`) carries the
/// token; one that registers a helper and never names it (a web-identity
/// token file, which calls nothing back) does not, and its run needs no route
/// to the socket.
fn hands_helper(rendered: &hplugin::credential::Rendered, token: &str) -> bool {
    if token.is_empty() {
        return !rendered.shims.is_empty();
    }
    let needle = token.as_bytes();
    !rendered.shims.is_empty()
        || rendered.env.values().any(|v| v.contains(token))
        || rendered
            .files
            .values()
            .any(|b| b.windows(needle.len()).any(|w| w == needle))
        || rendered
            .sections
            .iter()
            .flat_map(|s| &s.entries)
            .any(|(_, v)| v.contains(token))
}

pub(crate) struct HelperSlot<'a> {
    /// Who the presentation is for, which a refresh through the socket
    /// answers to.
    pub(crate) owner: HelperOwner,
    pub(crate) teardown: &'a mut CredentialTeardown,
    /// The chain the material was acquired under, which names its cache cell.
    pub(crate) chain: &'a Chain,
    /// The declaration the material was acquired from: a refresh re-runs
    /// the chosen source as it declared it (R-I5).
    pub(crate) def: &'a CredentialDef,
    /// The consumer's live log, which refreshed material is scrubbed from
    /// (`None` without log capture, or for a credential command, whose
    /// output is material).
    pub(crate) log: Option<&'a Arc<crate::engine::run_log::RunLog>>,
    /// Whether the presentation is a target's run, whose files are
    /// rewritten before expiry when they qualify (R-I2). A credential
    /// command's presentation lives only as long as the command: it keeps
    /// nothing and renders no dummy.
    pub(crate) rewritable: bool,
    /// A target's run only: material expiring before this is checked for
    /// environment variables holding it (R-I9). `None` checks nothing.
    pub(crate) snapshot_by: Option<SystemTime>,
}

/// Who a helper socket's presentations are for.
#[derive(Clone)]
pub(crate) enum HelperOwner {
    /// A consumer's run: a refresh stops with its request.
    Consumer(Arc<RequestState>),
    /// A command flight's own command, which holds no request (I-W1): a
    /// refresh is recorded on the flight (A4) and stops only when its wait
    /// is dropped, with the socket.
    Flight(Arc<crate::engine::credential_flight::NestedAnswers>),
    /// A sign-in's own command (`heph auth login`), run under its state's
    /// lock: recorded as a flight's is, and never refreshed
    /// ([`CannotRefresh::DuringSignIn`]).
    SignIn(Arc<crate::engine::credential_flight::NestedAnswers>),
}

/// The engine, as the helper socket sees it.
///
/// It holds the engine weakly: a command flight's socket must not keep the
/// engine alive (§10 A2).
struct EngineHelperHost {
    engine: std::sync::Weak<Engine>,
}

impl EngineHelperHost {
    fn engine(&self) -> anyhow::Result<Arc<Engine>> {
        self.engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the engine shut down"))
    }

    /// The presenter on its own: the engine is let go before anything waits
    /// on it.
    fn presenter(&self, component: &str) -> anyhow::Result<Arc<RegisteredPresenter>> {
        Ok(Arc::clone(self.engine()?.presenter(component)?))
    }
}

#[async_trait::async_trait]
impl crate::engine::credential_socket::HelperHost for EngineHelperHost {
    fn reads_request(&self, component: &str) -> anyhow::Result<bool> {
        Ok(self
            .engine()?
            .presenter(component)?
            .declaration()
            .reads_request)
    }

    async fn respond(
        &self,
        component: &str,
        req: &hplugin::credential::RespondRequest,
    ) -> anyhow::Result<Vec<u8>> {
        self.presenter(component)?.respond(req).await
    }
}

#[async_trait::async_trait]
impl crate::engine::credential_listener::ListenerHost for EngineHelperHost {
    async fn admit(
        &self,
        component: &str,
        req: &hplugin::credential::ServeRequest,
    ) -> anyhow::Result<hplugin::credential::Admission> {
        self.presenter(component)?.admit(req).await
    }

    async fn serve(
        &self,
        component: &str,
        req: &hplugin::credential::ServeRequest,
    ) -> anyhow::Result<hplugin::credential::ServeResponse> {
        self.presenter(component)?.serve(req).await
    }
}

/// `heph __auth-helper` — the hidden subcommand a tool calls back into.
///
/// Parsed before the argument parser, since its argv and stdin belong to the
/// calling tool rather than to heph.
pub const AUTH_HELPER_SUBCOMMAND: &str = "__auth-helper";

/// Deletes a run's presented credential files.
///
/// Fires whatever the outcome. A failed target's sandbox can be kept for
/// inspection (`--keep-failed-sandboxes`), and also lives on while its failure
/// slot is filled; its log is what makes it useful, not the token.
///
/// It also owns the run's helper socket, when a credential is presented
/// through a helper: the engine frame around the run holds this guard, so the
/// socket closes and its file is unlinked when the run exits, is cancelled or
/// is abandoned on a timeout (D26). Each listener a presenter declared
/// (`credential_listener`) is held the same way, and closed with the socket.
///
/// When the run's files are rewritten before expiry, it also owns the run's
/// [`RunFiles`]: teardown marks them closed, waits for a write in progress,
/// then removes the directories, so a rewrite lands wholly before the
/// removal or not at all (R-I1, R-I4).
///
/// The engine [`close`](Self::close)s it at the end of a run, in this order:
/// the refresh-ahead task stops (its `stopped` event is the run's last),
/// the socket closes, the live holds close, the files are closed, which
/// drops the presenter call a rewrite is in, and then they are removed on
/// the blocking pool, once a rewrite already writing has finished. No
/// runtime worker waits for that one.
/// Dropped without `close` (the run's future was abandoned), it does the
/// same with the removal detached: it still happens, after the drop.
pub struct CredentialTeardown {
    dirs: Vec<PathBuf>,
    socket: Option<crate::engine::credential_socket::HelperSocket>,
    /// One per credential presented through a presenter's listener: empty,
    /// and so unallocated, for a run that has none. Closed with the socket.
    listeners: Vec<crate::engine::credential_listener::CredentialListener>,
    /// One per credential whose rendering hands the target the helper
    /// (`hands_helper`): what the run's runner is asked to reach. A helper
    /// registered on the socket but named nowhere the target reads (a
    /// web-identity token file) is not here. Empty, and so unallocated, for a run with
    /// none.
    helper_uses: Vec<HelperUse>,
    files: Option<Arc<RunFiles>>,
    /// The run's live holds, one per credential (R-D2), built on first use:
    /// empty, and so unallocated, for a run that needs none (R-I14).
    /// Closed at teardown, after the socket.
    live: Vec<Arc<LiveCredential>>,
    /// The run's refresh-ahead task, when a credential qualified (R-I14):
    /// stopped first at teardown, before the files are closed (R-I1).
    refresher: Option<crate::engine::credential_refresh::RunRefresher>,
    /// The per-address sandbox claim the run was presented under: a
    /// removal that runs after the run (an abandoned one's) removes nothing
    /// once a later run of the address has claimed the path. `None` for a
    /// directory no other run reuses (an invocation's, a source command's).
    claim: Option<SandboxClaim>,
}

/// A per-address sandbox directory and the generation a run claimed it as
/// (`sandbox_cleaner::generation`).
#[derive(Debug)]
struct SandboxClaim {
    dir: PathBuf,
    generation: u64,
}

/// What tearing a run's credentials down leaves to the blocking pool:
/// closing its rewritable files, then removing its directories.
///
/// Runs once, from [`finish`](Self::finish) or, when it is dropped unrun
/// (a runtime shutting down drops a queued task), inline from its drop: a
/// removal is never skipped.
struct FilesRemoval {
    dirs: Vec<PathBuf>,
    files: Option<Arc<RunFiles>>,
    claim: Option<SandboxClaim>,
}

impl FilesRemoval {
    fn is_empty(&self) -> bool {
        self.dirs.is_empty() && self.files.is_none()
    }

    /// Blocking: may wait on the files' mutex for a rewrite that is writing,
    /// never for one whose presenter is asked.
    fn finish(mut self) {
        self.run();
    }

    fn run(&mut self) {
        // The files' mutex first: a rewrite writing under it finishes, and
        // one that takes it after sees `closed` and writes nothing (R-I4).
        // Released before the removal: nothing writes from here on, and the
        // rewrite never creates a directory, so none comes back.
        if let Some(files) = self.files.take() {
            files.close_blocking();
        }
        let dirs = std::mem::take(&mut self.dirs);
        if dirs.is_empty() {
            return;
        }
        let remove = move || {
            for dir in dirs {
                drop(std::fs::remove_dir_all(dir));
            }
            Ok(())
        };
        // Lock order: the path's walk lock alone; the files' mutex is not
        // held here, and no rewrite takes the walk lock.
        let removed = match self.claim.take() {
            Some(c) => crate::engine::sandbox_cleaner::generation::run_if_current(
                &c.dir,
                c.generation,
                "credential files removal",
                remove,
            ),
            None => remove(),
        };
        drop(removed);
    }
}

impl Drop for FilesRemoval {
    fn drop(&mut self) {
        self.run();
    }
}

impl CredentialTeardown {
    /// A run with no credentials: allocates nothing (R-I14).
    pub(crate) fn none() -> Self {
        Self {
            dirs: Vec::new(),
            socket: None,
            listeners: Vec::new(),
            helper_uses: Vec::new(),
            files: None,
            live: Vec::new(),
            refresher: None,
            claim: None,
        }
    }

    pub(crate) fn at(dir: PathBuf) -> Self {
        Self {
            dirs: vec![dir],
            socket: None,
            listeners: Vec::new(),
            helper_uses: Vec::new(),
            files: None,
            live: Vec::new(),
            refresher: None,
            claim: None,
        }
    }

    /// Tear the run's credentials down and wait for its files to be
    /// removed, the removal on the blocking pool. Dropping this future
    /// mid-way does not stop the removal.
    pub(crate) async fn close(mut self) {
        let removal = self.stop();
        if removal.is_empty() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            // A task of its own, so the removal outlives this future.
            Ok(handle) => {
                let joined = handle
                    .spawn(hcore::blocking::run(move || removal.finish()))
                    .await;
                if let Err(e) = joined
                    && let Ok(panic) = e.try_into_panic()
                {
                    std::panic::resume_unwind(panic);
                }
            }
            Err(_) => removal.finish(),
        }
    }

    /// Every step of teardown but the removal, which is returned: the
    /// timer, the socket, the live holds, the files' presenter calls. None
    /// of them waits on anything.
    fn stop(&mut self) -> FilesRemoval {
        // The timer first: its `stopped` event is the run's last, and it
        // starts no rewrite after (R-I1). A refresh in flight is the cell's;
        // the run only stops waiting on it.
        if let Some(r) = self.refresher.take() {
            r.stop();
        }
        // Then the socket and the listeners: no new request is answered
        // once teardown begins (a listener refuses at once; its connections
        // are aborted at their next poll, one answer already being written
        // excepted).
        drop(self.socket.take());
        self.listeners.clear();
        // Then the live holds: a refresh still in flight holds and scrubs
        // plugin logs only (R-I16).
        for live in &self.live {
            live.close();
        }
        // Then the files, before their removal is queued: this drops the
        // presenter call a rewrite is in, and with it gives back the slot of
        // the blocking pool the removal may need.
        if let Some(files) = &self.files {
            files.close();
        }
        FilesRemoval {
            dirs: std::mem::take(&mut self.dirs),
            files: self.files.take(),
            claim: self.claim.take(),
        }
    }

    /// [`Self::none`], for `tests/teardown_alloc.rs`: the one test that
    /// counts allocations needs its own binary and global allocator.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn none_for_tests() -> Self {
        Self::none()
    }

    /// [`Self::arm`], for `tests/teardown_alloc.rs`.
    #[cfg(feature = "test-support")]
    #[doc(hidden)]
    pub fn arm_for_tests(
        &mut self,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        timing: crate::engine::credential_refresh::Timing,
    ) {
        self.arm(rs, consumer, timing);
    }

    /// Whether a refresh-ahead task was armed for the run.
    pub fn is_armed(&self) -> bool {
        self.refresher.is_some()
    }

    /// `e`, the run's failure, with a hint per credential whose refresh
    /// ahead failed and was not mended since (R-I8).
    pub(crate) fn with_refresh_hints(&self, e: anyhow::Error, now: SystemTime) -> anyhow::Error {
        let Some(r) = &self.refresher else {
            return e;
        };
        let e = e.context(hplugin::diagnostic::RefreshEventsFrame(r.emitted()));
        let hints = r.failure_hints(now);
        if hints.is_empty() {
            return e;
        }
        e.context(hplugin::diagnostic::HintFrame(hints))
    }

    /// Arm the run's refresh-ahead task over every live hold that kept
    /// rewritable files: none, and no task, when nothing qualified (R-I14).
    fn arm(
        &mut self,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        timing: crate::engine::credential_refresh::Timing,
    ) {
        let Some(files) = &self.files else {
            return;
        };
        let held: Vec<(Arc<LiveCredential>, Vec<String>)> = files
            .rewritable()
            .into_iter()
            .filter_map(|(index, credential)| {
                let live = self.live.iter().find(|l| l.addr().format() == credential)?;
                Some((Arc::clone(live), files.file_names(index)))
            })
            .collect();
        if held.is_empty() {
            return;
        }
        self.refresher =
            crate::engine::credential_refresh::RunRefresher::arm(rs, consumer, held, timing);
    }

    /// The run's live hold on `addr`, built from `make` on first use: the
    /// socket and the run's timer share one per credential.
    fn live_credential(
        &mut self,
        addr: &Addr,
        make: impl FnOnce() -> Arc<LiveCredential>,
    ) -> Arc<LiveCredential> {
        if let Some(live) = self.live.iter().find(|l| l.addr() == addr) {
            return Arc::clone(live);
        }
        let live = make();
        self.live.push(Arc::clone(&live));
        live
    }

    /// Hand each live hold whose credential kept rewritable files its index
    /// in them, once the run's files are kept.
    fn attach_files(&self) {
        let Some(files) = &self.files else {
            return;
        };
        if self.live.is_empty() {
            return;
        }
        for (index, credential) in files.rewritable() {
            if let Some(live) = self.live.iter().find(|l| l.addr().format() == credential) {
                live.attach_files(Arc::clone(files), index);
            }
        }
    }

    /// The run's rewritable files, created on first use: a run with no
    /// qualifying file has none (R-I14).
    pub fn run_files(&mut self) -> &Arc<RunFiles> {
        self.files.get_or_insert_with(Arc::default)
    }

    /// The run's rewritable files, when any of its credentials qualified
    /// (R-I2): what a refresher is armed over. `None` arms nothing (R-I14).
    pub fn files(&self) -> Option<&Arc<RunFiles>> {
        self.files.as_ref()
    }

    /// The run's helper socket, bound on first use: a run whose credentials
    /// present no helper opens none.
    fn helper_socket(
        &mut self,
        engine: &Arc<Engine>,
    ) -> anyhow::Result<&crate::engine::credential_socket::HelperSocket> {
        if self.socket.is_none() {
            let host = Arc::new(EngineHelperHost {
                engine: Arc::downgrade(engine),
            });
            self.socket = Some(crate::engine::credential_socket::HelperSocket::bind(
                Path::new(hexecrunner::session::SOCKET_ROOT),
                host,
            )?);
        }
        self.socket
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("the helper socket was not bound"))
    }

    /// Open a listener for one credential's presentation, held until the
    /// run's frame lets go; returns what the presenter is handed of it.
    fn listen(
        &mut self,
        engine: &Arc<Engine>,
        new: crate::engine::credential_listener::NewListener,
    ) -> anyhow::Result<hplugin::credential::ListenerHandle> {
        self.listen_with(
            new,
            Arc::new(EngineHelperHost {
                engine: Arc::downgrade(engine),
            }),
        )
    }

    /// [`listen`](Self::listen), answered through `host`.
    pub(crate) fn listen_with(
        &mut self,
        new: crate::engine::credential_listener::NewListener,
        host: Arc<dyn crate::engine::credential_listener::ListenerHost>,
    ) -> anyhow::Result<hplugin::credential::ListenerHandle> {
        let listener = crate::engine::credential_listener::CredentialListener::bind(new, host)?;
        let handle = listener.handle();
        self.listeners.push(listener);
        Ok(handle)
    }

    /// Every endpoint on this host a process in the run has to reach: each
    /// listener, and the helper socket once per credential whose rendering
    /// hands the target the helper. With the credential and the presenter
    /// component each serves, and the presenter's remedy (empty for the
    /// helper, which declares none).
    pub(crate) fn client_endpoints(&self) -> Vec<ClientNeed<'_>> {
        let mut out = Vec::with_capacity(self.listeners.len() + self.helper_uses.len());
        for l in &self.listeners {
            out.push(ClientNeed {
                credential: l.credential(),
                component: l.component(),
                endpoint: hexecrunner::client::ClientEndpoint::Loopback(l.local()),
                hint: l.unreachable_hint(),
            });
        }
        if let Some(socket) = &self.socket {
            for u in &self.helper_uses {
                out.push(ClientNeed {
                    credential: &u.credential,
                    component: &u.component,
                    endpoint: hexecrunner::client::ClientEndpoint::HelperSocket {
                        path: socket.path().to_path_buf(),
                        command: u.command.clone(),
                    },
                    hint: "",
                });
            }
        }
        out
    }

    /// Claim a fresh, uniquely-named private directory under `root`, owned by
    /// this guard.
    ///
    /// Unique per call rather than keyed on anything: two acquisitions of the
    /// same credential resolve to the same key, and a shared directory means one
    /// teardown deletes files another subprocess is still reading.
    fn add_under(&mut self, root: &Path) -> anyhow::Result<PathBuf> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let dir = root.join("acquire").join(format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        crate::engine::credential_store::ensure_private_dir(&dir)?;
        self.dirs.push(dir.clone());
        Ok(dir)
    }
}

/// The teardown of a run that was not [`close`](CredentialTeardown::close)d:
/// its future was abandoned, or a step before `close` failed. The same
/// steps, with the removal detached onto the blocking pool when this runs
/// on a runtime worker, and done inline anywhere else (a blocking job, no
/// runtime).
impl Drop for CredentialTeardown {
    fn drop(&mut self) {
        let removal = self.stop();
        if removal.is_empty() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            Ok(handle) if !hcore::blocking::in_blocking_job() => {
                drop(handle.spawn(hcore::blocking::run(move || removal.finish())));
            }
            _ => removal.finish(),
        }
    }
}

/// Why a presented file stays the snapshot the run started with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotReason {
    /// The rename over it was refused with `EBUSY`: a runner bind-mounted
    /// this one file, so its reader holds the old inode (R-E3).
    FilePinned,
}

/// One credential's part of a run's rewritable files (R-D9).
///
/// A credential that qualifies (R-I2) keeps its render inputs. One that does
/// not is here only when it shares a merged document (a netrc, a cloud
/// CLI's config) with one that does, and then keeps only its sections of that
/// document, which the re-merge needs: never its presentation or its
/// deferred values.
#[derive(Default)]
pub struct CredentialFiles {
    /// The credential's address, as presented.
    pub credential: String,
    /// The sections it contributed to the merged documents a rewrite
    /// re-merges, by presenter component.
    pub sections: Vec<(String, Vec<ConfigSection>)>,
    /// What re-rendering it needs: `None` when it does not qualify. Shared,
    /// so a rewrite reads it after letting the files' mutex go.
    pub(crate) inputs: Option<Arc<RenderInputs>>,
    /// The number of the rewrite its kept sections and files are from: 0
    /// for its first presentation. A lower one lands nothing.
    landed: u64,
}

/// Names only: a section's entries hold material (a netrc password).
impl std::fmt::Debug for CredentialFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CredentialFiles")
            .field("credential", &self.credential)
            .field(
                "sections",
                &self.sections.iter().map(|(c, _)| c).collect::<Vec<_>>(),
            )
            .field("inputs", &self.inputs)
            .finish()
    }
}

impl CredentialFiles {
    /// Whether it keeps what re-rendering it needs: it qualified (R-I2).
    pub fn rewritable(&self) -> bool {
        self.inputs.is_some()
    }
}

/// What re-rendering a qualifying credential needs (R-I2): retained only for
/// a credential with a file whose bytes move with its material.
pub(crate) struct RenderInputs {
    /// The declaring package, as the presenters were handed it.
    package: String,
    /// The credential's presentation directory.
    dir: PathBuf,
    /// The deferred values its declaration names, as resolved at
    /// presentation: a rewrite resolves nothing.
    deferred: BTreeMap<String, String>,
    helper: Option<HelperCall>,
    /// Only the calls something of which qualifies, in presentation order.
    calls: Vec<RenderCall>,
}

/// Names only: deferred values and the helper's token are not secrets, but
/// nothing here needs them shown either.
impl std::fmt::Debug for RenderInputs {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderInputs")
            .field("dir", &self.dir)
            .field(
                "calls",
                &self
                    .calls
                    .iter()
                    .map(|c| c.presenter.component())
                    .collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

/// One presenter call of a qualifying credential, kept to re-render it.
pub(crate) struct RenderCall {
    presenter: Arc<RegisteredPresenter>,
    config: serde_json::Value,
    /// The files earlier calls of the same presentation wrote, name → path:
    /// with the new material's own files, its `PresentRequest::files`.
    earlier: BTreeMap<String, PathBuf>,
    /// Its qualifying files, name → path.
    files: Vec<(String, PathBuf)>,
    /// Whether its sections of a merged document qualify.
    sections: bool,
    /// Its listener, when it has one: a re-render names the same one.
    listener: Option<hplugin::credential::ListenerHandle>,
}

/// One merged document a rewrite re-merges: a presenter's merge of every
/// contributing credential's sections, written into the consumer's
/// directory.
struct MergedDoc {
    presenter: Arc<RegisteredPresenter>,
    dir: PathBuf,
    /// Indices into [`RunFilesState::credentials`], in the order the first
    /// merge took them.
    contributors: Vec<usize>,
    /// Every file the merge wrote, name → path.
    files: Vec<(String, PathBuf)>,
}

/// A re-render a rewrite refused to write: the presenter failed, or no
/// longer rendered a file it rendered at first. The old files stay
/// (R-D3, `failed{render_failed}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderFailed {
    /// The credential's address.
    pub credential: String,
    /// The presenter component that failed.
    pub presenter: String,
    /// The file it failed for, when it is one.
    pub file: Option<String>,
}

impl std::fmt::Display for RenderFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "rewrite credential {} through `{}`",
            self.credential, self.presenter
        )?;
        if let Some(file) = &self.file {
            write!(f, ": it no longer renders `{file}`")?;
        }
        Ok(())
    }
}

impl std::error::Error for RenderFailed {}

/// What a [`RunFiles`] write did.
#[derive(Debug, PartialEq, Eq)]
pub enum FilesWritten {
    /// Teardown came first: nothing was updated or written (R-I4).
    Closed,
    /// The files were renamed into place, one by one in path order (R-E2).
    Written {
        /// The files replaced.
        replaced: Vec<PathBuf>,
        /// Files this write found it cannot replace. Each is reported once
        /// and never rewritten again.
        snapshot_only: Vec<(PathBuf, SnapshotReason)>,
        /// The run's exec runner keeps the files the target started with
        /// (R-E3): what was replaced never reaches it.
        runner_pins: bool,
    },
}

/// How long the presenters of one rewrite of a credential's files have to
/// answer, all together. Past it the rewrite fails ([`RenderFailed`]) and
/// the old files stay.
const RENDER_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// How often a rewrite merges its documents again because another
/// credential's rewrite changed what they are merged from. Each time takes
/// another rewrite that landed meanwhile, so nothing real comes near it: it
/// is what ends two that keep changing under each other.
const MERGE_ROUNDS: usize = 16;

/// A run's presented files that are rewritten before their material expires,
/// with what re-rendering them needs (R-D9).
///
/// One per run, shared by every qualifying credential of it, so that two
/// credentials of one consumer refreshing together cannot lose each other's
/// netrc or cloud-config section: what a document was merged from is
/// compared with what every contributor keeps, and the document written,
/// under one hold of `state`'s mutex (R-I4). The presenters are asked before
/// that, with no lock held, so a slow one holds up neither another
/// credential's rewrite nor the run's teardown.
///
/// Lock order: `LiveCredential::adopting`, then `state`, which is a leaf.
/// Under it there is only comparing sections and file IO: never a presenter,
/// never an `.await`, and no other lock.
#[derive(Default)]
pub struct RunFiles {
    /// Cancelled when the run ends, without the mutex: it drops the
    /// presenter call a rewrite is in, and no rewrite starts another. A
    /// rewrite asks it again under the mutex before it writes, and teardown
    /// takes the mutex once after cancelling it, so a write that began goes
    /// first and none begins later (R-I4).
    closed: hcore::hasync::StdCancellationToken,
    /// The last number given to a rewrite ([`rerender`](Self::rerender)).
    rewrites: std::sync::atomic::AtomicU64,
    /// The documents rewrites re-merge, as first presented.
    merged: Vec<MergedDoc>,
    /// The registry's reservations as the run was presented: a re-render is
    /// held to the same checks as the first render.
    res: Reservations,
    state: parking_lot::Mutex<RunFilesState>,
}

#[derive(Default)]
struct RunFilesState {
    credentials: Vec<CredentialFiles>,
    /// Every rewritable file's bytes as they are on disk: a rewrite writes
    /// only a file whose bytes it changes (R-I2), and a file whose write
    /// failed keeps its old bytes here, so the next rewrite tries it again.
    on_disk: BTreeMap<PathBuf, Vec<u8>>,
    /// Indices into [`RunFiles::merged`] of the documents a failed write may have left
    /// behind the sections kept in `credentials`: the next rewrite of a
    /// contributor merges them again, whatever its own sections did.
    unwritten: BTreeSet<usize>,
    /// Files a rename was refused for: never rewritten again.
    pinned: std::collections::BTreeSet<PathBuf>,
    /// The run's exec runner keeps the files the target started with
    /// (R-E3, [`Engine::runner_pins_files`]). The files are still
    /// rewritten, and each write says so.
    runner_pins: bool,
    /// Called between a file's write and its rename.
    #[cfg(test)]
    before_rename: Option<BeforeRename>,
    /// What stands for [`RENDER_BOUND`].
    #[cfg(test)]
    render_bound: Option<std::time::Duration>,
}

#[cfg(test)]
type BeforeRename = Arc<dyn Fn(&Path) -> std::io::Result<()> + Send + Sync>;

impl std::fmt::Debug for RunFiles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.lock();
        f.debug_struct("RunFiles")
            .field("closed", &self.is_closed())
            .field("credentials", &state.credentials)
            .field("files", &state.on_disk.keys().collect::<Vec<_>>())
            .field("pinned", &state.pinned)
            .field("runner_pins", &state.runner_pins)
            .finish()
    }
}

impl RunFiles {
    /// Whether teardown has closed the files: no write begins after, though
    /// one already under the mutex still ends. Never waits, so the refresh
    /// timer may ask it on a runtime worker.
    pub fn is_closed(&self) -> bool {
        hcore::hasync::Cancellable::is_cancelled(&self.closed)
    }

    /// Let no rewrite begin to write, and drop the presenter call one is in.
    /// Never waits.
    fn close(&self) {
        self.closed.cancel();
    }

    /// Blocking: [`close`](Self::close), then wait for a write in progress
    /// (file IO only, no presenter) to land. Nothing is written after (R-I4).
    fn close_blocking(&self) {
        self.close();
        drop(self.state.lock());
    }

    /// Keep a credential's part, and return its index for later writes.
    pub fn add(&self, files: CredentialFiles) -> usize {
        let mut state = self.state.lock();
        state.credentials.push(files);
        state.credentials.len() - 1
    }

    /// [`write_blocking`](Self::write_blocking) on the blocking pool.
    ///
    /// Dropping the future does not stop a write already started: it runs
    /// to its end under the mutex, so teardown still sees it whole or not
    /// at all.
    pub async fn write<F>(self: &Arc<Self>, update: F) -> anyhow::Result<FilesWritten>
    where
        F: FnOnce(&mut [CredentialFiles]) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>>
            + Send
            + 'static,
    {
        let this = Arc::clone(self);
        hcore::blocking::run(move || this.write_blocking(update)).await
    }

    /// Under the run's file mutex: unless teardown has closed the files,
    /// let `update` change the kept parts and return the files to write,
    /// then replace each in path order (R-I4, R-E2).
    ///
    /// A file a rename refused with `EBUSY` is reported once as
    /// [`SnapshotReason::FilePinned`] and skipped from then on. Any other
    /// failure stops the write with an error: the files already renamed
    /// stay, the rest keep their old bytes.
    pub fn write_blocking<F>(&self, update: F) -> anyhow::Result<FilesWritten>
    where
        F: FnOnce(&mut [CredentialFiles]) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>>,
    {
        let mut state = self.state.lock();
        // Under the mutex, which teardown takes once after closing.
        if self.is_closed() {
            return Ok(FilesWritten::Closed);
        }
        let files = update(&mut state.credentials)?;
        state.replace_all(files)
    }

    /// Every credential that keeps its render inputs (R-I2), with its index
    /// for [`rerender`](Self::rerender): what a refresher is armed for.
    pub fn rewritable(&self) -> Vec<(usize, String)> {
        self.state
            .lock()
            .credentials
            .iter()
            .enumerate()
            .filter(|(_, c)| c.rewritable())
            .map(|(i, c)| (i, c.credential.clone()))
            .collect()
    }

    /// The names of the files rewriting credential `index` rewrites: its
    /// qualifying files, then the merged documents it contributes
    /// qualifying sections to, each once, in that order. What the refresh
    /// event names (R-D12).
    pub fn file_names(&self, index: usize) -> Vec<String> {
        let state = self.state.lock();
        let Some(inputs) = state.credentials.get(index).and_then(|c| c.inputs.as_ref()) else {
            return Vec::new();
        };
        let mut names: Vec<String> = Vec::new();
        for call in &inputs.calls {
            for (name, _) in &call.files {
                if !names.contains(name) {
                    names.push(name.clone());
                }
            }
        }
        if inputs.calls.iter().any(|c| c.sections) {
            for doc in self
                .merged
                .iter()
                .filter(|d| d.contributors.contains(&index))
            {
                for (name, _) in &doc.files {
                    if !names.contains(name) {
                        names.push(name.clone());
                    }
                }
            }
        }
        names
    }

    /// [`rerender_blocking`](Self::rerender_blocking) on the blocking pool.
    ///
    /// Dropping the future does not stop a rewrite already started: the run
    /// holds the new material by then, and its files must not fall behind
    /// it. Rewrites are numbered here, in the order they are asked for, so
    /// one that was left behind cannot undo a newer one.
    pub async fn rerender(
        self: &Arc<Self>,
        index: usize,
        material: Material,
    ) -> anyhow::Result<FilesWritten> {
        let number = self.number();
        let this = Arc::clone(self);
        hcore::blocking::run(move || this.rerender_as(number, index, &material)).await
    }

    /// Re-render credential `index` with `material` and rewrite whatever of
    /// it changed (R-D9, R-I4): its qualifying files, and every merged
    /// document its qualifying sections are part of, re-merged from the
    /// sections every contributor keeps.
    ///
    /// Everything is rendered before anything is written, so a presenter
    /// that fails (or no longer renders a file) writes nothing and the old
    /// files stay ([`RenderFailed`], R-D3). A file whose bytes did not
    /// change is not touched (R-I2). Changed environment values and shims
    /// are ignored: a running process's environment is fixed (R-E1).
    ///
    /// A presenter is waited on in place, on this blocking thread, but never
    /// under the mutex. So what a document was merged from may be outdated
    /// by the time it is written: under the mutex the sections of every
    /// contributor are compared with those merged, and a document that
    /// differs is merged again, [`MERGE_ROUNDS`] times at most. All its
    /// presenters together have [`RENDER_BOUND`] to answer. A run that ends
    /// meanwhile drops the call it is in and starts no other
    /// ([`FilesWritten::Closed`]); a newer rewrite of the same credential
    /// that got there first leaves this one nothing to write.
    pub fn rerender_blocking(
        &self,
        index: usize,
        material: &Material,
    ) -> anyhow::Result<FilesWritten> {
        self.rerender_as(self.number(), index, material)
    }

    /// The next rewrite's number, from 1.
    fn number(&self) -> u64 {
        self.rewrites
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1
    }

    fn rerender_as(
        &self,
        number: u64,
        index: usize,
        material: &Material,
    ) -> anyhow::Result<FilesWritten> {
        let (credential, inputs, bound) = {
            let state = self.state.lock();
            if let Some(over) = self.over(&state, number, index) {
                return Ok(over);
            }
            let cred = state
                .credentials
                .get(index)
                .ok_or_else(|| anyhow::anyhow!("no rewritable credential at {index}"))?;
            let Some(inputs) = &cred.inputs else {
                anyhow::bail!("credential {} keeps nothing to re-render", cred.credential);
            };
            #[cfg(test)]
            let bound = state.render_bound.unwrap_or(RENDER_BOUND);
            #[cfg(not(test))]
            let bound = RENDER_BOUND;
            (cred.credential.clone(), Arc::clone(inputs), bound)
        };
        let deadline = std::time::Instant::now() + bound;
        let failed = |presenter: &RegisteredPresenter, file: Option<&str>| RenderFailed {
            credential: credential.clone(),
            presenter: presenter.component().to_string(),
            file: file.map(str::to_string),
        };
        let silent = |presenter: &RegisteredPresenter| {
            anyhow::anyhow!(
                "presenter `{}` did not answer within {bound:?}",
                presenter.component()
            )
        };

        let mut own: Vec<(PathBuf, Vec<u8>)> = Vec::new();
        let mut sections: Vec<(String, Vec<ConfigSection>)> = Vec::new();
        for call in &inputs.calls {
            let mut files = material.files.clone();
            files.extend(call.earlier.iter().map(|(n, p)| (n.clone(), p.clone())));
            let req = PresentRequest {
                credential: credential.clone(),
                package: inputs.package.clone(),
                material: material.clone(),
                config: call.config.clone(),
                deferred: inputs.deferred.clone(),
                dir: inputs.dir.clone(),
                files,
                helper: inputs.helper.clone(),
                listener: call.listener.clone(),
                credential_shims: BTreeMap::new(),
            };
            let Some(answer) = self.ask(deadline, call.presenter.render(&self.res, &req)) else {
                return Ok(FilesWritten::Closed);
            };
            let mut rendered = answer
                .unwrap_or_else(|| Err(silent(&call.presenter)))
                .map_err(|e| e.context(failed(&call.presenter, None)))?;
            for (name, path) in &call.files {
                let body = rendered
                    .files
                    .remove(name)
                    .ok_or_else(|| anyhow::Error::new(failed(&call.presenter, Some(name))))?;
                own.push((path.clone(), body));
            }
            if call.sections {
                sections.push((call.presenter.component().to_string(), rendered.sections));
            }
        }

        // Each document merged so far, with what it was merged from.
        let mut merged: BTreeMap<usize, Remerged> = BTreeMap::new();
        let mut rounds = 0;
        loop {
            let to_merge = {
                let mut state = self.state.lock();
                if let Some(over) = self.over(&state, number, index) {
                    return Ok(over);
                }
                let wanted = self.documents(&state, index, &sections);
                if wanted
                    .iter()
                    .all(|(d, req)| merged.get(d).is_some_and(|m| m.from == *req))
                {
                    // The mutex is held from the comparison to the last
                    // rename: nothing merged is outdated when it lands.
                    let documents = wanted.iter().map(|(d, _)| *d).collect();
                    let mut writes = own;
                    for (d, _) in &wanted {
                        writes.extend(merged.remove(d).into_iter().flat_map(|m| m.files));
                    }
                    return state.land(number, index, sections, documents, writes);
                }
                wanted
            };
            // The first merge, then `MERGE_ROUNDS` more. No presenter's
            // failure: like a failed write, the files of the material held
            // are written again after the floor.
            anyhow::ensure!(
                rounds <= MERGE_ROUNDS,
                "rewrite credential {credential}: the documents it shares with this run's \
                 other credentials changed again each of the {rounds} times they were merged"
            );
            rounds += 1;
            for (d, from) in to_merge {
                if merged.get(&d).is_some_and(|m| m.from == from) {
                    continue;
                }
                let Some(doc) = self.merged.get(d) else {
                    continue;
                };
                let Some(answer) = self.ask(deadline, doc.presenter.merge_render(&self.res, &from))
                else {
                    return Ok(FilesWritten::Closed);
                };
                let mut out = answer
                    .unwrap_or_else(|| Err(silent(&doc.presenter)))
                    .map_err(|e| e.context(failed(&doc.presenter, None)))?;
                let mut files = Vec::with_capacity(doc.files.len());
                for (name, path) in &doc.files {
                    let body = out
                        .files
                        .remove(name)
                        .ok_or_else(|| anyhow::Error::new(failed(&doc.presenter, Some(name))))?;
                    files.push((path.clone(), body));
                }
                merged.insert(d, Remerged { from, files });
            }
        }
    }

    /// Wait for a presenter's `answer`, holding no lock: `None` once the
    /// run has ended, before or during the call, and `Some(None)` when it
    /// was still pending at `deadline`. Both drop the call.
    fn ask<T>(
        &self,
        deadline: std::time::Instant,
        answer: impl Future<Output = anyhow::Result<T>>,
    ) -> Option<Option<anyhow::Result<T>>> {
        let answer = hcore::blocking::block_on_until(
            async {
                tokio::select! {
                    biased;
                    () = hcore::hasync::Cancellable::cancelled(&self.closed) => None,
                    out = answer => Some(out),
                }
            },
            deadline,
        );
        (!self.is_closed()).then_some(answer.flatten())
    }

    /// Why rewrite `number` of credential `index` writes nothing, when it
    /// is over: the run has ended, or newer material got there first.
    /// `state` is [`Self::state`], locked: the answer holds until it is let
    /// go.
    fn over(&self, state: &RunFilesState, number: u64, index: usize) -> Option<FilesWritten> {
        if self.is_closed() {
            return Some(FilesWritten::Closed);
        }
        let landed = state.credentials.get(index)?.landed;
        (landed > number).then(|| state.written(Vec::new(), Vec::new()))
    }

    /// The merged documents to write with credential `index`'s new
    /// `sections`, and what each is merged from: its sections and every
    /// other contributor's kept ones. A document it is in is to be written
    /// when its sections of it moved, or when its last write failed.
    fn documents(
        &self,
        state: &RunFilesState,
        index: usize,
        sections: &[(String, Vec<ConfigSection>)],
    ) -> Vec<(usize, MergeRequest)> {
        let of = |sections: &[(String, Vec<ConfigSection>)], component: &str| {
            sections
                .iter()
                .find(|(c, _)| c == component)
                .map(|(_, s)| s.clone())
        };
        let mut out = Vec::new();
        for (d, doc) in self.merged.iter().enumerate() {
            if !doc.contributors.contains(&index) {
                continue;
            }
            let component = doc.presenter.component();
            let kept = |i: usize| {
                let c = state.credentials.get(i)?;
                Some((c, of(&c.sections, component)))
            };
            let new = of(sections, component);
            let moved = new.is_some() && new != kept(index).and_then(|(_, s)| s);
            if !moved && !state.unwritten.contains(&d) {
                continue;
            }
            let parts = doc
                .contributors
                .iter()
                .filter_map(|&i| {
                    let (c, kept) = kept(i)?;
                    let new = new.clone().filter(|_| i == index);
                    Some(MergePart {
                        credential: c.credential.clone(),
                        sections: new.or(kept).unwrap_or_default(),
                    })
                })
                .collect();
            out.push((
                d,
                MergeRequest {
                    dir: doc.dir.clone(),
                    parts,
                },
            ));
        }
        out
    }

    /// Keep what rewriting a run's qualifying files needs (R-I2, R-D9), from
    /// one consumer's presentation: each credential's qualifying calls,
    /// the sections and the merges. `None` when nothing qualifies, so a run
    /// that has nothing to rewrite keeps nothing (R-I14).
    fn keep(presented: Kept) -> Option<Self> {
        let Kept {
            mut credentials,
            merged,
            merge_dir,
            res,
            runner_pins,
        } = presented;
        // A merged document is rewritten when some contributor's sections
        // of it qualify; then every contributor's sections of it are kept.
        let qualifies = |i: usize, component: &str| {
            credentials
                .get(i)
                .and_then(|c| c.qualifying.as_ref())
                .is_some_and(|q| {
                    q.inputs
                        .calls
                        .iter()
                        .any(|c| c.sections && c.presenter.component() == component)
                })
        };
        let merged: Vec<_> = merged
            .into_iter()
            .filter(|m| m.contributors.iter().any(|&i| qualifies(i, &m.component)))
            .collect();
        if merged.is_empty() && credentials.iter().all(|c| c.qualifying.is_none()) {
            return None;
        }
        let mut documents = Vec::with_capacity(merged.len());
        let mut state = RunFilesState {
            runner_pins,
            ..RunFilesState::default()
        };
        let mut index = vec![None; credentials.len()];
        for (i, c) in credentials.iter_mut().enumerate() {
            let contributes = merged.iter().any(|m| m.contributors.contains(&i));
            if c.qualifying.is_none() && !contributes {
                continue;
            }
            let mut sections = std::mem::take(&mut c.sections);
            sections.retain(|(component, _)| {
                merged
                    .iter()
                    .any(|m| m.component == *component && m.contributors.contains(&i))
            });
            let inputs = c.qualifying.take().map(|q| {
                state.on_disk.extend(q.written);
                Arc::new(q.inputs)
            });
            if let Some(slot) = index.get_mut(i) {
                *slot = Some(state.credentials.len());
            }
            state.credentials.push(CredentialFiles {
                credential: std::mem::take(&mut c.credential),
                sections,
                inputs,
                landed: 0,
            });
        }
        let dir = merge_dir.unwrap_or_default();
        for m in merged {
            // Where `finish_presented_keeping` merged it.
            let doc_dir = m.presenter.files_dir(&dir);
            let files = m
                .files
                .into_iter()
                .map(|(name, body)| {
                    let path = doc_dir.join(&name);
                    state.on_disk.insert(path.clone(), body);
                    (name, path)
                })
                .collect();
            documents.push(MergedDoc {
                presenter: m.presenter,
                dir: doc_dir,
                contributors: m
                    .contributors
                    .iter()
                    .filter_map(|&i| index.get(i).copied().flatten())
                    .collect(),
                files,
            });
        }
        Some(Self {
            merged: documents,
            res,
            state: parking_lot::Mutex::new(state),
            ..Self::default()
        })
    }

    /// Call `hook` between each file's write and its rename. It runs under
    /// the mutex; its error stands for the rename's.
    #[cfg(test)]
    pub(crate) fn set_before_rename(
        &self,
        hook: impl Fn(&Path) -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        self.state.lock().before_rename = Some(Arc::new(hook));
    }

    /// Give every later rewrite `bound` in place of [`RENDER_BOUND`].
    #[cfg(test)]
    pub(crate) fn set_render_bound(&self, bound: std::time::Duration) {
        self.state.lock().render_bound = Some(bound);
    }

    /// Every file a rewrite may replace.
    #[cfg(test)]
    pub(crate) fn kept_files(&self) -> Vec<PathBuf> {
        self.state.lock().on_disk.keys().cloned().collect()
    }

    /// Each kept credential: its address, whether it keeps its render
    /// inputs, and the components whose sections it keeps.
    #[cfg(test)]
    pub(crate) fn kept_credentials(&self) -> Vec<(String, bool, Vec<String>)> {
        self.state
            .lock()
            .credentials
            .iter()
            .map(|c| {
                (
                    c.credential.clone(),
                    c.rewritable(),
                    c.sections.iter().map(|(s, _)| s.clone()).collect(),
                )
            })
            .collect()
    }
}

/// One merged document a rewrite merged again, not written yet.
struct Remerged {
    /// What it was merged from.
    from: MergeRequest,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl RunFilesState {
    /// Keep what rewrite `number` of credential `index` rendered, then write
    /// what of it differs from the files on disk. What it rendered is kept
    /// even when a write fails: the next rewrite tries those files again,
    /// and an older one still lands nothing.
    fn land(
        &mut self,
        number: u64,
        index: usize,
        sections: Vec<(String, Vec<ConfigSection>)>,
        documents: Vec<usize>,
        mut writes: Vec<(PathBuf, Vec<u8>)>,
    ) -> anyhow::Result<FilesWritten> {
        if let Some(cred) = self.credentials.get_mut(index) {
            cred.landed = number;
            for (component, new) in sections {
                match cred.sections.iter_mut().find(|(c, _)| *c == component) {
                    Some((_, kept)) => *kept = new,
                    None => cred.sections.push((component, new)),
                }
            }
        }
        writes.retain(|(path, body)| self.on_disk.get(path) != Some(body));
        self.unwritten.extend(&documents);
        let written = self.replace_all(writes)?;
        for d in &documents {
            self.unwritten.remove(d);
        }
        Ok(written)
    }

    /// A [`FilesWritten::Written`] of this run.
    fn written(
        &self,
        replaced: Vec<PathBuf>,
        snapshot_only: Vec<(PathBuf, SnapshotReason)>,
    ) -> FilesWritten {
        FilesWritten::Written {
            replaced,
            snapshot_only,
            runner_pins: self.runner_pins,
        }
    }

    /// Replace each of `files` in path order (R-E2), skipping a pinned
    /// one, and record the bytes of each written. A file a rename refused
    /// with `EBUSY` is reported once and pinned.
    fn replace_all(&mut self, mut files: Vec<(PathBuf, Vec<u8>)>) -> anyhow::Result<FilesWritten> {
        use crate::engine::credential_store::{Replaced, replace_private_file_with};
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let mut replaced = Vec::with_capacity(files.len());
        let mut snapshot_only = Vec::new();
        for (path, body) in files {
            if self.pinned.contains(&path) {
                continue;
            }
            #[cfg(test)]
            let hook = self.before_rename.clone();
            let outcome = replace_private_file_with(&path, &body, |_p| {
                #[cfg(test)]
                if let Some(hook) = &hook {
                    return hook(_p);
                }
                Ok(())
            })?;
            match outcome {
                Replaced::Written => {
                    if let Some(kept) = self.on_disk.get_mut(&path) {
                        *kept = body;
                    }
                    replaced.push(path);
                }
                Replaced::Pinned => {
                    snapshot_only.push((path.clone(), SnapshotReason::FilePinned));
                    self.pinned.insert(path);
                }
            }
        }
        Ok(self.written(replaced, snapshot_only))
    }
}

/// One consumer's presentation, as [`RunFiles::keep`] takes it.
struct Kept {
    credentials: Vec<KeptCredential>,
    merged: Vec<MergedOut>,
    /// Where the merges wrote, when anything merged.
    merge_dir: Option<PathBuf>,
    /// The registry's reservations, a re-render's output is checked against.
    res: Reservations,
    /// The run's exec runner keeps the files the target started with.
    runner_pins: bool,
}

/// One credential of a [`Kept`].
struct KeptCredential {
    credential: String,
    sections: Vec<(String, Vec<ConfigSection>)>,
    qualifying: Option<Qualifying>,
}

/// A qualifying credential's render inputs, and its qualifying files' bytes
/// as first written.
pub(crate) struct Qualifying {
    inputs: RenderInputs,
    written: Vec<(PathBuf, Vec<u8>)>,
}

/// One merge [`finish_presented`] ran: the presenter, the contributing
/// credentials (indices into what it was handed), and the files it wrote.
struct MergedOut {
    component: String,
    presenter: Arc<RegisteredPresenter>,
    contributors: Vec<usize>,
    files: BTreeMap<String, Vec<u8>>,
}

/// A source's own `env`, rendered for this workspace. Its command, its login
/// and its in-sandbox refresh all take it from here, so the three cannot
/// disagree about which config the CLI reads.
pub(crate) fn source_env(
    source: &SourceDecl,
    root: &Path,
) -> anyhow::Result<Vec<(String, String)>> {
    source.own_env(root)
}

/// One credential presented: its mount, and the sections each presenter
/// rendered for the consumer's merged documents, by component.
pub(crate) struct Presented {
    pub(crate) mount: CredentialMount,
    sections: Vec<(String, Vec<ConfigSection>)>,
    /// What re-rendering it needs, when it qualifies (R-I2). Only a
    /// target's presentation asks.
    qualifying: Option<Qualifying>,
    /// The environment variables whose values move with material expiring
    /// within the run's snapshot window (R-I9); empty outside it.
    snapshot_env: BTreeSet<String>,
}

/// What [`finish_presented`] did: the mounts, and what a rewrite of the
/// run's files needs from the merge.
struct Finished {
    mounts: Vec<CredentialMount>,
    /// Each credential's sections, in the order it was handed them.
    sections: Vec<Vec<(String, Vec<ConfigSection>)>>,
    merged: Vec<MergedOut>,
    /// Where the merges wrote, when anything merged.
    merge_dir: Option<PathBuf>,
}

/// A presenter call, as a message names it: the template presenter is the
/// author's own `env`/`files`.
fn presenter_role(component: &str) -> String {
    if component == TEMPLATE_PRESENTER {
        "this presentation's `env`".to_string()
    } else {
        format!("presenter `{component}`")
    }
}

/// Finish one consumer's presentations: every presenter that rendered
/// sections merges all of the consumer's into one document (one netrc, one
/// cloud config), and every credential that contributed carries the
/// environment the merge returned.
///
/// One document per consumer, because the variable naming it names one file:
/// two credentials each pointing it at their own would both claim the
/// variable, so a target could hold one such credential at most. Every
/// contributing mount carries the same values, which the drivers' collision
/// check accepts. A value already on a mount (its own `env`) must agree.
///
/// `dir` is asked for once, and only when some presenter has something to
/// merge.
///
/// Each merge is written right after the wait for it, so a caller whose run
/// can be stopped meanwhile awaits this through [`unless_cancelled`].
async fn finish_presented(
    presenters: &PresenterRegistry,
    presented: Vec<Presented>,
    dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<CredentialMount>> {
    Ok(finish_presented_keeping(presenters, presented, dir)
        .await?
        .mounts)
}

/// [`finish_presented`], also returning each credential's sections and each
/// merge's presenter, contributors and bytes: what [`RunFiles::keep`] needs.
async fn finish_presented_keeping(
    presenters: &PresenterRegistry,
    presented: Vec<Presented>,
    dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Finished> {
    // In the order the consumer's credentials first rendered for them.
    let mut components: Vec<&str> = Vec::new();
    for (component, _) in presented.iter().flat_map(|p| &p.sections) {
        if !components.contains(&component.as_str()) {
            components.push(component);
        }
    }
    if components.is_empty() {
        let (mounts, sections) = presented.into_iter().map(|p| (p.mount, p.sections)).unzip();
        return Ok(Finished {
            mounts,
            sections,
            merged: Vec::new(),
            merge_dir: None,
        });
    }
    let dir = dir()?;
    let mut merged: Vec<MergedOut> = Vec::with_capacity(components.len());
    let mut merged_env: Vec<BTreeMap<String, String>> = Vec::with_capacity(components.len());
    for component in components {
        let mut contributors = Vec::new();
        let mut parts = Vec::new();
        for (i, p) in presented.iter().enumerate() {
            for (c, sections) in &p.sections {
                if c == component {
                    contributors.push(i);
                    parts.push(MergePart {
                        credential: p.mount.addr.format(),
                        sections: sections.clone(),
                    });
                }
            }
        }
        let presenter = presenters.get(component)?;
        // Under the presenter's own subdirectory, when it declares one: a
        // tool whose variable names a directory reads that directory alone.
        let out = presenter
            .merge_and_write(
                presenters.reservations(),
                &MergeRequest {
                    dir: presenter.files_dir(&dir),
                    parts,
                },
            )
            .await?;
        merged_env.push(out.env);
        merged.push(MergedOut {
            component: component.to_string(),
            presenter: Arc::clone(presenter),
            contributors,
            files: out.files,
        });
    }
    let (mut mounts, sections): (Vec<CredentialMount>, Vec<_>) =
        presented.into_iter().map(|p| (p.mount, p.sections)).unzip();
    for (doc, env) in merged.iter().zip(&merged_env) {
        let component = &doc.component;
        for &i in &doc.contributors {
            let Some(mount) = mounts.get_mut(i) else {
                continue;
            };
            for (k, v) in env {
                if let Some(existing) = mount.env.get(k)
                    && existing != v
                {
                    anyhow::bail!(
                        "credential {}: `{k}` is set both by the document `{component}` merges \
                         for this target and by this presentation's `env`. One would shadow the \
                         other — drop it from `env`, or use a different variable",
                        mount.addr
                    );
                }
                mount.env.insert(k.clone(), v.clone());
            }
        }
    }
    Ok(Finished {
        mounts,
        sections,
        merged,
        merge_dir: Some(dir),
    })
}

/// The host variables an acquire subprocess is handed, and nothing else.
///
/// An explicit allowlist rather than an empty environment or the whole host's.
/// Empty is what the first version did, and it does not work: `execve` with a
/// cleared environ resolves a bare program name against `confstr(_CS_PATH)`, and
/// every vendor CLI worth acquiring from (a cloud CLI, a secrets-store CLI) reads
/// `$HOME` to find the session cache the probe just decided was there. Passing
/// the whole host environment is the other extreme, and is how a source quietly
/// picks up an ambient identity the declaration never mentioned — the accident
/// the chain exists to prevent.
///
/// So: enough to *find and run* a tool, and nothing that names an identity. A
/// source that needs more says so with `credentials`, which is presented on top
/// of this.
fn acquire_base_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    // `PATH` so the program can be found at all and can find its own libraries;
    // `HOME` because every vendor CLI keeps its session under it, which is what
    // the probe just decided was there; `TMPDIR` because some refuse to start
    // without one; `LANG`/`LC_ALL` so a CLI that formats its output formats it
    // the same way twice; `TERM` because one that finds none behaves better than
    // one that guesses.
    const ALLOWED: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "TERM"];
    ALLOWED
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (std::ffi::OsString::from(*k), v)))
        .collect()
}

/// A credential command's environment: `base`, then the kept sandbox's
/// `transitive` env over it (what the tools hand down, as a target's tools
/// would), then the source's own `env` over both. Each name appears once.
fn layer_env(
    base: Vec<(std::ffi::OsString, std::ffi::OsString)>,
    sandbox: Option<&crate::engine::credential_sandbox::KeptSandbox>,
    own_env: &[(String, String)],
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let transitive = sandbox.map_or(&[][..], |sb| sb.env());
    let in_own = |k: &std::ffi::OsStr| own_env.iter().any(|(n, _)| k == n.as_str());
    let in_transitive = |k: &std::ffi::OsStr| transitive.iter().any(|(n, _)| k == n);
    base.into_iter()
        .filter(|(k, _)| !in_own(k) && !in_transitive(k))
        .chain(transitive.iter().filter(|(k, _)| !in_own(k)).cloned())
        .chain(
            own_env
                .iter()
                .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v))),
        )
        .collect()
}

/// Put the kept sandbox's tools first on `env`'s `PATH`, keeping the rest of
/// it as it was, in raw bytes.
fn set_tools_path(
    env: &mut Vec<(std::ffi::OsString, std::ffi::OsString)>,
    sandbox: &crate::engine::credential_sandbox::KeptSandbox,
) -> anyhow::Result<()> {
    let at = env.iter().position(|(k, _)| k == "PATH");
    let base = at.map(|i| env.swap_remove(i).1);
    let path = sandbox.path_env(base.as_deref())?;
    env.push((std::ffi::OsString::from("PATH"), path));
    Ok(())
}

/// The part of a source declaration that decides which material it yields.
///
/// The **whole** declaration, not just its `kind`. Two `exec` sources running one
/// command under different `when`s serialize their kinds identically, and keying
/// on that alone would let a build under `when = "env:STAGING"` be served the
/// entry a build under `when = "env:PROD"` wrote — which is a build acting as the
/// wrong principal, the one thing this key exists to prevent.
///
/// An `exec` source's `env` is keyed **rendered** as well: `${workspace}` is
/// the same text in every checkout, and two checkouts sharing one heph home
/// whose commands read two different `TOOL_CONFIG`s must not share
/// material. A source with no `env` keeps the bare declaration as its key, so
/// its cached material outlives the field's introduction. What the command
/// reads from those files is not keyed, as a CLI's `~/.tool/config` never was. A
/// tools source's `run` is keyed rendered too, for the same reason, when
/// rendering changes it.
fn source_config_key(source: &SourceDecl, root: &Path) -> anyhow::Result<String> {
    let mut key = serde_json::to_string(source).context("serialize the source declaration")?;
    let env = source_env(source, root)?;
    if !env.is_empty() {
        key.push('\n');
        key.push_str(&serde_json::to_string(&env).context("serialize the source's `env`")?);
    }
    if let Some(run) = source.rendered_run(root)? {
        key.push('\n');
        key.push_str(&serde_json::to_string(&run).context("serialize the source's `run`")?);
    }
    Ok(key)
}

/// [`source_config_key`] for a source whose target is a producer `P`: the
/// declaration naming `P`, then `P`'s driver and definition hash.
///
/// `P`'s definition is to a producer what the command is to an `exec`
/// source: edit it to fetch another role and the entry the old definition
/// filed must not be served. Its **definition** hash, not its input hash:
/// what `P` reads (its sources, its deps' outputs), and where it reads each,
/// need not move it. An `exec` or `bash` def hash holds the names of
/// the dep groups only. Both are [`producer_inputs_part`]'s, so the two parts
/// are only sound together. A delegation keeps the
/// bare declaration, and its key folds `delegate:<key>`, the delegated
/// credential's own key, which covers its sources and its `env_digest`.
fn producer_config_key(mut config: String, driver: &str, def_hash: &[u8]) -> String {
    config.push_str("\nproducer:");
    config.push_str(driver);
    config.push(':');
    config.push_str(&hex::encode(def_hash));
    config
}

/// [`source_config_key`], for the golden keys a test crate outside this one
/// pins (the vendor plugins' functions and presets): a pinned key is only
/// worth anything computed by the code the store keys with.
#[cfg(any(test, feature = "test-support"))]
pub fn source_config_key_for_tests(source: &SourceDecl, root: &Path) -> anyhow::Result<String> {
    source_config_key(source, root)
}

/// The store key of material a component source yields, and of a producer's
/// whose closure uses no credential and that has no hashed input: the
/// address, the source's configuration ([`source_config_key`]) and the keys
/// of the chain it was acquired under, those of the credentials the source
/// names last, in the order they were acquired, then the sign-in
/// `generation` of a source that signs in itself, then the `pass_env` parent
/// of a source passing host variables to its command
/// ([`Engine::pass_env_parent`]). A source with neither (`None`, `None`)
/// keys as it always did. What acquisition files it under and what
/// [`Engine::store_key_prediction`] computes, so the two cannot drift.
fn chain_key(
    addr: &Addr,
    config: &str,
    chain_keys: &[String],
    generation: Option<String>,
    pass_env: Option<String>,
) -> String {
    if generation.is_none() && pass_env.is_none() {
        return crate::engine::credential_store::resolution_key(&addr.format(), config, chain_keys);
    }
    let mut parents = Vec::with_capacity(chain_keys.len().saturating_add(2));
    parents.extend_from_slice(chain_keys);
    parents.extend(generation);
    parents.extend(pass_env);
    crate::engine::credential_store::resolution_key(&addr.format(), config, &parents)
}

/// What [`Engine::store_key_prediction`] can tell, with nothing acquired,
/// built or run, of the store key a run acquiring a credential through one
/// source files its material under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreKeyPrediction {
    /// The key. `parents` are the credentials the source names, in
    /// declaration order: each one's key is folded in, computed as acquiring
    /// it keys it, through the source its own chain walk chooses here.
    ///
    /// Exact unless one of them, or one up its chain, yields material derived
    /// from host environment values (D22): acquiring it folds a digest of
    /// those values into its key, which only acquiring it gives, and nothing
    /// is then filed under this key.
    Known { key: String, parents: Vec<Addr> },
    /// The store is neither read nor written for it: a credential it is
    /// derived from declares `persist = False`.
    NotStored,
    /// Known only by acquiring, reading or running `parents`, which
    /// `heph auth` status and explain never do: the target the source names
    /// (a delegation or a producer, what its material is derived under is
    /// known once the target is read or run), or each credential the source
    /// names whose own key is unknown here (its chosen source is a target,
    /// none of its sources applies, its walk failed, or it closes a loop).
    Unknown { parents: Vec<Addr> },
}

/// What [`Engine::stored_hit`] finds in the credential store.
#[derive(Debug)]
pub enum StoreLookup {
    /// The entry a run acquiring the credential through the source would be
    /// handed instead of running it.
    Hit(crate::engine::credential_store::Hit),
    /// Nothing a run would be handed: no usable entry under the key, and,
    /// when the key depends on another credential, no usable entry for this
    /// credential at all. Also a key the store is never read under
    /// ([`StoreKeyPrediction::NotStored`]).
    Nothing,
    /// The store holds usable material for the credential, but not under the
    /// key computed here, or the key could not be computed: it depends on
    /// `parents` ([`StoreKeyPrediction`]), so whether a run would be handed
    /// that material is known only by acquiring them.
    DependsOn { parents: Vec<Addr> },
}

impl Engine {
    /// The store key a run's acquisition of `addr` through `source`, with
    /// nothing up the chain (a credential a target names), files its
    /// material under: for `heph auth status` and `explain`, which read the
    /// store and acquire nothing. `None` unless the prediction is
    /// [`StoreKeyPrediction::Known`].
    pub async fn stored_key(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<Option<String>> {
        Ok(match self.store_key_prediction(rs, addr, source).await? {
            StoreKeyPrediction::Known { key, .. } => Some(key),
            StoreKeyPrediction::NotStored | StoreKeyPrediction::Unknown { .. } => None,
        })
    }

    /// [`stored_key`](Self::stored_key), saying why when it has no key.
    ///
    /// Computed by what acquisition keys with ([`source_config_key`],
    /// [`chain_key`]), so it moves when they do. A credential the source
    /// names is keyed as acquiring it keys it: its declaration read, its
    /// chain walked (probes only, as `status` and `explain` walk the
    /// credential itself) and the chosen source's key computed the same way,
    /// under the keys of those named before it. A source that signs in
    /// itself, at any level, folds in its state's generation as a run reads
    /// it, and one passing host variables to its command (`pass_env`), at
    /// any level, what it passes from this environment
    /// ([`pass_env_parent`](Self::pass_env_parent)). Nothing is acquired.
    ///
    /// Material a source derived from host environment values (D22) is never
    /// stored, so this key finds nothing for it, as a run's store lookup
    /// does not. The source itself signing in itself and signed out is the
    /// run's [`AuthRequiredError`]; a credential it names that is is
    /// [`StoreKeyPrediction::Unknown`].
    pub async fn store_key_prediction(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<StoreKeyPrediction> {
        // A root acquisition's chain holds no keys, and has visited nothing.
        self.predict_key_under(rs, addr, source, &[], &[]).await
    }

    /// [`store_key_prediction`](Self::store_key_prediction) of `addr`
    /// through `source`, acquired under a chain that visited `visited` and
    /// holds `chain_keys`, as [`resolve_source`](Self::resolve_source) keys
    /// it.
    #[async_recursion::async_recursion]
    async fn predict_key_under<'a>(
        self: &'a Arc<Self>,
        rs: &'a Arc<RequestState>,
        addr: &'a Addr,
        source: &'a SourceDecl,
        visited: &'a [Addr],
        chain_keys: &'a [String],
    ) -> anyhow::Result<StoreKeyPrediction> {
        if let Some(target) = source.target() {
            return Ok(StoreKeyPrediction::Unknown {
                parents: vec![self.parse_credential_addr(target, addr)?],
            });
        }
        let mut visited = visited.to_vec();
        visited.push(addr.clone());
        let mut keys = chain_keys.to_vec();
        let mut parents = Vec::with_capacity(source.credentials.len());
        let mut unknown = Vec::new();
        let mut memory_only = false;
        for cred in &source.credentials {
            let cred_addr = self.parse_credential_addr(cred, addr)?;
            // Past an unknown key, those after it are acquired under a chain
            // this cannot give either; each is still read, for `persist`.
            match self
                .predict_credential_key(rs, &cred_addr, &visited, &keys)
                .await
            {
                Ok(StoreKeyPrediction::Known { key, .. }) => keys.push(key),
                Ok(StoreKeyPrediction::NotStored) => memory_only = true,
                Ok(StoreKeyPrediction::Unknown { .. }) => unknown.push(cred_addr.clone()),
                Err(err) => {
                    tracing::debug!(credential = %addr, parent = %cred_addr, error = %format!("{err:#}"), "no store key for a credential the source names");
                    unknown.push(cred_addr.clone());
                }
            }
            parents.push(cred_addr);
        }
        // What is derived from memory-only material is memory-only, whatever
        // its key: a run reads no entry for it.
        if memory_only {
            return Ok(StoreKeyPrediction::NotStored);
        }
        if !unknown.is_empty() {
            return Ok(StoreKeyPrediction::Unknown { parents: unknown });
        }
        let config = source_config_key(source, &self.cfg.root)
            .with_context(|| format!("credential {addr} via {}", source.label()))?;
        // A source that signs in itself keys under the generation a run reads
        // (I-S7). Signed out is an `AuthRequiredError`: the caller's for the
        // source it asked about, `Unknown` for a credential that one names
        // (the loop above).
        let sign_in = self.source_sign_in(rs, source).await?;
        let generation = self
            .signed_in_generation(rs, addr, source, sign_in.as_ref())
            .await?;
        Ok(StoreKeyPrediction::Known {
            key: chain_key(
                addr,
                &config,
                &keys,
                generation,
                self.pass_env_parent(source),
            ),
            parents,
        })
    }

    /// The key acquiring credential `addr` under a chain that visited
    /// `visited` and holds `chain_keys` is handed: its declaration read and
    /// its chain walked as a run's acquisition does, nothing acquired.
    async fn predict_credential_key(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        visited: &[Addr],
        chain_keys: &[String],
    ) -> anyhow::Result<StoreKeyPrediction> {
        let unknown = || StoreKeyPrediction::Unknown {
            parents: vec![addr.clone()],
        };
        // A run fails here with a `CredentialLoop`.
        if visited.contains(addr) {
            return Ok(unknown());
        }
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        if spec.driver != DRIVER_NAME {
            anyhow::bail!("{addr} is a `{}` target, not a credential", spec.driver);
        }
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        if !def.persist {
            return Ok(StoreKeyPrediction::NotStored);
        }
        let walk = self.walk_chain(rs, addr, &def).await?;
        let Some(source) = walk
            .iter()
            .find(|s| s.skipped.is_none())
            .and_then(|s| def.sources.get(s.index))
        else {
            return Ok(unknown());
        };
        self.predict_key_under(rs, addr, source, visited, chain_keys)
            .await
    }

    /// The store entry a run acquiring `addr` through `source` would be
    /// handed instead of running it, looked up under the key
    /// [`store_key_prediction`](Self::store_key_prediction) gives, as a run
    /// looks it up; or, when there is none there and the key depends on
    /// another credential, whether the store holds this one's material under
    /// some other key ([`StoreLookup::DependsOn`]). No entry is chosen by
    /// address: one filed under another parent's key is never reported as
    /// the one a run would be handed.
    pub async fn stored_hit(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<StoreLookup> {
        let store = self.credential_store();
        let now = self.wall_clock.now();
        let parents = match self.store_key_prediction(rs, addr, source).await? {
            StoreKeyPrediction::NotStored => return Ok(StoreLookup::Nothing),
            StoreKeyPrediction::Known { key, parents } => {
                if let Some(hit) = StoreHit::Usable.get(&store, &key, now) {
                    return Ok(StoreLookup::Hit(hit));
                }
                parents
            }
            StoreKeyPrediction::Unknown { parents } => parents,
        };
        Ok(
            if !parents.is_empty() && store.holds_usable(&addr.format(), now) {
                StoreLookup::DependsOn { parents }
            } else {
                StoreLookup::Nothing
            },
        )
    }
}

/// Where a run's presented credential files go: beside the workspace directory,
/// never inside it. See the module docs — output collection walks the workspace
/// directory and packs every regular file it finds.
pub fn credential_dir(sandbox_dir: &Path) -> PathBuf {
    sandbox_dir.join(".heph").join("auth")
}

/// One path component per credential, from its *full* address.
///
/// The address rather than the name, so two credentials called `cloud` in different
/// packages cannot collide.
fn sanitize_addr(addr: &Addr) -> String {
    addr.format()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Read a host environment variable, treating empty as unset.
///
/// Empty-as-unset because CI systems routinely export a variable with no value
/// for a secret that was not configured, and treating that as "present" makes a
/// probe pick a source that cannot possibly work.
fn host_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A credential's declaration as a fetch reads it. Every fetch-time reader
/// (the walk, the acquire, `heph auth`) goes through here, so they all see
/// one chain; a source names its identity-token provider, so nothing about
/// the host picks one.
pub fn parse_for_fetch(spec: &hplugin::provider::TargetSpec) -> anyhow::Result<CredentialDef> {
    parse_declaration(spec)
}

/// How long a source's probe may take before it fails the walk (I8, O11,
/// [`ProbeTimedOut`]). Long enough for a runner's first preparation in a
/// request, short enough that a hung probe never stalls the chain.
pub const PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// A probe, bounded: one that does not answer within `bound` is a
/// [`ProbeTimedOut`] naming the source and the bound, never a skip. Dropping
/// the future stops a host-run command (its cancel token), not a blocking
/// body (D25).
pub(crate) async fn bounded_probe(
    addr: &Addr,
    source: &SourceDecl,
    component: &str,
    probe: impl std::future::Future<Output = anyhow::Result<ProbeOutcome>>,
    bound: std::time::Duration,
) -> anyhow::Result<ProbeOutcome> {
    match tokio::time::timeout(bound, probe).await {
        Ok(out) => out,
        Err(_elapsed) => Err(ProbeTimedOut {
            credential: addr.clone(),
            source: source.label(),
            component: component.to_owned(),
            bound,
        }
        .into()),
    }
}

/// A failed credential command's stderr, scrubbed of whatever its stdout
/// holds, of `request`'s values and of the material this process holds, before
/// the tail is kept (D35). A command names the token that lapsed, say, which
/// heph got from it earlier.
///
/// The command failed, so its stdout was never made into material, and
/// what it would have been is unknown: a mapping can fail on a document it
/// half printed. So every value stdout holds is scrubbed: each string and
/// number in it when it is JSON, else the whole text and each of its lines.
/// A value under [`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN) is
/// left, as everywhere.
fn scrubbed_stderr(
    stderr: &[u8],
    stdout: &[u8],
    request: &crate::engine::failure_record::Scrub,
) -> String {
    fn leaves(v: &serde_json::Value, out: &mut Vec<String>) {
        match v {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Number(n) => out.push(n.to_string()),
            serde_json::Value::Array(a) => a.iter().for_each(|v| leaves(v, out)),
            serde_json::Value::Object(o) => o.values().for_each(|v| leaves(v, out)),
            serde_json::Value::Null | serde_json::Value::Bool(_) => {}
        }
    }
    let stderr = String::from_utf8_lossy(stderr);
    let printed = String::from_utf8_lossy(stdout);
    let printed = printed.trim();
    let mut values = Vec::new();
    match serde_json::from_str::<serde_json::Value>(printed) {
        Ok(doc) => leaves(&doc, &mut values),
        Err(_) => {
            values.push(printed.to_owned());
            values.extend(printed.lines().map(|l| l.trim().to_owned()));
        }
    }
    let mut scrub = request.clone();
    scrub.extend(values);
    scrub.extend_live(hplugin_runtime::logs::live_needles().as_deref());
    scrub.apply(&stderr).into_owned()
}

/// The host side of a source's context: the environment, the program lookup
/// and `run_command` through the exec runner, with the source's nested
/// credentials presented (D25).
struct EngineSourceCtx<'a> {
    engine: &'a Arc<Engine>,
    rs: &'a Arc<RequestState>,
    addr: &'a Addr,
    source: &'a SourceDecl,
    /// The runners the walk resolved: `resolves` adds the one it names, and
    /// `run_command` runs only under one of them.
    runners: &'a WalkRunners,
    /// The source's sign-in, for a source that signs in itself: its state.
    /// `None` keeps no state.
    sign_in: Option<&'a SourceSignIn>,
}

/// A source context's state calls, over the source's sign-in: the probe's
/// context and a flight's answer them alike.
struct SourceStateAccess<'a> {
    source: &'a SourceDecl,
    sign_in: Option<&'a SourceSignIn>,
}

impl SourceStateAccess<'_> {
    /// The state a state call names, or why there is none.
    fn state(&self, what: &str) -> anyhow::Result<crate::engine::credential_state::SignInState> {
        self.sign_in.map(|s| s.state.clone()).ok_or_else(|| {
            anyhow::anyhow!(
                "{what}: credential source {} keeps no state (it declares no sign-in)",
                self.source.label()
            )
        })
    }

    async fn read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let state = self.state("state_read")?;
        let rel = rel.to_owned();
        hcore::blocking::run(move || state.read(&rel)).await
    }

    async fn write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        let state = self.state("state_write")?;
        let (rel, bytes) = (rel.to_owned(), bytes.to_vec());
        hcore::blocking::run(move || state.write(&rel, &bytes)).await
    }

    async fn remove(&self, rel: &str) -> anyhow::Result<()> {
        let state = self.state("state_remove")?;
        let rel = rel.to_owned();
        hcore::blocking::run(move || state.remove(&rel)).await
    }

    /// The stored answer only: a variable is read by `heph auth login`
    /// alone (I-S5). Only in a scope the sign-in declares: the material
    /// read from it is keyed on that scope's generation.
    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        let state = self.state("choice")?;
        if let Some(sign_in) = self.sign_in {
            sign_in::check_declared_scope(sign_in, scope)?;
        }
        let (id, scope) = (id.to_owned(), scope.to_owned());
        Ok(
            hcore::blocking::run(move || state.stored_choice(&id, &scope))
                .await?
                .map(|c| c.value),
        )
    }
}

impl EngineSourceCtx<'_> {
    fn state(&self) -> SourceStateAccess<'_> {
        SourceStateAccess {
            source: self.source,
            sign_in: self.sign_in,
        }
    }
}

#[async_trait::async_trait]
impl SourceContext for EngineSourceCtx<'_> {
    fn root(&self) -> &Path {
        &self.engine.cfg.root
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        Arc::new(host_env)
    }

    fn kinds(&self) -> &[hplugin::credential::source::MaterialKindDecl] {
        self.engine.presenters.kinds()
    }

    /// With `tools` on the declaration, `program` is looked up only in the
    /// staged tools, at the fetch: the probe asks whether every tool's def
    /// resolves and builds none of them (I8). The host's PATH (or a runner's)
    /// is never asked, so a host binary of the same name never makes the
    /// source apply.
    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let tools = self.source.tools();
        if !tools.is_empty() {
            return self.engine.probe_tools(self.rs, self.addr, tools).await;
        }
        self.engine
            .probe_program(self.rs, self.addr, program, runner, self.runners)
            .await
    }

    async fn run_command(&self, _req: CommandRequest) -> anyhow::Result<CommandOutput> {
        // A source runs its command in its flight's own context
        // (`FlightSourceCtx`), never in its probe's.
        anyhow::bail!(
            "credential {}: a source's probe runs no command of its own ({}); it asks `resolves`",
            self.addr,
            self.source.label()
        )
    }

    fn state_dir(&self) -> Option<&Path> {
        self.sign_in.map(|s| s.state.dir())
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.state().read(rel).await
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.state().write(rel, bytes).await
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        self.state().remove(rel).await
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        self.state().choice(id, scope).await
    }
}

/// How many times a fetch goes round when a nested credential lapses between
/// B and its flight, as the admission lapse rule does.
const LAPSE_ROUNDS: usize = 3;

/// Test-only: what a producer flight runs before `execute(P)`.
#[cfg(any(test, feature = "test-support"))]
pub type ProducerFlightHook = Arc<
    dyn Fn(Arc<Engine>, Arc<RequestState>) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
>;

/// Past the source's own `timeout`, how long heph waits for a command to
/// report its own timeout before it stops the source itself (D-W13).
const SOURCE_BOUND_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// heph's bound on one run of a source that runs no command of its own
/// (D-W13): the source reports no timeout, so the engine sets one.
const SOURCE_DEFAULT_BOUND: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Who started a flight: what it publishes to the cell with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Fetch,
    Refresh,
}

/// What phase B resolved for one credential under one chain: the source, its
/// resolution key, and everything the source run needs, so phase C reaches no
/// engine edge. It holds no material and no `EResult`.
///
/// The material it produced keeps it ([`Acquired::kept`]), so a refresh
/// re-runs it without walking; it lives as long as that material is held (a
/// cell, a helper socket's entry). Nested credentials keep their own, so the
/// resolutions form a DAG: a loop is refused before any resolution exists.
pub(crate) struct Resolution {
    def: Arc<CredentialDef>,
    index: usize,
    key: String,
    /// The source's own credentials, in order.
    nested: Vec<NestedDecl>,
    runners: Arc<WalkRunners>,
    run: SourceRun,
    /// What the material is derived under ([`Acquired::derived_from`]),
    /// settled: walked in B with the parents the key folds.
    derived_from: Arc<[String]>,
    /// `persist = False` on the credential or up what it is derived from
    /// ([`Acquired::memory_only`]): the store is neither read nor written.
    memory_only: bool,
}

impl std::fmt::Debug for Resolution {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolution")
            .field("key", &self.key)
            .field("index", &self.index)
            .finish_non_exhaustive()
    }
}

impl Resolution {
    /// The declaration the resolution was made from.
    pub(crate) fn def(&self) -> &CredentialDef {
        &self.def
    }

    /// The index of the source it chose in [`Self::def`].
    pub(crate) fn index(&self) -> usize {
        self.index
    }

    /// The resolution key, before any `env_digest`: the key of the command
    /// flight a refresh of it joins ([`Acquired::flight_key`]).
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    fn source(&self, addr: &Addr) -> anyhow::Result<&SourceDecl> {
        self.def.sources.get(self.index).ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: chain walk named a source that is not in the chain")
        })
    }
}

/// One of a source's own credentials, as B resolved it.
struct NestedDecl {
    addr: Addr,
    /// The chain it was acquired under.
    under: Chain,
    key: String,
    /// Its [`Acquired::flight_key`]: the flight a refresh of it joins.
    flight_key: String,
    /// The source it came from, in its own chain.
    index: usize,
    /// The resolution that produced it, which a refresh of this source
    /// starts the nested credential's own refresh from.
    kept: Option<Arc<Resolution>>,
    def: Arc<CredentialDef>,
    deferred: BTreeMap<String, String>,
    /// Its [`Acquired::memory_only`]: a refresh of it neither reads the
    /// store nor writes it.
    memory_only: bool,
}

/// Where a delegation's or a producer's material came from, for
/// [`Acquired::env_derived`].
#[derive(Debug, Clone, Copy)]
enum Derived {
    /// From its source alone: env-derived only through its own
    /// `env_digest`.
    Own,
    /// From a delegate whose material is env-derived, or a producer whose
    /// dependency closure used env-derived material.
    Env,
    /// From a producer whose run held another identity of one of its
    /// credentials than the key it is filed under names: not written, so
    /// that key never serves it to a run holding the identity it names.
    Diverged,
}

/// The credentials a producer's dependency closure uses, as the walk
/// acquired them ([`Engine::producer_closure`]).
#[derive(Debug, Default)]
struct ProducerClosure {
    /// A [`producer_credential_parent`] for each, by address: beside the
    /// chain's keys in the producer's resolution key.
    parents: Vec<String>,
    /// Whether any of them is env-derived (D22): the producer's material is
    /// then env-derived too, and never written.
    env_derived: bool,
    /// Whether any of them is memory-only ([`Acquired::memory_only`]): the
    /// producer's material is then memory-only too.
    memory_only: bool,
    /// Each of them and what each was derived under: forgetting any of them
    /// forgets the producer's material.
    derived_from: Vec<String>,
    /// The key each was acquired under, by address: the identity the
    /// producer's key names, which its run is checked against. Which target
    /// uses it, and how it is presented, are declarations: they cannot change
    /// between the key and the run, so there is nothing to check of them.
    keyed: BTreeMap<String, String>,
}

/// A credential a producer's dependency closure uses, and every use of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClosureCredential {
    addr: Addr,
    /// In no order.
    uses: Vec<CredentialUse>,
}

/// One target naming a credential.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CredentialUse {
    /// The target that names it.
    consumer: String,
    /// Its index among the credentials that target names, which the run can
    /// see: their `PATH` directories come in this order
    /// ([`CredentialMount::path_prefix`]).
    position: usize,
    /// The id the target's driver gave the input: what tells two credential
    /// options of one driver apart.
    origin_id: String,
}

/// The parent a producer's key folds for credential `cred`, acquired under
/// `key`, which its dependency closure uses:
/// `producer-credential:<addr>:<key>:<digest>`, the digest over how it is
/// presented (`present`, as declared) and each of its `uses`.
///
/// No def hash holds a target's `credentials`, so which target acts as which
/// identity is bound here alone: without the uses, a producer and its dep
/// trading credentials would keep the key and be served what the other
/// arrangement minted. The uses are hashed sorted, so the order the walk met
/// them in does not reach the key, and every field is length-prefixed, so no
/// two lists of uses write the same bytes.
fn producer_credential_parent(
    cred: &Addr,
    key: &str,
    present: &str,
    uses: &[CredentialUse],
) -> String {
    use std::hash::Hasher as _;
    let mut uses: Vec<&CredentialUse> = uses.iter().collect();
    uses.sort_unstable();
    let mut h = xxhash_rust::xxh3::Xxh3Default::new();
    let mut field = |bytes: &[u8]| {
        h.write_u64(bytes.len() as u64);
        h.write(bytes);
    };
    field(present.as_bytes());
    for CredentialUse {
        consumer,
        position,
        origin_id,
    } in uses
    {
        field(consumer.as_bytes());
        field(&(*position as u64).to_le_bytes());
        field(origin_id.as_bytes());
    }
    format!(
        "producer-credential:{}:{key}:{:016x}",
        cred.format(),
        h.finish()
    )
}

/// What phase C runs.
enum SourceRun {
    /// A source component's `acquire`: a command flight.
    Component {
        kind: Arc<dyn CredentialSource>,
        config: serde_json::Value,
        /// The source's sign-in, for a source that signs in itself: the
        /// state its context reads and writes, and what it passes through.
        sign_in: Option<Arc<SourceSignIn>>,
    },
    /// Another credential's material. `delegate` is the key its material
    /// carried when the walk resolved it, which the delegating credential's
    /// key folds as `delegate:<key>`.
    Delegated {
        target: Addr,
        chain: Chain,
        delegate: String,
        /// The delegate's material is memory-only ([`Acquired::memory_only`]).
        memory_only: bool,
    },
    /// A producer target's outputs: a producer flight. `closure` is what
    /// its dependency closure used, and `inputs` the `producer-inputs:<digest>`
    /// of what its hashed inputs hold (none without any), which its key folds.
    /// P's `hashin` is not here: phase C computes it only when the store has
    /// nothing under the key, so a store hit runs none of P's uncached deps.
    Producer {
        target: Addr,
        spec: Arc<crate::engine::spec::EngineTargetSpec>,
        linked: Arc<crate::engine::link::LinkedTargetDef>,
        closure: ProducerClosure,
        inputs: Option<String>,
    },
}

/// What a command flight holds of the engine: no `new_state`, no
/// `result_addr`, no `RequestState` (I-W1). The engine itself is borrowed
/// only for synchronous calls, so a flight never keeps it alive across an
/// await, and the engine's drop cancels `token`.
#[derive(Clone)]
struct FlightEngine {
    engine: std::sync::Weak<Engine>,
    token: hcore::hasync::StdCancellationToken,
    lock: Arc<CredentialLock>,
    home: PathBuf,
    root: PathBuf,
    /// Every registered material kind (G3), for the source's
    /// [`SourceContext::kinds`]: copied, as the engine is held weakly.
    kinds: Arc<[hplugin::credential::source::MaterialKindDecl]>,
    /// The engine's presenters: what the flight awaits of a presenter, it
    /// awaits through these, never holding the engine.
    presenters: Arc<PresenterRegistry>,
    /// The engine's wall clock: material ages on it, not on the system's,
    /// so a test that advances it lapses what a flight reads.
    wall_clock: Arc<crate::engine::wall_clock::WallClock>,
}

impl FlightEngine {
    fn of(engine: &Arc<Engine>) -> Self {
        Self {
            engine: Arc::downgrade(engine),
            token: engine.credential_flights.clone(),
            lock: Arc::clone(&engine.credential_lock),
            home: engine.home.to_path_buf(),
            root: engine.cfg.root.clone(),
            kinds: engine.presenters.kinds().into(),
            presenters: Arc::clone(&engine.presenters),
            wall_clock: Arc::clone(&engine.wall_clock),
        }
    }

    fn store(&self) -> crate::engine::credential_store::CredentialStore {
        crate::engine::credential_store::CredentialStore::new(&self.home)
    }

    /// Run `f` on the engine, synchronously.
    fn with<R>(&self, f: impl FnOnce(&Arc<Engine>) -> R) -> anyhow::Result<R> {
        let engine = self
            .engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the engine shut down"))?;
        Ok(f(&engine))
    }
}

/// Whether phase B keys a source that signs in itself under its state's
/// generation ([`Engine::resolve_source_keyed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenerationKey {
    /// Read it (once per request, I-S7) and fold it in; signed out fails.
    Read,
    /// A sign-in's own commands: not read, not keyed.
    NotRead,
}

/// A command flight: its own task, on its own token (§10 A2).
struct CommandFlight {
    fe: FlightEngine,
    cell: Arc<CredentialCell>,
    addr: Addr,
    res: Arc<Resolution>,
    /// The source's own credentials, as C took them.
    nested: Vec<Acquired>,
    /// The refreshes of them its command asked for through its helper
    /// socket, which a failure of the source is put down to (A4).
    answers: Arc<crate::engine::credential_flight::NestedAnswers>,
    origin: Origin,
    /// The permit a top-level waiter moved in when it created the flight
    /// (D-W10): held until the command exits, through any detach, or given
    /// back before a wait on another process's lock and never taken again
    /// (D-W11, A6). Taking one while holding the lock would make a permit
    /// holder wait on a permit.
    permit: parking_lot::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    /// What its re-check under the lock may answer with: any usable
    /// material for a fetch, only material fresher than what it replaces
    /// for a top-level refresh.
    want: StoreHit,
    seed: Seed,
}

/// What one source command runs with ([`Engine::run_flight_command`]): a
/// command flight's, or a sign-in's, which runs under its state's lock with
/// what it resolved and took before that lock, no flight-map entry and no
/// permit (a sign-in is the person's, serialised by that lock).
#[derive(Clone, Copy)]
struct CommandRun<'a> {
    fe: &'a FlightEngine,
    addr: &'a Addr,
    res: &'a Resolution,
    /// The source's own credentials, in `res.nested`'s order.
    nested: &'a [Acquired],
    /// The refreshes of them its command asks for through its helper socket.
    answers: &'a Arc<crate::engine::credential_flight::NestedAnswers>,
    /// The command is a sign-in's: its helper socket refreshes nothing
    /// ([`CannotRefresh::DuringSignIn`]).
    sign_in: bool,
    /// Stops the command.
    token: &'a hcore::hasync::StdCancellationToken,
}

impl CommandRun<'_> {
    /// Whether `program` resolves for `source`'s command: on the host, or
    /// under a runner B prepared (never one prepared here, which would be a
    /// build inside a command).
    async fn resolves(
        &self,
        source: &SourceDecl,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let Some(runner) = runner else {
            return Ok(probe_local(&self.fe.root, program));
        };
        let runner_addr = parse_credential_addr(runner, self.addr)?;
        let prepared = self.res.runners.get(&runner_addr).ok_or_else(|| {
            anyhow::Error::new(RunnerNotResolved {
                credential: self.addr.clone(),
                source: source.label(),
                runner: runner_addr.clone(),
            })
        })?;
        probe_under(&prepared, &self.fe.root, program, &runner_addr, self.token).await
    }

    /// Who the command's helper socket serves.
    fn helper_owner(&self) -> HelperOwner {
        let answers = Arc::clone(self.answers);
        if self.sign_in {
            HelperOwner::SignIn(answers)
        } else {
            HelperOwner::Flight(answers)
        }
    }
}

impl CommandFlight {
    /// The flight's own command run.
    fn command_run(&self) -> CommandRun<'_> {
        CommandRun {
            fe: &self.fe,
            addr: &self.addr,
            res: &self.res,
            nested: &self.nested,
            answers: &self.answers,
            sign_in: false,
            token: &self.seed.token,
        }
    }

    async fn run(self) -> FlightOutcome {
        let _remove = RemoveOnExit {
            cell: Arc::clone(&self.cell),
            key: self.res.key.clone(),
            id: self.seed.id,
        };
        // The engine's drop ends the flight, and its command with it.
        let _engine_gone = crate::engine::run_timeout::AbortOnDrop(tokio::spawn(
            enclose::enclose!((self.fe.token => parent, self.seed.token => token) async move {
                tokio::select! {
                    () = hcore::hasync::Cancellable::cancelled(&parent) => token.cancel(),
                    () = hcore::hasync::Cancellable::cancelled(&token) => {}
                }
            }),
        ));
        let out = self.body().await.map_err(Arc::new);
        // Before `_remove` takes the entry out of the map.
        remember_flight_failure(&self.cell, &self.addr, &self.res.key, &out, self.fe.store()).await;
        out
    }

    async fn body(&self) -> anyhow::Result<Acquired> {
        let key = self.res.key.as_str();
        let addr = &self.addr;
        let source = self.res.source(addr)?;
        let SourceRun::Component {
            kind,
            config,
            sign_in,
        } = &self.res.run
        else {
            anyhow::bail!("credential {addr}: a command flight for a source that runs no command");
        };

        // Before the lock, so no presenter is waited on under it. An error
        // among them is `finish_acquired`'s to return. Its last waiter leaving
        // ends the wait, as it ends the one for the lock.
        let accepted = tokio::select! {
            biased;
            () = hcore::hasync::Cancellable::cancelled(&self.seed.token) => {
                return Err(FlightCancelled.into());
            }
            a = accepted_by_calls(&self.fe.presenters, &self.res.def, source) => a,
        };

        // Cross-process lock, so two concurrent `heph` invocations do not both
        // drive an interactive vendor CLI for the same credential.
        self.seed.phase.set(Phase::AwaitingOtherProcess);
        let _guard = match self.fe.lock.try_write(key)? {
            Some(g) => g,
            // Another process holds it, for as long as its sign-in takes:
            // wait without a permit (D-W11), so this flight's own waiters
            // never wait on another process through one.
            None => {
                drop(self.permit.lock().take());
                tokio::select! {
                biased;
                () = hcore::hasync::Cancellable::cancelled(&self.seed.token) => {
                    return Err(FlightCancelled.into());
                }
                g = self.fe.lock.write(key) => g.with_context(|| format!("lock credential {addr}"))?,
                }
            }
        };
        // Re-check under the lock: the process we waited for may have just
        // written the entry. A refresh's flight is not answered by the
        // material it replaces, which a refresh ahead finds still usable.
        let now = self.fe.wall_clock.now();
        if let Some(a) = self.cell.answer_under(now, key, self.want) {
            return Ok(a);
        }
        // Memory-only material is never served from the store: an entry
        // written before `persist = False` was declared (the option is not in
        // the key) must not outlive that declaration.
        let hit = if self.res.memory_only {
            None
        } else {
            self.want.get(&self.fe.store(), key, now)
        };
        if let Some(hit) = hit {
            let a = from_store(hit, &self.res);
            self.publish(&a);
            return Ok(a);
        }
        // I-W6, R-I7, D37: a waiter that found no flight may have missed one
        // that just failed (its waiters had not read the memory yet when it
        // left the map, which it did only after recording its failure), or
        // passed A before that failure was recorded: the remembered failure
        // is the answer, no source runs again. A first fetch's flight too:
        // a first fetch takes the memory, at A and here alike.
        if let Some(e) = self
            .cell
            .remembered_source_failure_under(addr, key.to_owned(), self.fe.store())
            .await
        {
            return Err(e);
        }
        let now = self.fe.wall_clock.now();
        for (n, got) in self.res.nested.iter().zip(&self.nested) {
            if !got.material.usable_at(now, got.acquired_at) {
                return Err(InputsLapsed {
                    credential: n.addr.clone(),
                }
                .into());
            }
        }

        // Killed before it ran (its last waiter left before the task was
        // first polled, or while it took the lock): no command, no publish.
        // The waiters of a killed flight are gone or start again from A.
        if self.seed.token.is_cancelled() {
            return Err(FlightCancelled.into());
        }
        self.seed.phase.set(Phase::Running);
        let acquired_at = self.fe.wall_clock.now();
        let ctx = FlightSourceCtx {
            flight: self,
            source,
            sign_in: sign_in.as_deref(),
            command_failed: std::sync::atomic::AtomicBool::new(false),
        };
        let bound = source_bound(source);
        let acquire = kind.acquire(&ctx, config);
        #[cfg(test)]
        let acquire = crate::engine::credential_flight::FLIGHT_ANSWERS
            .scope(Arc::clone(&self.answers), acquire);
        let got = match tokio::time::timeout(bound, acquire).await {
            Ok(got) => got,
            Err(_) => {
                self.seed.token.cancel_timed_out();
                Err(SourceTimedOut {
                    credential: addr.clone(),
                    label: source.label(),
                    after: bound,
                }
                .into())
            }
        };
        // A4: the source failed while a credential it needs, asked for again
        // by its command, had no material for it. Typed, so the failure
        // names that credential rather than only the command's exit.
        let got = got.map_err(|e| match self.answers.unmet() {
            Some((credential, answer)) => {
                anyhow::Error::new(crate::engine::credential_flight::NestedNotMaterial {
                    credential,
                    answer,
                    source: e.into(),
                })
            }
            None => e,
        });
        // I-W6: what the D37 memory may keep is decided here, typed, where
        // the flight still knows who started it and why it ended: only the
        // source's own failure, in a flight a refresh started, and not a
        // stop of the flight's own token (a waiter's cancel), unless that
        // stop was heph's bound on the source (D-W13).
        let own = self.origin == Origin::Refresh
            && (!self.seed.token.is_cancelled() || self.seed.token.timed_out());
        let material = match got.map_err(|e| {
            let remember = own
                && hcore::hmemoizer::find::<crate::engine::credential_flight::NestedNotMaterial>(
                    &e,
                )
                .is_none()
                && hcore::hmemoizer::find::<RunnerNotResolved>(&e).is_none();
            let seen = SourceRunSeen {
                remember,
                signs_in_itself: sign_in.is_some(),
                command_ran_and_failed: ctx
                    .command_failed
                    .load(std::sync::atomic::Ordering::Relaxed),
            };
            source_failed(e, addr, source, seen)
        })? {
            SourceAcquired::Material(m) => m,
            // Typed, never text: the same refusal a stale session gets, so
            // `heph auth login` is what the error offers.
            SourceAcquired::NeedsLogin { argv, reason } => {
                return Err(AuthRequiredError {
                    addr: addr.clone(),
                    source: source.label(),
                    login: argv,
                    remember: own,
                    reason,
                }
                .into());
            }
        };
        let acquired = self.fe.with(|e| {
            e.finish_acquired(
                addr,
                &self.res,
                source,
                material,
                acquired_at,
                Derived::Own,
                Arc::clone(&self.res.derived_from),
                accepted,
            )
        })??;
        self.publish(&acquired);
        Ok(acquired)
    }

    /// Publish to the cell, whether or not a waiter is left (D-W12).
    fn publish(&self, acquired: &Acquired) {
        // Either way only a later expiry replaces the cell's material (R-D6).
        match self.origin {
            Origin::Fetch => {
                self.cell.set(acquired.clone());
            }
            Origin::Refresh => {
                self.cell.publish(acquired.clone());
            }
        }
    }
}

/// heph's bound on one source run (D-W13): a command-running source's own
/// timeout plus a grace for it to report its own, or [`SOURCE_DEFAULT_BOUND`].
fn source_bound(source: &SourceDecl) -> std::time::Duration {
    source.command_timeout().map_or(SOURCE_DEFAULT_BOUND, |t| {
        t.saturating_add(SOURCE_BOUND_GRACE)
    })
}

/// A source's context inside its command flight: the program lookup and
/// `run_command` through a runner B prepared, and nothing else (I-W7).
struct FlightSourceCtx<'a> {
    flight: &'a CommandFlight,
    source: &'a SourceDecl,
    /// The source's sign-in, for a source that signs in itself: its state
    /// and what it passes through. `None` keeps no state.
    sign_in: Option<&'a SourceSignIn>,
    /// Set when a command of the source's own ran and failed
    /// ([`CommandFailedError`]): what the flight reads, since the error a
    /// source returns across the plugin seam carries no type.
    command_failed: std::sync::atomic::AtomicBool,
}

impl FlightSourceCtx<'_> {
    fn state(&self) -> SourceStateAccess<'_> {
        SourceStateAccess {
            source: self.source,
            sign_in: self.sign_in,
        }
    }
}

#[async_trait::async_trait]
impl SourceContext for FlightSourceCtx<'_> {
    fn root(&self) -> &Path {
        &self.flight.fe.root
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        Arc::new(host_env)
    }

    fn kinds(&self) -> &[hplugin::credential::source::MaterialKindDecl] {
        &self.flight.fe.kinds
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.flight
            .command_run()
            .resolves(self.source, program, runner)
            .await
    }

    async fn run_command(&self, mut req: CommandRequest) -> anyhow::Result<CommandOutput> {
        // Transport settings the declaration passes through, under the
        // command's own `env`; in no key.
        if let Some(sign_in) = self.sign_in {
            sign_in::add_pass_env(&mut req.env, &sign_in.decl.pass_env, |name| {
                std::env::var_os(name)
            });
        }
        let stdout = Engine::run_flight_command(self.flight.command_run(), self.source, req)
            .await
            .inspect_err(|e| {
                if e.is::<CommandFailedError>() {
                    self.command_failed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
            })?;
        Ok(CommandOutput { stdout })
    }

    fn state_dir(&self) -> Option<&Path> {
        self.sign_in.map(|s| s.state.dir())
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.state().read(rel).await
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.state().write(rel, bytes).await
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        self.state().remove(rel).await
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        self.state().choice(id, scope).await
    }
}

/// Wait on a flight, attached; leaving by the request's cancel is a cancel,
/// leaving on `bound` is a detach (D-W12): the flight runs on and publishes,
/// and this waiter answers [`CredentialLockBusy`].
///
/// The wait holds nothing but the attachment. The phase it watches is a
/// `watch` channel the flight writes without waiting, and the detach takes
/// the flight map's lock for one update. So no bound can deadlock: it only
/// ends a wait sooner.
async fn await_flight(
    token: &hcore::hasync::StdCancellationToken,
    attached: Attached,
    mut done: FlightFuture,
    bound: WaitBound,
    addr: &Addr,
) -> anyhow::Result<Acquired> {
    let started = tokio::time::Instant::now();
    // D33 measures only the time the flight is seen waiting on another
    // process; the other bounds need no phase.
    let mut phase = match bound {
        WaitBound::OtherProcess(_) => attached.phase().map(|p| p.watch()),
        WaitBound::None | WaitBound::Deadline(_) => None,
    };
    let mut awaiting_since = None;
    loop {
        let deadline = match bound {
            WaitBound::None => None,
            WaitBound::Deadline(d) => Some(d),
            WaitBound::OtherProcess(w) => {
                let awaiting = phase
                    .as_mut()
                    .is_some_and(|p| *p.borrow_and_update() == Phase::AwaitingOtherProcess);
                if awaiting {
                    let since = *awaiting_since.get_or_insert_with(tokio::time::Instant::now);
                    Some(since + w)
                } else {
                    awaiting_since = None;
                    None
                }
            }
        };
        let expired = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        };
        let changed = async {
            // A flight gone from the map ends `done` too.
            let gone = match phase.as_mut() {
                Some(p) => p.changed().await.is_err(),
                None => true,
            };
            if gone {
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            biased;
            () = hcore::hasync::Cancellable::cancelled(token) => {
                drop(attached);
                return Err(hplugin::error::CancelledError.into());
            }
            r = &mut done => {
                attached.settle();
                return r.map_err(hcore::hmemoizer::unwrap_arc_err);
            }
            () = expired => {
                attached.detach();
                return Err(CredentialLockBusy {
                    addr: addr.clone(),
                    waited: started.elapsed(),
                }
                .into());
            }
            () = changed => {}
        }
    }
}

/// What a top-level waiter has before it creates a command flight.
enum JoinOrPermit {
    /// The flight on its key, joined: a join adds no run and takes no
    /// permit.
    Joined(u64, crate::engine::credential_flight::FlightFuture),
    /// A permit, to move into the flight it creates (D-W10).
    Permit(tokio::sync::OwnedSemaphorePermit),
}

/// A top-level waiter's way to a command flight on `key` (D-W10): join the
/// one in the air, else wait for a permit, holding nothing. A flight
/// created on `key` while it waits (by an exempt waiter, or one that got a
/// permit first) is joined, and the permit wait dropped (cq r5 3), rather
/// than waited past for as long as other credentials' commands run.
///
/// Cannot deadlock: the waiter holds nothing while it waits, and the
/// creation wake-up only ends the wait early; a permit's wait is
/// [`refresh_permit`]'s. A wake-up for another key's flight re-checks this
/// key and waits again: at most one loop per flight created in the cell.
/// The permit wait is one future across those loops, so a waiter keeps its
/// place in the semaphore's queue; only the join check is redone.
async fn join_or_permit(
    cell: &CredentialCell,
    key: &str,
    permits: Arc<tokio::sync::Semaphore>,
    token: &hcore::hasync::StdCancellationToken,
    bound: WaitBound,
    addr: &Addr,
) -> anyhow::Result<JoinOrPermit> {
    let permit = refresh_permit(permits, token, bound, addr);
    tokio::pin!(permit);
    loop {
        // Registered before the check, so a flight created between the
        // check and the wait still wakes this one.
        let created = cell.flights.created();
        tokio::pin!(created);
        created.as_mut().enable();
        if let Some((id, done)) = cell.flights.join(key, FlightKind::Command) {
            return Ok(JoinOrPermit::Joined(id, done));
        }
        tokio::select! {
            biased;
            permit = &mut permit => return permit.map(JoinOrPermit::Permit),
            () = &mut created => {}
        }
    }
}

/// A [`REFRESH_CLI_MAX`](crate::engine::live_credential::REFRESH_CLI_MAX)
/// permit for a top-level waiter about to create a command flight
/// ([`PermitClass`]), waited for while it holds nothing: no flight, no lock.
/// Every holder is a flight whose wait is bounded without a permit (D-W10,
/// D-W11), so this wait ends. Until `token` is cancelled, or for the cache
/// client `bound`'s deadline, which covers its whole wait (D-W5).
async fn refresh_permit(
    permits: Arc<tokio::sync::Semaphore>,
    token: &hcore::hasync::StdCancellationToken,
    bound: WaitBound,
    addr: &Addr,
) -> anyhow::Result<tokio::sync::OwnedSemaphorePermit> {
    let started = tokio::time::Instant::now();
    let deadline = async {
        match bound {
            WaitBound::Deadline(d) => tokio::time::sleep_until(d).await,
            WaitBound::None | WaitBound::OtherProcess(_) => std::future::pending().await,
        }
    };
    tokio::select! {
        biased;
        () = hcore::hasync::Cancellable::cancelled(token) => {
            Err(hplugin::error::CancelledError.into())
        }
        permit = permits.acquire_owned() => {
            permit.with_context(|| format!("credential {addr}: the refresh permits closed"))
        }
        () = deadline => Err(CredentialLockBusy {
            addr: addr.clone(),
            waited: started.elapsed(),
        }
        .into()),
    }
}

/// A source's own `timeout`, which D33's bound never exceeds:
/// [`SOURCE_DEFAULT_BOUND`] for a source that runs no command.
fn source_timeout(source: &SourceDecl) -> std::time::Duration {
    source.command_timeout().unwrap_or(SOURCE_DEFAULT_BOUND)
}

impl Engine {
    /// Join or create the producer flight on `res`'s key.
    ///
    /// It runs on its owner's state, on a task of its own (as a command
    /// flight does, §10 A2); the owner leaving (cancelled, or its wait
    /// dropped) cancels it, and its joiners start again from phase A, one of
    /// them as the new owner (I-W5).
    ///
    /// Its own task, because P's run may hold its thread while its process
    /// lives (exec's output park on macOS is a `block_in_place`). Polled by
    /// a waiter, that waiter's poll would not return until P's process
    /// exited: an aborted owner's abort would never land, so its leave never
    /// ran and nothing ever stopped the process; a joiner polling it would
    /// never see the flight's token either. A waiter now only awaits the
    /// task's handle, and the owner's leave always runs.
    ///
    /// The flight's token is also P's run's stop ([`ExecuteFlags::stop`]):
    /// the run hears the owner leave directly, from the task that waits on
    /// P's process, and kills it, whether or not the run ever yields.
    ///
    /// Its material is keyed (`res.key`) by the declaration naming P and P's
    /// definition hash ([`producer_config_key`]), as an `exec` source's by
    /// its command: edit P's definition and a new process fetches again. It
    /// also folds the key of each credential P's dependency closure uses, and
    /// which targets use it ([`Engine::producer_closure`]), so another
    /// identity there, or the same ones held by other targets, keys apart,
    /// and what P's hashed inputs hold (`producer-inputs:`), not P's
    /// `hashin`: `hashin`, which the run needs, is computed by the caller on
    /// a store miss only.
    ///
    /// [`ExecuteFlags::stop`]: crate::engine::execute::ExecuteFlags::stop
    async fn join_producer_flight(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        cell: &Arc<CredentialCell>,
        addr: &Addr,
        res: &Arc<Resolution>,
        hashin: String,
    ) -> anyhow::Result<Acquired> {
        let (id, role, done) = cell.flights.join_or_create_as(
            crs.request_id(),
            &res.key,
            FlightKind::Producer,
            |seed| {
                let id = seed.id;
                let flight = enclose::enclose!((self => engine, crs, cell, addr, res) async move {
                    let _remove = RemoveOnExit {
                        cell: Arc::clone(&cell),
                        key: res.key.clone(),
                        id: seed.id,
                    };
                    seed.phase.set(Phase::Running);
                    let producer = match &res.run {
                        SourceRun::Producer { target, .. } => target.clone(),
                        _ => addr.clone(),
                    };
                    // A panic is every waiter's `FlightPanicked`, with
                    // its message, as a command flight's is.
                    let run = std::panic::AssertUnwindSafe(
                        crate::engine::credential_flight::in_producer_flight(
                            &producer,
                            engine.producer_flight(&crs, &addr, &res, &hashin, &seed.token),
                        ),
                    )
                    .catch_unwind();
                    tokio::select! {
                        biased;
                        () = hcore::hasync::Cancellable::cancelled(&seed.token) => {
                            Err(Arc::new(anyhow::Error::new(FlightCancelled)))
                        }
                        r = run => match r {
                            // The owner left while P's run ended: its
                            // request was cancelled (P's run hears that
                            // token before the owner's wait does) or its
                            // wait went. Whatever the run returned then,
                            // a cancellation as a rule, is the owner's
                            // own and not the joiners' failure: they take
                            // over (I-W5). Decided from the tokens, both
                            // set before a run they stopped can return.
                            Ok(Err(_))
                                if seed.token.is_cancelled()
                                    || crs.ctoken().is_cancelled() =>
                            {
                                Err(Arc::new(anyhow::Error::new(FlightCancelled)))
                            }
                            Ok(r) => r.map_err(Arc::new),
                            Err(panic) => Err(Arc::new(anyhow::Error::new(FlightPanicked {
                                message: panic_payload_message(panic.as_ref()),
                            }))),
                        },
                    }
                });
                let handle = tokio::spawn(flight);
                flight_future(handle, Arc::clone(cell), res.key.clone(), id)
            },
        );
        let owner = role == Role::Owner;
        let attached = Attached::new(Arc::clone(cell), res.key.clone(), id, owner);
        // A producer flight has no detach (I-W5): nobody with a bound joins it.
        let wait = await_flight(crs.ctoken(), attached, done, WaitBound::None, addr);
        if role == Role::JoinedAnotherRequest {
            // P runs on the owner's request, whose dependencies this one's
            // graph does not have. For a flight of this request it does, and
            // announcing would release lookups the flight does not need.
            self.announce_if_blocked(crs, addr, wait).await
        } else {
            wait.await
        }
    }

    async fn producer_flight(
        self: &Arc<Self>,
        crs: &Arc<RequestState>,
        addr: &Addr,
        res: &Arc<Resolution>,
        hashin: &str,
        stop: &hcore::hasync::StdCancellationToken,
    ) -> anyhow::Result<Acquired> {
        let source = res.source(addr)?;
        let key = res.key.as_str();
        // Before the lock, so no presenter is waited on under it.
        let accepted = accepted_by_calls(&self.presenters, &res.def, source).await;
        // Another process may hold it through a run of P, whose dependencies
        // no graph here has.
        let _guard = self
            .announce_if_blocked(crs, addr, self.credential_lock_guard(key))
            .await
            .with_context(|| format!("lock credential {addr}"))?;
        // Memory-only material is not served from the store, as C does not
        // serve it: an entry written before `persist = False` was declared
        // (the option is not in the key) must not outlive that declaration.
        // `finish_acquired` neither promotes nor writes it, and marks it
        // memory-only, so what is derived from it is too.
        if !res.memory_only
            && let Some(hit) = self.credential_store().get(key, self.wall_clock.now())
        {
            return Ok(from_store(hit, res));
        }
        let acquired_at = self.wall_clock.now();
        let (material, held) = self
            .run_producer(crs, addr, res, hashin, stop)
            .await
            .map_err(|e| acquire_failed(e, addr, source))?;
        let SourceRun::Producer { closure, .. } = &res.run else {
            anyhow::bail!("credential {addr}: a producer flight for a source with no producer");
        };
        // What the run held, beside what the closure acquired for the key:
        // forgetting what the run's credentials were derived from forgets
        // this too. A run holding another identity than the key names minted
        // what that key does not name.
        let mut diverged = false;
        let mut derived_from = res.derived_from.to_vec();
        for id in held {
            diverged |= closure.keyed.get(&id.addr) != Some(&id.key);
            derived_from.extend(id.derived_from.iter().cloned());
            derived_from.push(id.addr);
        }
        // The deps' runs held theirs out of sight, from the same cells the
        // closure was keyed from (`Chain::for_producer`: no parents). A cell
        // that no longer holds the key it was keyed on was forgotten or
        // filled again under another while they ran (a chain falling back
        // after a lapse), and a dep may have run with that other identity.
        diverged |= closure.keyed.iter().any(|(cred, key)| {
            self.credential_cache
                .peek(cred, &[])
                .is_none_or(|now| now.key != *key)
        });
        // Minted from env-derived material, it is env-derived too (D22): its
        // key already moves with that material's, and it is not written.
        let derived = if closure.env_derived {
            Derived::Env
        } else if diverged {
            Derived::Diverged
        } else {
            Derived::Own
        };
        self.finish_acquired(
            addr,
            res,
            source,
            material,
            acquired_at,
            derived,
            settled(derived_from),
            accepted,
        )
    }
}

/// What the store holds, as an [`Acquired`] from source `res.index`.
fn from_store(hit: crate::engine::credential_store::Hit, res: &Arc<Resolution>) -> Acquired {
    stored(hit, res.index, &res.key, Some(Arc::clone(res)))
}

/// What the store holds under `key`, as an [`Acquired`] from source `index`.
fn stored(
    hit: crate::engine::credential_store::Hit,
    index: usize,
    key: &str,
    kept: Option<Arc<Resolution>>,
) -> Acquired {
    redact_plugin_logs(key, &hit.material);
    Acquired {
        material: hit.material,
        source: hit.source,
        source_index: index,
        acquired_at: hit.acquired_at,
        key: key.to_owned(),
        // The store keeps no material keyed by an `env_digest`.
        flight_key: key.to_owned(),
        from_disk: true,
        env_derived: false,
        // A store hit is never memory-only.
        memory_only: false,
        // What the entry recorded, and what this walk found: an entry
        // re-read after a parent joined still names it.
        derived_from: settled(
            kept.iter()
                .flat_map(|r| r.derived_from.iter().cloned())
                .chain(hit.derived_from)
                .collect(),
        ),
        kept,
    }
}

/// A source run's failure, naming the credential and its source, unless it
/// is a loop, whose path names each hop already.
fn acquire_failed(e: anyhow::Error, addr: &Addr, source: &SourceDecl) -> anyhow::Error {
    source_failed(e, addr, source, SourceRunSeen::default())
}

/// What a command flight saw of its source's run, beside the error.
#[derive(Debug, Clone, Copy, Default)]
struct SourceRunSeen {
    /// I-W6's marker: the flight classified the failure as its source's
    /// own, in a refresh.
    remember: bool,
    /// The source signs in itself: `heph auth login` repairs it.
    signs_in_itself: bool,
    /// A command of the source's own ran and failed. Across the plugin seam
    /// the source's error carries no type, so the chain alone would miss it.
    command_ran_and_failed: bool,
}

/// [`acquire_failed`], with what the command flight saw of the run.
fn source_failed(
    e: anyhow::Error,
    addr: &Addr,
    source: &SourceDecl,
    seen: SourceRunSeen,
) -> anyhow::Error {
    if hcore::hmemoizer::find::<CredentialLoop>(&e).is_some() {
        return e;
    }
    let ran_and_failed = seen.command_ran_and_failed
        || hcore::hmemoizer::downcast_chain_ref::<CommandFailedError>(&e).is_some();
    let sign_in = ran_and_failed && (seen.signs_in_itself || !source_login(source).is_empty());
    e.context(AcquireFailed {
        addr: addr.clone(),
        source: source.label(),
        sign_in,
        remember: seen.remember,
    })
}

/// Whether the D37 memory keeps `e` for `credential` (I-W6): only when the
/// command flight marked it as `credential`'s own source failing in a
/// flight a refresh started. Found typed through the memo wrapper, as
/// [`hcore::hmemoizer::find`] walks it; the outermost marker is the
/// credential's own, so a nested credential's failure is not the outer
/// one's. A cancel, a `Busy`, a first fetch, `InputsLapsed`,
/// `NestedNotMaterial` and `RunnerNotResolved` carry no marker.
pub(crate) fn remembered_failure(e: &anyhow::Error, credential: &Addr) -> bool {
    hcore::hmemoizer::find::<AcquireFailed>(e).is_some_and(|f| f.remember && f.addr == *credential)
        || hcore::hmemoizer::find::<AuthRequiredError>(e)
            .is_some_and(|f| f.remember && f.addr == *credential)
}

/// A flight task's handle, as the future every waiter of flight `id` on
/// `key` awaits.
///
/// The task builds its [`RemoveOnExit`] when first polled. A task the
/// runtime dropped before that (it was shutting down) never did, so its
/// entry is removed here, by the first waiter that polls this, and every
/// waiter gets [`FlightCancelled`]: from phase A again, onto a new flight.
/// Not built in the `create` closure and moved into the task instead: that
/// closure runs under the flight map's lock, and a spawn onto a runtime
/// that is shutting down drops the task's future on the spot, so the
/// guard's `remove` would take that lock again on the same thread.
fn flight_future(
    handle: tokio::task::JoinHandle<FlightOutcome>,
    cell: Arc<CredentialCell>,
    key: String,
    id: u64,
) -> FlightFuture {
    async move {
        handle.await.unwrap_or_else(|e| {
            if e.is_panic() {
                return Err(Arc::new(anyhow::Error::new(FlightPanicked {
                    message: panic_payload_message(e.into_panic().as_ref()),
                })));
            }
            cell.flights.remove(&key, id);
            Err(Arc::new(anyhow::Error::new(FlightCancelled)))
        })
    }
    .boxed()
    .shared()
}

/// I-W6, R-I7: a command flight on `key` that ended with `out`, a failure
/// it marked as `addr`'s own source failing in a flight a refresh started
/// ([`remembered_failure`]), records it in `cell`'s memory against `key`'s
/// entry stamp, **before** its map entry is removed: a refresh arriving
/// after the flight finds either the flight or the memory, never neither,
/// so the source does not run twice. A flight no waiter is left on (all
/// detached) records it too.
async fn remember_flight_failure(
    cell: &CredentialCell,
    addr: &Addr,
    key: &str,
    out: &FlightOutcome,
    store: impl std::borrow::Borrow<CredentialStore> + Send + 'static,
) {
    let Err(e) = out else { return };
    if !remembered_failure(e, addr) {
        return;
    }
    let owned = key.to_owned();
    let stamp = hcore::blocking::run(move || store.borrow().entry_stamp(&owned)).await;
    cell.live
        .remember(key, format!("{e:#}"), Some(Arc::clone(e)), stamp);
}

/// A refresh's end as [`Rerun`]: a typed [`RefreshCannot`] is `Cannot`, a
/// detach at its bound ([`CredentialLockBusy`]) is `Busy`.
fn rerun_of(refreshed: anyhow::Result<Acquired>) -> anyhow::Result<Rerun> {
    match refreshed {
        Ok(acquired) => Ok(Rerun::Acquired(acquired)),
        Err(e) => {
            if let Some(cannot) = hcore::hmemoizer::find::<RefreshCannot>(&e) {
                Ok(Rerun::Cannot(cannot.why))
            } else if hcore::hmemoizer::find::<CredentialLockBusy>(&e).is_some() {
                Ok(Rerun::Busy)
            } else {
                Err(e)
            }
        }
    }
}

/// A test's stand-in for a refresh's command flight: `fake` runs in a
/// command flight on `key` in `cell`'s flight map, joined or created as
/// [`Engine::rerun_without_engine`]'s is, as a top-level waiter: it joins
/// the flight in the air with no permit, else takes a permit of `permits`
/// (the process's when `None`) before it creates the flight and moves it
/// in (D-W10's order, [`join_or_permit`]). The flight's token drops `fake`
/// when its last waiter leaves by cancel (R-I1).
///
/// Its body is [`CommandFlight::body`]'s where a refresh's sharing rests on
/// it: it answers from the cell under `want` before `fake` runs, and
/// publishes what `fake` brings before it leaves the map. Without them a
/// refresh that missed a finished flight, which the real flight answers
/// from the cell, ran `fake` a second time.
#[cfg(test)]
pub(crate) async fn fake_flight(
    cell: &Arc<CredentialCell>,
    key: &str,
    addr: &Addr,
    store: &Arc<CredentialStore>,
    permits: Option<Arc<tokio::sync::Semaphore>>,
    want: StoreHit,
    fake: crate::engine::live_credential::FakeRun,
) -> anyhow::Result<Rerun> {
    let token = hcore::hasync::StdCancellationToken::new();
    let permits = permits.unwrap_or_else(crate::engine::live_credential::refresh_cli);
    let (id, owner, done) = match join_or_permit(cell, key, permits, &token, WaitBound::None, addr)
        .await?
    {
        JoinOrPermit::Joined(id, done) => (id, false, done),
        JoinOrPermit::Permit(permit) => cell
        .flights
        .join_or_create(key, FlightKind::Command, |seed| {
            let id = seed.id;
            let own_key = key.to_owned();
            let run = enclose::enclose!((cell, addr, store) async move {
                let _remove = RemoveOnExit {
                    cell: Arc::clone(&cell),
                    key: own_key.clone(),
                    id: seed.id,
                };
                // Held until the fake ends, as a command flight's.
                let _permit = permit;
                let fake = async {
                    // As a refresh's command flight re-checks the cell
                    // before its source: a flight that finished just before
                    // this one was created published its material there.
                    if let Some(a) = cell.answer_under(SystemTime::now(), &own_key, want) {
                        return Ok(a);
                    }
                    // As a refresh's command flight does before its source.
                    if let Some(e) = cell
                        .remembered_source_failure_under(&addr, own_key.clone(), Arc::clone(&store))
                        .await
                    {
                        return Err(e);
                    }
                    match fake().await {
                        // Published before the flight leaves the map, as
                        // a refresh's command flight does (D-W12).
                        Ok(Rerun::Acquired(a)) => {
                            cell.publish(a.clone());
                            Ok(a)
                        }
                        Ok(Rerun::Cannot(why)) => Err(RefreshCannot {
                            credential: addr.clone(),
                            why,
                        }
                        .into()),
                        Ok(Rerun::Busy) => Err(CredentialLockBusy {
                            addr: addr.clone(),
                            waited: std::time::Duration::ZERO,
                        }
                        .into()),
                        Err(e) => Err(e),
                    }
                };
                let out: FlightOutcome = tokio::select! {
                    biased;
                    () = hcore::hasync::Cancellable::cancelled(&seed.token) => {
                        Err(Arc::new(anyhow::Error::new(FlightCancelled)))
                    }
                    r = fake => r.map_err(Arc::new),
                };
                remember_flight_failure(&cell, &addr, &own_key, &out, store).await;
                out
            });
            flight_future(tokio::spawn(run), Arc::clone(cell), key.to_owned(), id)
        }),
    };
    let attached = Attached::new(Arc::clone(cell), key.to_owned(), id, owner);
    rerun_of(await_flight(&token, attached, done, WaitBound::None, addr).await)
}

fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "a panic with no message".to_owned())
}

/// Resolve an address written in a credential declaration.
///
/// Relative to the *declaring credential's* package, not the consumer's:
/// a chain is written once and read from everywhere, so what `:secrets` means
/// must not depend on who asked.
fn parse_credential_addr(raw: &str, from: &Addr) -> anyhow::Result<Addr> {
    hmodel::htaddr::parse_addr_with_base(raw, &from.package)
        .with_context(|| format!("credential {from} names {raw:?}"))
}

/// The absolute path of this heph binary, for a config document that calls back.
fn helper_command() -> anyhow::Result<PathBuf> {
    std::env::current_exe()
        .context("cannot determine this heph binary's path, which a credential helper has to name")
}

/// Take a producer target's outputs into the credential store.
///
/// One convention, not configuration: an output group named `credential` is read
/// as JSON and its top-level keys become fields; every other group becomes a named
/// file. An inline `exec` source needs a `fields` map instead, and the asymmetry is
/// deliberate — a target's `run` can pipe through `jq` and shape its own output,
/// so it does not need one; a vendor's stdout is whatever the vendor decided, so
/// it does.
fn read_producer_outputs(
    artifacts: &[crate::engine::driver::outputartifact::OutputArtifact],
    store: CredentialStore,
    key: &str,
) -> anyhow::Result<Material> {
    use crate::engine::driver::outputartifact::Type;
    use hcore::hartifactcontent::{Content as _, WalkEntryKind};

    // Staged, not durable: whether these bytes may outlive this process is not
    // known until the material's expiry is, which is only after every group has
    // been read.
    store.sweep_dead_staged();
    store
        .ensure_root()
        .context("prepare the credential store")?;
    let dir = store.staged_files_dir(key);
    drop(std::fs::remove_dir_all(&dir));
    let mut fields = BTreeMap::new();
    let mut files = BTreeMap::new();
    let mut expires_at = None;

    for artifact in artifacts
        .iter()
        .filter(|a| matches!(a.r#type, Type::Output))
    {
        let mut body = Vec::new();
        for entry in artifact.walk()? {
            let entry = entry?;
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                std::io::copy(&mut data, &mut body)
                    .with_context(|| format!("read credential output `{}`", artifact.group))?;
            }
        }
        // Same escape as a presented file name, and the same fix: the group name
        // becomes one path component under the credential store.
        hbuiltins::plugincredential::present::validate_file_name(&artifact.group)
            .with_context(|| format!("credential source output group `{}`", artifact.group))?;
        if artifact.group == CREDENTIAL_OUTPUT_GROUP {
            let text = String::from_utf8(body).context(
                "the `credential` output group is read as JSON, and this is not valid UTF-8",
            )?;
            let m = material_from_json_object(&text)?;
            fields.extend(m.fields);
            expires_at = expires_at.or(m.expires_at);
        } else {
            let path = dir.join(&artifact.group);
            crate::engine::credential_store::write_private_file(&path, &body)?;
            files.insert(artifact.group.clone(), path);
        }
    }

    if fields.is_empty() && files.is_empty() {
        anyhow::bail!(
            "the target produced no outputs, so there is no material — a credential source names \
             its material in `out`, with the group `{CREDENTIAL_OUTPUT_GROUP}` read as JSON"
        );
    }
    Ok(Material {
        fields,
        files,
        expires_at,
        env_digest: None,
        expiry_note: None,
    })
}

/// The reserved output-group name whose contents are read as JSON fields.
pub const CREDENTIAL_OUTPUT_GROUP: &str = "credential";

/// Every top-level key of a JSON object becomes a field.
fn material_from_json_object(text: &str) -> anyhow::Result<Material> {
    let doc: serde_json::Value = serde_json::from_str(text.trim()).context(
        "the `credential` output group is read as JSON — pipe the tool's output through `jq` if \
         it prints something else",
    )?;
    let obj = doc.as_object().ok_or_else(|| {
        anyhow::anyhow!("the `credential` output group must be a JSON object of fields")
    })?;
    let mut fields = BTreeMap::new();
    for (k, v) in obj {
        // Expiry, by whichever of the two names the tool used. Not a field: it is
        // metadata about the material rather than part of it.
        if k == "expires_at" || k == "expires_in" {
            continue;
        }
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            // Nested structure is not a credential field. Silently flattening or
            // JSON-encoding it would hand a tool something that looks like a
            // token and is not.
            _ => continue,
        };
        fields.insert(k.clone(), s);
    }
    let expires_at = obj
        .get("expires_at")
        .or_else(|| obj.get("expires_in"))
        .map(parse_expiry)
        .transpose()?;
    Ok(Material {
        fields,
        files: BTreeMap::new(),
        expires_at,
        env_digest: None,
        expiry_note: None,
    })
}

/// Every presentation a credential could use: each source's override, and the
/// credential's own. Which one wins is not known until acquisition, and a
/// collision that only appears on a laptop is worse than one that appears
/// everywhere.
fn every_presentation(rc: &ResolvedCredential) -> impl Iterator<Item = &Presentation> {
    rc.def
        .sources
        .iter()
        .filter_map(|s| s.present.as_ref())
        .chain(rc.def.present.as_ref())
}

/// What each presenter call of one source's presentation reads, in call
/// order and up to the first that fails: a check of them meets that failure
/// where it would have asked. The outer error is a presentation with no calls
/// to ask.
type AcceptedByCalls = anyhow::Result<
    Vec<(
        String,
        anyhow::Result<Vec<hplugin::credential::AcceptedField>>,
    )>,
>;

/// Ask every presenter call of the presentation `source` uses what it reads
/// (`requires`, which depends on nothing but the call's config).
async fn accepted_by_calls(
    presenters: &PresenterRegistry,
    def: &CredentialDef,
    source: &SourceDecl,
) -> AcceptedByCalls {
    let mut out = Vec::new();
    for call in def.presentation_for(source)?.calls()? {
        let needs = match presenters.get(call.component) {
            Ok(p) => p.requires(&call.config).await,
            Err(e) => Err(e.into()),
        };
        let failed = needs.is_err();
        out.push((call.component.to_string(), needs));
        if failed {
            break;
        }
    }
    Ok(out)
}

/// Two credentials on one target presenting the same thing: one environment
/// variable, or what the claim rules refuse ([`check_consumer`]: one claim
/// of one presenter, or an identity in the environment beside a presentation
/// through the presenter that reads it).
///
/// Rejected rather than resolved: silently winning either way leaves one of the
/// two identities inoperative with nothing to see, and "which credential am I
/// actually using?" is the question this whole feature exists to answer.
async fn check_presentation_collisions(
    presenters: &PresenterRegistry,
    consumer: &Addr,
    resolved: &[ResolvedCredential],
) -> anyhow::Result<()> {
    let mut seen: BTreeMap<&str, &Addr> = BTreeMap::new();
    for rc in resolved {
        for present in every_presentation(rc) {
            for name in present.env.keys() {
                if let Some(other) = seen.insert(name, &rc.addr)
                    && other != &rc.addr
                {
                    anyhow::bail!(
                        "{consumer} declares both {other} and {}, and both present `{name}`. One \
                         would shadow the other — drop one of them, or change the variable on its \
                         presentation",
                        rc.addr
                    );
                }
            }
        }
    }

    // What presenters' per-consumer documents cannot share, as each
    // presenter claims it.
    let mut creds = Vec::with_capacity(resolved.len());
    for rc in resolved {
        let addr = rc.addr.format();
        let mut claims = Vec::new();
        for present in every_presentation(rc) {
            claims.push(PresentationClaims::of(presenters, &addr, present).await?);
        }
        creds.push((addr, claims));
    }
    check_consumer(presenters, &consumer.format(), &creds)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbuiltins::plugincredential::SourceKind;
    use hbuiltins::plugincredential::present::NETRC_ENV;
    use hbuiltins::plugincredential::source::When;
    use hbuiltins::plugincredential::sources::env_field_name;

    fn when_unmet(when: &When) -> Option<String> {
        when.unmet(&host_env, &[])
    }

    /// R-D6: a publish replaces the cell's material only with a later expiry,
    /// so a slower fetch finishing with an older token cannot un-publish a
    /// refresh.
    #[test]
    fn cell_set_is_monotonic() {
        let acquired = |token: &str, expires_at: Option<u64>| Acquired {
            memory_only: false,
            material: Material {
                fields: [("token".to_string(), token.to_string())].into(),
                expires_at,
                ..Material::default()
            },
            source: "exec(x)".to_string(),
            source_index: 0,
            acquired_at: SystemTime::UNIX_EPOCH,
            key: "k".to_string(),
            flight_key: "k".to_string(),
            from_disk: false,
            env_derived: false,
            kept: None,
            derived_from: Vec::new().into(),
        };
        let held = |cell: &CredentialCell| {
            cell.current
                .read()
                .as_ref()
                .and_then(|a| a.material.fields.get("token").cloned())
        };
        let cell = CredentialCell::default();
        assert!(
            cell.set(acquired("first", Some(100))),
            "an empty cell takes anything"
        );
        assert!(cell.set(acquired("later", Some(200))));
        assert_eq!(held(&cell).as_deref(), Some("later"));
        assert!(
            !cell.set(acquired("older", Some(150))),
            "an earlier expiry loses"
        );
        assert!(
            !cell.set(acquired("same", Some(200))),
            "an equal expiry is not later"
        );
        assert_eq!(held(&cell).as_deref(), Some("later"));
        assert!(
            cell.set(acquired("forever", None)),
            "no expiry is the latest"
        );
        assert!(!cell.set(acquired("bounded", Some(u64::MAX))));
        assert!(!cell.set(acquired("forever too", None)));
        assert_eq!(held(&cell).as_deref(), Some("forever"));
    }

    /// A source kind whose probe never answers.
    struct HungProbe;

    #[async_trait::async_trait]
    impl hplugin::credential::source::CredentialSource for HungProbe {
        fn name(&self) -> &str {
            "exec"
        }
        async fn yields(
            &self,
            _config: &serde_json::Value,
            _kinds: &[hplugin::credential::source::MaterialKindDecl],
        ) -> anyhow::Result<hplugin::credential::source::Yield> {
            Ok(hplugin::credential::source::Yield::Deferred)
        }
        async fn probe(
            &self,
            _ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<ProbeOutcome> {
            std::future::pending().await
        }
        async fn acquire(
            &self,
            _ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<hplugin::credential::source::Acquired> {
            anyhow::bail!("a hung probe's source is never acquired from")
        }
    }

    /// I8: a probe that never answers within the bound fails the walk with a
    /// typed error naming the source and the bound. It is not a hang, and not
    /// a skip: the `env` source after it, which applies here, is never
    /// chosen. On tokio's paused clock, so the bound passes without a real
    /// wait.
    #[tokio::test(start_paused = true)]
    async fn a_hung_probe_fails_the_walk_naming_its_source_and_bound() {
        use super::keys_golden::{call, list, map, s};
        let dir = tempfile::tempdir().expect("tempdir");
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
        engine
            .credential_sources
            .insert("auth.exec".to_string(), Arc::new(HungProbe));
        let engine = Arc::new(engine);
        let addr = crate::engine::cache_test_support::addr("c");
        // `PATH` is set wherever the test runs, so the `env` source applies.
        let spec = hplugin::provider::TargetSpec {
            addr: addr.clone(),
            driver: DRIVER_NAME.to_string(),
            config: [
                (
                    "sources".to_string(),
                    hcore::htvalue::Value::List(vec![
                        call("exec", vec![list(&["acme"])], &[]),
                        call("env", vec![list(&["PATH"])], &[]),
                    ]),
                ),
                (
                    "present".to_string(),
                    map(&[("env", map(&[("T", s("${path}"))]))]),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let def = parse_declaration(&spec).expect("the declaration parses");

        let err = engine
            .walk_chain(&engine.new_state(), &addr, &def)
            .await
            .expect_err("a hung probe fails the walk; it is not skipped");
        let timed_out = err.downcast_ref::<ProbeTimedOut>().expect("typed");
        assert_eq!(timed_out.bound, PROBE_BOUND);
        assert_eq!(timed_out.source, "exec(acme)");
        assert_eq!(timed_out.component, "auth.exec");
        let msg = format!("{err:#}");
        assert!(msg.contains("30s"), "{msg}");
        assert!(msg.contains("exec(acme)"), "{msg}");
    }

    /// A component whose probe applies without asking `resolves`, and whose
    /// acquire runs a command under a runner nobody named before.
    struct UnprobedRunner;

    #[async_trait::async_trait]
    impl hplugin::credential::source::CredentialSource for UnprobedRunner {
        fn name(&self) -> &str {
            "exec"
        }
        async fn yields(
            &self,
            _config: &serde_json::Value,
            _kinds: &[hplugin::credential::source::MaterialKindDecl],
        ) -> anyhow::Result<hplugin::credential::source::Yield> {
            Ok(hplugin::credential::source::Yield::Deferred)
        }
        async fn probe(
            &self,
            _ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<ProbeOutcome> {
            Ok(ProbeOutcome::Applies)
        }
        async fn acquire(
            &self,
            ctx: &dyn SourceContext,
            _config: &serde_json::Value,
        ) -> anyhow::Result<hplugin::credential::source::Acquired> {
            ctx.run_command(CommandRequest {
                argv: vec!["true".to_string()],
                env: vec![],
                runner: Some("//r:r".to_string()),
                timeout: std::time::Duration::from_secs(5),
            })
            .await?;
            anyhow::bail!("a command under an unresolved runner must not run")
        }
    }

    /// A source's command runs only under a runner its walk resolved: one
    /// first named at acquire is refused, typed, rather than built inside the
    /// command, off the credential's graph and under its timeout.
    #[tokio::test]
    async fn a_command_under_a_runner_the_walk_did_not_resolve_is_refused() {
        use super::keys_golden::{call, list, map, s};
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path())).expect("engine");
        engine
            .credential_sources
            .insert("auth.exec".to_string(), Arc::new(UnprobedRunner));
        let engine = Arc::new(engine);
        let addr = crate::engine::cache_test_support::addr("c");
        let spec = hplugin::provider::TargetSpec {
            addr: addr.clone(),
            driver: DRIVER_NAME.to_string(),
            config: [
                (
                    "sources".to_string(),
                    hcore::htvalue::Value::List(vec![call("exec", vec![list(&["acme"])], &[])]),
                ),
                (
                    "present".to_string(),
                    map(&[("env", map(&[("T", s("${token}"))]))]),
                ),
            ]
            .into_iter()
            .collect(),
            ..Default::default()
        };
        let def = parse_declaration(&spec).expect("the declaration parses");
        let consumer = crate::engine::cache_test_support::addr("u");

        let err = engine
            .acquire_declared(
                &engine.new_state(),
                &addr,
                &def,
                &Chain::for_consumer(&consumer),
            )
            .await
            .expect_err("an unresolved runner fails the acquire");
        let refused = hcore::hmemoizer::find::<RunnerNotResolved>(&err)
            .unwrap_or_else(|| panic!("a RunnerNotResolved, got: {err:#}"));
        assert_eq!(refused.credential, addr);
        assert_eq!(refused.runner.format(), "//r:r");
    }
    use hbuiltins::plugincredential::presenters::NETRC_MERGED_NAME;
    use hplugin::driver::Deferred;

    /// I6: a runtime read's edge has a credential's flags (`hashed: false,
    /// runtime: false`) but not its annotation, so the predicate — and every
    /// presentation path behind it — leaves it alone.
    #[test]
    fn a_runtime_read_edge_is_not_a_credential() {
        let pkg = hmodel::htpkg::PkgBuf::from("p");
        let config = std::collections::HashMap::from([(
            "run".to_string(),
            hcore::htvalue::Value::String("${runtime_read://infra:version}".to_string()),
        )]);
        let refs = crate::engine::deferred::collect(&config, &pkg).expect("collect");
        let edges = crate::engine::deferred::inputs_for(&refs);
        assert_eq!(edges.len(), 1);
        assert!(
            !edges[0].hashed && !edges[0].runtime,
            "the shape a credential shares"
        );
        assert!(!is_credential_input(&edges[0]));

        // The control: a real credential reference of the same producer is one.
        let cred = hdriver_support::credential::inputs(&["//infra:version".to_string()], &pkg)
            .expect("credential inputs");
        assert!(is_credential_input(&cred[0]));
    }

    #[test]
    fn a_fetch_stderr_is_scrubbed_of_its_material() {
        const TOKEN: &str = "FETCH-TOKEN-SECRET-77";
        const HELD: &str = "HELD-BY-THE-REQUEST-88";
        let request = crate::engine::failure_record::Scrub::new([HELD.to_owned()]);
        let stderr = format!("got {TOKEN}\nand {HELD}\n");
        // JSON on stdout, the field the mapping wanted or not.
        for stdout in [
            format!(r#"{{"t":"{TOKEN}"}}"#),
            format!(r#"{{"nested":{{"list":["{TOKEN}"]}}}}"#),
            // Not JSON: a bare token, and one line of several.
            format!("{TOKEN}\n"),
            format!("header line\n  {TOKEN}  \n"),
        ] {
            let kept = scrubbed_stderr(stderr.as_bytes(), stdout.as_bytes(), &request);
            let tail = StderrTail::of(kept.as_bytes());
            assert!(tail.text.contains("got [redacted]"), "{stdout:?}: {tail:?}");
            assert!(!tail.text.contains(TOKEN), "{stdout:?}: {tail:?}");
            assert!(!tail.text.contains(HELD), "{stdout:?}: {tail:?}");
        }
    }

    /// A command says which token has lapsed: one that heph got from it before, and that is neither
    /// on its stdout nor handed to it. Blanked before the tail is cut, which could halve it.
    #[test]
    fn a_fetch_stderr_is_scrubbed_of_what_heph_got_before() {
        const LAPSED: &str = "LAPSED-TOKEN-SECRET-99";
        hplugin_runtime::logs::add_log_redaction("a-fetch-stderr", [LAPSED]);
        let nothing = crate::engine::failure_record::Scrub::default();
        let rest = "x".repeat(STDERR_BYTES - 4);
        let stderr = format!("token {LAPSED}{rest}");
        let kept = scrubbed_stderr(stderr.as_bytes(), b"", &nothing);
        let tail = StderrTail::of(kept.as_bytes());
        assert_eq!(kept, format!("token [redacted]{rest}"));
        assert!(!tail.text.contains("T-99"), "half a secret: {tail:?}");
    }

    #[test]
    fn a_source_stderr_keeps_its_last_lines_within_its_bytes() {
        // Short: all of it, nothing left out.
        assert_eq!(
            StderrTail::of(b"\n  one\ntwo\n\n"),
            StderrTail {
                text: "one\ntwo".to_owned(),
                omitted: 0
            }
        );
        assert_eq!(StderrTail::of(b"").text, "");

        // Long: the last twenty lines, and how many came before.
        let long: String = (1..=100).map(|i| format!("line-{i:03}\n")).collect();
        let tail = StderrTail::of(long.as_bytes());
        assert_eq!(tail.omitted, 80);
        assert!(tail.text.starts_with("line-081\n"), "{}", tail.text);
        assert!(tail.text.ends_with("line-100"), "{}", tail.text);

        // Wide: fewer lines, so the bytes stay bounded.
        let wide: String = (0..10)
            .map(|i| format!("{i}{}\n", "x".repeat(1000)))
            .collect();
        let tail = StderrTail::of(wide.as_bytes());
        assert!(tail.text.len() <= STDERR_BYTES, "{}", tail.text.len());
        assert_eq!(tail.omitted, 6);
        assert!(tail.text.starts_with('6'), "{}", tail.text);

        // One line over the cap: its end, cut on a character boundary.
        let one = format!("{}end", "é".repeat(STDERR_BYTES));
        let tail = StderrTail::of(one.as_bytes());
        assert_eq!(tail.omitted, 0);
        assert!(tail.text.starts_with('…') && tail.text.ends_with("éend"));
        assert!(tail.text.len() <= STDERR_BYTES + '…'.len_utf8());

        let failed = CommandFailedError {
            program: "sh".to_owned(),
            exit: CommandExit::Code(1),
            stderr: StderrTail::of(long.as_bytes()),
        }
        .to_string();
        assert!(
            failed.starts_with(
                "`sh` exited with code 1: (80 earlier lines of stderr not shown)\nline-081\n"
            ),
            "{failed}"
        );

        let timed_out = CommandFailedError {
            program: "sh".to_owned(),
            exit: CommandExit::TimedOut(std::time::Duration::from_secs(90)),
            stderr: StderrTail::of(b""),
        }
        .to_string();
        assert_eq!(timed_out, "`sh` timed out after 1m30s");
    }

    #[test]
    fn forgetting_a_credential_drops_its_cells_under_every_parent_and_no_other() {
        let cache = CredentialCache::default();
        let parent = ["p".to_string()];
        drop(cache.cell("//auth:a", &[]));
        drop(cache.cell("//auth:a", &parent));
        drop(cache.cell("//auth:ab", &[]));
        drop(cache.cell("//auth:ab", &parent));

        cache.forget("//auth:a");

        let mut left: Vec<String> = cache.cells.lock().keys().cloned().collect();
        left.sort();
        assert_eq!(left, ["//auth:ab", "//auth:ab\u{1f}p"]);
    }

    /// The process tier drops what was derived under a forgotten credential,
    /// directly or through another, whatever its own parent keys; a cell
    /// derived under another credential, or under a near-miss address, and a
    /// cell still fetching (nothing derived yet), are kept.
    #[test]
    fn forgetting_a_credential_drops_the_cells_derived_under_it() {
        let cache = CredentialCache::default();
        let holding = |addr: &str, parents: &[String], derived_from: &[&str]| {
            cache.cell(addr, parents).store(Acquired {
                memory_only: false,
                material: Material::default(),
                source: "exec(x)".to_string(),
                source_index: 0,
                acquired_at: SystemTime::UNIX_EPOCH,
                key: format!("{addr}-key"),
                flight_key: format!("{addr}-key"),
                from_disk: false,
                env_derived: false,
                kept: None,
                derived_from: derived_from.iter().map(|s| (*s).to_string()).collect(),
            });
        };
        let cloud_key = ["cloud-key".to_string()];
        holding("//auth:cloud", &[], &[]);
        holding("//auth:kc", &[], &["//auth:cloud"]);
        holding("//auth:deep", &cloud_key, &["//auth:cloud", "//auth:kc"]);
        holding("//auth:other", &[], &["//auth:store"]);
        holding("//auth:near", &[], &["//auth:cloud2"]);
        drop(cache.cell("//auth:fetching", &[]));

        cache.forget("//auth:cloud");

        let mut left: Vec<String> = cache.cells.lock().keys().cloned().collect();
        left.sort();
        assert_eq!(left, ["//auth:fetching", "//auth:near", "//auth:other"]);
    }

    #[test]
    fn a_presented_file_lands_beside_the_workspace_and_never_inside_it() {
        // The whole reason for this path: output collection is rooted at the
        // workspace directory and packs every regular file it walks.
        let sandbox = Path::new("/s/__target_x");
        let dir = credential_dir(sandbox);
        assert_eq!(dir, Path::new("/s/__target_x/.heph/auth"));
        assert!(!dir.starts_with(sandbox.join("ws")));
    }

    #[test]
    fn a_credential_directory_is_named_by_its_full_address() {
        let a = Addr::new(
            hmodel::htpkg::PkgBuf::from("infra/auth"),
            "cloud".to_string(),
            Default::default(),
        );
        let b = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc/auth"),
            "cloud".to_string(),
            Default::default(),
        );
        assert_ne!(
            sanitize_addr(&a),
            sanitize_addr(&b),
            "two credentials called `cloud` in different packages must not collide"
        );
        assert!(!sanitize_addr(&a).contains('/'));
    }

    #[test]
    fn the_credential_output_group_becomes_fields_and_expiry() {
        let m = material_from_json_object(r#"{"token":"t","expires_in":120,"nested":{"a":1}}"#)
            .expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        assert!(
            !m.fields.contains_key("expires_in"),
            "expiry is metadata about the material, not part of it"
        );
        assert!(
            !m.fields.contains_key("nested"),
            "nested structure is not a credential field"
        );
        assert!(m.expires_at.is_some());
    }

    #[test]
    fn a_when_is_evaluated_against_this_host() {
        assert!(when_unmet(&When::Os("linux".to_string())).is_none() == cfg!(target_os = "linux"));
        assert!(when_unmet(&When::Env("HEPH_SURELY_UNSET_XYZ".to_string())).is_some());
    }

    #[test]
    fn two_credentials_claiming_one_variable_are_refused() {
        use hbuiltins::plugincredential::Presentation;
        let mk = |name: &str, var: &str| ResolvedCredential {
            addr: Addr::new(
                hmodel::htpkg::PkgBuf::from("auth"),
                name.to_string(),
                Default::default(),
            ),
            def: CredentialDef {
                sources: vec![],
                present: Some(Presentation {
                    env: BTreeMap::from([(var.to_string(), Deferred::new("${token}"))]),
                    ..Presentation::default()
                }),
                ttl: None,
                persist: true,
            },
            deferred: vec![],
        };
        let consumer = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc"),
            "deploy".to_string(),
            Default::default(),
        );
        let ps = builtin_presenters();
        let check = |creds: &[ResolvedCredential]| {
            hcore::blocking::block_on(check_presentation_collisions(&ps, &consumer, creds))
        };
        check(&[mk("a", "TOKEN"), mk("b", "OTHER")]).expect("two variables");
        let err = check(&[mk("a", "TOKEN"), mk("b", "TOKEN")]).expect_err("must fail");
        assert!(format!("{err:#}").contains("shadow"), "{err:#}");
    }

    /// A credential presenting `var` through its `env`, and nothing else.
    fn env_credential(name: &str, var: &str) -> ResolvedCredential {
        ResolvedCredential {
            addr: Addr::new(
                hmodel::htpkg::PkgBuf::from("auth"),
                name.to_string(),
                Default::default(),
            ),
            def: CredentialDef {
                sources: vec![],
                present: Some(Presentation {
                    env: BTreeMap::from([(var.to_string(), Deferred::new("${token}"))]),
                    ..Presentation::default()
                }),
                ttl: None,
                persist: true,
            },
            deferred: vec![],
        }
    }

    /// The auth plugin's presenters alone, which the collision tests present
    /// through.
    fn builtin_presenters() -> PresenterRegistry {
        PresenterRegistry::with_plugins([(
            "auth",
            hbuiltins::plugincredential::presenters::presenters(),
        )])
        .expect("register the auth presenters")
    }

    /// Finish through the auth plugin's presenters, whose netrc merge these
    /// tests exercise (each vendor plugin tests its own merge's document).
    fn finish(
        presented: Vec<Presented>,
        dir: impl FnOnce() -> anyhow::Result<PathBuf>,
    ) -> anyhow::Result<Vec<CredentialMount>> {
        hcore::blocking::block_on(finish_presented(&builtin_presenters(), presented, dir))
    }

    /// The consumer's one merged document: written private, and every mount
    /// that contributed a section, and only those, carries the environment
    /// the merge returned. No section, no document and no directory asked
    /// for.
    #[test]
    fn a_merged_document_reaches_every_contributor_and_no_other() {
        let root = tempfile::tempdir().expect("tempdir");
        let plain = Presented {
            mount: CredentialMount {
                addr: Addr::new(
                    hmodel::htpkg::PkgBuf::from("auth"),
                    "forge".to_string(),
                    Default::default(),
                ),
                env: BTreeMap::from([("CI_TOKEN".to_string(), "t".to_string())]),
                path_prefix: vec![],
                redact: vec![],
                netrc: None,
            },
            sections: vec![],
            qualifying: None,
            snapshot_env: Default::default(),
        };
        let mounts = finish(
            vec![
                netrc_presented("z", &["z.example"]),
                plain,
                netrc_presented("e", &["e.example"]),
            ],
            || Ok(root.path().to_path_buf()),
        )
        .expect("merge");
        let path = root.path().join(NETRC_MERGED_NAME);
        let want = path.to_string_lossy();
        for i in [0, 2] {
            let env = &mounts.get(i).expect("mount").env;
            assert_eq!(env.get(NETRC_ENV).map(String::as_str), Some(&*want));
        }
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        }
        let forge = &mounts.get(1).expect("mount").env;
        assert!(!forge.contains_key(NETRC_ENV), "not a netrc credential");
        assert_eq!(forge.get("CI_TOKEN").map(String::as_str), Some("t"));

        // No credential, no file and no directory asked for.
        let mounts = finish(vec![], || anyhow::bail!("must not be asked")).expect("none");
        assert!(mounts.is_empty());
    }

    /// Credentials with no section come back exactly as they went in, and
    /// no directory is asked for.
    #[test]
    fn credentials_with_no_section_are_returned_unchanged() {
        let mount = |name: &str, var: &str| CredentialMount {
            addr: Addr::new(
                hmodel::htpkg::PkgBuf::from("auth"),
                name.to_string(),
                Default::default(),
            ),
            env: BTreeMap::from([(var.to_string(), "v".to_string())]),
            path_prefix: vec![PathBuf::from("/bin")],
            redact: vec!["secret-value".to_string()],
            netrc: None,
        };
        let want = vec![mount("forge", "CI_TOKEN"), mount("cdn", "CDN_API_TOKEN")];
        let got = finish(
            want.iter()
                .cloned()
                .map(|mount| Presented {
                    mount,
                    sections: vec![],
                    qualifying: None,
                    snapshot_env: Default::default(),
                })
                .collect(),
            || anyhow::bail!("must not be asked"),
        )
        .expect("no section");
        assert_eq!(got, want);
    }

    fn netrc_presented(name: &str, machines: &[&str]) -> Presented {
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("auth"),
            name.to_string(),
            Default::default(),
        );
        Presented {
            mount: CredentialMount {
                addr,
                netrc: Some(PathBuf::from(format!("/own/{name}"))),
                ..CredentialMount::default()
            },
            sections: vec![(
                "auth.netrc".to_string(),
                machines
                    .iter()
                    .map(|m| ConfigSection {
                        claims: vec![m.to_ascii_lowercase()],
                        entries: vec![
                            ("machine".to_string(), m.to_string()),
                            ("login".to_string(), name.to_string()),
                            ("password".to_string(), "p".to_string()),
                        ],
                    })
                    .collect(),
            )],
            qualifying: None,
            snapshot_env: Default::default(),
        }
    }

    /// 6a: every netrc credential of a target lands in one netrc, in machine
    /// order, each mount's `NETRC` pointing at it and its own file kept; one
    /// machine in two credentials is refused naming both.
    #[test]
    fn every_netrc_credential_of_a_target_lands_in_one_netrc() {
        let root = tempfile::tempdir().expect("tempdir");
        let mounts = finish(
            vec![
                netrc_presented("z", &["z.example"]),
                netrc_presented("a", &["b.example", "a.example"]),
            ],
            || Ok(root.path().to_path_buf()),
        )
        .expect("merge");
        let merged = root.path().join(NETRC_MERGED_NAME);
        assert_eq!(
            std::fs::read_to_string(&merged).expect("merged"),
            "machine a.example login a password p\nmachine b.example login a password p\n\
             machine z.example login z password p\n"
        );
        for m in &mounts {
            assert_eq!(
                m.env.get(NETRC_ENV).map(String::as_str),
                merged.to_str(),
                "{m:?}"
            );
            assert!(m.netrc.is_some(), "its own file is kept: {m:?}");
        }
        let err = finish(
            vec![
                netrc_presented("a", &["x.example"]),
                netrc_presented("b", &["X.EXAMPLE"]),
            ],
            || Ok(root.path().to_path_buf()),
        )
        .expect_err("one machine twice");
        assert!(
            format!("{err:#}")
                .contains("//auth:a and //auth:b both present the netrc machine `x.example`"),
            "{err:#}"
        );
    }

    /// 6a: on the declarations, one netrc machine in two credentials is
    /// refused, and so is a hand-written `NETRC` beside a merged netrc; two
    /// netrc credentials for two machines are not.
    #[test]
    fn netrc_collisions_are_refused_on_the_declarations() {
        let consumer = Addr::new(
            hmodel::htpkg::PkgBuf::from("app"),
            "use".to_string(),
            Default::default(),
        );
        let netrc = |name: &str, machines: &[&str]| {
            let mut rc = env_credential(name, "UNUSED");
            rc.def.present = Some(Presentation {
                netrc: Some(hbuiltins::plugincredential::present::Netrc {
                    machines: machines.iter().map(|m| m.to_string()).collect(),
                    login: Deferred::new("${username}"),
                    password: Deferred::new("${token}"),
                }),
                ..Presentation::default()
            });
            rc
        };
        let ps = builtin_presenters();
        let check = |creds: &[ResolvedCredential]| {
            hcore::blocking::block_on(check_presentation_collisions(&ps, &consumer, creds))
        };
        check(&[netrc("a", &["a.x"]), netrc("b", &["b.x"])]).expect("two machines");
        let err = check(&[netrc("a", &["a.x"]), netrc("b", &["A.X"])]).expect_err("one machine");
        assert!(
            format!("{err:#}").contains(
                "//app:use declares both //auth:a and //auth:b, and both present the netrc \
                 machine `a.x`"
            ),
            "{err:#}"
        );
        let err = check(&[env_credential("own", NETRC_ENV), netrc("b", &["b.x"])])
            .expect_err("NETRC beside a merged netrc");
        assert!(
            format!("{err:#}").contains(
                "//app:use declares both //auth:own and //auth:b, and //auth:own presents \
                 `NETRC` itself beside //auth:b's presentation through `auth.netrc`: it would \
                 shadow the netrc heph merges"
            ),
            "{err:#}"
        );
    }

    /// A variable a merge sets, already on the mount: the same value is no
    /// conflict, a different one is refused rather than overwritten.
    #[test]
    fn a_merged_variable_already_on_the_mount_must_agree() {
        let root = tempfile::tempdir().expect("tempdir");
        let with = |value: String| {
            let mut p = netrc_presented("e", &["e.example"]);
            p.mount.env.insert(NETRC_ENV.to_string(), value);
            p
        };
        let err = finish(vec![with("/elsewhere".to_string())], || {
            Ok(root.path().to_path_buf())
        })
        .expect_err("another netrc");
        assert!(
            format!("{err:#}").contains(&format!("`{NETRC_ENV}`")),
            "{err:#}"
        );

        let same = root
            .path()
            .join(NETRC_MERGED_NAME)
            .to_string_lossy()
            .into_owned();
        let mounts = finish(vec![with(same.clone())], || Ok(root.path().to_path_buf()))
            .expect("the same netrc");
        assert_eq!(
            mounts.first().expect("mount").env.get(NETRC_ENV),
            Some(&same)
        );
    }

    /// An `exec` source's `env` is keyed rendered, so two checkouts sharing
    /// one heph home never share material through `${workspace}`; a source
    /// without one keeps the bare declaration as its key.
    #[test]
    fn a_source_key_holds_its_rendered_env() {
        let exec = |env: BTreeMap<String, String>| SourceDecl {
            kind: SourceKind::Exec {
                pass_env: vec![],
                run: vec!["cloud".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: None,
                tools: vec![],
                env,
                timeout: hbuiltins::plugincredential::source::EXEC_DEFAULT_TIMEOUT,
                yields: None,
                ttl: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        };
        let with_env = exec(BTreeMap::from([(
            "TOOL_CONFIG".to_string(),
            "${workspace}/tools/cloud/config".to_string(),
        )]));
        let a = source_config_key(&with_env, Path::new("/ws/a")).expect("key");
        let b = source_config_key(&with_env, Path::new("/ws/b")).expect("key");
        assert_ne!(a, b, "two checkouts, two keys");
        assert!(a.contains("/ws/a/tools/cloud/config"), "{a}");

        for plain in [
            exec(BTreeMap::new()),
            SourceDecl {
                kind: SourceKind::Env {
                    fields: Default::default(),
                    names: vec!["TOKEN".to_string()],
                    yields: None,
                },
                when: None,
                credentials: vec![],
                present: None,
                hint: None,
            },
        ] {
            let want = serde_json::to_string(&plain).expect("serialize");
            for root in ["/ws/a", "/ws/b"] {
                assert_eq!(
                    source_config_key(&plain, Path::new(root)).expect("key"),
                    want
                );
            }
        }
    }

    /// The unit half of `tools_do_not_move_the_resolution_key` (D8, E1): the
    /// tools a source declares are part of the declaration, so adding or
    /// changing them is another key; a source without tools keys byte for byte
    /// as it did before `tools` existed, so its stored material survives the
    /// upgrade. (What the tools *contain* never reaches the key: crates/e2e.)
    #[test]
    fn tools_do_not_move_the_resolution_key() {
        let exec = |tools: &[&str]| SourceDecl {
            kind: SourceKind::Exec {
                pass_env: vec![],
                run: vec!["cloud".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: None,
                tools: tools.iter().map(|t| (*t).to_string()).collect(),
                env: BTreeMap::new(),
                timeout: hbuiltins::plugincredential::source::EXEC_DEFAULT_TIMEOUT,
                yields: None,
                ttl: None,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        };
        let root = Path::new("/ws");
        let key = |tools: &[&str]| source_config_key(&exec(tools), root).expect("key");
        let plain = key(&[]);
        assert_eq!(
            plain,
            r#"{"kind":{"Exec":{"run":["cloud"],"fields":{},"expires":null,"login":[],"runner":null}},"when":null,"credentials":[],"present":null,"hint":null}"#,
            "a source without tools keys as before `tools` existed"
        );
        let with = key(&["//tools:cloud"]);
        assert_ne!(plain, with, "adding tools is another key");
        assert_ne!(with, key(&["//tools:cloud2"]), "another tool, another key");
        assert_eq!(
            with,
            key(&["//tools:cloud"]),
            "the same tools, the same key"
        );
    }

    #[test]
    fn an_env_variable_becomes_a_lowercase_field() {
        assert_eq!(env_field_name("CI_TOKEN"), "ci_token");
    }

    #[test]
    fn an_empty_variable_reads_as_unset() {
        // CI systems export an empty variable for a secret that was not
        // configured; treating that as present picks a source that cannot work.
        // SAFETY: single-threaded test, and the variable is unique to it.
        unsafe { std::env::set_var("HEPH_TEST_EMPTY_CRED", "") };
        assert!(host_env("HEPH_TEST_EMPTY_CRED").is_none());
        // SAFETY: as above.
        unsafe { std::env::remove_var("HEPH_TEST_EMPTY_CRED") };
    }

    /// A rendering hands the target the helper when it writes a shim, or
    /// carries the socket token anywhere the target reads it; one that
    /// registered a helper and names it nowhere (a web-identity token file) does
    /// not, nor does a near miss of the token.
    #[test]
    fn a_rendering_hands_the_helper_only_when_it_carries_the_token() {
        use hplugin::credential::{ConfigSection, Rendered};
        const TOKEN: &str = "tok-0123456789abcdef";
        let args = format!("auth-helper p --socket /s --token {TOKEN}");
        let cases: Vec<(&str, Rendered, bool)> = vec![
            ("nothing", Rendered::default(), false),
            (
                "a web identity: a file, no token",
                Rendered {
                    files: [("token".to_string(), b"eyJ.material".to_vec())].into(),
                    env: [("CLOUD_ROLE".to_string(), "role:1/r".to_string())].into(),
                    ..Rendered::default()
                },
                false,
            ),
            (
                "a shim",
                Rendered {
                    shims: vec!["registry-credential-heph".to_string()],
                    ..Rendered::default()
                },
                true,
            ),
            (
                "an env value",
                Rendered {
                    env: [("HELPER".to_string(), args.clone())].into(),
                    ..Rendered::default()
                },
                true,
            ),
            (
                "a cluster config's exec args",
                Rendered {
                    files: [(
                        "cluster-config".to_string(),
                        format!("users:\n- user:\n    exec:\n      args: [{args}]\n").into_bytes(),
                    )]
                    .into(),
                    ..Rendered::default()
                },
                true,
            ),
            (
                "a section entry",
                Rendered {
                    sections: vec![ConfigSection {
                        claims: vec![],
                        entries: vec![("credential_process".to_string(), args.clone())],
                    }],
                    ..Rendered::default()
                },
                true,
            ),
            (
                "a near miss of the token",
                Rendered {
                    env: [("HELPER".to_string(), "tok-0123456789abcde".to_string())].into(),
                    ..Rendered::default()
                },
                false,
            ),
            (
                "the token as a section's key only",
                Rendered {
                    sections: vec![ConfigSection {
                        claims: vec![TOKEN.to_string()],
                        entries: vec![(TOKEN.to_string(), "x".to_string())],
                    }],
                    ..Rendered::default()
                },
                false,
            ),
        ];
        for (what, rendered, want) in cases {
            assert_eq!(hands_helper(&rendered, TOKEN), want, "{what}");
        }
    }
}

#[cfg(test)]
#[path = "credential_keys_golden.rs"]
mod keys_golden;

#[cfg(test)]
#[path = "credential_kinds_tests.rs"]
mod kinds_tests;

#[cfg(test)]
#[path = "credential_flight_engine_tests.rs"]
mod flight_engine_tests;

#[cfg(test)]
#[path = "credential_files_tests.rs"]
mod files_tests;

#[cfg(test)]
#[path = "credential_rewrite_tests.rs"]
mod rewrite_tests;

#[cfg(test)]
#[path = "credential_gate_tests.rs"]
mod gate_tests;

#[cfg(test)]
#[path = "credential_render_tests.rs"]
mod credential_render;

#[cfg(test)]
#[path = "credential_source_gate_tests.rs"]
mod source_gate_tests;

#[cfg(test)]
#[path = "credential_redaction_tests.rs"]
mod redaction_tests;
