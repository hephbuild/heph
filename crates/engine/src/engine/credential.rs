//! Host-side handling of credential references: the chain walk, acquisition, and
//! presentation.
//!
//! A credential is declared as a target (`driver = "auth.credential"`) and referenced
//! by addr from the targets that use it. The reference arrives as an [`Input`]
//! with `hashed: false, runtime: false`, marked by
//! [`CREDENTIAL_ANNOTATION`](hdriver_support::credential::CREDENTIAL_ANNOTATION).
//!
//! # Two rules that other code relies on
//!
//! **Nothing about a credential enters `hashin`**: not the material, not the
//! chosen source, not the declaration, not even the names of the variables it
//! presents. The structure guarantees this. `hashin` is computed over
//! `hashed: true` inputs only, so an edge with both flags false cannot reach it.
//!
//! **A credential is acquired only on a miss.** `execute` calls everything in
//! this module, and a cache hit never reaches `execute`. A fully cached build
//! probes nothing, spawns nothing and prompts nobody.
//!
//! # Where a run's credential files live, and why
//!
//! Presentation files are written at `<sandbox_dir>/.heph/auth/<addr>/<name>`.
//! This is a sibling of the workspace directory, **never inside it**. Output
//! collection starts at the workspace directory and packs every regular file it
//! finds there. The artifact packer refuses a scratch mount, which is a symlink
//! to an absolute path. A token file is an ordinary file: it would be packed
//! without an error, stored in the local cache and pushed to the shared remote.
//!
//! Two more rules apply to the directory:
//!
//! - It is named by the full sanitized *address*, not by the target name. So two
//!   credentials called `cloud` in different packages cannot collide.
//! - It is deleted at the end of the run, whatever the outcome. A failed target's
//!   sandbox can be kept for inspection (`--keep-failed-sandboxes`), but the log
//!   is what makes it useful, not the token.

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
use crate::engine::execrunner_host::CredentialCas;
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
    /// Examples are a role ARN or a workload-identity audience: values that
    /// belong to the Terraform that created them, not to this BUILD file.
    ///
    /// These become inputs of the **consumer**, not of the credential. A build
    /// never calls `get_def` on a credential target: a reference resolves
    /// through `get_spec` and `parse_declaration`. So an edge added to the
    /// credential's own def would never be resolved and would reach no key. A
    /// deferred value that shapes a run but moves no cache key gives a wrong
    /// build without an error. One build reads `registry.dev`, the next reads
    /// `registry.prod` under the same `hashin`, and gets the first one's
    /// artifact.
    ///
    /// So the consumer gets the producer as an ordinary `hashed: true, runtime:
    /// false` input, as for a reference in a driver option. The cost is that a
    /// changed role ARN rebuilds the targets that use it. That is an unneeded
    /// miss, not a wrong build.
    ///
    /// The *material* stays unhashed, because a target's output must be the same
    /// whichever identity produced it. That is not true of an ARN that selects
    /// an account.
    pub deferred: Vec<crate::engine::deferred::DeferredRef>,
}

/// A target's credentials with their material acquired and not yet presented.
/// [`Engine::acquire_credentials`] hands them to
/// [`Engine::present_credentials`] across the wait for the run's pools.
///
/// Held in memory only. The process cache holds the same material, and nothing
/// here writes it anywhere.
pub(crate) struct HeldCredentials {
    held: Vec<HeldCredential>,
}

/// One credential of a [`HeldCredentials`].
struct HeldCredential {
    rc: ResolvedCredential,
    acquired: Acquired,
    /// When its acquisition returned, on the engine's wall clock. The wait for
    /// the run starts here. `acquired.acquired_at` is earlier: it is when the
    /// source started, and a command takes seconds. For material that the store
    /// or the process cache served, it is when it was first acquired.
    got_at: SystemTime,
}

impl HeldCredentials {
    /// Each held credential's resolution key, and the values of its material
    /// that a log scrubs. The run is handed these at spawn.
    pub(crate) fn spawn_values(
        &self,
    ) -> impl Iterator<Item = (&str, impl Iterator<Item = &str> + '_)> + '_ {
        self.held
            .iter()
            .map(|h| (h.acquired.key.as_str(), h.acquired.material.secrets()))
    }

    /// Which identity of each credential the run holds. A producer's credential
    /// is derived from these. They are read from the run, because another
    /// request may have dropped or refilled the cell meanwhile.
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

    /// Hold each credential's spawn values in the history of the plugin log
    /// set. Another credential may be handed the same value and then refresh.
    /// The value then stays scrubbed while this credential still holds it.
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
/// The two are separate because they answer different questions:
///
/// - `visited` is the **recursion guard**, and holds addresses. A credential
///   that names itself, directly or through another, must fail, not deadlock.
/// - `keys` is the **identity**, and holds resolution keys. Material minted
///   under one root must never be served to a run that holds another. The
///   process cache and the disk store both check this.
///
/// A guard that compared a 16-hex resolution key with `"//auth:x"` would never
/// stop a loop.
///
/// `consumer` is the target the whole chain is acquired for, when there is
/// one. Every material acquired along the chain, a source's own credentials
/// included, is added to that target's failure scrub. It is neither identity
/// nor guard, so it reaches no cell and no key.
///
/// **Every store entry is written under a key some presentation reads.** Only
/// `acquire_source` writes the store, under the key derived from the chain it
/// was handed. Every chain is built from the declarations alone:
///
/// - for a consumer's credential, and for `heph auth`: empty;
/// - for a source's credential and a delegation: `descend`, plus the keys of
///   the credentials before it;
/// - for a presentation or a helper refresh: the chain the material was first
///   fetched under ([`for_source_credential`](Self::for_source_credential), the
///   helper slot's chain).
///
/// So the next run with the same declarations asks for every key this one
/// wrote. A chain built any other way breaks this, for example a source's
/// credential presented under the chain that already holds its own key. It runs
/// its source a second time and stores an entry that no run asks for again. That
/// entry holds live material until it lapses and the store's sweep removes it.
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

    /// The loop that entering `addr` would close, when `addr` is already being
    /// acquired further up. It runs from `addr` to the loop's closing
    /// credential, then to `addr` again. The closing credential is the last one
    /// entered, whose source names `addr`. The credentials before `addr` led
    /// into the loop and are not part of it.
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
    /// credentials under, before the producer's key is computed.
    ///
    /// It has no keys. The producer's run and each of its deps' runs acquire
    /// from the same cell, as consumers. So what keys the material is what those
    /// runs are handed. The visited path is kept: a producer whose closure uses
    /// the credential it produces is a [`CredentialLoop`], not a wait on that
    /// credential's own cell. The consumer is kept, so its failure is scrubbed
    /// of these too.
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

/// Scrub `acquired`'s material out of the failure of the chain's consumer, if
/// it has one, from the moment it is held. A failure to present it, or to
/// acquire anything after it, is then recorded scrubbed. That includes a later
/// source's command that quotes it. Every field is scrubbed, as
/// `present_material`'s `redact` does, and `add_scrub` applies the same floor.
///
/// Also adds it to the plugins' live redaction set. A value already in the set
/// costs a read lock.
fn scrub_for_consumer(rs: &RequestState, chain: &Chain, acquired: &Acquired) {
    redact_plugin_logs(&acquired.key, &acquired.material);
    if let Some(consumer) = &chain.consumer {
        rs.add_scrub(consumer, acquired.material.secrets().map(str::to_owned));
    }
}

/// Whom the material a refresh obtains is scrubbed for. A first fetch scrubs
/// through `chain.consumer`; a refresh has no walk to carry the consumer down.
/// [`Engine::refresh_from`] applies it to every nested credential it refreshes,
/// at any depth. Its caller applies it to what it returns.
#[derive(Clone, Copy)]
pub(crate) enum RefreshScrub<'a> {
    /// The consumer `chain` names, on its request.
    Consumer(&'a RequestState, &'a Chain),
    /// No consumer is known: a command flight's helper refresh serves the
    /// whole process. Only the plugins' logs are scrubbed.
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
/// stopped. A stop while a source runs reaches the consumer as that source's
/// own error (a spawn's "cancelled", a command killed). So the request's token
/// decides, and the error says it by type, as an execute's does. Nothing then
/// records it as the consumer's failure.
fn stop_reads_as_one(rs: &RequestState, e: anyhow::Error) -> anyhow::Error {
    if !hplugin::error::is_cancelled(&e) && hcore::hasync::Cancellable::is_cancelled(rs.ctoken()) {
        e.context(hplugin::error::CancelledError)
    } else {
        e
    }
}

/// What a mount scrubs from its run's log: every material field, and the secret
/// of the listener the presentation was handed. A presenter may render that
/// secret into a file the tool reads, and the run could print it. Each value is
/// at least [`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN) long.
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

/// Scrub `material`'s secrets out of every line a plugin logs from now on. A
/// cdylib's tracing reaches the host unredacted. This is called wherever
/// material comes into this process, before any plugin is handed it:
///
/// - when it is read from the store;
/// - when it is freshly acquired, by a chain walk or by a helper's refresh;
/// - on every hand-out (`scrub_for_consumer`).
///
/// The floor (`REDACT_MIN_LEN`) applies there as it does to the run log.
///
/// `key` is the credential's resolution key, and the material counts as that
/// credential's. So its values stay scrubbed until every credential that holds
/// them has refreshed past them, not just the first. A fresh acquisition records
/// the material under the key it was acquired under, before a digest of host
/// environment values changes that key. The hand-out also records it under the
/// final key. The values leave once both keys have let them go.
fn redact_plugin_logs(key: &str, material: &Material) {
    hplugin_runtime::logs::add_log_redaction(key, material.secrets());
}

/// A run's own redaction sets, which [`redact_adopted`] adds a refreshed
/// material to: the failure scrub of the run's consumer and its live log
/// (`None` for a run without log capture).
#[derive(Debug, Clone, Copy)]
pub struct RunRedaction<'a> {
    pub(crate) consumer: Option<&'a Addr>,
    pub(crate) log: Option<&'a crate::engine::run_log::RunLog>,
}

/// Redact `new`, which replaces `held` mid-run as the material of the
/// credential resolved under `key`. This happens before the new material is
/// held, served or written, in this order:
///
/// 1. every plugin log line, process-wide;
/// 2. the consumer's recorded failure ([`RequestState::rotate_scrub`]);
/// 3. the run's live log, from its next byte ([`RunLog::add_needles`]).
///
/// `run` is `None` once the run is closed, and steps 2 and 3 are then skipped.
/// Each set keeps the credential's current material and the 4 before it, `held`
/// (the material the run started with) among them. An older value leaves every
/// set.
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
    /// The resolution key before any `env_digest` is folded in. It keys the
    /// command flight and the credential lock that produced the material, and a
    /// refresh joins those. It equals `key` for material whose source derives
    /// nothing from the host environment, the only material the store keeps.
    pub(crate) flight_key: String,
    /// Whether it came from the disk tier rather than being freshly acquired.
    pub from_disk: bool,
    /// Whether the material was derived from host environment values that a
    /// declaration names. They are its own source's (`key` folds the digest),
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
    /// both tiers. Every run that holds this material, and every credential
    /// derived from it, shares the same list.
    pub derived_from: Arc<[String]>,
    /// Whether the material is kept in this process's memory only. Either its
    /// credential declares `persist = False`, or one it was derived from is
    /// kept so: a credential its source names, the one it delegates to, one a
    /// producer's closure uses. Such material is never written to disk and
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
    /// fetch sandbox for them. A refresh never builds one. The walk builds it
    /// only when the command may run (the store had nothing) or a helper
    /// presents the material. Stored material presented any other way builds
    /// nothing, so its refresh walks again.
    NoKeptSandbox,
    /// The declaration has no source at the position the first fetch
    /// chose: a run's refresh speaks for that source only.
    NoSource,
    /// The hold belongs to the command of a sign-in (`heph auth login`), which
    /// runs under the lock of its state. It is served what was acquired before
    /// the lock was taken, and never waits on a refresh under that lock.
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
/// ([`Engine::rerun_without_engine`]). This decides its bound and its
/// [`PermitClass`]. `W` below is `Engine::lapse_lock_wait`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefreshWaiter {
    /// A target's hold (its timer, its helper socket): at most `W` over the
    /// time its flight waits on another process. `nested`: the hold belongs to
    /// a credential's command, served through the helper socket its command
    /// flight handed it, and takes no permit.
    Target { nested: bool },
    /// The remote cache client: one `W` over its whole wait, the permit
    /// included.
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
    /// the consumer's `hashin` holds. It says where the input is read, how it
    /// is staged, what is selected of it and the hashouts of that. It has no
    /// hashouts for a [`ProducerInputFrom::Def`], whose output keys nothing.
    record: Vec<u8>,
    /// The dep's address. A `hashin` leaves it out where the run cannot see
    /// it. This key holds it: to mint again without need is safe, but to serve
    /// the material of another arrangement of deps is not.
    dep: String,
    from: ProducerInputFrom,
}

/// What a [`ProducerInputKey`] says the dep holds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum ProducerInputFrom {
    /// The hashouts in its record.
    Record,
    /// An uncached input that has inputs of its own and was not run: its
    /// driver and def hash. Neither says which dep is read where, so each of
    /// its inputs is keyed beside it, as this dep reads it.
    Def { driver: String, hash: Vec<u8> },
}

/// The key part over a producer's hashed inputs: where each is read and what
/// it holds. `None` when it has no hashed input: such a producer keeps the key
/// that older versions of heph stored its material under.
///
/// The def hash beside it holds the names the producer gives its deps, not what
/// is read under them. So this part must change when two deps swap places. The
/// entries are hashed sorted, so the order they were met in does not reach the
/// key, and none is dropped as a duplicate. Every field is length-prefixed, so
/// no two lists of entries write the same bytes.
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

/// `rs` entered at `addr`, as [`Engine::meta`] enters it. The edge from the
/// current parent is tracked, so a cycle back fails instead of waiting on its
/// own cell. `addr` becomes the parent of what is resolved under it.
fn entered(rs: &Arc<RequestState>, addr: &Addr) -> anyhow::Result<Arc<RequestState>> {
    if rs.parent() == Some(addr) {
        return Ok(Arc::clone(rs));
    }
    rs.track_dep(addr).map_err(anyhow::Error::new)?;
    Ok(rs.with_parent(addr.clone()))
}

/// The outcome of [`Engine::rerun_without_engine`].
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
    /// Its bound passed before the refresh had material. It detached, and the
    /// flight continues and publishes.
    Busy,
}

/// How long a waiter waits on a command flight before it detaches and
/// answers [`CredentialLockBusy`]. Whatever the bound, a wait that ends on it
/// detaches. The flight runs to its source's bound and publishes, so the
/// material is there for a later operation. `W` is `Engine::lapse_lock_wait`.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WaitBound {
    /// A first fetch: as long as the flight takes. heph bounds every source
    /// run, and a first fetch must wait for another process's sign-in.
    None,
    /// A refresh: at most `W`, and at most the source's own `timeout`. The
    /// bound covers only the time its flight waits for another process's hold
    /// of the credential lock (`AwaitingOtherProcess`). A flight that is
    /// running its source is waited for with no clock.
    OtherProcess(std::time::Duration),
    /// The remote cache client's refresh: one bound over its whole wait,
    /// whatever the flight is doing.
    Deadline(tokio::time::Instant),
}

impl WaitBound {
    fn passed(self) -> bool {
        matches!(self, Self::Deadline(d) if tokio::time::Instant::now() >= d)
    }
}

/// Whether a command flight that a wait creates counts against
/// [`REFRESH_CLI_MAX`](crate::engine::live_credential::REFRESH_CLI_MAX).
///
/// The permit comes before the flight. A waiter of class
/// [`TopLevel`](Self::TopLevel) joins a flight already on its key with no
/// permit. Only when it would create a flight does it take a permit, which it
/// moves into the flight. The flight holds the permit until its command exits,
/// even when the waiter detaches. It gives the permit back early when it has to
/// wait on another process's credential lock.
///
/// So no flight ever waits on a permit. A flight waits only on its own command,
/// which heph bounds, on the lock, with no permit held, and on nested flights,
/// which take none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PermitClass {
    /// A top-level refresh: a target's (its timer, its helper socket), the
    /// remote cache client's, or a first fetch that found the key's material
    /// lapsed. The nested credentials it refreshes first are top-level too.
    /// Each finishes before the caller takes its own permit, so none is held
    /// across another's wait.
    TopLevel,
    /// Takes none. This is a first fetch with nothing lapsed, or a refresh
    /// through the helper socket of a credential's own command, at any depth
    /// below it: the flight of that command holds a permit already.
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

/// A source's `tools`, as the inputs of a target that lists them as its own
/// `tools`. So what they hand down is collected as for such a target.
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
    /// Skipped for a reason that its `login` repairs: the probe looked for
    /// what a sign-in writes. Never for a missing program, an unmet `when` or
    /// a probe that failed: no sign-in fixes those.
    pub sign_in_repairs: bool,
}

/// One source's side of the check that its presenters accept the kind it
/// yields, as `heph auth explain` shows it.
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

/// Every source was skipped, the most common failure in CI. The error prints
/// the walk, with the fix on the line that failed.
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
/// A build never signs anyone in. It fails with the exact command to run, and a
/// human runs it. The command is a hint ([`AuthRequiredError::hint`]), not
/// part of the sentence, so no renderer joins the next cause onto the address.
/// The `login` argvs are structured data, so `--json` consumers and the TUI
/// render the same instruction.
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
    /// As [`AcquireFailed::remember`]: `addr`'s own source answered that it
    /// needs a sign-in, in a flight a refresh started.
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

/// A run refused before its command starts. A credential is presented through
/// an endpoint on this host (a listener, the helper socket) that the run's
/// process has to reach. The run's runner says that it cannot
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
/// lines were left out. What is kept is recorded everywhere the failure goes:
/// the message, `diagnostic.json` and the session's events.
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
        // The last line alone is over the cap: keep its end, where a command
        // says what went wrong.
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
/// which source, and whether its sign-in may repair it. It is typed, so the
/// record offers `heph auth login` from the fact, not from the words.
#[derive(Debug)]
pub struct AcquireFailed {
    pub addr: Addr,
    pub source: String,
    /// The source declares a `login` and its command ran and failed: what
    /// a lapsed sign-in looks like from here.
    pub sign_in: bool,
    /// Whether the helper socket and the remote cache client remember this
    /// failure; see [`remembered_failure`]. They do only when `addr`'s own
    /// source failed, in a command flight that a refresh started. A flight that
    /// its own token stopped does not count, unless heph's bound on the source
    /// stopped it. The flight sets this.
    pub remember: bool,
}

impl std::fmt::Display for AcquireFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "credential {} via {}", self.addr, self.source)
    }
}

impl std::error::Error for AcquireFailed {}

/// Context over a credential producer's own process failing: `producer`'s
/// `execute` failed with a process that ended (it exited non-zero, was killed,
/// timed out). It is not put over any other failure:
///
/// - Another failure of its run. For example, when the producer's own credential
///   lapses before its process starts, its consumer stays the culprit.
/// - A failure to read its outputs into the store afterwards.
/// - A failure before the run (its approval, its lock).
///
/// The classifier blames the producer, as it blames a failing dependency. So the
/// consumer, which never ran, is not shown with the producer's exit
/// (`✗ //app:use · exit status 1`).
///
/// Its own text is empty, and an empty frame gets no row. When the producer is
/// the culprit, its record's message also leaves out every frame above this one
/// (the `AcquireFailed` frame, `credential K via target(<producer>)`). Those
/// frames say how the consumer reached it, and the record's path already says
/// that (`reached by: //app:use → K → <producer>`).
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
///
/// - Under [`WaitBound::OtherProcess`], another process held the cross-process
///   credential lock past the bound. It is likely a sign-in waiting on a browser.
/// - Under [`WaitBound::Deadline`], the flight had no material in time.
///
/// The waiter detached, and the flight continues and publishes. This failure is
/// never remembered, because it does not say that the source fails.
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
    /// Only an entry that is before its own refresh point and expires later
    /// than the material a run holds, which expires at the given time.
    ///
    /// A merely usable entry can be the very material the run is replacing. So
    /// can one still before its refresh point, because the run's timer may fire
    /// inside its jitter. An entry that expires later is another process's
    /// refresh.
    FresherThan(Option<u64>),
}

impl StoreHit {
    /// Whether usable material in the cell that expires at `expires_at` is an
    /// answer. For a fetch, any is. For a refresh, only material that expires
    /// later than what it replaces: a refresh ahead of time finds the material
    /// it replaces still usable.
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

/// A source's probe did not answer within [`PROBE_BOUND`].
///
/// This is a failure of the walk, not a skip. A slow probe does not answer "is
/// this source applicable here?". A skip would give the chain to the next
/// source, so a slow tool would choose a different identity. The walk stops
/// here. The acquisition, `heph auth explain` and a refresh fail, and name the
/// source and the bound.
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

/// A source's command asked for a runner that its walk never resolved. It is
/// neither the source's own `runner` nor one its probe named in `resolves`.
///
/// The walk resolves every runner a credential's command runs under, on the
/// credential's own request state. So the runner's build is an edge of the
/// dependency graph: a runner that depends on the credential's consumer is a
/// cycle error. The build also never runs under the probe bound or inside a
/// command. A runner first named at acquire would be built there, so it is
/// refused.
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

/// Whether `e` is, or wraps, a dependency cycle. A walk fails on a cycle; it
/// does not skip the source it was resolving for. The search is the one the
/// engine uses, so a cycle in one member of an aggregate counts.
fn is_cycle(e: &anyhow::Error) -> bool {
    hcore::hmemoizer::find::<hplugin::error::CycleError>(e).is_some()
}

/// Turn a dependency cycle that failed `producer`'s resolution into a
/// [`CredentialLoop`], when the cycle's closing edge runs from `producer` itself
/// into a credential that `chain` is acquiring. The producer then uses the
/// credential it produces, directly (`a → a`) or through another credential's
/// producer (`a → b → a`).
///
/// The walk resolves the producer on the credential's own edges. So the
/// producer's `get_def`, whose `resolve_credentials` names the credential, meets
/// the cycle before `producer_closure` could name the loop as
/// `acquire_credential` does. This function names it the same way.
///
/// It reads the cycle's typed path, never its text. The path starts at the
/// member that the rejected edge re-entered, and its next-to-last member is where
/// that edge came from. The cycle check before the consumer's build
/// (`Engine::refuse_build_cycle`) may have recorded the producer's own edges
/// first. The rejected edge is then the credential's edge to the producer: the
/// path starts at the producer, and its second member is what the producer uses.
///
/// A cycle closed anywhere else stays a dependency cycle. Examples are one that
/// re-enters the consumer, and a credential reached through a target in the
/// producer's closure. In the second, that target's own credential edge closes
/// the cycle, as
/// `a_plain_run_of_the_producer_racing_a_consumer_is_two_cycle_errors` asserts.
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

/// A credential whose source needs a credential already being acquired further
/// up, under the source's `credentials` or as the source itself (a delegation).
/// This is a loop, which no acquisition can finish.
///
/// The failure belongs to the closing credential, the one whose source names the
/// earlier member (`blame`). It is located at that credential's `sources`, the
/// option that holds both spellings. A consumer that led into the loop is
/// skipped because of it. A target dependency cycle belongs to the requested
/// target instead, because no single site closes it. A loop is caught at the
/// edge that closes it.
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

/// A credential listed as an ordinary input (`deps`, `tools`, …): the inverse
/// of [`NotACredential`]. An `auth.credential` target has no outputs. If this
/// were accepted, the consumer would run without the identity it named, and
/// nothing would say so. The input's driver decides, never its name.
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
    /// Refuse `addr` when it is a credential, for a command that would run it
    /// directly. The driver of its spec decides. The run reports a spec that
    /// does not resolve.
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
/// `present` names what it does not have ([`UnknownPresentRef`]). This is a
/// defect of the credential's declaration, as a missing dep is a defect of the
/// target that declares it. The failure belongs to the credential (`blame`), is
/// located at its `present`, and the consumer is skipped because of it.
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
    /// Both are needed: the walk says *why nothing applied*, and this error says
    /// *what to run about it*. A `--json` consumer downcasts to this error. A
    /// human reads both paragraphs.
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

/// True when this input is a credential reference, not an ordinary dep.
///
/// It has both flags false *and* the annotation. A scratch input has the same
/// flags, so only the annotation tells them apart.
pub fn is_credential_input(i: &Input) -> bool {
    !i.hashed && !i.runtime && is_credential(&i.annotations)
}

/// The per-process acquisition cache.
///
/// Not the engine's [`Memoizer`](hcore::hmemoizer::Memoizer): a memoized cell is
/// computed once and kept forever, and material expires. In a three-hour build
/// with a one-hour token, a target that starts at hour two would get material
/// that lapsed an hour earlier. So each key gets a [`CredentialCell`]. It runs
/// one fetch at a time *and* acquires again on expiry.
#[derive(Default)]
pub struct CredentialCache {
    cells: parking_lot::Mutex<std::collections::HashMap<String, Arc<CredentialCell>>>,
    /// The kept fetch sandboxes of sources with `tools`. They are apart from the
    /// cells because material lapses, but a sandbox stays until the engine
    /// exits. Neither `clear` nor `forget` touches them.
    sandboxes: crate::engine::credential_sandbox::KeptSandboxes,
}

/// One credential's slot in the [`CredentialCache`].
///
/// It has two halves, so a reader never waits on a fetch:
///
/// - `current` is what a reader takes. A reader is the helper socket that serves
///   a running target, or a consumer that finds usable material.
/// - `flights` holds every source run that replaces `current`, for a first fetch
///   and for a helper refresh ([`credential_flight`]). At most one runs per
///   resolution key in the process.
///
/// Nothing waits on the cell while a request walks the chain. Each request does
/// its own walk, on its own edges, and only the source run is shared. The
/// previous material stays readable until a flight publishes the new one.
///
/// `live` holds what a refresh mid-run is remembered by: the failure memory and
/// the source the first fetch chose. Every run and helper that holds this
/// credential shares it.
///
/// [`credential_flight`]: crate::engine::credential_flight
#[derive(Default)]
pub(crate) struct CredentialCell {
    pub(crate) flights: crate::engine::credential_flight::FlightMap,
    current: parking_lot::RwLock<Option<Acquired>>,
    pub(crate) live: crate::engine::live_credential::CellLive,
}

/// `v` in the form of an [`Acquired::derived_from`]: sorted, without
/// duplicates. So an entry stored again with the same parents is the same entry.
fn settled(mut v: Vec<String>) -> Arc<[String]> {
    v.sort_unstable();
    v.dedup();
    v.into()
}

/// Whether material expiring at `new` expires later than material expiring
/// at `old`. No expiry counts as the latest.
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

    /// The failure of `addr`'s own source that this cell remembers for its
    /// current material's key, while that key's store entry is as the failure
    /// left it. A refresh left the failure. A consumer's first fetch takes it as
    /// its answer, with the type and the words of a failed fetch, and does not
    /// run the source again. Costs no stat when none is remembered.
    async fn remembered_source_failure(
        &self,
        addr: &Addr,
        store: CredentialStore,
    ) -> Option<anyhow::Error> {
        let key = self.current_key()?;
        self.remembered_source_failure_under(addr, key, store).await
    }

    /// The failure of `addr`'s own source this cell remembers under `key`,
    /// while `key`'s store entry is as the failure left it. Costs no stat when
    /// none is remembered.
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

    /// Publish a refresh's `acquired` as [`set`](Self::set) does: only a later
    /// expiry replaces the current material. It also replaces only material from
    /// the same source. A refresh answers for the source the first fetch chose,
    /// and a consumer's walk chooses its own.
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

    /// Publish `acquired`, only if it expires later than what the cell holds.
    /// No expiry counts as the latest. A publish that loses changes nothing. So
    /// a consumer that starts after a refresh presents the token that refresh
    /// published, never an older one from a slower fetch. Returns whether it
    /// replaced the current material.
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
    /// return the installed one. An `sb` that is not installed is removed before
    /// this returns.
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
    /// Keyed on the address **and** the parents' resolution keys, as the disk
    /// store's key is. A derived credential can be reached directly from a
    /// consumer, and also as a source's credential under some parent. With the
    /// address alone as the key, the material that reached the cell first would
    /// serve both for the rest of the process.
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
    /// checks. A mistake in a declaration then fails at `get_def`, while the
    /// author still works on the file. Otherwise the identity would do nothing,
    /// much later, without an error.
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
            // Check what each source yields against what its presentation
            // reads, before anything is acquired. A mismatch is a defect of the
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
    /// The process runs one source at a time per resolution key. Lapsed material
    /// is acquired again, and the disk store is read first. `chain` carries the
    /// keys of the credentials that *led* here, so a derived credential minted
    /// under one root identity is never served to a run that holds another. It is
    /// also the recursion guard.
    #[async_recursion::async_recursion]
    pub async fn acquire_credential<'a>(
        self: &'a Arc<Self>,
        rs: &'a Arc<RequestState>,
        addr: &'a Addr,
        chain: &'a Chain,
    ) -> anyhow::Result<Acquired> {
        // Before anything takes a lock. Otherwise a credential that names itself
        // would wait on its own cell forever, with no timeout and no error.
        if let Some((path, closing)) = chain.loop_through(addr) {
            let at = rs.decl_field_loc(closing, Some("sources")).await;
            return Err(CredentialLoop {
                path,
                closing: closing.clone(),
                at,
            }
            .into());
        }
        // The closures of its tools and of its producer are resolved here and
        // staged later. Under `heph auth`, no consumer's resolution holds them.
        let _resolving = self.resolving(rs).await?;
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        if spec.driver != DRIVER_NAME {
            anyhow::bail!("{addr} is a `{}` target, not a credential", spec.driver);
        }
        let def = parse_for_fetch(&spec).with_context(|| format!("credential {addr}"))?;
        // A nested or delegated credential, or a sign-in, gets here without a
        // consumer's `resolve_credentials`. So the same check runs here, before
        // any lock.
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
        // Built on the first miss, so a warm hit pays for neither. The state is
        // the credential's own. Everything the walk resolves (a runner, a nested
        // credential, a producer) is an edge from `addr`, so a dependency back
        // to its consumer is a cycle error, not a wait.
        let mut walk: Option<(Arc<RequestState>, Arc<CredentialDef>)> = None;
        let mut lapses = 0usize;
        loop {
            // First the cell, with nothing held and nothing allocated: the
            // credential's state and the def's copy wait for a miss.
            if let Some(a) = cell.usable(self.wall_clock.now()) {
                scrub_for_consumer(rs, chain, &a);
                return Ok(a);
            }
            // A refresh of this credential's own source failed, and its store
            // entry has not changed since. That failure is the answer, and no
            // source runs. `remembered_failure` decides what is remembered.
            if let Some(e) = cell
                .remembered_source_failure(addr, self.credential_store())
                .await
            {
                return Err(e);
            }
            let (crs, def) =
                &*walk.get_or_insert_with(|| (rs.with_parent(addr.clone()), Arc::new(def.clone())));
            // Then this request's walk, once per `(addr, chain keys)`. No
            // context names `addr` here: every error it returns names it
            // already, and a consumer's failure names the credential once.
            let res = self.resolve_walk(crs, addr, def, chain).await?;
            // Last, the process's flight on the resolution key.
            match self
                .run_resolution(crs, &cell, addr, &res, Origin::Fetch)
                .await
            {
                Ok(acquired) => {
                    scrub_for_consumer(rs, chain, &acquired);
                    cell.set(acquired.clone());
                    return Ok(acquired);
                }
                // The flight was cancelled (`FlightCancelled` says by what), but
                // this waiter's own request was not: start again from the cell.
                Err(e) if hcore::hmemoizer::find::<FlightCancelled>(&e).is_some() => {}
                // A nested credential lapsed before the source ran. The next
                // round's walk fetches it again.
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
    /// tool that needs this credential itself is a [`CycleError`] that names the
    /// cycle. It builds the tools, stages them into a sandbox of their own and
    /// installs that sandbox until the engine exits. Concurrent first fetches in
    /// one request share one memo cell. Another request stages on its own edges,
    /// and the first to install wins.
    ///
    /// `crs` is the credential's own state (`rs.with_parent(addr)`), as in the
    /// walk, so the builds are edges from `addr`. This is called from the walk
    /// and before a command flight is created. It is never called from inside a
    /// flight or from a refresh.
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

    /// What `tools` hand down through their `transitive`. It is merged with the
    /// same walk as for a target that lists them as its `tools`. Then the tools
    /// and runtime deps are built on the credential's edge, and the env is
    /// resolved, for the credential's fetch sandbox.
    ///
    /// - A tool the source also declares is not staged twice.
    /// - A hash-only dep is left out, as a target leaves it out of its sandbox.
    /// - An env literal that holds a deferred reference is refused, as the exec
    ///   driver refuses it.
    /// - `PATH` is refused, as a source's own `env` refuses it, because the
    ///   tools' `bin/` goes first on it.
    /// - A passed variable is read from this process's environment.
    ///
    /// Nothing about any of this reaches a key.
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

    /// Walk the chain, and resolve the winning source on `crs`'s edges, holding
    /// no credential lock. Memoized on the request.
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

    /// Walk the chain and resolve the first applicable source.
    ///
    /// A probe answers "is this source applicable here?", not "will it
    /// succeed?". The first applicable source *is* the source. When it fails to
    /// acquire, the credential fails, and the next source is not tried.
    /// Otherwise a role misconfigured in CI would fall back to whatever identity
    /// the runner has, without an error.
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
            // When no source applies, a sign-in may repair it, or the
            // configuration is wrong. The message must say which: the first is a
            // command to run. Only a skip that a sign-in repairs counts. A
            // source whose program is not installed may declare a `login` too,
            // and running it would fail the same way.
            //
            // A source that signs in itself has no command to show. Its hint is
            // `heph auth login <addr>`, and its skip says why. The sign-in is
            // known here, because the probe that skipped it asked for it first.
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

    /// The walk's tool step, on `crs`'s edges and holding nothing. It prepares
    /// the kept fetch sandbox of the winner's tools when its command may run,
    /// that is when the store has nothing under its key. The flight then runs the
    /// command in a sandbox already kept, and builds nothing.
    ///
    /// A target can refresh a helper presentation mid-run. For one, the source
    /// and every credential under it are prepared whatever is stored. A refresh
    /// never builds a sandbox, and it refreshes the credentials under it in
    /// place.
    ///
    /// Stored material may lapse before the flight.
    /// [`run_resolution`](Self::run_resolution) then prepares the sandbox on its
    /// store miss, before it creates the flight. Nothing comes back here.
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
        // A memory-only credential's command runs whatever is stored: nothing
        // reads the store for it.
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

    /// Resolve the source at `index` in `def`'s chain, under `chain`. A chain
    /// walk's winner and a helper refresh both use this, so the two key the
    /// material alike. The source's own credentials come first: their keys make
    /// this one's key specific to an identity. Then what the source run needs is
    /// resolved on `rs`'s edges, so the run reaches no engine edge.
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

        // The parents this source itself needs are acquired first: their keys
        // make this credential's key specific to an identity. `descend` adds
        // `addr` to the recursion guard for everything below.
        let mut inner = chain.descend(addr);
        let mut nested = Vec::with_capacity(source.credentials.len());
        // Forgetting any of these forgets this material too: each credential
        // this source named, and what that one was derived under. A target
        // source adds its own below.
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
                    // A loop is the closing credential's failure, and its path
                    // names each credential in it. So no context is added here,
                    // for one in the loop or for one that led into it: the
                    // record's path shows the consumer's route. `find` also sees
                    // through the wrapper that the walk's memo shares errors in.
                    if hcore::hmemoizer::find::<CredentialLoop>(&e).is_some() {
                        e
                    } else {
                        e.context(format!("{addr} source {label} needs {cred_addr}"))
                    }
                })?;
            // Resolve here what presenting it to the source's command needs, so
            // the command flight reaches no engine edge.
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

        // A source that signs in itself keys its material under the parents and
        // the sign-in generation this run read. So a new login changes the key
        // of the material and of everything derived from it. The generation is
        // read before the store, the choice and the command. A signed-out state
        // fails here. Every other source's key has no generation in it.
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
                // A source with no component must be a target. One that is
                // neither is a declaration the parser should have refused: fail,
                // and do not use an empty address.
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
        // `persist = False` also applies when it is set on what a target source
        // was derived from: the credential it delegates to, or one its
        // producer's closure uses.
        memory_only |= match &run {
            SourceRun::Delegated { memory_only, .. } => *memory_only,
            SourceRun::Producer { closure, .. } => closure.memory_only,
            SourceRun::Component { .. } => false,
        };
        // A producer's definition is part of what decides its material, as an
        // `exec` source's command is. `resolve_producer` already gave the def.
        let config = match &run {
            SourceRun::Producer { spec, linked, .. } => {
                producer_config_key(config, &spec.driver, &linked.target.hash)
            }
            SourceRun::Component { .. } | SourceRun::Delegated { .. } => config,
        };
        // A delegation's material is its delegate's, so the delegate's key is
        // part of its key. That key folds the delegate's parents and any
        // `env_digest` of its own. With the chain's keys alone, a second CI job
        // would get what the first job's environment derived.
        let key = match &run {
            SourceRun::Delegated { delegate, .. } => {
                let mut parents = Vec::with_capacity(inner.keys().len().saturating_add(1));
                parents.extend_from_slice(inner.keys());
                parents.push(format!("delegate:{delegate}"));
                crate::engine::credential_store::resolution_key(&addr.format(), &config, &parents)
            }
            // A producer's material is minted with the credentials its run and
            // its deps' runs hold. So their keys are part of its key, with the
            // digest folded in for env material. Which of those runs holds which
            // credential is part of it too ([`producer_credential_parent`]).
            //
            // What its hashed inputs hold, and where each is read, follows as
            // `producer-inputs:<digest>`. The def hash leaves out what reaches
            // only `hashin`: a source file's content, a dep's outputs, which dep
            // is read where.
            //
            // A producer whose closure uses no credential and that has no hashed
            // input is keyed by the chain alone.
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
            // The parents' keys, then the generation of a source that signs in
            // itself, then the values an `exec` source passes through. A source
            // with neither adds nothing, so older store entries keep their key.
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

    /// Check what a source yielded, bound it by `ttl` and store it. Every source
    /// run does this with its material, in a flight or in a delegation. The
    /// material keeps `res`, which a refresh starts from.
    ///
    /// - `derived` says whether a delegation's material came from the host
    ///   environment, or a producer's run held another identity than its key
    ///   names.
    /// - `derived_from` is what the material was derived under. It is `res`'s
    ///   unless a producer's run held more.
    /// - `accepted` is what the source's presentation reads. It is asked before
    ///   the credential's lock is taken ([`accepted_by_calls`]), because a flight
    ///   calls this under that lock and must not wait on a presenter there.
    ///
    /// Synchronous, so what it stores is stored whole or not at all.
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
        // Material derived from host environment values the declaration names is
        // never persisted, and the key it is handed out under changes with those
        // values. So a credential acquired through it gets another key when the
        // machine's next job brings another identity.
        //
        // The digest is taken off here, and nothing past this point (store,
        // presenters) sees it. The key folds in the digest keyed with this home's
        // secret. The key is stored and printed, and a plain digest of a secret
        // would let a reader confirm a guess of that secret.
        let env_digest = material.env_digest.take();
        let key = match &env_digest {
            Some(digest) => crate::engine::credential_store::resolution_key(
                &addr.format(),
                &key,
                &[self.keyed_env_digest(digest)],
            ),
            None => key,
        };
        // The yield of a target, or of a kind that defers it, is known only here.
        // It is checked before anything is stored or presented. A refusal also
        // removes a producer's staged files.
        self.check_acquired_kind(addr, index, source, &material, &key, accepted)?;

        // A declared `ttl` stands in for the expiry when a source reports none.
        // Without either, such material is never cached on disk.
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

        // Material without an expiry is not kept on disk, and that covers *files*
        // too. `put` cannot apply this rule, because a producer's outputs are
        // written before anything knows whether the material has an expiry. So
        // they are staged under a per-process directory, and the next heph
        // process removes the directories of dead pids. They move to their
        // durable place only when the material may outlive this process.
        //
        // A producer credential without an expiry still works for the whole run.
        // It does not leave behind a `0600` secret that only `heph auth logout`
        // would remove.
        let staged = !material.files.is_empty()
            && material
                .files
                .values()
                .any(|p| p.starts_with(store.staged_files_dir(&key)));
        // A delegation to env-derived material, or a producer whose closure used
        // some, is env-derived itself. Its key already changes with that
        // material's, through `delegate:<key>` or
        // `producer-credential:<addr>:<key>:<digest>`. It is not written to disk
        // either.
        let env_derived = env_digest.is_some() || matches!(derived, Derived::Env);
        // Two more kinds of material are not written to disk:
        //
        // - What a producer minted while it held another identity of one of its
        //   credentials than the key names. That happens when the credential was
        //   forgotten and acquired again under another source or sign-in
        //   meanwhile. The key would serve the material to a later run that holds
        //   the identity the key does name. This run and this process's cell
        //   still hold it.
        // - Memory-only material (`persist = False` here or on what it was
        //   derived from). A producer's files stay staged under this pid, and
        //   the next heph process removes them once this one has exited.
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
    /// This is not a chain walk. The host already chose, and a refresh must not
    /// choose differently. So this either acquires from that source or fails and
    /// says why it cannot. It never uses another source. It runs in the main heph
    /// process, in the host's environment, never in the target's sandbox.
    ///
    /// Material from that source that is still usable is returned as it is.
    /// Otherwise this refreshes ([`refresh_from`](Self::refresh_from)) from the
    /// resolution that the cell's material from that source keeps. The key and
    /// the nested credentials are the same, so it reads and writes the store
    /// entry the first acquire did. It joins the command flight on that key and
    /// does not start a second run. Only a source component's command without a
    /// runner refreshes. Any other source is [`RefreshCannot`], before anything
    /// is resolved.
    ///
    /// The cell may keep nothing from that source: this is a test's entry point,
    /// after [`forget_credentials`](Self::forget_credentials). It then resolves
    /// the source once on `rs`, with no probe because the host already chose, and
    /// refreshes from that.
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

    /// Resolve `def`'s source `source_index` once on `rs`, for a refresh of
    /// material that kept no resolution. There is no probe: the host already
    /// chose.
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
        // On the credential's own state, as a walk is, so everything it resolves
        // is an edge from `addr`.
        let crs = rs.with_parent(addr.clone());
        let runners = Arc::new(WalkRunners::default());
        Ok(Arc::new(
            self.resolve_source(&crs, addr, def, source_index, chain, runners)
                .await
                .with_context(|| format!("refresh credential {addr} via {label}"))?,
        ))
    }

    /// A live hold on `addr`'s material `held`, as a helper would have it, with
    /// no run. Tests drive the refresh path through it. It resolves the
    /// declaration at once, and `held` names the chosen source and the key.
    /// Material built outside a fetch kept no resolution. When its source can
    /// refresh, one is resolved here, as [`refresh_credential_source`] does.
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
    /// its helper socket) or a cache client mid-operation.
    ///
    /// It refreshes from `res`, the resolution the first fetch produced the
    /// material with, into `cell`, the one the holder's chain names. For the hold
    /// of a credential's command, that is the nested credential's own cell. It
    /// uses no request state, no spec, no tool, no result lock and no edge.
    ///
    /// It joins the command flight on `res`'s key, or creates it. Every holder of
    /// the credential and a first fetch share that key. A source that cannot
    /// re-run in place ([`RefreshCannot`]) is [`Rerun::Cannot`]: a target source,
    /// one under a runner, tools with no kept sandbox here, or a nested
    /// credential with nothing held.
    ///
    /// `waiter` decides the bound on the wait ([`RefreshWaiter`]). Past it, the
    /// refresh **detaches** from the flight it waits on and answers
    /// [`Rerun::Busy`]. The flight continues to its source's bound and publishes,
    /// so a later refresh finds the material. Do not put a timeout around the
    /// wait instead: dropping this future counts as a cancel, and kills a flight
    /// that has no other waiter.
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

    /// The bound on a target's refresh: `lapse_lock_wait`, over the time its
    /// flight waits on another process.
    fn refresh_bound(&self) -> WaitBound {
        WaitBound::OtherProcess(self.lapse_lock_wait())
    }

    /// Run one sign-in command, in the environment its source runs in.
    ///
    /// It goes through `hexecrunner`, not `std::process::Command`, as the *probe*
    /// does. A source may name a runner because its tool lives in a devenv shell,
    /// and the login for that tool lives there too. If the login ran on the bare
    /// host, the user would be told to run a command that cannot work.
    ///
    /// Stdio is **inherited**. A browser flow needs the terminal when there is
    /// one. When there is none, an agent needs to *see* the URL and the code on
    /// its own output, and captured output would hide them.
    pub async fn run_login(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        argv: &[String],
    ) -> anyhow::Result<std::process::ExitStatus> {
        self.run_login_with(rs, addr, source, argv, false).await
    }

    /// [`run_login`](Self::run_login), with the command's stdout sent to heph's
    /// stderr when `stdout_to_stderr`. heph's own stdout then carries a document
    /// (`heph auth login --json`), and a reader of stderr still gets the URL and
    /// the code.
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
        // A source with tools signs in with its tools. So the tools are built and
        // staged first, into the sandbox its fetches run in, and argv[0] is
        // looked up among them as run[0] is.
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
        // A login is interactive and belongs to the user, not to a build. So it
        // gets the user's own environment, not the acquire allowlist. A browser
        // flow reads `BROWSER`, `DISPLAY`, proxy settings and whatever else the
        // vendor CLI needs to open a page.
        //
        // The source's own `env` goes on top. Otherwise a login could read
        // another `TOOL_CONFIG` than its command reads, and sign in to a session
        // the command never sees. With tools, the tools' `transitive` env goes
        // between the two, as for the command, and the tools go first on the
        // user's PATH.
        let own_env = source_env(source, &self.cfg.root)?;
        let mut env = layer_env(std::env::vars_os().collect(), sandbox.as_deref(), &own_env);
        if let Some(sb) = &sandbox {
            set_tools_path(&mut env, sb)?;
        }
        // The source's commands get its `pass_env` in their own `env`. A login has
        // those variables from the user's environment already. An empty one is not
        // passed, so it does not count here either.
        let mut declared = declared_names(sandbox.as_deref(), &own_env);
        let names = env.iter().filter(|(_, v)| !v.is_empty());
        let names = names.filter_map(|(k, _)| k.to_str());
        declared.extend(names.filter(|k| source.passes_env(k)).map(str::to_string));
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
            &declared,
            runner_addr.as_ref(),
            Arc::new(hcore::hasync::StdCancellationToken::new()),
        )
        .await
    }

    /// Probe the sources in order until one applies, and record a step for every
    /// source, with why it was skipped.
    ///
    /// `heph auth explain` and the "no source applies" error print the same
    /// structure, so the two always agree.
    ///
    /// The walk fails in these cases:
    ///
    /// - A probe does not answer within [`PROBE_BOUND`] ([`ProbeTimedOut`]). No
    ///   source after it is probed, because choosing one would switch identity
    ///   only because a tool was slow.
    /// - A source's runner closes a dependency cycle ([`CycleError`]). No source
    ///   below it repairs that.
    /// - The request is cancelled.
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
                // These three fail the walk; the next source is not tried:
                //
                // - A probe that did not answer said nothing about whether its
                //   source applies.
                // - A runner that closes a cycle is a broken graph, and the next
                //   source would only hide it.
                // - A stop is the end of the request, not this source's answer.
                //   `stop_reads_as_one` types it, whatever the probe or the
                //   runner's build returned. The next source would run for a
                //   request that is gone, and publish its identity to the cell
                //   for every later request.
                Err(e)
                    if e.is::<ProbeTimedOut>()
                        || is_cycle(&e)
                        || hplugin::error::is_cancelled(&e) =>
                {
                    return Err(e);
                }
                // A probe that *errors* is a skip with the error as the reason.
                // It means "not applicable here", as a clean miss does. If it
                // failed the build, an unrelated broken tool on PATH would break
                // a chain that has a working source below it.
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

    /// The sources of `def` that a walk of its chain could choose here, in order,
    /// without probing any. It leaves out a source whose `when` is unmet. It also
    /// leaves out every source below a target source whose `when` holds, because
    /// that one always applies.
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
    /// When a source's `when` holds, its own `runner` is resolved into `runners`
    /// first, on `rs` and outside the probe's bound. A runner's build is a build
    /// that waits for its pools like any other, not a probe that hangs. A cancel
    /// of `rs` ends the wait for the probe and drops it.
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
        // A target has no cheap probe: only a run of it says whether it applies
        // here. So `when` alone selects it. "Am I in CI" is a `when`; "is the
        // cloud CLI installed" is a probe.
        let Some((component, kind)) = self.source_component(source)? else {
            return Ok(None);
        };
        let config = source.config()?;
        // A source that signs in itself and finds no generation is signed out,
        // whatever its state holds. `heph auth login` repairs it.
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

    /// The parse-time half of the kind check. It checks every source whose yield
    /// is known from its declaration against every presenter call of the
    /// presentation it uses. A target source, and any source whose kind defers
    /// its yield, is checked at acquire instead.
    ///
    /// Then each presenter checks its own calls in every presentation. Every
    /// source must also make the same claims of each presenter that asks for it
    /// ([`check_uniform`]).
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
            // A wrong sign-in declaration fails here, before any run, not at
            // the first acquire or login.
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

    /// Check that every presenter a presentation of `def` calls (the credential's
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

    /// What the kind check sees of one source, for `heph auth explain`. That is
    /// what the source yields, and each presenter call of its presentation with
    /// the kinds that presenter accepts, in call order. The yield is
    /// [`Yield::Deferred`] for a target, and for a kind that knows only at
    /// acquire.
    ///
    /// A presenter of a plugin that is not configured is a
    /// [`PresenterPluginMissing`], as on every other path. The registry's bare
    /// [`UnknownPresenter`] would not tell the user which `.hephconfig` entry
    /// to add.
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

    /// The kind check that parse and acquire share. It checks `yields` against
    /// the fields that each presenter call of `source`'s presentation reads.
    /// It fails with a typed [`KindMismatch`] that names the source and holds
    /// no material.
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

    /// The part of [`check_source_kind`](Self::check_source_kind) that comes
    /// after each presenter call said what it reads. It checks `yields` against
    /// `accepted`, in call order.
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

    /// The acquire-time half of the kind check. It checks what was acquired,
    /// before that is stored or presented. A refusal also deletes a producer's
    /// staged files under `key`, whether the chain or a helper's refresh
    /// acquired them.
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

    /// Whether every tool of a source resolves. Returns why not, naming the
    /// tool, and the source is then skipped.
    ///
    /// It builds no tool. It resolves each tool's def on the edge credential →
    /// tool, so `heph auth status` and the walk cost only a def lookup.
    ///
    /// A cycle through the credential does not skip the source, because it is a
    /// configuration error. The source applies, and its first fetch fails and
    /// names the cycle. `run[0]` is not checked: the fetch looks it up in the
    /// staged tools and fails when it is missing.
    ///
    /// This is part of the walk, and `crs` is the credential's own state.
    /// A stop of the request is an error and not a skip, so the walk ends
    /// instead of trying the next source.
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
    /// Under a runner, this looks in the *runner's* environment and not on this
    /// host. A program may exist only in a devenv shell. A probe of the host
    /// would miss it, and the chain would silently use the next source.
    ///
    /// When the source did not name the runner already, it is resolved into the
    /// walk's `runners` (on `rs`, the credential's own state). A command that
    /// the source runs later may then run under it.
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
    // `execvp` reads a name with a `/` as a path and does not look it up on
    // PATH, so the message says what is wrong with the path itself. A relative
    // path starts at the workspace root, where the program is spawned.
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
        // `command -v` in a POSIX shell is the portable way to ask whether a
        // program resolves. It is also the only way to ask *inside* another
        // environment without running the program itself.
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
    /// `res`'s own credentials, in order, each taken again through its own cell
    /// (normally a hit). One whose key differs from the key the walk saw is a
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

    /// Run what the walk resolved, or take what the store holds.
    ///
    /// First it takes the source's own credentials again, each through its own
    /// cell (normally a hit), so that the flight checks current material. Then
    /// it reads the store. Last, it joins the flight on the resolution key, or
    /// creates it.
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
        // Lapsed material for this key, in the cell or in the store, makes this
        // fetch a refresh. A refresh that creates the flight counts against the
        // process's cap. This looks before the sweep, which would remove a
        // lapsed entry. It stats the entry only when the cell has nothing, and
        // off the runtime's workers.
        // The store entry of a memory-only credential is not its material (see
        // below), so it does not make this fetch a refresh.
        let lapsed = cell.current_under(&res.key)
            || (!res.memory_only && {
                let (store, key) = (self.credential_store(), res.key.clone());
                hcore::blocking::run(move || store.entry_stamp(&key).is_some()).await
            });
        self.sweep_credential_store_once();
        // The entry comes back with its own acquisition time. With `now`
        // instead, the skew margin (`min(60s, lifetime/2)`) would shrink for the
        // oldest entries: a one-hour token with 70 seconds left would get a
        // margin of 35 seconds instead of 60.
        // Memory-only material is never served from the store. The key does not
        // hold `persist`, so an entry written before `persist = False` was
        // declared may still be there, and it must not be used.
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
                // The delegated credential has its own flight, so none is needed
                // here. This credential only stores under its own key.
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
                // This credential's key holds the delegate's key as the walk
                // found it.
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
                // The walk does not prepare the sandbox when the store has the
                // material, and that material may have lapsed since. The sandbox
                // is prepared on `crs`'s edges before the flight exists, so the
                // flight builds nothing. It is a hit when the walk prepared it.
                if has_tools(source) {
                    self.source_sandbox(crs, addr, source).await?;
                }
                // The wait has no bound (`WaitBound::None`): a first fetch must
                // wait for another process's sign-in.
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
                // The producer's `hashin` builds its inputs and runs its uncached
                // deps. It is computed only here, after a store miss, so a hit
                // runs none of them. As with a command's sandbox, this is on
                // `crs`'s edges before the flight exists, so the flight resolves
                // nothing but the producer's own execute.
                let meta = Arc::clone(self)
                    .meta(crs.clone(), target)
                    .await
                    .with_context(|| format!("credential {addr} via {}", source.label()))?;
                // The producer is about to run, so the deps that were keyed
                // without running here must be realized. This is before the
                // flight for the same reason.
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

    /// Join the command flight on `res`'s key, or create it with `nested`, the
    /// material of the source's own credentials. Then wait on it until `token`
    /// is cancelled or `bound` passes. When `bound` passes, the waiter detaches.
    ///
    /// A [`PermitClass::TopLevel`] waiter joins a running flight without a
    /// permit. Only to create a flight does it take a permit first, while it
    /// holds nothing else, and the permit moves into the flight. When a flight
    /// on its key appears during the wait for the permit, the waiter joins it
    /// and stops waiting ([`join_or_permit`]). When one appears after it got
    /// the permit, the waiter joins it and gives the permit back.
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
        // The source's own `timeout` also limits the wait for another process,
        // so a source with a short one gives up sooner on that process's
        // sign-in.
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
        // `permit` moves into the flight this creates. When a flight is joined
        // instead, the closure is dropped without running, which gives the
        // permit back.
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

    /// Refresh mode: run `res` again, because material it produced lapsed or is
    /// about to, and publish to `cell`.
    ///
    /// It does no walk and adds no engine edge. The source's own credentials
    /// come from their kept resolutions
    /// ([`refresh_nested`](Self::refresh_nested)). Then it reads the store, and
    /// last it joins or creates the command flight on `res`'s key. Only a source
    /// component's command without a runner runs this way. Anything else is a
    /// [`RefreshCannot`].
    ///
    /// While it waits on a flight, it holds only its attachment to that flight.
    /// `token` ends the attachment as a cancel, and `bound` ends it as a detach
    /// ([`CredentialLockBusy`]). Class [`PermitClass::TopLevel`] also waits for
    /// a permit right before it creates a flight, and holds nothing then.
    ///
    /// Every wait here, nested refreshes included, has the same `bound` and
    /// `class`. A nested credential's refresh finishes before this one takes its
    /// own permit.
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
        // A refresh never builds a sandbox, so without a kept one it fails here,
        // before any nested refresh runs. Kept sandboxes outlive every
        // resolution, so one that the walk prepared is still there.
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
            // `want` excludes the material that this refresh replaces. A refresh
            // ahead of the expiry runs while that material is still usable.
            if let Some(a) = cell.answer_under(self.wall_clock.now(), &res.key, want) {
                return Ok(a);
            }
            // Past the cache client's deadline, a new flight would have no
            // waiter, so start none.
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
                // Registered before the source's command runs, because the
                // command may print the material.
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
                // Two failures start the loop again, as in a fetch: the last
                // waiter cancelled the flight, or a nested credential lapsed
                // before the source ran. The loop uses the kept resolutions and
                // never goes back to the walk.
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

    /// One of a refreshed source's own credentials, without a walk. It takes the
    /// first of these that exists:
    ///
    /// 1. its cell's material under the key that the resolution recorded;
    /// 2. the store's material;
    /// 3. the command flight already running on that key;
    /// 4. a refresh from its own kept resolution.
    ///
    /// It never joins a producer flight. That one runs on its owner's request
    /// state, and a refresh has no request state.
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
        // Memory-only material is never served from the store. An entry written
        // before `persist = False` was declared may still be there.
        if !n.memory_only
            && let Some(hit) = self.credential_store().get(&n.key, self.wall_clock.now())
        {
            let a = stored(hit, n.index, &n.key, kept);
            cell.publish(a.clone());
            return Ok(a);
        }
        // A flight's key does not hold the `env_digest`, so this is
        // `flight_key` and not `key`.
        if let Some((id, done)) = cell.flights.join(&n.flight_key, FlightKind::Command) {
            let attached = Attached::new(Arc::clone(&cell), n.flight_key.clone(), id, false);
            // The caller's `bound` holds for a nested credential too.
            match await_flight(token, attached, done, bound, &n.addr).await {
                Ok(a) => return Ok(a),
                // The flight ended without material, so refresh it here.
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
        // The outer refresh does not replace a nested credential's material, so
        // any usable material is enough here.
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
    /// It is relative to the package of the credential that *declares* it, not to
    /// the consumer's. Many packages use the same chain, so the meaning of
    /// `:secrets` must not depend on the consumer.
    pub(crate) fn parse_credential_addr(&self, raw: &str, from: &Addr) -> anyhow::Result<Addr> {
        parse_credential_addr(raw, from)
    }

    /// A source that is a target: either another credential (a delegation) or a
    /// producer whose outputs are the material. The driver of the target decides
    /// which, so a declaration needs no syntax for it.
    ///
    /// Adds to `derived_from` the credential delegated to, or each credential
    /// that the producer's dependency closure uses. It also adds what each of
    /// these was derived from.
    async fn resolve_target_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        chain: &Chain,
        derived_from: &mut Vec<String>,
    ) -> anyhow::Result<SourceRun> {
        // A delegation back into the chain is a loop, and `acquire_credential`
        // reports it before it resolves anything. Resolving the spec first would
        // add the edge from `rs`'s credential to `target` to the graph, and the
        // user would see a dependency cycle instead of the loop.
        let delegated = chain.loop_through(target).is_some()
            || match Arc::clone(self).get_spec(rs.clone(), target).await {
                Ok(spec) => spec.driver == DRIVER_NAME,
                Err(e) => return Err(cycle_into_loop(rs, target, chain, e).await),
            };
        if delegated {
            // A delegation takes that credential's material and applies this
            // credential's presentation. `chain` already includes the delegating
            // credential, so `a → a` and `a → b → a` fail instead of waiting on
            // a flight forever.
            //
            // The walk fetches it here, like a source's own credentials, because
            // its key is part of this credential's key. Otherwise a delegation
            // to the environment-derived token of one CI job would have the same
            // key in another job. `run_resolution` takes it again from its cell.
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

    /// Each credential that `producer`'s dependency closure uses. Each is
    /// acquired under [`Chain::for_producer`], which names the cell that the
    /// runs read.
    ///
    /// As with a delegate, this happens before the producer's key is computed,
    /// because their keys are part of it. Otherwise a cluster config made from
    /// the environment-derived token of one CI job would have the same key in
    /// another job.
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
            // The presentation is how the runs receive the material. A source's
            // own `present` is in `got.key`. The credential's `present`, which
            // most declare, is not, because it changes no material.
            let spec = Arc::clone(self).get_spec(rs.clone(), cred).await?;
            let def = parse_for_fetch(&spec)?;
            // A credential with no presentation fails the run that names it. It
            // does not fail the key.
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
    /// which the producer's closure uses. If `cred` is already being acquired
    /// further up the chain, this fails with the same `CycleError` as resolving
    /// the edges.
    ///
    /// Resolving them does not always find the cycle. A definition that the
    /// request already has is returned with no edge tracked, and the check before
    /// a build ([`Engine::refuse_build_cycle`]) resolves these under no
    /// credential. A query skips a candidate for a cycle, but fails for a
    /// [`CredentialLoop`]. So which of the two errors it gets must not depend on
    /// who resolved the edges first.
    async fn track_use(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
        cred: &Addr,
    ) -> anyhow::Result<()> {
        // Each target found, with the index of the one that led to it.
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

    /// Every credential that `producer`'s dependency closure uses, sorted by
    /// address, without duplicates. The closure is the producer and each target
    /// it reaches through its inputs (deps, tools and runners), transitively. It
    /// stops at a credential, because a credential's own key holds what it was
    /// derived from.
    ///
    /// `heph auth` uses this to list what it reaches from a producer. The key of
    /// a credential with a producer source holds the same credentials, with
    /// where each is used ([`producer_credential_parent`]).
    pub async fn producer_closure_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        producer: &Addr,
    ) -> anyhow::Result<Vec<Addr>> {
        let found = self.closure_credentials(rs, producer).await?;
        Ok(found.iter().map(|c| c.addr.clone()).collect())
    }

    /// [`producer_closure_credentials`](Self::producer_closure_credentials),
    /// each with its uses. A request computes this once per producer, however
    /// many consumers acquire its credential.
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

    /// The traversal behind [`closure_credentials`](Self::closure_credentials).
    /// It is breadth first, and resolves the targets of a level concurrently.
    /// The order in which they resolve does not change the result: the
    /// credentials are sorted, and the uses of each are sorted where they are
    /// keyed.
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

    /// Where each of `producer`'s hashed inputs is read and what it holds, in no
    /// order. The key of the producer's credential holds this beside the
    /// producer's def hash. It leaves out the output of any uncached target that
    /// has inputs, because that output may not be a function of the inputs.
    ///
    /// Each dep is resolved once, and contributes once for every place in
    /// every target that reads it.
    ///
    /// - An input that is cacheable, or has no hashed input of its own (a
    ///   source file, a glob), is resolved as `hashin` resolves it: a cache
    ///   hit, a build, or a run of a target without inputs. It keys on its
    ///   hashouts.
    /// - An uncached input with hashed inputs of its own is not run here. It
    ///   keys on its driver and def hash, and its own inputs are handled the
    ///   same way. The producer's `hashin` may run it, but its output is in no
    ///   key.
    /// - Runtime-only inputs and credentials are in no `hashin`, and not here.
    ///
    /// Nothing typed says whether a run is a function of its inputs. So an
    /// uncached target without inputs that is not one (`date > out`) gives the
    /// producer's credential another key in every process. That costs a fetch,
    /// and never serves the wrong material.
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

    /// Resolve a producer target, whose outputs are the material, into the
    /// source run that [`run_producer`](Self::run_producer) performs.
    ///
    /// Material must never reach the build cache, where a target's outputs
    /// normally go. So a producer runs through `execute` directly, and its
    /// output bytes are copied into the credential store at `0600`. The run
    /// never reaches `cache_locally`, and no artifact for it exists.
    ///
    /// This refuses a producer without `cache = False`. A cacheable one would
    /// be pushed to the shared remote before anything here could stop it.
    ///
    /// The producer's run uses the resource pools as any run does: its deps, its
    /// admission for cpu and a `sandbox` slot. That cannot deadlock only because
    /// no caller holds any of them: a consumer acquires before its execute lock
    /// and its admission (`Engine::acquire_credentials`).
    ///
    /// `rs` is the credential's own state, so the producer and everything it
    /// resolves are edges from the credential. A producer that depends on the
    /// credential's consumer is then a cycle error.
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
        // Before anything in the producer's closure is built. A closure that
        // uses the credential that the producer produces is a `CredentialLoop`
        // here, and does not wait on its own cell.
        let closure = self.producer_closure(rs, target, chain).await?;
        let linked = Arc::clone(self)
            .link(rs.clone(), Arc::clone(&def.target_def))
            .await
            .with_context(|| format!("link credential source {target}"))?;
        // `producer_closure` resolved the def of every target in the producer's
        // closure, so the whole closure is on the credential's edges already. A
        // producer that reaches its consumer is therefore a cycle error before
        // any wait. The producer's `hashin` runs its uncached deps, so it is
        // computed only on a store miss (`run_resolution`).
        //
        // This comes after the closure's credentials, so a loop through one of
        // them fails as a loop before any input is built.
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

    /// The producer flight's run: the producer's approval, its execute lock and
    /// its `execute`, on the owner's `rs`. Then its outputs go into the store.
    ///
    /// It asks for approval here and not in the walk, so a producer whose
    /// material the store already holds never prompts.
    ///
    /// `stop` is the flight's token. It stops the producer's run, as `rs`'s
    /// token does.
    ///
    /// It returns the material, and the identity of each credential that the
    /// producer's run held. The identities come from the run itself. Another
    /// request may drop a cell (`heph auth logout`) or refill it during the run,
    /// and the cell would then name another identity, or none.
    ///
    /// The credentials that the runs of the producer's deps held are not
    /// returned. Their keys are the ones the closure acquired, unless one was
    /// forgotten and acquired again under another identity during those runs.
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

        // The execute lock of the producer's address. It is taken here because
        // this path does not go through `result_addr`. Without it, this run and
        // an ordinary `heph run` of the same target both claim
        // `<home>/sandbox/<pkg>/__target_<name>`, and the `remove_stale` of the
        // second claim deletes the first run's live tree. `credential_lock` does
        // not prevent that, because its key is a resolution key and not an
        // address.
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
                    // When the owner leaves, this stops the producer's process
                    // even while the run holds its thread (see
                    // `join_producer_flight`).
                    stop: Some(stop.clone()),
                    ..Default::default()
                },
            ))
            .await;

        // The fields left out here have no use. A credential source has no live
        // log, because its output is material. It is never cached, so no cache
        // entry can record its host paths.
        //
        // A failed run adds no frame that a renderer shows. The only caller adds
        // an `AcquireFailed` frame right above, `credential K via
        // target(<target>)`, which already names the target. A run whose process
        // ended adds the silent marker that makes the target the failure's
        // culprit.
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
    /// The command goes through `hexecrunner`, like every other subprocess that
    /// heph spawns. So a source can name a runner, and its command runs inside
    /// that environment. A source that calls a secret manager can also get the
    /// credentials it needs, presented exactly as to a consumer.
    ///
    /// A command that still runs at `timeout` is stopped, and the source fails
    /// with [`CommandExit::TimedOut`]. That is a failure, not a cancellation.
    ///
    /// This runs inside a command flight, which holds no request state and no
    /// engine. The walk resolved the source's credentials, and `run_resolution`
    /// took them again. The walk also prepared the runner. The engine is
    /// borrowed only for the synchronous part of the presentation.
    ///
    /// A sign-in's command runs through here too ([`CommandRun`]), with what it
    /// resolved before its lock.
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

        // With tools, `run[0]` must be one of the tools. It is looked up in the
        // `bin/` of the kept sandbox by its exact bytes, and the tools go first
        // on PATH.
        //
        // The walk kept the sandbox, or `run_resolution` did after a store miss,
        // before the flight. A flight never prepares one, because that builds
        // targets and a flight adds no engine edge. A refresh is refused before
        // its flight when no sandbox is kept. The sandbox is held until the
        // command exits.
        //
        // With tools, the command also runs *in* the kept sandbox, in its
        // `ws/`. What it writes is readable only by the owner, never lands in
        // the checkout, and is deleted when the engine exits. The command names
        // a workspace file by `${workspace}/…` (rendered by the source) or by an
        // absolute path. Without tools, it runs in the workspace root.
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

        // The source's own credentials are presented to its subprocess by the
        // same code that presents them to a consumer.
        //
        // An RAII guard (`presented`) deletes the presented files. This function
        // can end by `?` (a second credential's presentation fails) or by a drop
        // (cancellation). Without the guard, both would leave a 0600 token on
        // disk that nothing deletes.
        //
        // The tools' `transitive` env overrides the allowlist, and the source's
        // own `env` overrides both. So the command gets what the author wrote,
        // even for `HOME`.
        let mut env = layer_env(acquire_base_env(), sandbox.as_deref(), &own_env);
        let mut declared = declared_names(sandbox.as_deref(), &own_env);
        // The presented files go under the store's root, so the root is made
        // private and kept out of backups before anything is written.
        fe.store()
            .ensure_root()
            .context("prepare the credential store")?;
        let mut presented = CredentialTeardown::none();
        let mut source_mounts = Vec::with_capacity(source.credentials.len());
        let store_root = fe.store().root().to_path_buf();
        // Each is presented under the chain it was acquired under, so a refresh
        // through the helper finds its cell.
        for (n, acquired) in run.res.nested.iter().zip(run.nested) {
            let cred_addr = &n.addr;
            let present = match n.def.sources.get(acquired.source_index) {
                Some(sd) => n.def.presentation_for(sd)?,
                None => anyhow::bail!("credential {cred_addr} chose a source that vanished"),
            };
            // The directory is unique per acquisition, not per resolution key.
            // Two credentials that name one source credential resolve to the
            // same key. With a shared directory, the teardown of one acquisition
            // would delete the files that the other's subprocess still reads.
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
            // This borrows the engine for the synchronous half only. The half
            // that waits on a presenter uses the flight's own registry.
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
                // When the source's `env` and a credential it names set the same
                // variable, that is a conflict and is refused, as on a target.
                // An equal value is no conflict, and is in `env` already.
                if let Some((_, mine)) = own_env.iter().find(|(n, _)| *n == k) {
                    if *mine == v {
                        continue;
                    }
                    // The declaration says which of the source's two settings
                    // set the variable: `pass_env` when its `env` does not.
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
                declared.insert(k.clone());
                env.push((std::ffi::OsString::from(k), std::ffi::OsString::from(v)));
            }
        }

        // Only a runner that the walk resolved is used. Building one here would
        // put a build inside a command, outside the credential's graph.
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
        // The probe used `which::which` with heph's own PATH, so the spawn must
        // look there too. In a cleared environment, a bare program name resolves
        // against `confstr(_CS_PATH)`, which is `/usr/bin:/bin`. No supported
        // target has a cloud or secrets-store CLI there. A runner supplies its
        // own PATH and resolves the name itself, so the name stays as it is.
        if let Some(sb) = &sandbox {
            set_tools_path(&mut env, sb)?;
        }
        let program_path = command_program(sandbox.as_deref(), prepared.is_some(), program)?;
        let cwd = sandbox
            .as_ref()
            .map_or_else(|| fe.root.clone(), |sb| sb.cwd().to_path_buf());
        let mut spec = hproc::proc_exec::Spec {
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
        // The command's own token. Cancelling it is what stops the process. A
        // cancel of `run.token` cancels it, and at `timeout` it is cancelled as
        // timed out.
        //
        // A separate task watches for both. A `select!` with the wait would not
        // work, because the wait may hold its thread (on macOS, while it waits
        // for output), and the `select!` would not be polled until then.
        //
        // The clock also covers the start of the runner's session. It does not
        // cover the runner's build, because the walk resolved the runner
        // already.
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
        let out = async {
            // Under the clock, because this can start the runner's session.
            fe.cas
                .add_to(&mut spec.env, &declared, prepared.as_deref(), &deadline)
                .await?;
            hexecrunner::output(runner_ref, spec, &deadline).await
        }
        .await;
        presented.close().await;
        // `is_err` means that the wait was stopped. A command that exited just
        // as the clock ran out is reported with its own exit.
        if out.is_err() && deadline.timed_out() {
            // The wait does not keep what the command printed before the stop.
            return Err(CommandFailedError {
                program: program.clone(),
                exit: CommandExit::TimedOut(timeout),
                stderr: StderrTail::of(b""),
            }
            .into());
        }
        // The wait reports a stop as plain text. This code knows that it was a
        // stop, so it gives the error its type. A source only passes on the
        // error it gets.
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
            // The error quotes stderr and never stdout, because stdout is the
            // credential. A command that printed its material and then failed
            // may have printed it on stderr too. So the tail is scrubbed of the
            // material, and of the source's own credentials that the command
            // got, before anything shows or records it.
            // A flight holds no request, so it can scrub only those. Each
            // consumer's failure record also scrubs its own request's values.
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
    /// This is called before the target takes its execute lock or its admission
    /// (cpu and a `sandbox` slot), because acquiring can *build*. A producer
    /// source is an `execute` of its own, with deps, the producer's build lock,
    /// cpu and a sandbox slot. A consumer that held any of these while it waited
    /// on that build would deadlock in two cases:
    ///
    /// - the pool is small (`-j 1`, `--resource sandbox=1`);
    /// - a plain run of the producer holds the producer's lock while it waits
    ///   for the pool.
    ///
    /// [`present_credentials`](Self::present_credentials) writes the material
    /// into the sandbox once the run has its pools.
    ///
    /// This must always run *after* the runner is prepared. The devenv `wrap`
    /// runner captures its environment into a `runner.json` that is cached and
    /// may go to the remote cache, so that capture must never see material. The
    /// order holds because the runner is a dep, and deps are resolved before
    /// this call.
    pub(crate) async fn acquire_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        resolved: Vec<ResolvedCredential>,
    ) -> anyhow::Result<HeldCredentials> {
        let mut held = Vec::with_capacity(resolved.len());
        for rc in resolved {
            // The chain names the consumer, so `acquire_declared` scrubs every
            // material from the consumer's failure and from its run's log. That
            // covers this material and the credentials of its sources.
            // The error gets no context here. The failure is the consumer's,
            // whose record names it, and the error names the credential.
            let acquired = self
                .acquire_declared(rs, &rc.addr, &rc.def, &Chain::for_consumer(consumer))
                .await
                .map_err(|e| stop_reads_as_one(rs, e))?;
            // `got_at` uses the clock by which the cell and the store age
            // material. `LapseWatch` reads the same clock.
            held.push(HeldCredential {
                rc,
                acquired,
                got_at: self.wall_clock.now(),
            });
        }
        Ok(HeldCredentials { held })
    }

    /// Refresh, in place, every credential in `held` whose material lapsed. The
    /// consumer holds its scratch slots, its execute lock and its admission
    /// during this.
    ///
    /// Each refresh runs from the resolution that produced the material
    /// ([`refresh_from`](Self::refresh_from)). It does no walk and builds
    /// nothing, so it waits on nothing that waits for what the consumer holds.
    ///
    /// A credential with no kept resolution, or whose source cannot run again in
    /// place, fails with [`RefreshCannot`]. The caller then gives back
    /// everything it holds and acquires again. Any other error means that the
    /// source failed, and it is the run's error.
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
            // The next wait starts here, as after an acquisition.
            *got_at = self.wall_clock.now();
        }
        Ok(())
    }

    /// Present the material that
    /// [`acquire_credentials`](Self::acquire_credentials) returned, into the
    /// sandbox that `lease` holds.
    ///
    /// Returns the mounts that the driver applies, and a teardown that deletes
    /// the presented files. It acquires nothing, because anything that builds
    /// must happen before the run takes its pools.
    ///
    /// `log` is the run's live log, from which refreshed material is scrubbed.
    /// It is `None` without log capture.
    ///
    /// `timeout` is the target's. An environment variable is a snapshot: the
    /// process keeps the value it started with. When its material expires within
    /// `max(SNAPSHOT_WARN, timeout)`, that is reported once per credential.
    ///
    /// `inputs` are those of the consumer's def. When a file qualifies for a
    /// rewrite, the runner inputs decide whether the target ever sees a
    /// rewritten file ([`runner_pins_files`](Self::runner_pins_files)).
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
        // The teardown exists before the first file is written. When the second
        // credential's template fails, this returns by `?`, and the first
        // credential's files must be deleted. Otherwise they would stay in a
        // failed sandbox that `--keep-failed-sandboxes` keeps.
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
            // The deferred values that this declaration names, read from the
            // store. Their producers are built already: they are `hashed` inputs
            // of the credential's own def, so its `hashin` waited on them.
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
        // Taken out before the merge consumes the rest, and reported after the
        // merge succeeds. This is empty and allocates nothing, unless an
        // environment variable holds a snapshot that expires too soon.
        let snapshots: Vec<(usize, BTreeSet<String>)> = presented
            .iter_mut()
            .enumerate()
            .filter(|(_, p)| !p.snapshot_env.is_empty())
            .map(|(i, p)| (i, std::mem::take(&mut p.snapshot_env)))
            .collect();
        // Taken out before the merge consumes the rest. It is collected only when
        // something qualifies, so a run with nothing to rewrite allocates
        // nothing for it.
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
        // Reported once per credential, when it is first presented.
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
            // This is asked only here, so a run with nothing to rewrite resolves
            // no runner for it.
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
            // The refresh timer needs one live hold per qualifying credential.
            // When a helper made one already, the timer shares it.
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

    /// The half of a presentation that needs the engine. It opens what the
    /// rendering names: the run's helper socket, a presenter's listener, and the
    /// live hold that both answer from. `slot.teardown` owns all of them.
    ///
    /// It is synchronous, writes no file and calls no presenter.
    /// [`ToRender::render`] does these, and holds no engine.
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
        // The expiry is checked first. Material that never expires renders no
        // dummy and keeps nothing.
        let dummies = (qualify && material.expiry().is_some())
            .then(|| crate::engine::credential_presenter::dummy_materials(material));
        // The run reports an environment variable whose value depends on
        // material that expires before `snapshot_by`. The same dummy renders
        // find it, so a value derived from the material (a `Basic` header, an
        // escaped JSON blob) counts too.
        let env_snapshot = slot
            .snapshot_by
            .zip(material.expiry())
            .is_some_and(|(by, expiry)| expiry < by);

        // The credential is registered on the consumer's helper socket before
        // anything that may name the socket, because the argv in every helper
        // document points at it. This holds for every helper. A web-identity
        // token file calls nothing back itself, but the templates of its
        // presentation may still name `${helper:command}` or `${helper:args}`.
        //
        // Nothing is written to disk. The socket answers from memory, only while
        // the run lasts. The helper's own presenter answers, so the call and the
        // argv name the same component.
        let responder = calls.iter().find(|c| {
            c.helper == Some(c.component)
                && self
                    .presenter(c.component)
                    .is_ok_and(|p| p.declaration().responds)
        });
        // The run has one live hold per credential, and its socket and its
        // listener share it. A consumer's run scrubs refreshed material from its
        // log. The command of a command flight has no request. Its flight may
        // hold a permit already, so its refreshes take none.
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
        // The socket's token for this credential, and the component that answers
        // it. They show whether a rendering gives the helper to the target
        // (`hands_helper`).
        let mut helper_token: Option<(String, &str)> = None;
        let helper = match (&present.helper, responder) {
            (Some(_), Some(call)) => {
                // The refreshes of a flight's command are recorded on the flight.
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
        // A presenter that serves a listener gets one for this credential. The
        // listener opens before the presenter renders, because the rendering
        // names its address. Like the socket, it answers from the run's live
        // hold, only while the run lasts.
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
                    // The listener's secret is scrubbed like the material: from
                    // the consumer's failure record, failure slot and exec
                    // failure. `CredentialMount::redact` scrubs only its live
                    // log.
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

/// Run `work`, or fail with a cancel once `token` is cancelled.
///
/// Every poll checks the token first. So when a presenter answers after its run
/// was stopped, the presentation is dropped and writes nothing.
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

/// A presentation ready to render ([`Engine::prepare_presentation`]). It
/// holds no engine, so a flight renders it without keeping the engine alive.
///
/// Its files go under `dir`, which the teardown passed to
/// [`render`](Self::render) already owns. So a render dropped at any await
/// leaves no file: the teardown deletes what it wrote.
struct ToRender<'a> {
    addr: &'a Addr,
    material: &'a Material,
    present: &'a Presentation,
    dir: &'a Path,
    deferred: &'a BTreeMap<String, String>,
    /// Set when the presentation is checked for which of its files and
    /// variables change with the material.
    dummies: Option<[Material; 2]>,
    env_snapshot: bool,
    helper: Option<HelperCall>,
    /// The helper socket's token for this credential, and the component
    /// that answers it.
    helper_token: Option<(String, &'a str)>,
    /// The component that a listener was opened for, and the handle it gets.
    listener: Option<(&'a str, hplugin::credential::ListenerHandle)>,
}

impl ToRender<'_> {
    /// Turn material and a presentation into a mount, and write its files.
    ///
    /// The presenter calls run in the order of `Presentation::calls`. Each
    /// renders through its registered presenter, is checked against that
    /// presenter's declaration and is written by the host. The result keeps the
    /// sections for a per-consumer document (a cloud CLI's profile, netrc
    /// machines). [`finish_presented`] merges them with those of the consumer's
    /// other credentials.
    ///
    /// Each write follows a wait on a presenter. A caller whose run can be
    /// stopped during that wait must await this through [`unless_cancelled`].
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
        // The files that earlier presenters of this presentation wrote. A kept
        // call takes them as its `earlier`.
        let mut presented_files: BTreeMap<String, PathBuf> = BTreeMap::new();
        let mut hands_the_helper = false;

        // This starts with the material's files. Each presenter's own files are
        // added, so a later call (an `env` template, a web-identity token file)
        // may name one.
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
                // each other. An equal value is no conflict.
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
            // Every material *field*, whether or not this presentation uses it.
            // So a credential that presents only `${access_key_id}` still scrubs
            // its session token, which is the value that a build step is most
            // likely to print.
            //
            // Material in files is **not** scrubbed. A path is not a secret, and
            // redacting it would damage ordinary output. The files are `0600`,
            // inside a sandbox that is deleted when the run ends. As a result, a
            // target that runs `cat` on its own cluster config puts that token
            // in `log.txt` (`docs/CREDENTIALS.md`, "Redaction").
            //
            // `mount_redact` drops values that are too short, so a driver gets
            // only what it can safely scrub.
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
    /// Drop every credential that this process acquired, for `heph auth logout`.
    pub fn forget_credentials(&self) {
        self.credential_cache.clear();
    }

    /// Drop everything held for one credential, and everything derived from it,
    /// in this process and on disk. `heph auth login --force` and `heph auth
    /// logout <addr>` call this. It returns only what the disk held, because a
    /// `heph` process that just started holds nothing in memory.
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

    /// Test-only: how many credential flights this engine has running.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_flights_for_test(&self) -> usize {
        self.credential_cache
            .cells
            .lock()
            .values()
            .map(|c| c.flights.len())
            .sum()
    }

    /// Test-only: how many waiters are attached to `addr`'s flights, under
    /// every parent identity.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_waiters_for_test(&self, addr: &Addr) -> usize {
        self.credential_cache
            .cells_of(&addr.format())
            .iter()
            .map(|c| c.flights.waiters())
            .sum()
    }

    /// How long a refresh waits at most for another process's credential lock.
    /// It also bounds the whole refresh wait of the remote cache client. The
    /// default is `LAPSE_LOCK_WAIT`.
    pub(crate) fn lapse_lock_wait(&self) -> std::time::Duration {
        std::time::Duration::from_millis(
            self.lapse_lock_wait
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Test-only: set this engine's `lapse_lock_wait`, so that a test does not
    /// wait for the default of 20s.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_lapse_lock_wait_for_test(&self, w: std::time::Duration) {
        self.lapse_lock_wait.store(
            u64::try_from(w.as_millis()).unwrap_or(u64::MAX),
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// The permits that this engine's top-level refreshes take
    /// ([`PermitClass::TopLevel`]). They are the process's, unless a test set
    /// its own.
    pub(crate) fn refresh_permits(&self) -> Arc<tokio::sync::Semaphore> {
        #[cfg(any(test, feature = "test-support"))]
        if let Some(p) = &*self.refresh_permits.lock() {
            return Arc::clone(p);
        }
        crate::engine::live_credential::refresh_cli()
    }

    /// Test-only: give this engine `n` permits of its own instead of the
    /// process's [`REFRESH_CLI_MAX`], and return them. A test can then hold all
    /// of them, and read how many are free. A second call replaces them for
    /// every permit taken after it. A permit taken before that goes back to the
    /// semaphore it came from.
    ///
    /// [`REFRESH_CLI_MAX`]: crate::engine::live_credential::REFRESH_CLI_MAX
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_refresh_permits_for_test(&self, n: usize) -> Arc<tokio::sync::Semaphore> {
        let permits = Arc::new(tokio::sync::Semaphore::new(n));
        *self.refresh_permits.lock() = Some(Arc::clone(&permits));
        permits
    }

    /// Test-only: the furthest phase of `addr`'s flights, if any is running.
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

    /// Test-only: how many walks of a source chain this engine ran.
    #[cfg(any(test, feature = "test-support"))]
    pub fn credential_walks_for_test(&self) -> usize {
        self.credential_walks
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Test-only: run `hook` inside every producer flight, on the flight's
    /// engine and owner state. It runs after the flight takes the producer's
    /// execute lock and before the producer's `execute`.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_producer_flight_hook_for_test(&self, hook: ProducerFlightHook) {
        *self.producer_flight_hook.lock() = Some(hook);
    }

    fn credential_store(&self) -> CredentialStore {
        CredentialStore::new(&self.home)
    }

    /// Start the store's sweep ([`CredentialStore::sweep`]) the first time
    /// this engine uses the store, and return at once.
    ///
    /// Without the sweep, an entry that nothing asks for again would stay on
    /// disk until `heph auth logout`. An entry becomes one when its declaration
    /// changes.
    ///
    /// The sweep runs in a blocking task that the build never awaits. It cannot
    /// deadlock. It takes each key's acquisition lock with `try_write` and skips
    /// a key whose lock is held, so it waits on nothing. An acquisition that
    /// finds the sweep holding a key's lock waits only until one entry is read
    /// and removed. The sweep holds the lock and the store's path, not the
    /// engine.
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

    /// A source's env digest, keyed with this home's secret. A resolution key
    /// holds this, so no key reveals anything about the values.
    pub(crate) fn keyed_env_digest(&self, digest: &str) -> String {
        use crate::engine::credential_env_key as k;
        let key = self
            .credential_env_key
            .get_or_init(|| k::load_or_create(&self.home));
        k::keyed_digest(key, digest)
    }

    /// What a source that passes host variables to its command (`pass_env`)
    /// adds to the parents of its resolution key. It is `pass-env:` and the
    /// digest of the values, keyed as an env digest is. So an entry stored under
    /// one value (a profile, a config directory) is never served under another,
    /// and an unset variable differs from a set one.
    ///
    /// Material read from the environment is not stored, but this material is:
    /// the values only select it. `None` for a source that passes no variable,
    /// which leaves its key unchanged.
    pub(crate) fn pass_env_parent(&self, source: &SourceDecl) -> Option<String> {
        source
            .pass_env_digest(host_env)
            .map(|digest| format!("pass-env:{}", self.keyed_env_digest(&digest)))
    }

    /// The cross-process acquisition lock for one resolution key.
    ///
    /// Two `heph` processes must not both run an interactive vendor CLI for the
    /// same credential. The user would get two browser windows and two sessions.
    async fn credential_lock_guard(
        self: &Arc<Self>,
        key: &str,
    ) -> anyhow::Result<Box<dyn std::any::Any + Send>> {
        self.credential_lock.write(key).await
    }
}

/// The cross-process acquisition lock, keyed by resolution key.
///
/// It is a [`KeyedFileLock`](crate::engine::keyed_file_lock::KeyedFileLock) over
/// `<home>/lock/auth/<key>.auth.lock`. It is only taken for write, because
/// processes never share an acquisition.
///
/// It stops two `heph` processes from both running an interactive vendor CLI for
/// the same credential. The user would get two browser windows and two sessions.
pub struct CredentialLock(crate::engine::keyed_file_lock::KeyedFileLock);

impl CredentialLock {
    pub fn new(backend: crate::engine::result_lock::LockBackend, dir: PathBuf) -> Self {
        Self(crate::engine::keyed_file_lock::KeyedFileLock::new(
            backend,
            dir,
            ".auth.lock",
        ))
    }

    /// Take the exclusive guard for `key`. Its type is erased, because callers
    /// only hold it and drop it.
    pub async fn write(&self, key: &str) -> anyhow::Result<Box<dyn std::any::Any + Send>> {
        // No cancel reaches this token. The wait is for an acquisition that runs
        // in another process, and giving up on it would only start a second
        // one.
        let ct = hcore::hasync::StdCancellationToken::new();
        self.0.write(key.to_string(), &ct).await
    }

    /// Take the exclusive guard for `key` if it is free. While an acquisition in
    /// any process holds it, this returns `None` without waiting. The store's
    /// sweep uses this, so it never waits on a build.
    pub fn try_write(&self, key: &str) -> anyhow::Result<Option<Box<dyn std::any::Any + Send>>> {
        self.0.try_write(key.to_string())
    }
}

/// A credential whose rendering gives the helper to the target. The run's
/// process calls back into the helper socket by running `command`.
#[derive(Debug)]
struct HelperUse {
    credential: Addr,
    /// The presenter that answers it on the socket.
    component: String,
    command: PathBuf,
}

/// One endpoint on this host that a run's process must reach, and what it
/// serves ([`CredentialTeardown::client_endpoints`]).
#[derive(Debug)]
pub(crate) struct ClientNeed<'a> {
    pub(crate) credential: &'a Addr,
    pub(crate) component: &'a str,
    pub(crate) endpoint: hexecrunner::client::ClientEndpoint,
    /// The presenter's advice for a consumer that cannot reach it. Empty when
    /// the presenter declared none.
    pub(crate) hint: &'a str,
}

/// Whether `rendered` gives the target the helper registered on the socket
/// under `token`. It does with a shim (which calls the helper), or with the
/// token in an environment value, a file's bytes or a merged section's entry.
///
/// Every rendering that names the helper's argv (`${helper:args}`) holds the
/// token. A web-identity token file calls nothing back: it registers a helper
/// but never names it, so it does not hold the token. Its run needs no route to
/// the socket.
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

/// Where a helper presentation registers itself: the teardown of the consumer's
/// run, which owns its helper socket. It also holds what a refresh and the cell
/// lookup need.
///
/// **Why the socket answers from the source that the host chose.** A helper runs
/// inside the *target's* sandbox. The environment is cleared there, `PATH` is the
/// sandbox's, and there is no `HOME`. A helper that walked the chain again would
/// probe that environment, and could choose *another source* and silently acquire
/// another identity.
///
/// For example, on a CI runner the host chooses the source of the CI provider's
/// identity token. In the sandbox, the helper finds no OIDC endpoint and falls to
/// `exec(cloud)`. The build then uses whatever identity the runner has.
///
/// So the helper resolves nothing and asks the host. The host answers from the
/// material it presented, and refreshes only from the *index of the chosen
/// source*.
pub(crate) struct HelperSlot<'a> {
    /// Who the presentation is for. This decides what stops a refresh through
    /// the socket, and where it is recorded.
    pub(crate) owner: HelperOwner,
    pub(crate) teardown: &'a mut CredentialTeardown,
    /// The chain the material was acquired under, which names its cache cell.
    pub(crate) chain: &'a Chain,
    /// The declaration that the material was acquired from. A refresh runs the
    /// chosen source again as this declares it.
    pub(crate) def: &'a CredentialDef,
    /// The consumer's live log, from which refreshed material is scrubbed.
    /// `None` without log capture, or for a credential command, whose output is
    /// material.
    pub(crate) log: Option<&'a Arc<crate::engine::run_log::RunLog>>,
    /// Whether the presentation is for a target's run. The files of such a run
    /// are rewritten before the material expires, when they qualify. A
    /// credential command's presentation lasts only as long as the command, so
    /// it keeps nothing and renders no dummy.
    pub(crate) rewritable: bool,
    /// Set only for a target's run. When the material expires before this time,
    /// the presentation is checked for environment variables that hold it.
    /// `None` checks nothing.
    pub(crate) snapshot_by: Option<SystemTime>,
}

/// Who a helper socket's presentations are for.
#[derive(Clone)]
pub(crate) enum HelperOwner {
    /// A consumer's run: a refresh stops with its request.
    Consumer(Arc<RequestState>),
    /// A command flight's own command, which holds no request. A refresh is
    /// recorded on the flight. It stops only when its wait is dropped, together
    /// with the socket.
    Flight(Arc<crate::engine::credential_flight::NestedAnswers>),
    /// A sign-in's own command (`heph auth login`), which runs under the lock of
    /// its state. Its answers are recorded as a flight's are, and it never
    /// refreshes ([`CannotRefresh::DuringSignIn`]).
    SignIn(Arc<crate::engine::credential_flight::NestedAnswers>),
}

/// The engine, as the helper socket sees it.
///
/// It holds the engine weakly, because the socket of a command flight must not
/// keep the engine alive.
struct EngineHelperHost {
    engine: std::sync::Weak<Engine>,
}

impl EngineHelperHost {
    fn engine(&self) -> anyhow::Result<Arc<Engine>> {
        self.engine
            .upgrade()
            .ok_or_else(|| anyhow::anyhow!("the engine shut down"))
    }

    /// The presenter alone, without the engine. The engine is released before
    /// anything waits on the presenter.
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

/// `heph __auth-helper`, the hidden subcommand that a tool calls back into.
///
/// It is handled before the argument parser, because its argv and stdin belong
/// to the calling tool and not to heph.
pub const AUTH_HELPER_SUBCOMMAND: &str = "__auth-helper";

/// Deletes a run's presented credential files.
///
/// It deletes them whether the run succeeds or fails. The sandbox of a failed
/// target may be kept (`--keep-failed-sandboxes`), and exists until its failure
/// slot is filled. The log is useful there, and the token is not.
///
/// When a credential is presented through a helper, this also owns the run's
/// helper socket. The engine holds this guard around the run. So the socket
/// closes and its file is unlinked when the run exits, is cancelled or is
/// abandoned on a timeout. This holds each listener that a presenter declared
/// (`credential_listener`) in the same way, and closes it with the socket.
///
/// When the run's files are rewritten before expiry, this also owns the run's
/// [`RunFiles`]. The teardown marks them closed, waits for a write in progress,
/// then removes the directories. So a rewrite either completes before the
/// removal, or writes nothing.
///
/// The engine calls [`close`](Self::close) at the end of a run. It does this, in
/// order:
///
/// 1. The refresh-ahead task stops. Its `stopped` event is the run's last.
/// 2. The socket and the listeners close.
/// 3. The live holds close.
/// 4. The files are closed, which drops the presenter call that a rewrite waits
///    on.
/// 5. The files are removed on the blocking pool, after a rewrite that already
///    writes has finished. No runtime worker waits for that rewrite.
///
/// A drop without `close` (the run's future was abandoned) does the same, but
/// nothing waits for the removal, which happens after the drop.
pub struct CredentialTeardown {
    dirs: Vec<PathBuf>,
    socket: Option<crate::engine::credential_socket::HelperSocket>,
    /// One per credential presented through a presenter's listener. They close
    /// with the socket. A run without one allocates nothing here.
    listeners: Vec<crate::engine::credential_listener::CredentialListener>,
    /// One per credential whose rendering gives the helper to the target
    /// (`hands_helper`). The run's runner must be able to reach these. A helper
    /// that is on the socket but that nothing the target reads names (a
    /// web-identity token file) is not here. A run without one allocates nothing
    /// here.
    helper_uses: Vec<HelperUse>,
    files: Option<Arc<RunFiles>>,
    /// The run's live holds, one per credential, each built on first use. The
    /// teardown closes them after the socket. A run that needs none allocates
    /// nothing here.
    live: Vec<Arc<LiveCredential>>,
    /// The run's refresh-ahead task, when a credential qualified. The teardown
    /// stops it first, before it closes the files.
    refresher: Option<crate::engine::credential_refresh::RunRefresher>,
    /// The claim on the address's sandbox under which the run was presented.
    /// The removal of an abandoned run's files may come late. It then removes
    /// nothing if a later run of the address has claimed the path. `None` for a
    /// directory that no other run reuses (an invocation's, a source command's).
    claim: Option<SandboxClaim>,
}

/// The sandbox directory of an address, and the generation under which a run
/// claimed it (`sandbox_cleaner::generation`).
#[derive(Debug)]
struct SandboxClaim {
    dir: PathBuf,
    generation: u64,
}

/// The part of a teardown that runs on the blocking pool. It closes the run's
/// rewritable files, then removes its directories.
///
/// It runs once, from [`finish`](Self::finish). A runtime that shuts down may
/// drop the queued task before that. The drop then does the work itself, so a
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

    /// This blocks. It may wait on the files' mutex for a rewrite that is
    /// writing, but never for one that still waits on its presenter.
    fn finish(mut self) {
        self.run();
    }

    fn run(&mut self) {
        // This takes the files' mutex first. A rewrite that writes under the
        // mutex finishes, and one that takes it later sees `closed` and writes
        // nothing. The mutex is released before the removal. Nothing writes
        // after that, and a rewrite never creates a directory, so no removed
        // directory comes back.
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
        // Lock order: this takes only the path's walk lock. The files' mutex is
        // not held here, and no rewrite takes the walk lock.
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
    /// The teardown of a run with no credentials. It allocates nothing.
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

    /// Tear down the run's credentials, and wait until its files are removed on
    /// the blocking pool. Dropping this future does not stop the removal.
    pub(crate) async fn close(mut self) {
        let removal = self.stop();
        if removal.is_empty() {
            return;
        }
        match tokio::runtime::Handle::try_current() {
            // The removal has a task of its own, so it outlives this future.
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

    /// Every step of the teardown except the removal, which is returned. It
    /// stops the refresh-ahead task, the socket, the live holds and the files'
    /// presenter calls. No step waits on anything.
    fn stop(&mut self) -> FilesRemoval {
        // The refresh-ahead task stops first. Its `stopped` event is the run's
        // last, and it starts no rewrite after that. A running refresh belongs
        // to the cell, so the run only stops waiting on it.
        if let Some(r) = self.refresher.take() {
            r.stop();
        }
        // Then the socket and the listeners close, so no new request is answered
        // once the teardown begins. A listener refuses at once. Its connections
        // are aborted at their next poll, except one whose answer is being
        // written.
        drop(self.socket.take());
        self.listeners.clear();
        // Then the live holds close. After that, a refresh that still runs only
        // keeps its material and scrubs the plugins' logs.
        for live in &self.live {
            live.close();
        }
        // Then the files close, before their removal is queued. This drops the
        // presenter call that a rewrite waits on, which frees a slot of the
        // blocking pool that the removal may need.
        if let Some(files) = &self.files {
            files.close();
        }
        FilesRemoval {
            dirs: std::mem::take(&mut self.dirs),
            files: self.files.take(),
            claim: self.claim.take(),
        }
    }

    /// [`Self::none`], for `tests/teardown_alloc.rs`. That test counts
    /// allocations, so it needs its own binary and global allocator.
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

    /// Add to `e`, the run's failure, one hint per credential whose refresh
    /// ahead failed and has not succeeded since.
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

    /// Start the run's refresh-ahead task for every live hold that kept
    /// rewritable files. When nothing qualified, no task starts.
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

    /// The run's live hold on `addr`, built with `make` on first use. The
    /// socket, the listener and the refresh-ahead task share one per credential.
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

    /// Give the run's files to each live hold whose credential kept rewritable
    /// ones, with its index in them. Call this once the files are kept.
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

    /// The run's rewritable files, created on first use. A run with no
    /// qualifying file has none.
    pub fn run_files(&mut self) -> &Arc<RunFiles> {
        self.files.get_or_insert_with(Arc::default)
    }

    /// The run's rewritable files, when any of its credentials qualified. The
    /// refresh-ahead task works on these, and `None` starts no task.
    pub fn files(&self) -> Option<&Arc<RunFiles>> {
        self.files.as_ref()
    }

    /// The run's helper socket, bound on first use. A run whose credentials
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

    /// Open a listener for one credential's presentation, and return the handle
    /// that the presenter gets. The listener stays open until this teardown.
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

    /// [`listen`](Self::listen), with `host` answering the requests.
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

    /// Every endpoint on this host that a process in the run must reach. That is
    /// each listener, and the helper socket once per credential whose rendering
    /// gives the helper to the target. Each comes with the credential and the
    /// presenter component that it serves, and with the presenter's advice. The
    /// advice is empty for the helper, which declares none.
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

    /// Create a new private directory with a unique name under `root`. This
    /// guard owns it.
    ///
    /// The name is unique per call and holds no key. Two acquisitions of the
    /// same credential resolve to the same key. With a shared directory, one
    /// teardown would delete files that another subprocess still reads.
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

/// The teardown of a run without a call to
/// [`close`](CredentialTeardown::close): its future was abandoned, or a step
/// before `close` failed. The steps are the same. On a runtime worker, the
/// removal goes to the blocking pool and nothing waits for it. Anywhere else (a
/// blocking job, no runtime), it is done inline.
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
    /// The rename over it was refused with `EBUSY`. A runner bind-mounted this
    /// one file, so its reader holds the old inode.
    FilePinned,
}

/// One credential's part of a run's rewritable files.
///
/// A credential qualifies when a file of its presentation changes with its
/// material and the material expires. It then keeps its render inputs. One that
/// does not qualify is here only when it shares a merged document (a netrc, a
/// cloud CLI's config) with one that does. It then keeps only its sections of
/// that document, which the next merge needs. It never keeps its presentation or
/// its deferred values.
#[derive(Default)]
pub struct CredentialFiles {
    /// The credential's address, as presented.
    pub credential: String,
    /// The sections it contributed to the merged documents that a rewrite
    /// merges again, by presenter component.
    pub sections: Vec<(String, Vec<ConfigSection>)>,
    /// What a new render of it needs. `None` when it does not qualify. It is
    /// shared, so a rewrite can read it after releasing the files' mutex.
    pub(crate) inputs: Option<Arc<RenderInputs>>,
    /// The number of the rewrite that its kept sections and files come from.
    /// The first presentation is 0. A rewrite with a lower number writes
    /// nothing.
    landed: u64,
}

/// This prints only names, because the entries of a section hold material (a
/// netrc password).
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
    /// Whether it qualified, and so keeps what a new render needs.
    pub fn rewritable(&self) -> bool {
        self.inputs.is_some()
    }
}

/// What a new render of a qualifying credential needs. It is kept only for a
/// credential with a file whose bytes change with its material.
pub(crate) struct RenderInputs {
    /// The declaring package, as the presenters got it.
    package: String,
    /// The credential's presentation directory.
    dir: PathBuf,
    /// The deferred values that its declaration names, as resolved for the first
    /// presentation. A rewrite resolves nothing.
    deferred: BTreeMap<String, String>,
    helper: Option<HelperCall>,
    /// The calls that have a qualifying file or section, in presentation order.
    calls: Vec<RenderCall>,
}

/// This prints only names. Deferred values and the helper's token are not
/// secrets, but nobody needs to see them here.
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

/// One presenter call of a qualifying credential, kept to render it again.
pub(crate) struct RenderCall {
    presenter: Arc<RegisteredPresenter>,
    config: serde_json::Value,
    /// The files that earlier calls of the same presentation wrote, name →
    /// path. These and the new material's own files are the
    /// `PresentRequest::files` of a new render.
    earlier: BTreeMap<String, PathBuf>,
    /// Its qualifying files, name → path.
    files: Vec<(String, PathBuf)>,
    /// Whether its sections of a merged document qualify.
    sections: bool,
    /// Its listener, when it has one. A new render names the same one.
    listener: Option<hplugin::credential::ListenerHandle>,
}

/// One merged document that a rewrite merges again. A presenter merges the
/// sections of every contributing credential into it, and it is written into the
/// consumer's directory.
struct MergedDoc {
    presenter: Arc<RegisteredPresenter>,
    dir: PathBuf,
    /// Indices into [`RunFilesState::credentials`], in the order the first
    /// merge took them.
    contributors: Vec<usize>,
    /// Every file the merge wrote, name → path.
    files: Vec<(String, PathBuf)>,
}

/// A new render that a rewrite refused to write. The presenter failed, or did
/// not render a file that it rendered at first. The old files stay, and the
/// refresh event is `failed{render_failed}`.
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
    /// The teardown came first, so nothing was updated or written.
    Closed,
    /// The files were renamed into place, one by one in path order.
    Written {
        /// The files replaced.
        replaced: Vec<PathBuf>,
        /// Files that this write found it cannot replace. Each is reported once
        /// and never rewritten again.
        snapshot_only: Vec<(PathBuf, SnapshotReason)>,
        /// The run's exec runner keeps the files that the target started with,
        /// so the target never sees the replaced ones.
        runner_pins: bool,
    },
}

/// How long all the presenters of one rewrite have to answer, together. After
/// that, the rewrite fails ([`RenderFailed`]) and the old files stay.
const RENDER_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// How many times a rewrite merges its documents again because another
/// credential's rewrite changed their sections. Each time needs another rewrite
/// that completed during the merge, so a real run stays far below this. The limit
/// ends two rewrites that keep changing each other's sections.
const MERGE_ROUNDS: usize = 16;

/// A run's presented files that are rewritten before their material expires,
/// with what a new render of them needs.
///
/// A run has one, which all its qualifying credentials share. Two credentials of
/// one consumer may refresh together, and neither may lose the other's section of
/// a netrc or a cloud config. So one hold of `state`'s mutex covers two steps: it
/// compares what a document was merged from with what every contributor keeps,
/// and it writes the document. The presenters run before that, with no lock held.
/// A slow one then delays neither another credential's rewrite nor the run's
/// teardown.
///
/// Lock order: `LiveCredential::adopting`, then `state`, which comes last. Under
/// `state` there is only the comparison of sections and file IO. There is never a
/// presenter call, an `.await` or another lock.
#[derive(Default)]
pub struct RunFiles {
    /// Cancelled when the run ends, without the mutex. The cancel drops the
    /// presenter call that a rewrite waits on, and no rewrite starts another.
    ///
    /// A rewrite checks it again under the mutex before it writes. The teardown
    /// cancels it and then takes the mutex once. So a write that began finishes
    /// first, and none begins later.
    closed: hcore::hasync::StdCancellationToken,
    /// The last number given to a rewrite ([`rerender`](Self::rerender)).
    rewrites: std::sync::atomic::AtomicU64,
    /// The documents that rewrites merge again, as first presented.
    merged: Vec<MergedDoc>,
    /// The registry's reservations when the run was presented. A new render gets
    /// the same checks as the first one.
    res: Reservations,
    state: parking_lot::Mutex<RunFilesState>,
}

#[derive(Default)]
struct RunFilesState {
    credentials: Vec<CredentialFiles>,
    /// The bytes of every rewritable file, as they are on disk. A rewrite writes
    /// only a file whose bytes it changes. A file whose write failed keeps its
    /// old bytes here, so the next rewrite tries it again.
    on_disk: BTreeMap<PathBuf, Vec<u8>>,
    /// Indices into [`RunFiles::merged`] of documents that may be older than the
    /// sections in `credentials`, because a write failed. The next rewrite of a
    /// contributor merges them again, even when its own sections did not change.
    unwritten: BTreeSet<usize>,
    /// Files whose rename was refused. They are never rewritten again.
    pinned: std::collections::BTreeSet<PathBuf>,
    /// The run's exec runner keeps the files that the target started with
    /// ([`Engine::runner_pins_files`]). The files are still rewritten, and the
    /// result of each write says so.
    runner_pins: bool,
    /// Called between a file's write and its rename.
    #[cfg(test)]
    before_rename: Option<BeforeRename>,
    /// Replaces [`RENDER_BOUND`] when set.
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
    /// Whether the teardown has closed the files. No write begins after that,
    /// but one already under the mutex still finishes. This never waits, so the
    /// refresh-ahead task may call it on a runtime worker.
    pub fn is_closed(&self) -> bool {
        hcore::hasync::Cancellable::is_cancelled(&self.closed)
    }

    /// Let no rewrite begin to write, and drop the presenter call that one waits
    /// on. This never waits.
    fn close(&self) {
        self.closed.cancel();
    }

    /// [`close`](Self::close), then block until a write in progress finishes.
    /// That write is only file IO, with no presenter. Nothing is written after
    /// this.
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
    /// Dropping the future does not stop a write that already started. The write
    /// runs to its end under the mutex, so the teardown never sees a part of
    /// it.
    pub async fn write<F>(self: &Arc<Self>, update: F) -> anyhow::Result<FilesWritten>
    where
        F: FnOnce(&mut [CredentialFiles]) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>>
            + Send
            + 'static,
    {
        let this = Arc::clone(self);
        hcore::blocking::run(move || this.write_blocking(update)).await
    }

    /// Write files under the mutex of the run's files, unless the teardown has
    /// closed them. `update` changes the kept parts and returns the files to
    /// write. Each is then replaced, in path order.
    ///
    /// A file whose rename fails with `EBUSY` is reported once as
    /// [`SnapshotReason::FilePinned`], and skipped after that. Any other failure
    /// stops the write with an error. The files already renamed stay, and the
    /// others keep their old bytes.
    pub fn write_blocking<F>(&self, update: F) -> anyhow::Result<FilesWritten>
    where
        F: FnOnce(&mut [CredentialFiles]) -> anyhow::Result<Vec<(PathBuf, Vec<u8>)>>,
    {
        let mut state = self.state.lock();
        // Checked under the mutex, which the teardown takes once after it closes
        // the files.
        if self.is_closed() {
            return Ok(FilesWritten::Closed);
        }
        let files = update(&mut state.credentials)?;
        state.replace_all(files)
    }

    /// Every credential that keeps its render inputs, with its index for
    /// [`rerender`](Self::rerender). The refresh-ahead task handles these.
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

    /// The names of the files that a rewrite of credential `index` replaces, for
    /// the refresh event. First come its qualifying files, then the merged
    /// documents to which it contributes qualifying sections. Each name is there
    /// once.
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
    /// Dropping the future does not stop a rewrite that already started. The run
    /// holds the new material by then, and its files must not stay older than
    /// it. Rewrites get their number here, in the order of the calls, so a late
    /// one cannot undo a newer one.
    pub async fn rerender(
        self: &Arc<Self>,
        index: usize,
        material: Material,
    ) -> anyhow::Result<FilesWritten> {
        let number = self.number();
        let this = Arc::clone(self);
        hcore::blocking::run(move || this.rerender_as(number, index, &material)).await
    }

    /// Render credential `index` again with `material`, and rewrite the files
    /// that changed. These are its qualifying files, and every merged document
    /// that holds its qualifying sections. Such a document is merged again from
    /// the sections that every contributor keeps.
    ///
    /// Everything is rendered before anything is written. So when a presenter
    /// fails, or does not render a file that it rendered at first, nothing is
    /// written and the old files stay ([`RenderFailed`]). A file whose bytes did
    /// not change is not touched. Changed environment values and shims are
    /// ignored, because the environment of a running process is fixed.
    ///
    /// This blocks its thread while it waits on a presenter, but never holds the
    /// mutex then. So the sections that a document was merged from may be old
    /// when it is written. Under the mutex, the sections of every contributor are
    /// compared with the merged ones. A document that differs is merged again, at
    /// most [`MERGE_ROUNDS`] times. All the presenters together have
    /// [`RENDER_BOUND`] to answer.
    ///
    /// When the run ends during this, the current call is dropped and no other
    /// starts ([`FilesWritten::Closed`]). When a newer rewrite of the same
    /// credential finishes first, this one writes nothing.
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
                    // The mutex is held from the comparison to the last rename,
                    // so every merged document is current when it is written.
                    let documents = wanted.iter().map(|(d, _)| *d).collect();
                    let mut writes = own;
                    for (d, _) in &wanted {
                        writes.extend(merged.remove(d).into_iter().flat_map(|m| m.files));
                    }
                    return state.land(number, index, sections, documents, writes);
                }
                wanted
            };
            // The first merge, then `MERGE_ROUNDS` more. This is not a
            // `RenderFailed`, because no presenter failed. As after a failed
            // write, the refresh-ahead task writes the files of the held
            // material again after its minimum delay.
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

    /// Wait for a presenter's `answer`, holding no lock. Returns `None` when the
    /// run ended before or during the call, and `Some(None)` when the call was
    /// still pending at `deadline`. Both drop the call.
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

    /// The result of rewrite `number` of credential `index` when it must write
    /// nothing: the run has ended, or newer material was written first. `None`
    /// when the rewrite must go on. `state` is [`Self::state`], locked, and the
    /// answer is valid until it is unlocked.
    fn over(&self, state: &RunFilesState, number: u64, index: usize) -> Option<FilesWritten> {
        if self.is_closed() {
            return Some(FilesWritten::Closed);
        }
        let landed = state.credentials.get(index)?.landed;
        (landed > number).then(|| state.written(Vec::new(), Vec::new()))
    }

    /// The merged documents to write with credential `index`'s new
    /// `sections`, and what each is merged from: the new sections, and the kept
    /// ones of every other contributor. A document that the credential is in must
    /// be written when the credential's sections of it changed, or when the last
    /// write of the document failed.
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

    /// Keep what a rewrite of a run's qualifying files needs, from one consumer's
    /// presentation: each credential's qualifying calls, the sections and the
    /// merges. `None` when nothing qualifies, so a run that has nothing to
    /// rewrite keeps nothing.
    fn keep(presented: Kept) -> Option<Self> {
        let Kept {
            mut credentials,
            merged,
            merge_dir,
            res,
            runner_pins,
        } = presented;
        // A merged document is rewritten when the sections of at least one
        // contributor qualify. Every contributor's sections of it are then kept.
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
            // `finish_presented_keeping` merged it into this directory.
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

    /// Call `hook` between each file's write and its rename. It runs under the
    /// mutex, and its error is used as the rename's.
    #[cfg(test)]
    pub(crate) fn set_before_rename(
        &self,
        hook: impl Fn(&Path) -> std::io::Result<()> + Send + Sync + 'static,
    ) {
        self.state.lock().before_rename = Some(Arc::new(hook));
    }

    /// Give every later rewrite `bound` instead of [`RENDER_BOUND`].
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

/// One document that a rewrite merged again and has not written yet.
struct Remerged {
    /// What it was merged from.
    from: MergeRequest,
    files: Vec<(PathBuf, Vec<u8>)>,
}

impl RunFilesState {
    /// Keep what rewrite `number` of credential `index` rendered, then write
    /// the files that differ from those on disk. What it rendered is kept
    /// even when a write fails. The next rewrite then tries those files again,
    /// and an older rewrite still writes nothing.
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

    /// Replace each of `files` in path order, except a pinned one, and record
    /// the bytes of each file written. A file whose rename fails with `EBUSY`
    /// is reported once and pinned.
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
    /// The registry's reservations. The output of a new render is checked
    /// against them.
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
/// credentials (indices into its `presented` argument), and the files it wrote.
struct MergedOut {
    component: String,
    presenter: Arc<RegisteredPresenter>,
    contributors: Vec<usize>,
    files: BTreeMap<String, Vec<u8>>,
}

/// A source's own `env`, rendered for this workspace. Its command, its login
/// and its refresh in the sandbox all take it from here, so all three make
/// the CLI read the same config.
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
    /// What a new render of it needs, when it qualifies. Only a target's
    /// presentation asks for this.
    qualifying: Option<Qualifying>,
    /// The environment variables whose values change with the material, when
    /// the material expires within the run's snapshot window. Otherwise empty.
    snapshot_env: BTreeSet<String>,
}

/// What [`finish_presented`] did: the mounts, and what a rewrite of the
/// run's files needs from the merge.
struct Finished {
    mounts: Vec<CredentialMount>,
    /// Each credential's sections, in the order of the `presented` argument.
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

/// Finish one consumer's presentations. Every presenter that rendered sections
/// merges all of the consumer's sections into one document (one netrc, one
/// cloud config). Every credential that contributed carries the environment
/// that the merge returned.
///
/// There is one document per consumer, because the variable that names it
/// names one file. If two credentials each pointed it at their own file, both
/// would claim the variable, so a target could hold at most one such
/// credential. Every contributing mount carries the same values, which the
/// drivers' collision check accepts. A value already on a mount (its own
/// `env`) must be equal.
///
/// `dir` is called once, and only when some presenter has something to merge.
///
/// Each merge is written right after the wait for it. So a caller whose run
/// can be stopped during that wait awaits this through [`unless_cancelled`].
async fn finish_presented(
    presenters: &PresenterRegistry,
    presented: Vec<Presented>,
    dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<CredentialMount>> {
    Ok(finish_presented_keeping(presenters, presented, dir)
        .await?
        .mounts)
}

/// Like [`finish_presented`], and also returns what [`RunFiles::keep`] needs:
/// each credential's sections, and each merge's presenter, contributors and
/// bytes.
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

/// The only host variables that an acquire subprocess gets.
///
/// They are enough to *find and run* a tool, and none of them names an
/// identity. A source that needs more says so with `credentials`, which is
/// presented on top of this.
///
/// An empty environment does not work. `execve` with a cleared environment
/// resolves a bare program name against `confstr(_CS_PATH)`. A cloud CLI or a
/// secrets-store CLI also reads `$HOME` to find the session cache that the
/// probe just found. The whole host environment is wrong too: a source could
/// then use an identity of the host that the declaration never names.
fn acquire_base_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    // - `PATH`: to find the program, and for the program to find its own tools.
    // - `HOME`: every vendor CLI keeps its session under it.
    // - `TMPDIR`: some CLIs refuse to start without one.
    // - `LANG`, `LC_ALL`: a CLI then formats its output the same way each time.
    // - `TERM`: a CLI then does not have to guess the terminal.
    const ALLOWED: &[&str] = &["PATH", "HOME", "TMPDIR", "LANG", "LC_ALL", "TERM"];
    ALLOWED
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (std::ffi::OsString::from(*k), v)))
        .collect()
}

/// A credential command's environment: `base`, then the kept sandbox's
/// `transitive` env over it (what the tools give their user, as for a
/// target), then the source's own `env` over both. Each name appears once.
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

/// The variables of [`layer_env`] that the tools' `transitive` env or `own_env`
/// sets. heph's CA variables do not replace their values.
fn declared_names(
    sandbox: Option<&crate::engine::credential_sandbox::KeptSandbox>,
    own_env: &[(String, String)],
) -> BTreeSet<String> {
    let transitive = sandbox.map_or(&[][..], |sb| sb.env()).iter();
    let transitive = transitive.filter_map(|(k, _)| k.to_str());
    let own = own_env.iter().map(|(k, _)| k.as_str());
    transitive.chain(own).map(str::to_string).collect()
}

/// Put the kept sandbox's tools first on `env`'s `PATH`. The rest of `PATH`
/// keeps its raw bytes.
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
/// It is the **whole** declaration, not just its `kind`. Two `exec` sources that
/// run one command under different `when`s serialize to the same kind. With a key
/// on the kind alone, a build under `when = "env:STAGING"` could get the entry
/// that a build under `when = "env:PROD"` wrote, and act as the wrong principal.
///
/// The key also holds an `exec` source's **rendered** `env`. `${workspace}` is
/// the same text in every checkout, but two checkouts can share one heph home
/// while their commands read two different `TOOL_CONFIG`s. They must not share
/// material. A tools source's `run` is keyed rendered too, for the same reason,
/// when rendering changes it.
///
/// A source with no `env` has the bare declaration as its key, so material that
/// heph stored before the field existed stays valid. What the command reads from
/// the files that `env` names is not keyed, and neither is a CLI's
/// `~/.tool/config`.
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

/// [`source_config_key`] for a source whose target is a producer: the
/// declaration that names the producer, then the producer's driver and
/// definition hash.
///
/// A producer's definition is what the command is to an `exec` source. After an
/// edit that makes it fetch another role, the entry stored under the old
/// definition must not be served.
///
/// This is the **definition** hash, not the input hash. It need not change with
/// what the producer reads (its sources, its deps' outputs) or with where it
/// reads each: an `exec` or `bash` def hash holds only the names of the dep
/// groups. [`producer_inputs_part`] covers both, so the two parts are only sound
/// together.
///
/// A delegation keeps the bare declaration. Its key folds in `delegate:<key>`,
/// the delegated credential's own key, which covers its sources and its
/// `env_digest`.
fn producer_config_key(mut config: String, driver: &str, def_hash: &[u8]) -> String {
    config.push_str("\nproducer:");
    config.push_str(driver);
    config.push(':');
    config.push_str(&hex::encode(def_hash));
    config
}

/// [`source_config_key`], for the golden keys that a test crate outside this
/// one pins (the vendor plugins' functions and presets). A pinned key proves
/// something only when the code that keys the store computes it.
#[cfg(any(test, feature = "test-support"))]
pub fn source_config_key_for_tests(source: &SourceDecl, root: &Path) -> anyhow::Result<String> {
    source_config_key(source, root)
}

/// The store key of the material that a component source yields. It is also the
/// key of a producer's material, when the producer has no hashed input and its
/// closure uses no credential.
///
/// The key holds, in this order:
///
/// - the address;
/// - the source's configuration ([`source_config_key`]);
/// - the keys of the chain it was acquired under, in the order they were
///   acquired. Those of the credentials that the source names come last;
/// - the sign-in `generation` of a source that signs in itself;
/// - the `pass_env` parent of a source that passes host variables to its
///   command ([`Engine::pass_env_parent`]).
///
/// A source with neither of the last two (`None`, `None`) has the key that
/// older versions of heph stored its material under. Acquisition and
/// [`Engine::store_key_prediction`] both use this function, so their keys are
/// the same.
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

/// The store key under which a run would store the material of a credential
/// acquired through one source, as far as [`Engine::store_key_prediction`] can
/// tell. It acquires, builds and runs nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoreKeyPrediction {
    /// The key. `parents` are the credentials the source names, in
    /// declaration order. The key of each is folded in. It is computed as
    /// an acquisition computes it, through the source that the parent's own
    /// chain walk chooses here.
    ///
    /// The key is exact, with one exception: one of the parents, or a
    /// credential up its chain, yields material derived from host environment
    /// values. Its acquisition folds a digest of those values into its key,
    /// and only the acquisition gives that digest. Nothing is then stored
    /// under the key given here.
    Known { key: String, parents: Vec<Addr> },
    /// The store is neither read nor written for it: a credential it is
    /// derived from declares `persist = False`.
    NotStored,
    /// The key is known only after `parents` are acquired, read or run, which
    /// `heph auth` status and explain never do. `parents` is one of:
    ///
    /// - the target that the source names (a delegation or a producer). Only
    ///   once it is read or run is it known what its material is derived from;
    /// - each credential that the source names whose own key is unknown here:
    ///   its chosen source is a target, none of its sources applies, its walk
    ///   failed, or it closes a loop.
    Unknown { parents: Vec<Addr> },
}

/// What [`Engine::stored_hit`] finds in the credential store.
#[derive(Debug)]
pub enum StoreLookup {
    /// The entry that a run would use instead of running the source.
    Hit(crate::engine::credential_store::Hit),
    /// Nothing that a run would use. There is no usable entry under the key.
    /// When the key depends on another credential, there is no usable entry
    /// for this credential at all. This is also the answer when the store is
    /// never read for it ([`StoreKeyPrediction::NotStored`]).
    Nothing,
    /// The store holds usable material for the credential, but not under the
    /// key computed here, or the key could not be computed. The key depends on
    /// `parents` ([`StoreKeyPrediction`]), so only acquiring them tells whether
    /// a run would use that material.
    DependsOn { parents: Vec<Addr> },
}

impl Engine {
    /// The store key under which a run stores the material of `addr` acquired
    /// through `source`, with nothing up the chain (a credential that a target
    /// names). It is for `heph auth status` and `explain`, which read the store
    /// and acquire nothing. `None` unless the prediction is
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

    /// Like [`stored_key`](Self::stored_key), but says why when there is no key.
    ///
    /// Acquisition computes its key with the same functions
    /// ([`source_config_key`], [`chain_key`]). Nothing is acquired here.
    ///
    /// - A credential that the source names has the key that its acquisition
    ///   would give it. Its declaration is read and its chain is walked (probes
    ///   only, as `status` and `explain` do for the credential itself). The key
    ///   of the chosen source is computed the same way, under the keys of the
    ///   credentials named before it.
    /// - A source that signs in itself, at any level, folds in the generation of
    ///   its state, as a run reads it.
    /// - A source that passes host variables to its command (`pass_env`), at any
    ///   level, folds in what it passes from this environment
    ///   ([`pass_env_parent`](Self::pass_env_parent)).
    ///
    /// Material that a source derives from host environment values is never
    /// stored. So this key finds nothing for it, and neither does a run's store
    /// lookup.
    ///
    /// When `source` signs in itself and is signed out, this fails with the
    /// run's [`AuthRequiredError`]. When that is true of a credential it names,
    /// the answer is [`StoreKeyPrediction::Unknown`].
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
            // After an unknown key, the chain of the later ones is unknown too.
            // Each is still read, for its `persist`.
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
        // What is derived from memory-only material is memory-only too,
        // whatever its key. A run reads no entry for it.
        if memory_only {
            return Ok(StoreKeyPrediction::NotStored);
        }
        if !unknown.is_empty() {
            return Ok(StoreKeyPrediction::Unknown { parents: unknown });
        }
        let config = source_config_key(source, &self.cfg.root)
            .with_context(|| format!("credential {addr} via {}", source.label()))?;
        // A source that signs in itself has the generation that a run reads in
        // its key. When it is signed out, this is an `AuthRequiredError`. The
        // caller gets it for the source it asked about. For a credential that
        // the source names, the loop above turns it into `Unknown`.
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

    /// The key that an acquisition of credential `addr` would get, under a
    /// chain that visited `visited` and holds `chain_keys`. This reads the
    /// declaration and walks the chain as a run does, and acquires nothing.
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

    /// The store entry that a run would use for `addr` instead of running
    /// `source`. It is looked up as a run does it, under the key that
    /// [`store_key_prediction`](Self::store_key_prediction) gives.
    ///
    /// When there is none and the key depends on another credential, this says
    /// whether the store holds material of `addr` under some other key
    /// ([`StoreLookup::DependsOn`]). It never reports such an entry as the one
    /// that a run would use.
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
/// never inside it. Output collection walks the workspace directory and packs
/// every regular file it finds.
pub fn credential_dir(sandbox_dir: &Path) -> PathBuf {
    sandbox_dir.join(".heph").join("auth")
}

/// One path component per credential, from its *full* address. With the name
/// alone, two credentials called `cloud` in different packages would collide.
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

/// Read a host environment variable. An empty one counts as unset.
///
/// CI systems often export a variable with no value for a secret that is not
/// configured. If that counted as set, a probe would pick a source that cannot
/// work.
fn host_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// A credential's declaration as a fetch reads it. The walk, the acquire and
/// `heph auth` all read it through here, so they see one chain. A source names
/// its identity-token provider, so nothing about the host picks one.
pub fn parse_for_fetch(spec: &hplugin::provider::TargetSpec) -> anyhow::Result<CredentialDef> {
    parse_declaration(spec)
}

/// How long a source's probe may take before it fails the walk
/// ([`ProbeTimedOut`]). This is enough for a runner's first preparation in a
/// request, and it keeps a hung probe from blocking the chain.
pub const PROBE_BOUND: std::time::Duration = std::time::Duration::from_secs(30);

/// Run a probe for at most `bound`. One that does not answer in time is a
/// [`ProbeTimedOut`] that names the source and the bound, never a skip.
/// Dropping the future stops a command that the host runs, through its cancel
/// token. It does not stop blocking code in the probe.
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

/// A failed credential command's stderr, scrubbed before its tail is kept. It
/// loses every value that the command's stdout holds, `request`'s values and
/// the material this process holds. A command can print a token that heph got
/// from it earlier, for example to say that the token expired.
///
/// The command failed, so its stdout never became material, and heph cannot
/// tell which part of it is secret. A command can fail after it printed half a
/// document. So every value in stdout is scrubbed: each string and number when
/// stdout is JSON, otherwise the whole text and each of its lines. A value
/// shorter than [`REDACT_MIN_LEN`](hplugin::driver::REDACT_MIN_LEN) stays, as
/// everywhere.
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

/// The host side of a source's context during its probe: the environment, the
/// program lookup and the source's sign-in state. Its `run_command` always
/// fails: a source runs its command in its flight ([`FlightSourceCtx`]).
struct EngineSourceCtx<'a> {
    engine: &'a Arc<Engine>,
    rs: &'a Arc<RequestState>,
    addr: &'a Addr,
    source: &'a SourceDecl,
    /// The runners the walk resolved: `resolves` adds the one it names, and
    /// `run_command` runs only under one of them.
    runners: &'a WalkRunners,
    /// The sign-in of a source that signs in itself, which holds its state.
    /// With `None`, the source keeps no state.
    sign_in: Option<&'a SourceSignIn>,
}

/// A source context's state calls, over the source's sign-in. The context of a
/// probe and that of a flight both use it, so they give the same answers.
struct SourceStateAccess<'a> {
    source: &'a SourceDecl,
    sign_in: Option<&'a SourceSignIn>,
}

impl SourceStateAccess<'_> {
    /// The source's state, or an error that says why there is none. `what` is
    /// the call that needs it.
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

    /// The stored answer only: `heph auth login` alone reads a variable. The
    /// scope must be one that the sign-in declares, because the material is
    /// keyed on the generations of the declared scopes.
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
    /// staged tools, when the source runs. The probe checks that the def of
    /// every tool resolves, and builds none of them. It never looks at the
    /// `PATH` of the host or of a runner, so a host binary of the same name
    /// never makes the source apply.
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

/// How many times a fetch starts again when a nested credential lapses between
/// the walk and the flight. A lapse during admission has the same limit.
const LAPSE_ROUNDS: usize = 3;

/// Test-only: what a producer flight runs before it executes the producer.
#[cfg(any(test, feature = "test-support"))]
pub type ProducerFlightHook = Arc<
    dyn Fn(Arc<Engine>, Arc<RequestState>) -> futures::future::BoxFuture<'static, ()> + Send + Sync,
>;

/// After the source's own `timeout`, how long heph waits for a command to
/// report its own timeout before heph stops the source.
const SOURCE_BOUND_GRACE: std::time::Duration = std::time::Duration::from_secs(10);

/// The engine's bound on one run of a source that runs no command of its own.
/// Such a source reports no timeout, so the engine sets one.
const SOURCE_DEFAULT_BOUND: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Who started a flight. It decides how the flight publishes to the cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Origin {
    Fetch,
    Refresh,
}

/// What the walk resolved for one credential under one chain: the source, its
/// resolution key, and everything that the source run needs. So the flight
/// needs no engine edge. This holds no material and no `EResult`.
///
/// The material it produced keeps it ([`Acquired::kept`]), so a refresh runs
/// the source again without a walk. It lives as long as something holds that
/// material (a cell, a helper socket's entry). Nested credentials keep their
/// own resolutions. These form a DAG, because a loop is refused before any
/// resolution exists.
pub(crate) struct Resolution {
    def: Arc<CredentialDef>,
    index: usize,
    key: String,
    /// The source's own credentials, in order.
    nested: Vec<NestedDecl>,
    runners: Arc<WalkRunners>,
    run: SourceRun,
    /// What the material is derived from ([`Acquired::derived_from`]). It is
    /// final: the walk found it with the parents that the key folds in.
    derived_from: Arc<[String]>,
    /// `persist = False` on the credential or on one it is derived from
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

/// One of a source's own credentials, as the walk resolved it.
struct NestedDecl {
    addr: Addr,
    /// The chain it was acquired under.
    under: Chain,
    key: String,
    /// Its [`Acquired::flight_key`]: the flight a refresh of it joins.
    flight_key: String,
    /// The source it came from, in its own chain.
    index: usize,
    /// The resolution that produced it. A refresh of this source starts the
    /// nested credential's own refresh from it.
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
    /// From its source alone. It is env-derived only through its own
    /// `env_digest`.
    Own,
    /// From a delegate whose material is env-derived, or a producer whose
    /// dependency closure used env-derived material.
    Env,
    /// From a producer whose run held, for one of its credentials, another
    /// identity than its key names. It is not written. Otherwise that key would
    /// serve it to a run that holds the identity it names.
    Diverged,
}

/// The credentials a producer's dependency closure uses, as the walk
/// acquired them ([`Engine::producer_closure`]).
#[derive(Debug, Default)]
struct ProducerClosure {
    /// A [`producer_credential_parent`] for each, by address. They are in the
    /// producer's resolution key, beside the chain's keys.
    parents: Vec<String>,
    /// Whether any of them is env-derived. The producer's material is then
    /// env-derived too, and never written.
    env_derived: bool,
    /// Whether any of them is memory-only ([`Acquired::memory_only`]). The
    /// producer's material is then memory-only too.
    memory_only: bool,
    /// Each of them and what each was derived from. When any of them is
    /// forgotten, the producer's material is too.
    derived_from: Vec<String>,
    /// The key each was acquired under, by address. This is the identity that
    /// the producer's key names, and the producer's run is checked against it.
    /// Which target uses it, and how it is presented, are declarations. They
    /// cannot change between the key and the run, so they are not checked.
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
    /// Its index among the credentials that the target names. The run can see
    /// it: their `PATH` directories come in this order
    /// ([`CredentialMount::path_prefix`]).
    position: usize,
    /// The id that the target's driver gave the input. It tells two credential
    /// options of one driver apart.
    origin_id: String,
}

/// The parent that a producer's key folds in for credential `cred`, acquired
/// under `key`, which its dependency closure uses:
/// `producer-credential:<addr>:<key>:<digest>`. The digest covers how the
/// credential is presented (`present`, as declared) and each of its `uses`.
///
/// No def hash holds a target's `credentials`, so only this says which target
/// acts as which identity. Without the uses, a producer and its dep could swap
/// credentials and keep the key. They would then get the material that the
/// other arrangement produced.
///
/// The uses are hashed sorted, so the order in which the walk met them does not
/// reach the key. Every field is length-prefixed, so no two lists of uses write
/// the same bytes.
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

/// What the flight runs.
enum SourceRun {
    /// A source component's `acquire`: a command flight.
    Component {
        kind: Arc<dyn CredentialSource>,
        config: serde_json::Value,
        /// The sign-in of a source that signs in itself: the state that its
        /// context reads and writes, and the host variables it passes.
        sign_in: Option<Arc<SourceSignIn>>,
    },
    /// Another credential's material. `delegate` is the key that its material
    /// had when the walk resolved it. The delegating credential's key folds it
    /// in as `delegate:<key>`.
    Delegated {
        target: Addr,
        chain: Chain,
        delegate: String,
        /// The delegate's material is memory-only ([`Acquired::memory_only`]).
        memory_only: bool,
    },
    /// A producer target's outputs: a producer flight. The key folds in two
    /// things: `closure`, the credentials that its dependency closure uses, and
    /// `inputs`, the `producer-inputs:<digest>` of what its hashed inputs hold
    /// (`None` when it has no hashed input).
    ///
    /// The producer's `hashin` is not here. The flight computes it only when
    /// the store has nothing under the key, so a store hit runs none of the
    /// producer's uncached deps.
    Producer {
        target: Addr,
        spec: Arc<crate::engine::spec::EngineTargetSpec>,
        linked: Arc<crate::engine::link::LinkedTargetDef>,
        closure: ProducerClosure,
        inputs: Option<String>,
    },
}

/// What a command flight holds of the engine. It has no `RequestState`, and it
/// calls neither `new_state` nor `result_addr`. It borrows the engine itself
/// only for synchronous calls, so a flight never keeps the engine alive across
/// an await. The engine's drop cancels `token`.
#[derive(Clone)]
struct FlightEngine {
    engine: std::sync::Weak<Engine>,
    token: hcore::hasync::StdCancellationToken,
    lock: Arc<CredentialLock>,
    home: PathBuf,
    root: PathBuf,
    /// Every registered material kind, for the source's
    /// [`SourceContext::kinds`]. It is a copy, because the engine is held
    /// weakly.
    kinds: Arc<[hplugin::credential::source::MaterialKindDecl]>,
    /// The engine's presenters. The flight awaits a presenter through these, so
    /// it does not hold the engine during the wait.
    presenters: Arc<PresenterRegistry>,
    /// The engine's wall clock. The age of material is measured on it, not on
    /// the system's clock, so a test can advance it to make material lapse.
    wall_clock: Arc<crate::engine::wall_clock::WallClock>,
    cas: CredentialCas,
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
            cas: CredentialCas::of(engine),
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

/// Whether the walk folds the generation of the state into the key of a source
/// that signs in itself ([`Engine::resolve_source_keyed`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenerationKey {
    /// Read it, once per request, and fold it in. Fails when signed out.
    Read,
    /// For a sign-in's own commands: neither read nor in the key.
    NotRead,
}

/// A command flight: its own task, on its own token.
struct CommandFlight {
    fe: FlightEngine,
    cell: Arc<CredentialCell>,
    addr: Addr,
    res: Arc<Resolution>,
    /// The source's own credentials, as the flight got them.
    nested: Vec<Acquired>,
    /// The refreshes of them that its command asked for through its helper
    /// socket. When one gave no material and the source fails, the error
    /// names that credential.
    answers: Arc<crate::engine::credential_flight::NestedAnswers>,
    origin: Origin,
    /// The permit that a top-level waiter moved in when it created the flight.
    /// The flight keeps it until the command exits, even after a detach. It
    /// gives it back before a wait on another process's lock, and never takes
    /// one again. If it took one while it holds the lock, a lock holder would
    /// wait for a permit.
    permit: parking_lot::Mutex<Option<tokio::sync::OwnedSemaphorePermit>>,
    /// What the second check, under the lock, may answer with. For a fetch it
    /// is any usable material. For a top-level refresh it is only material
    /// fresher than what the refresh replaces.
    want: StoreHit,
    seed: Seed,
}

/// What one source command runs with ([`Engine::run_flight_command`]). The
/// command belongs to a command flight or to a sign-in.
///
/// A sign-in's command runs under the lock of the sign-in's state, with what
/// the sign-in resolved and acquired before it took that lock. It has no entry
/// in the flight map and no permit: a person runs a sign-in, and that lock
/// allows one at a time.
#[derive(Clone, Copy)]
struct CommandRun<'a> {
    fe: &'a FlightEngine,
    addr: &'a Addr,
    res: &'a Resolution,
    /// The source's own credentials, in `res.nested`'s order.
    nested: &'a [Acquired],
    /// The refreshes of them its command asks for through its helper socket.
    answers: &'a Arc<crate::engine::credential_flight::NestedAnswers>,
    /// The command is a sign-in's, so its helper socket refreshes nothing
    /// ([`CannotRefresh::DuringSignIn`]).
    sign_in: bool,
    /// Stops the command.
    token: &'a hcore::hasync::StdCancellationToken,
}

impl CommandRun<'_> {
    /// Whether `program` resolves for `source`'s command, on the host or under
    /// a runner that the walk prepared. This never prepares a runner itself,
    /// because that would be a build inside a command.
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

        // This is before the lock, so the flight waits for no presenter while
        // it holds the lock. `finish_acquired` returns any error among them.
        // The wait ends when the last waiter leaves, as the wait for the lock
        // does.
        let accepted = tokio::select! {
            biased;
            () = hcore::hasync::Cancellable::cancelled(&self.seed.token) => {
                return Err(FlightCancelled.into());
            }
            a = accepted_by_calls(&self.fe.presenters, &self.res.def, source) => a,
        };

        // The cross-process lock: two concurrent `heph` invocations must not
        // both run an interactive vendor CLI for the same credential.
        self.seed.phase.set(Phase::AwaitingOtherProcess);
        let _guard = match self.fe.lock.try_write(key)? {
            Some(g) => g,
            // Another process holds it, for as long as its sign-in takes. So
            // wait without a permit. Otherwise whoever waits for a permit would
            // wait for that process too.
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
        // Check again under the lock, because the process that held it may have
        // just written the entry. The material that a refresh replaces does not
        // answer the refresh's flight, although a refresh ahead of the expiry
        // finds it still usable.
        let now = self.fe.wall_clock.now();
        if let Some(a) = self.cell.answer_under(now, key, self.want) {
            return Ok(a);
        }
        // Memory-only material is never served from the store. `persist` is not
        // in the key, so the store can hold an entry from before the
        // declaration said `persist = False`. That entry must not be served.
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
        // A remembered failure is the answer, and the source does not run
        // again. The waiter that created this flight may have missed a flight
        // that just failed, or checked the cell before that failure was
        // recorded. A flight records its failure before it leaves the map, so
        // the failure is visible here. This holds for a first fetch too, which
        // also reads the remembered failure when it checks the cell.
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

        // The flight was killed before the source ran: its last waiter left
        // before the task was first polled, or while it took the lock. So it
        // runs no command and publishes nothing. The waiters of a killed flight
        // are gone, or start again from the cell.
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
        // The source failed, and a credential that its command asked for again
        // had no material for it. The typed error names that credential, not
        // only the command's exit.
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
        // This marks, as a type, the failures that `remembered_failure` may
        // keep. Only here does the flight still know who started it and why it
        // ended. Such a failure is the source's own, in a flight that a refresh
        // started. A stop of the flight's own token (a waiter's cancel) does
        // not count, unless the engine's bound on the source caused the stop.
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
            // The same typed error as for a stale session, so it tells the user
            // to run `heph auth login`.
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

    /// Publish to the cell, whether or not a waiter is left.
    fn publish(&self, acquired: &Acquired) {
        // In both cases, only a later expiry replaces the cell's material.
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

/// The engine's bound on one source run. For a source that runs a command, it
/// is the source's own timeout plus [`SOURCE_BOUND_GRACE`], which lets the
/// command report its timeout first. Otherwise it is [`SOURCE_DEFAULT_BOUND`].
fn source_bound(source: &SourceDecl) -> std::time::Duration {
    source.command_timeout().map_or(SOURCE_DEFAULT_BOUND, |t| {
        t.saturating_add(SOURCE_BOUND_GRACE)
    })
}

/// A source's context inside its command flight. The program lookup and
/// `run_command` use only a runner that the walk prepared, so nothing here
/// builds a target.
struct FlightSourceCtx<'a> {
    flight: &'a CommandFlight,
    source: &'a SourceDecl,
    /// The sign-in of a source that signs in itself: its state and the host
    /// variables it passes. With `None`, the source keeps no state.
    sign_in: Option<&'a SourceSignIn>,
    /// Set when a command of the source ran and failed
    /// ([`CommandFailedError`]). The flight reads this flag, because the error
    /// that a source returns from a plugin has no type.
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
        // The host variables that the sign-in passes. The command's own `env`
        // wins over them.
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

/// Wait on a flight, attached. When the request is cancelled, this waiter
/// cancels its wait. When `bound` passes, it detaches and answers
/// [`CredentialLockBusy`], and the flight continues and publishes.
///
/// The wait holds only the attachment. The phase it watches is a `watch`
/// channel that the flight writes without waiting, and the detach takes the
/// flight map's lock for one update. So a bound cannot cause a deadlock. It
/// only ends a wait sooner.
async fn await_flight(
    token: &hcore::hasync::StdCancellationToken,
    attached: Attached,
    mut done: FlightFuture,
    bound: WaitBound,
    addr: &Addr,
) -> anyhow::Result<Acquired> {
    let started = tokio::time::Instant::now();
    // `WaitBound::OtherProcess` counts only the time that the flight waits for
    // another process. The other bounds need no phase.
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
    /// It joined the flight on its key. A join adds no run and takes no
    /// permit.
    Joined(u64, crate::engine::credential_flight::FlightFuture),
    /// A permit, to move into the flight it creates.
    Permit(tokio::sync::OwnedSemaphorePermit),
}

/// How a top-level waiter gets to a command flight on `key`. It joins the
/// flight in the air, if there is one. Otherwise it waits for a permit and
/// holds nothing during that wait.
///
/// An exempt waiter, or one that got a permit first, can create a flight on
/// `key` during the wait. This waiter then joins it and stops waiting for a
/// permit. Otherwise it would wait for as long as the commands of other
/// credentials run.
///
/// This cannot deadlock. The waiter holds nothing while it waits, and the wait
/// for a permit ends ([`refresh_permit`]). The wake-up for a created flight only
/// ends the wait early.
///
/// A wake-up for another key's flight checks this key again and waits again, so
/// there is at most one loop per flight created in the cell. The wait for a
/// permit is one future across those loops, so a waiter keeps its place in the
/// semaphore's queue.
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
        // Registered before the check, so a flight created between the check
        // and the wait still wakes this waiter.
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
/// permit for a top-level waiter that is about to create a command flight
/// ([`PermitClass`]). The waiter holds no flight and no lock during the wait.
///
/// The wait ends, because every holder is a flight whose command is bounded, and
/// a flight gives its permit back before it waits for another process. The wait
/// also ends when `token` is cancelled, or at the deadline of
/// [`WaitBound::Deadline`], which covers the remote cache client's whole wait.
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

/// A source's own `timeout`, or [`SOURCE_DEFAULT_BOUND`] for a source that runs
/// no command. A [`WaitBound::OtherProcess`] is never longer than this.
fn source_timeout(source: &SourceDecl) -> std::time::Duration {
    source.command_timeout().unwrap_or(SOURCE_DEFAULT_BOUND)
}

impl Engine {
    /// Join or create the producer flight on `res`'s key.
    ///
    /// The flight runs on its owner's state, on its own task. When the owner
    /// leaves (it is cancelled, or its wait is dropped), the flight is
    /// cancelled. Its joiners then start again from the cell, and one of them
    /// becomes the new owner.
    ///
    /// It needs its own task, because the producer's run may hold its thread
    /// for as long as its process lives: on macOS, the `exec` driver waits for
    /// output in a `block_in_place`. If a waiter polled the run, that poll
    /// would return only when the process exits. The abort of an owner would
    /// then have no effect, so the owner would never leave and nothing would
    /// stop the process. A joiner would not see the flight's token either. A
    /// waiter only awaits the task's handle, so the owner can always leave.
    ///
    /// The flight's token also stops the producer's run
    /// ([`ExecuteFlags::stop`]). The task that waits on the producer's process
    /// sees the token directly, and kills the process even when the run never
    /// yields.
    ///
    /// The key of the material (`res.key`) holds:
    ///
    /// - the declaration that names the producer, and the producer's definition
    ///   hash ([`producer_config_key`]). After an edit of the definition, a new
    ///   process fetches again, as for the command of an `exec` source;
    /// - the key of each credential that the producer's dependency closure uses,
    ///   and which targets use it ([`Engine::producer_closure`]). Another
    ///   identity there gives another key, and so do the same identities held
    ///   by other targets;
    /// - what the producer's hashed inputs hold (`producer-inputs:`).
    ///
    /// The key does not hold the producer's `hashin`. The run needs `hashin`,
    /// and the caller computes it only on a store miss.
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
                    // On a panic, every waiter gets a `FlightPanicked` with
                    // its message, as for a command flight.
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
                            // The owner left while the producer's run
                            // ended: its wait was dropped, or its request
                            // was cancelled. The run can see that cancel
                            // before the owner's wait does. The run's error,
                            // usually a cancellation, is then the owner's
                            // and not a failure for the joiners, who take
                            // over. The tokens decide this: each is set
                            // before a run that it stopped can return.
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
        // No waiter with a bound joins a producer flight, so nobody detaches
        // from one.
        let wait = await_flight(crs.ctoken(), attached, done, WaitBound::None, addr);
        if role == Role::JoinedAnotherRequest {
            // The producer runs on the owner's request, and this request's graph
            // does not have the dependencies of that one. It does have those of
            // a flight of its own. To announce such a wait would release
            // lookups that the flight does not need.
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
        // This is before the lock, so nothing waits for a presenter under it.
        let accepted = accepted_by_calls(&self.presenters, &res.def, source).await;
        // Another process may hold the lock while it runs the producer. No
        // graph in this process has the dependencies of that run.
        let _guard = self
            .announce_if_blocked(crs, addr, self.credential_lock_guard(key))
            .await
            .with_context(|| format!("lock credential {addr}"))?;
        // Memory-only material is never served from the store, as in a command
        // flight. `persist` is not in the key, so the store can hold an entry
        // from before the declaration said `persist = False`. That entry must
        // not be served. `finish_acquired` neither promotes nor writes such
        // material. It marks it memory-only, so what is derived from it is
        // memory-only too.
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
        // Add what the run held to what the closure acquired for the key. When
        // something that the run's credentials were derived from is forgotten,
        // this material is forgotten too. If the run held another identity than
        // the key names, its material does not belong under that key.
        let mut diverged = false;
        let mut derived_from = res.derived_from.to_vec();
        for id in held {
            diverged |= closure.keyed.get(&id.addr) != Some(&id.key);
            derived_from.extend(id.derived_from.iter().cloned());
            derived_from.push(id.addr);
        }
        // `held` does not show what the runs of the deps held. They took it from
        // the same cells that the closure was keyed from
        // (`Chain::for_producer`, with no parents). If a cell now holds another
        // key or nothing, it was forgotten during those runs, or filled again
        // under another key when a chain fell back after a lapse. A dep may
        // then have run with that other identity.
        diverged |= closure.keyed.iter().any(|(cred, key)| {
            self.credential_cache
                .peek(cred, &[])
                .is_none_or(|now| now.key != *key)
        });
        // Material made from env-derived material is env-derived too. Its key
        // already changes with the key of that material, and it is not written.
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
        // Both what the entry recorded and what this walk found. So a parent
        // that was added after the entry was written is here too.
        derived_from: settled(
            kept.iter()
                .flat_map(|r| r.derived_from.iter().cloned())
                .chain(hit.derived_from)
                .collect(),
        ),
        kept,
    }
}

/// A source run's failure, with the credential and its source named. A loop
/// stays as it is, because its path already names each hop.
fn acquire_failed(e: anyhow::Error, addr: &Addr, source: &SourceDecl) -> anyhow::Error {
    source_failed(e, addr, source, SourceRunSeen::default())
}

/// What a command flight saw of its source's run, beside the error.
#[derive(Debug, Clone, Copy, Default)]
struct SourceRunSeen {
    /// The marker that [`remembered_failure`] reads: the failure is the
    /// source's own, in a flight that a refresh started.
    remember: bool,
    /// The source signs in itself, so `heph auth login` repairs it.
    signs_in_itself: bool,
    /// A command of the source ran and failed. An error from a plugin's source
    /// has no type, so the error chain alone would not show it.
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

/// Whether the cell remembers `e` as a failure of `credential`. It does so only
/// when the command flight marked `e` as a failure of `credential`'s own
/// source, in a flight that a refresh started.
///
/// The marker is found by type, through the memoizer's wrapper
/// ([`hcore::hmemoizer::find`]). The outermost marker is the credential's own,
/// so a nested credential's failure does not count as the outer one's. A
/// cancel, a `Busy`, a first fetch, `InputsLapsed`, `NestedNotMaterial` and
/// `RunnerNotResolved` have no marker.
pub(crate) fn remembered_failure(e: &anyhow::Error, credential: &Addr) -> bool {
    hcore::hmemoizer::find::<AcquireFailed>(e).is_some_and(|f| f.remember && f.addr == *credential)
        || hcore::hmemoizer::find::<AuthRequiredError>(e)
            .is_some_and(|f| f.remember && f.addr == *credential)
}

/// A flight task's handle, as the future every waiter of flight `id` on
/// `key` awaits.
///
/// The task builds its [`RemoveOnExit`] when it is first polled. A runtime that
/// is shutting down can drop the task before that. The first waiter that polls
/// this future then removes the map entry here. Every waiter gets
/// [`FlightCancelled`], and starts again from the cell with a new flight.
///
/// The `create` closure must not build the guard and move it into the task. That
/// closure runs under the flight map's lock, and a runtime that is shutting down
/// drops a spawned future immediately. The guard's `remove` would then take the
/// same lock again on the same thread.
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

/// Record in `cell` the failure that a command flight on `key` ended with, if
/// `out` is one that [`remembered_failure`] keeps for `addr`. It is recorded
/// with the stamp of `key`'s store entry.
///
/// Call this **before** the flight's map entry is removed. A later refresh then
/// finds the flight or the remembered failure, so the source does not run twice.
/// A flight whose waiters all detached records its failure too.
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

/// A refresh's result as a [`Rerun`]. A [`RefreshCannot`] is `Cannot`, and a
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

/// A test's replacement for a refresh's command flight. `fake` runs in a
/// command flight on `key` in `cell`'s flight map.
///
/// The caller is a top-level waiter, as in [`Engine::rerun_without_engine`]. It
/// joins the flight in the air with no permit ([`join_or_permit`]). Otherwise it
/// takes a permit of `permits` (the process's when `None`), creates the flight
/// and moves the permit into it. When the last waiter leaves by a cancel, the
/// flight's token drops `fake`.
///
/// Like [`CommandFlight::body`], this answers from the cell under `want` before
/// `fake` runs, and publishes the material before the flight leaves the map.
/// Without these two steps, a refresh that missed a finished flight would run
/// `fake` a second time.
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
                // Held until `fake` ends, as in a command flight.
                let _permit = permit;
                let fake = async {
                    // As in a refresh's command flight, check the cell again
                    // before the source runs. A flight that finished just
                    // before this one was created published its material there.
                    if let Some(a) = cell.answer_under(SystemTime::now(), &own_key, want) {
                        return Ok(a);
                    }
                    // A refresh's command flight also does this before its
                    // source runs.
                    if let Some(e) = cell
                        .remembered_source_failure_under(&addr, own_key.clone(), Arc::clone(&store))
                        .await
                    {
                        return Err(e);
                    }
                    match fake().await {
                        // Published before the flight leaves the map, as in a
                        // refresh's command flight.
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
/// It is relative to the package of the *declaring credential*, not of the
/// consumer. Many consumers read one chain, so the meaning of `:secrets` must
/// not depend on which one asks.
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
/// This is a fixed convention, with nothing to configure. An output group named
/// `credential` is read as JSON, and its top-level keys become fields. Every
/// other group becomes a named file.
///
/// An inline `exec` source needs a `fields` map instead, because the vendor
/// decides what its command prints. A target does not need one: its `run` can
/// change its own output, for example with `jq`.
fn read_producer_outputs(
    artifacts: &[crate::engine::driver::outputartifact::OutputArtifact],
    store: CredentialStore,
    key: &str,
) -> anyhow::Result<Material> {
    use crate::engine::driver::outputartifact::Type;
    use hcore::hartifactcontent::{Content as _, WalkEntryKind};

    // The files are staged, not durable. Whether they may outlive this process
    // depends on the material's expiry, which is known only after every group
    // has been read.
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
        // The group name becomes one path component under the credential store.
        // Without this check it could point outside the store, as a presented
        // file name could.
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
        // The expiry, under either of the two names that tools use. It says
        // something about the material and is not part of it, so it is no field.
        if k == "expires_at" || k == "expires_in" {
            continue;
        }
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            // A nested value is not a credential field. If it were flattened or
            // encoded as JSON, a tool would get something that looks like a
            // token and is not one.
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
/// credential's own. Which one applies is known only after acquisition. A check
/// of all of them reports a collision on every machine, not only on the one
/// where that source is chosen.
fn every_presentation(rc: &ResolvedCredential) -> impl Iterator<Item = &Presentation> {
    rc.def
        .sources
        .iter()
        .filter_map(|s| s.present.as_ref())
        .chain(rc.def.present.as_ref())
}

impl Engine {
    /// The variables that the credentials in `inputs` can present to
    /// `consumer`, by their declarations. This signs in nowhere.
    pub(crate) async fn credential_env_names(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        inputs: &[Input],
    ) -> anyhow::Result<BTreeSet<String>> {
        let mut names = BTreeSet::new();
        for rc in self.resolve_credentials(rs, consumer, inputs).await? {
            for present in every_presentation(&rc) {
                names.extend(present.env.keys().cloned());
                for call in present.calls()? {
                    let decl = self.presenters.get(call.component)?.declaration();
                    names.extend(decl.env.iter().map(|name| match name {
                        hplugin::credential::EnvName::Exact(name) => name.clone(),
                        hplugin::credential::EnvName::Indexed(prefix) => format!("{prefix}<n>"),
                    }));
                }
            }
        }
        Ok(names)
    }
}

/// What each presenter call of one source's presentation reads, in call order.
/// The list ends with the first call that fails, so a check that goes through
/// it gets that failure at the same place. The outer error means that the
/// presentation's calls could not be listed.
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

/// Reject two credentials on one target that present the same thing. That is one
/// environment variable, or what the claim rules refuse ([`check_consumer`]):
/// one claim of one presenter, or an identity in the environment beside a
/// presentation through the presenter that reads it.
///
/// This is an error, because if one of them won, the other identity would have
/// no effect and nothing would say so. The user must always be able to tell
/// which credential a target uses.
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

    // What two credentials cannot share in a presenter's document for one
    // consumer, as each presenter claims it.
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

    /// A publish replaces the cell's material only with a later expiry.
    /// Otherwise a slower fetch that ends with an older token would replace the
    /// material of a refresh.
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

    /// A probe that does not answer within the bound fails the walk with a
    /// typed error that names the source and the bound. It does not hang, and
    /// it is not a skip: the `env` source after it applies here, but is never
    /// chosen. Tokio's paused clock makes the bound pass without a real wait.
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

    /// A component whose probe applies without a call to `resolves`, and whose
    /// acquire runs a command under a runner that nothing named before.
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

    /// A source's command runs only under a runner that its walk resolved. A
    /// runner first named at acquire is refused with a typed error. Otherwise
    /// it would be built inside the command, outside the credential's graph and
    /// under the command's timeout.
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

    /// A runtime read's edge has the flags of a credential (`hashed: false,
    /// runtime: false`) but not its annotation. So `is_credential_input` is
    /// false for it, and nothing presents it as a credential.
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

        // A real credential reference to the same producer is one.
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
        // JSON on stdout, whether or not the token is in a field that the
        // mapping reads.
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

    /// A command can print a token that has lapsed. heph got that token from it earlier, so it is
    /// neither on the command's stdout nor among the values given to it. It is scrubbed before the
    /// tail is cut, because the cut could leave half of it.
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

    /// The process cache drops what was derived from a forgotten credential,
    /// directly or through another one, whatever its own parent keys. It keeps
    /// a cell derived from another credential, even one with a similar address,
    /// and a cell that is still fetching, which has derived nothing yet.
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
        // Output collection starts at the workspace directory and packs every
        // regular file it finds there, so a token inside it would be packed.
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

    /// A credential that presents only `var`, through its `env`.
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

    /// Only the auth plugin's presenters, for the collision tests.
    fn builtin_presenters() -> PresenterRegistry {
        PresenterRegistry::with_plugins([(
            "auth",
            hbuiltins::plugincredential::presenters::presenters(),
        )])
        .expect("register the auth presenters")
    }

    /// Finish with the auth plugin's presenters. These tests cover its netrc
    /// merge. Each vendor plugin tests the document of its own merge.
    fn finish(
        presented: Vec<Presented>,
        dir: impl FnOnce() -> anyhow::Result<PathBuf>,
    ) -> anyhow::Result<Vec<CredentialMount>> {
        hcore::blocking::block_on(finish_presented(&builtin_presenters(), presented, dir))
    }

    /// The consumer's one merged document is written as a private file. Only the
    /// mounts that contributed a section carry the environment that the merge
    /// returned. Without a section, there is no document and `dir` is not
    /// called.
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

        // Without a credential, there is no file and `dir` is not called.
        let mounts = finish(vec![], || anyhow::bail!("must not be asked")).expect("none");
        assert!(mounts.is_empty());
    }

    /// Credentials with no section are returned unchanged, and `dir` is not
    /// called.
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

    /// Every netrc credential of a target is in one netrc, in machine order.
    /// Each mount's `NETRC` points at that file, and each mount keeps its own
    /// file. One machine in two credentials is refused, and the error names
    /// both.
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

    /// The check of the declarations refuses one netrc machine in two
    /// credentials, and a `NETRC` set by hand beside a merged netrc. It accepts
    /// two netrc credentials for two machines.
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

    /// A merge can set a variable that is already on the mount. The same value
    /// is accepted. A different one is refused, not overwritten.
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

    /// The key holds an `exec` source's rendered `env`, so two checkouts that
    /// share one heph home never share material through `${workspace}`. A source
    /// without `env` has the bare declaration as its key.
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

    /// The tools that a source declares are part of the declaration, so to add
    /// or change one gives another key. The key of a source without tools is
    /// the same, byte for byte, as in versions of heph without `tools`, so the
    /// material they stored stays valid. The test of the same name in
    /// `crates/e2e` proves that the *content* of the tools never reaches the
    /// key.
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
        // CI systems export an empty variable for a secret that is not
        // configured. If that counted as set, a probe would pick a source that
        // cannot work.
        // SAFETY: single-threaded test, and the variable is unique to it.
        unsafe { std::env::set_var("HEPH_TEST_EMPTY_CRED", "") };
        assert!(host_env("HEPH_TEST_EMPTY_CRED").is_none());
        // SAFETY: as above.
        unsafe { std::env::remove_var("HEPH_TEST_EMPTY_CRED") };
    }

    /// A rendering gives the helper to the target when it writes a shim, or has
    /// the socket token anywhere the target reads it. A rendering that registers
    /// a helper and names it nowhere (a web-identity token file) does not, and
    /// neither does one with a string that is only similar to the token.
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
