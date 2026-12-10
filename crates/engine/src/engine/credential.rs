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
//! `aws` in different packages cannot collide. And it is deleted at run end
//! regardless of outcome — a failed target's sandbox can be kept for
//! inspection (`--keep-failed-sandboxes`), and its log is what makes it
//! useful, not the token.

use crate::engine::Engine;
use crate::engine::credential_store::unix_secs;
use crate::engine::driver::targetdef::Input;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use hbuiltins::plugincredential::{
    CredentialDef, DRIVER_NAME, Dialect, Presentation, SourceDecl, SourceKind, When,
    parse_declaration,
    present::{
        AWS_DEFAULT_PROFILE, AWS_WEB_IDENTITY_TOKEN_FILE, NETRC_ENV, NETRC_FILE, NETRC_KIND,
        NetrcTokenProblem, validate_aws_profile_name,
    },
    source::{detected_ci_provider, render_exec_env},
};
use hcore::template::Ref;
use hdriver_support::credential::is_credential;
use hmodel::htaddr::Addr;
use hplugin::driver::{CREDENTIAL_ENV_MAX_BYTES, CredentialMount, Deferred};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

pub use crate::engine::credential_store::{CredentialStore, Material};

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
    held: Vec<(ResolvedCredential, Acquired)>,
}

impl HeldCredentials {
    /// A run with no credentials, for a test that calls `run_in_sandbox`.
    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self { held: Vec::new() }
    }

    /// The first credential whose material is no longer usable at `now` —
    /// expired, or inside its skew margin — when any is. Material can lapse
    /// while its consumer waits for its pools.
    pub(crate) fn lapsed(&self, now: SystemTime) -> Option<&Addr> {
        self.held
            .iter()
            .find(|(_, a)| !a.material.usable_at(now, a.acquired_at))
            .map(|(rc, _)| &rc.addr)
    }

    /// Back to the resolved references, to acquire again.
    pub(crate) fn into_resolved(self) -> Vec<ResolvedCredential> {
        self.held.into_iter().map(|(rc, _)| rc).collect()
    }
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

    fn with_key(&self, key: String) -> Self {
        let mut keys = self.keys.clone();
        keys.push(key);
        Self {
            visited: self.visited.clone(),
            keys,
            consumer: self.consumer.clone(),
        }
    }

    fn keys(&self) -> &[String] {
        &self.keys
    }
}

/// Scrub `acquired`'s material out of the failure of the chain's consumer,
/// if it has one, from the moment it is held: a failure presenting it, or
/// acquiring anything after it, a later source's command quoting it
/// included, is recorded scrubbed. Every field, as `present_material`'s
/// `redact`, whose floor `add_scrub` applies.
fn scrub_for_consumer(rs: &RequestState, chain: &Chain, acquired: &Acquired) {
    if let Some(consumer) = &chain.consumer {
        rs.add_scrub(consumer, acquired.material.secrets().map(str::to_owned));
    }
}

/// Material plus everything a human needs to know about how it got here.
#[derive(Debug, Clone)]
pub struct Acquired {
    pub material: Material,
    /// The winning source's label, e.g. `exec(aws)`.
    pub source: String,
    /// Index of the winning source in the chain.
    pub source_index: usize,
    pub acquired_at: SystemTime,
    /// The store key this was cached under. A child credential folds its
    /// parents' keys into its own.
    pub key: String,
    /// Whether it came from the disk tier rather than being freshly acquired.
    pub from_disk: bool,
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
    pub login: Vec<Vec<String>>,
}

impl std::fmt::Display for AuthRequiredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "credential {} needs a sign-in ({})",
            self.addr, self.source
        )
    }
}

impl std::error::Error for AuthRequiredError {}

/// How a credential command ended, when it did not succeed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandExit {
    /// It exited with this non-zero code.
    Code(i32),
    /// A signal ended it.
    Signal(i32),
    /// It was still running at the source's `timeout`, and was stopped.
    TimedOut(std::time::Duration),
}

impl CommandExit {
    /// How `status` ended; `None` for a success.
    fn of(status: std::process::ExitStatus) -> Option<Self> {
        use std::os::unix::process::ExitStatusExt as _;
        if status.success() {
            return None;
        }
        Some(match (status.code(), status.signal()) {
            (Some(code), _) => Self::Code(code),
            (None, Some(sig)) => Self::Signal(sig),
            // Neither a code nor a signal: a stopped child, which `wait`
            // does not report for a process it did not trace.
            (None, None) => Self::Code(-1),
        })
    }
}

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
}

impl std::fmt::Display for AcquireFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "credential {} via {}", self.addr, self.source)
    }
}

impl std::error::Error for AcquireFailed {}

impl AcquireFailed {
    /// What to run about it, when a sign-in may repair it.
    pub fn hint(&self) -> Option<hcore::diagnostic::Hint> {
        self.sign_in.then(|| sign_in_hint(&self.addr))
    }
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

/// A `present` template naming what its credential does not have: a
/// material field the chosen source does not yield, a file the presentation
/// does not write, a `${helper:…}` it has no dialect or no such argument
/// for, a template kind that does not exist. Raised by [`render`]; what
/// makes a presentation failure the credential's own defect
/// ([`PresentDefect`]) rather than its consumer's.
#[derive(Debug)]
struct UnknownPresentRef(String);

impl std::fmt::Display for UnknownPresentRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UnknownPresentRef {}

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
    match &src.kind {
        SourceKind::Exec { login, .. } | SourceKind::Passthrough { login, .. } => login,
        _ => &[],
    }
}

/// True when this input is a credential reference rather than an ordinary dep.
///
/// Both flags false *and* the annotation. The flags alone are the scratch shape
/// too, so the annotation is what tells them apart.
pub(crate) fn is_credential_input(i: &Input) -> bool {
    !i.hashed && !i.runtime && is_credential(&i.annotations)
}

/// The per-process acquisition cache.
///
/// Not the engine's [`Memoizer`](hcore::hmemoizer::Memoizer): a memoized cell is
/// computed once and kept forever, and material expires. A three-hour build with
/// a one-hour token would otherwise hand a target starting at hour two material
/// that lapsed an hour earlier. So each key gets an async mutex holding an
/// `Option`, which gives single-flighting *and* re-acquisition on expiry from the
/// same structure.
#[derive(Default)]
pub struct CredentialCache {
    cells: parking_lot::Mutex<
        std::collections::HashMap<String, Arc<tokio::sync::Mutex<Option<Acquired>>>>,
    >,
}

impl CredentialCache {
    /// The cell for one credential *under one root identity*.
    ///
    /// Keyed on the address **and** the parents' resolution keys, not the address
    /// alone. That is the same invariant the disk store's key enforces, and
    /// dropping it here would reintroduce one tier up exactly what the disk key
    /// exists to prevent: a derived credential is reachable both directly from a
    /// consumer and as a source-credential under some parent, and whichever
    /// material landed in the cell first would then serve both for the rest of
    /// the process.
    fn cell(&self, addr: &str, parents: &[String]) -> Arc<tokio::sync::Mutex<Option<Acquired>>> {
        let mut key = String::with_capacity(addr.len() + parents.len() * 17);
        key.push_str(addr);
        for p in parents {
            key.push('\u{1f}');
            key.push_str(p);
        }
        Arc::clone(
            self.cells
                .lock()
                .entry(key)
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None))),
        )
    }

    fn clear(&self) {
        self.cells.lock().clear();
    }

    /// Drop the cells for `addr` under every parent identity.
    fn forget(&self, addr: &str) {
        self.cells.lock().retain(|key, _| {
            key.strip_prefix(addr)
                .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('\u{1f}'))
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

            let def = parse_declaration(&spec)
                .with_context(|| format!("{consumer} references credential {addr}"))?;
            let deferred = self.deferred_refs(&spec, &spec.driver)?;
            crate::engine::deferred::refuse_in_credential(&deferred, &addr)?;
            resolved.push(ResolvedCredential {
                addr,
                def,
                deferred,
            });
        }

        check_presentation_collisions(consumer, &resolved)?;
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
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        if spec.driver != DRIVER_NAME {
            anyhow::bail!("{addr} is a `{}` target, not a credential", spec.driver);
        }
        let def = parse_declaration(&spec).with_context(|| format!("credential {addr}"))?;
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
        let mut held = cell.lock().await;
        let now = SystemTime::now();

        if let Some(a) = held.as_ref()
            && a.material.usable_at(now, a.acquired_at)
        {
            scrub_for_consumer(rs, chain, a);
            return Ok(a.clone());
        }

        // No context naming `addr` here: every error `walk_and_acquire`
        // returns names it already, and a consumer's failure names the
        // credential once.
        let acquired = self.walk_and_acquire(rs, addr, def, chain).await?;
        scrub_for_consumer(rs, chain, &acquired);
        *held = Some(acquired.clone());
        Ok(acquired)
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
    async fn walk_and_acquire(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
        chain: &Chain,
    ) -> anyhow::Result<Acquired> {
        let walk = self.walk_chain(rs, addr, def).await;
        let Some(step) = walk.iter().find(|s| s.skipped.is_none()) else {
            // A chain that applies nowhere but *could* be repaired by signing in
            // is a different failure from one that could not, and the difference
            // is the whole value of the message: one is a command to run, the
            // other is a configuration bug. The login argvs travel as structured
            // data so `--json` consumers and the terminal render the same
            // instruction. Only a skip a sign-in repairs counts: a source whose
            // program is not installed declares a `login` too, and running it
            // would fail the same way.
            let repairable: Vec<&WalkStep> = walk.iter().filter(|s| s.sign_in_repairs).collect();
            let login: Vec<Vec<String>> = repairable
                .iter()
                .filter_map(|s| def.sources.get(s.index))
                .flat_map(source_login)
                .cloned()
                .collect();
            if let Some(first) = repairable.first()
                && !login.is_empty()
            {
                return Err(AuthRequiredError {
                    addr: addr.clone(),
                    source: first.label.clone(),
                    login,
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
        let index = step.index;
        let source = def.sources.get(index).ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: chain walk named a source that is not in the chain")
        })?;

        // The parents this source itself needs, acquired first — their keys are
        // what makes this credential's key identity-specific. `descend` is what
        // arms the recursion guard for everything below.
        let mut inner = chain.descend(addr);
        for cred in &source.credentials {
            let cred_addr = self.parse_credential_addr(cred, addr)?;
            let got = self
                .acquire_credential(rs, &cred_addr, &inner)
                .await
                .map_err(|e| {
                    // A loop is the closing credential's failure, and its
                    // path names each hop of it: no hop restates one, and
                    // none that led into it (a consumer's route is the
                    // record's path, as a dependency cycle's is).
                    if e.is::<CredentialLoop>() {
                        e
                    } else {
                        e.context(format!("{addr} source {} needs {cred_addr}", step.label))
                    }
                })?;
            inner = inner.with_key(got.key);
        }

        let key = crate::engine::credential_store::resolution_key(
            &addr.format(),
            &source_config_key(source, &self.cfg.root)
                .with_context(|| format!("credential {addr} via {}", step.label))?,
            inner.keys(),
        );

        let store = self.credential_store();
        let now = SystemTime::now();
        // The entry's own acquisition time rides back with it. Substituting `now`
        // would shrink the skew margin — which is `min(60s, lifetime/2)` — for
        // exactly the entries that have been sitting longest, so a one-hour token
        // read with seventy seconds left would be handed out with a 35-second
        // margin instead of the sixty it was written to have.
        if let Some(hit) = store.get(&key, now) {
            return Ok(Acquired {
                material: hit.material,
                source: hit.source,
                source_index: index,
                acquired_at: hit.acquired_at,
                key,
                from_disk: true,
            });
        }

        // Cross-process lock, so two concurrent `heph` invocations do not both
        // drive an interactive vendor CLI for the same credential.
        let _guard = self
            .credential_lock_guard(&key)
            .await
            .with_context(|| format!("lock credential {addr}"))?;
        // Re-check under the lock: the process we waited for may have just
        // written the entry.
        if let Some(hit) = store.get(&key, SystemTime::now()) {
            return Ok(Acquired {
                material: hit.material,
                source: hit.source,
                source_index: index,
                acquired_at: hit.acquired_at,
                key,
                from_disk: true,
            });
        }

        let acquired_at = SystemTime::now();
        let mut material = self
            .acquire_from(rs, addr, source, &key, &inner)
            .await
            .map_err(|e| {
                // A delegation that closes a loop: the loop's failure, as
                // above.
                if e.is::<CredentialLoop>() {
                    return e;
                }
                let sign_in = !source_login(source).is_empty()
                    && hcore::hmemoizer::downcast_chain_ref::<CommandFailedError>(&e).is_some();
                e.context(AcquireFailed {
                    addr: addr.clone(),
                    source: step.label.clone(),
                    sign_in,
                })
            })?;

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
        if material.expires_at.is_some() && staged {
            let durable = store
                .promote_staged(&key)
                .with_context(|| format!("keep credential {addr}'s files"))?;
            for path in material.files.values_mut() {
                if let Some(name) = path.file_name() {
                    *path = durable.join(name);
                }
            }
        }
        store
            .put(&key, &addr.format(), &step.label, &material, acquired_at)
            .with_context(|| format!("cache credential {addr}"))?;

        Ok(Acquired {
            material,
            source: step.label.clone(),
            source_index: index,
            acquired_at,
            key,
            from_disk: false,
        })
    }

    /// Re-acquire from **one named source**, for a helper callback whose pinned
    /// material has lapsed.
    ///
    /// Deliberately not a chain walk. The host already chose; a callback running
    /// in a sandbox must not be able to choose differently, so this either
    /// acquires from that source or fails saying why it cannot — never silently
    /// from another. It is also why the failure message names the environment: a
    /// refresh inside a sandbox has no `HOME`, no vendor session and no OIDC
    /// endpoint, so an `exec`-sourced credential genuinely cannot refresh there,
    /// and saying so beats a vendor SDK's own error.
    pub async fn refresh_credential_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source_index: usize,
    ) -> anyhow::Result<Material> {
        let spec = Arc::clone(self).get_spec(rs.clone(), addr).await?;
        let def = parse_declaration(&spec).with_context(|| format!("credential {addr}"))?;
        let source = def.sources.get(source_index).ok_or_else(|| {
            anyhow::anyhow!(
                "credential {addr} no longer has a source at position {source_index} — the \
                 declaration changed while a target was running"
            )
        })?;
        if let Some(Skip { reason, .. }) = self
            .probe_source(rs, addr, source)
            .await
            .unwrap_or_else(|e| Some(Skip::because(format!("{e:#}"))))
        {
            anyhow::bail!(
                "credential {addr} expired and its source {} cannot be re-run here: {reason}. A \
                 credential helper is called back from inside the target's sandbox, which has no \
                 HOME, no vendor session and no CI OIDC endpoint — so a source that needs any of \
                 those can refresh only between builds, not during one. Shorten the target, or \
                 declare a source that can",
                source.label()
            );
        }
        let key = crate::engine::credential_store::resolution_key(
            &addr.format(),
            &source_config_key(source, &self.cfg.root)?,
            &[],
        );
        self.acquire_from(rs, addr, source, &key, &Chain::root())
            .await
            .with_context(|| format!("refresh credential {addr} via {}", source.label()))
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
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty login command"))?;
        let runner_addr = match &source.kind {
            SourceKind::Exec { runner, .. } => runner
                .as_deref()
                .map(|r| self.parse_credential_addr(r, addr))
                .transpose()?,
            _ => None,
        };
        let program_path = match runner_addr {
            None => which::which(program).unwrap_or_else(|_e| PathBuf::from(program)),
            Some(_) => PathBuf::from(program),
        };
        // A login is interactive and belongs to the user, not to a build, so it
        // gets the user's own environment rather than the acquire allowlist: a
        // browser flow reads `BROWSER`, `DISPLAY`, proxy settings and whatever
        // else the vendor CLI needs to open a page. The source's own `env` goes
        // on top: a login that read a different `AWS_CONFIG_FILE` from the one
        // its command reads would sign in to a session the command never sees.
        let own_env = source_env(source, &self.cfg.root)?;
        let env = std::env::vars_os()
            .filter(|(k, _)| !own_env.iter().any(|(n, _)| k.as_os_str() == n.as_str()))
            .chain(
                own_env
                    .iter()
                    .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v))),
            )
            .collect();
        let spec = hproc::proc_exec::Spec {
            program: program_path,
            args: args.iter().map(std::ffi::OsString::from).collect(),
            env,
            cwd: self.cfg.root.clone(),
            stdin: hproc::proc_exec::StdioSpec::Inherit,
            stdout: hproc::proc_exec::StdioSpec::Inherit,
            stderr: hproc::proc_exec::StdioSpec::Inherit,
            setsid: false,
            ctty: false,
        };
        let runner_ref = match &runner_addr {
            Some(a) => hexecrunner::RunnerRef::target(rs.request_id(), a),
            None => hexecrunner::RunnerRef::local(),
        };
        let handle = hexecrunner::spawn(runner_ref, spec, rs.ctoken())
            .await
            .with_context(|| format!("run {program}"))?;
        // `spawn_wait` rather than a bare await: waiting parks its worker for the
        // child's whole lifetime, which for a browser sign-in is however long the
        // human takes.
        handle
            .spawn_wait(Arc::new(hcore::hasync::StdCancellationToken::new()))
            .await
            .context("the sign-in task panicked")?
            .with_context(|| format!("wait for {program}"))
    }

    /// Probe every source in order, recording why each was skipped.
    ///
    /// The whole walk is computed rather than stopping at the winner, because
    /// `heph auth explain` and the "no source applies" error print the same
    /// structure — so the diagnostic and the failure can never drift apart.
    pub async fn walk_chain(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
    ) -> Vec<WalkStep> {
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
            let skip = match self.probe_source(rs, addr, source).await {
                Ok(skip) => skip,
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
        out
    }

    /// `Ok(None)` = applicable. `Ok(Some(skip))` = skipped, with the reason.
    async fn probe_source(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
    ) -> anyhow::Result<Option<Skip>> {
        if let Some(when) = &source.when
            && let Some(reason) = when_unmet(when)
        {
            return Ok(Some(Skip::because(reason)));
        }
        Ok(match &source.kind {
            SourceKind::Env { names } => names
                .iter()
                .find(|n| host_env(n).is_none())
                .map(|n| Skip::because(format!("{n} unset"))),
            SourceKind::File { path, .. } => {
                let p = expand_home(path);
                (!p.exists()).then(|| Skip::because(format!("{} does not exist", p.display())))
            }
            SourceKind::Exec { run, runner, .. } => {
                let program = run.first().map(String::as_str).unwrap_or_default();
                self.probe_program(rs, addr, program, runner.as_deref())
                    .await?
                    .map(Skip::because)
            }
            // What a passthrough exposes is what its tool's sign-in writes,
            // so a missing path is the one skip its `login` repairs.
            SourceKind::Passthrough { paths, login } => paths
                .values()
                .map(|p| expand_home(p))
                .find(|p| !p.exists())
                .map(|p| Skip {
                    reason: format!("{} does not exist", p.display()),
                    sign_in_repairs: !login.is_empty(),
                }),
            SourceKind::Oidc { provider, .. } => oidc_unavailable(provider).map(Skip::because),
            // A target has no cheap probe — you cannot ask "is this applicable
            // here?" of a target without running it — so it is selected by `when`
            // alone, which is exactly right for the case it serves: "am I in CI"
            // is a `when`, "is the AWS CLI installed" is a probe.
            SourceKind::Target { .. } => None,
        })
    }

    /// Whether `program` resolves where this source would run it.
    ///
    /// Under a runner the question is about the *runner's* environment, not this
    /// host's: probing the host for a program that lives in a devenv shell answers
    /// the wrong question, and answering it wrongly is how a chain silently picks
    /// the next source down.
    async fn probe_program(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        let Some(runner) = runner else {
            // A name with a `/` is a path, as `execvp` reads it: never looked
            // up on PATH, so say what is wrong with the path itself. A
            // relative one is from the workspace root, where it is spawned.
            if program.contains('/') {
                return Ok(program_path_unusable(&self.cfg.root.join(program)));
            }
            return Ok(which::which(program)
                .is_err()
                .then(|| format!("`{program}` not found on PATH")));
        };
        let runner_addr = self.parse_credential_addr(runner, addr)?;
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
            cwd: self.cfg.root.clone(),
            stdin: hproc::proc_exec::StdioSpec::Null,
            stdout: hproc::proc_exec::StdioSpec::Piped,
            stderr: hproc::proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let out = hexecrunner::output(
            hexecrunner::RunnerRef::target(rs.request_id(), &runner_addr),
            spec,
            rs.ctoken(),
        )
        .await
        .with_context(|| format!("probe `{program}` under runner {runner_addr}"))?;
        Ok((!out.status.success()).then(|| format!("`{program}` not found in {runner_addr}")))
    }

    async fn acquire_from(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        key: &str,
        chain: &Chain,
    ) -> anyhow::Result<Material> {
        match &source.kind {
            SourceKind::Env { names } => {
                let mut fields = BTreeMap::new();
                for n in names {
                    let v = host_env(n).ok_or_else(|| {
                        anyhow::anyhow!("{n} is unset — the probe said it was set")
                    })?;
                    fields.insert(env_field_name(n), v);
                }
                Ok(Material {
                    fields,
                    ..Material::default()
                })
            }
            SourceKind::File {
                path,
                fields,
                expires,
            } => {
                let p = expand_home(path);
                let body =
                    std::fs::read_to_string(&p).with_context(|| format!("read {}", p.display()))?;
                material_from_text(&body, fields, expires.as_deref())
            }
            SourceKind::Exec {
                run,
                fields,
                expires,
                runner,
                timeout,
                ..
            } => {
                let stdout = self
                    .run_acquire_command(rs, addr, source, run, runner.as_deref(), *timeout, chain)
                    .await?;
                // A command that succeeded and printed nothing has no credential
                // to give: refused here, rather than presented as an empty value
                // a consumer finds out about from a server's refusal.
                if stdout.trim().is_empty() {
                    let program = run.first().map(String::as_str).unwrap_or_default();
                    anyhow::bail!("`{program}` printed nothing");
                }
                material_from_text(&stdout, fields, expires.as_deref())
            }
            SourceKind::Passthrough { paths, .. } => {
                let mut files = BTreeMap::new();
                for (name, path) in paths {
                    let p = expand_home(path);
                    if !p.exists() {
                        anyhow::bail!("{} does not exist", p.display());
                    }
                    files.insert(name.clone(), p);
                }
                Ok(Material {
                    files,
                    ..Material::default()
                })
            }
            SourceKind::Oidc { provider, audience } => {
                let token = self.mint_oidc_token(provider, audience).await?;
                Ok(Material {
                    fields: BTreeMap::from([("id_token".to_string(), token)]),
                    ..Material::default()
                })
            }
            SourceKind::Target { addr: target } => {
                let target_addr = self.parse_credential_addr(target, addr)?;
                self.material_from_target(rs, &target_addr, key, chain)
                    .await
            }
        }
    }

    /// Resolve an address written in a credential declaration.
    ///
    /// Relative to the *declaring credential's* package, not the consumer's:
    /// a chain is written once and read from everywhere, so what `:vault` means
    /// must not depend on who asked.
    fn parse_credential_addr(&self, raw: &str, from: &Addr) -> anyhow::Result<Addr> {
        hmodel::htaddr::parse_addr_with_base(raw, &from.package)
            .with_context(|| format!("credential {from} names {raw:?}"))
    }

    /// A source that is a target: either another credential (a delegation) or a
    /// producer whose outputs are the material.
    ///
    /// The driver of the referenced target decides which, so this needs no syntax
    /// of its own.
    async fn material_from_target(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        key: &str,
        chain: &Chain,
    ) -> anyhow::Result<Material> {
        let spec = Arc::clone(self).get_spec(rs.clone(), target).await?;
        if spec.driver == DRIVER_NAME {
            // Delegation: take that credential's material, apply this
            // credential's presentation. `chain` already includes the delegating
            // credential, so `a → a` and `a → b → a` are caught rather than
            // parking on a held cell.
            return Ok(self.acquire_credential(rs, target, chain).await?.material);
        }
        self.material_from_producer(rs, target, key).await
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
    async fn material_from_producer(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        target: &Addr,
        key: &str,
    ) -> anyhow::Result<Material> {
        let spec = Arc::clone(self).get_spec(rs.clone(), target).await?;
        let def = Arc::clone(self).get_def(rs.clone(), target).await?;
        if def.target_def.cache.enabled {
            anyhow::bail!(
                "{target} is used as a credential source, so it must set `cache = False` — its \
                 outputs are material, and a cacheable target's outputs are written to the local \
                 cache and pushed to the shared remote automatically"
            );
        }
        let linked = Arc::clone(self)
            .link(rs.clone(), Arc::clone(&def.target_def))
            .await
            .with_context(|| format!("link credential source {target}"))?;
        let meta = Arc::clone(self).meta(rs.clone(), target).await?;
        self.gate_approval(rs, &spec, &linked)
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
                self.result_lock().lock_target(target, rs.ctoken()),
            )
            .await?;

        let run = Arc::clone(self)
            .execute(
                rs.clone(),
                target,
                &spec,
                &linked,
                &meta.hashin,
                None,
                crate::engine::execute::ExecuteFlags {
                    // The outputs are material: a failure removes the sandbox
                    // even under `--keep-failed-sandboxes`.
                    outputs_are_material: true,
                    ..Default::default()
                },
            )
            .await;

        // A credential source has no live log (its output is material), and
        // is never cached, so its host paths have no entry to ride.
        let crate::engine::execute::Executed {
            artifacts,
            teardown,
            sandbox_guards: guards,
            execute_guard: _execute_guard,
            ..
        } = match run {
            Ok(v) => v,
            Err(e) => {
                return Err(e).with_context(|| format!("run credential source {target}"));
            }
        };

        let material = read_producer_outputs(&artifacts, self.credential_store(), key)
            .with_context(|| format!("read credential material from {target}"));

        drop(guards);
        teardown.complete(target.format());
        material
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
    #[expect(
        clippy::too_many_arguments,
        reason = "each is one fact of the source being acquired; a struct of them would be built only to be taken apart here"
    )]
    async fn run_acquire_command(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        source: &SourceDecl,
        run: &[String],
        runner: Option<&str>,
        timeout: std::time::Duration,
        chain: &Chain,
    ) -> anyhow::Result<String> {
        let (program, args) = run
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty credential command"))?;

        // The source's own credentials, presented to its subprocess. The machinery
        // is the consumer's, unchanged: an acquire subprocess is just another
        // consumer of a presentation.
        //
        // The presented files ride an RAII guard rather than a deferred cleanup
        // list: this function can leave by `?` (a second credential's
        // presentation fails) or by being dropped (cancellation), and both used to
        // leave a 0600 token on disk with nothing to collect it.
        let mut env: Vec<(std::ffi::OsString, std::ffi::OsString)> = acquire_base_env();
        // The source's own `env`, over the allowlist: what the author wrote is
        // what the command gets, `HOME` included if they chose to set it.
        let own_env = source_env(source, &self.cfg.root)?;
        env.retain(|(k, _)| !own_env.iter().any(|(n, _)| k.as_os_str() == n.as_str()));
        env.extend(
            own_env
                .iter()
                .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v))),
        );
        let mut presented = CredentialTeardown::none();
        let mut source_mounts = Vec::with_capacity(source.credentials.len());
        for cred in &source.credentials {
            let cred_addr = self.parse_credential_addr(cred, addr)?;
            let cred_spec = Arc::clone(self).get_spec(rs.clone(), &cred_addr).await?;
            let cred_def = parse_declaration(&cred_spec)?;
            let acquired = self.acquire_credential(rs, &cred_addr, chain).await?;
            let source_decl = cred_def.sources.get(acquired.source_index);
            let present = match source_decl {
                Some(sd) => cred_def.presentation_for(sd)?,
                None => anyhow::bail!("credential {cred_addr} chose a source that vanished"),
            };
            // Unique per acquisition, not per resolution key: two credentials
            // naming one source-credential resolve to the same key, and a shared
            // directory means one acquisition's teardown deletes the other's
            // files while its subprocess is still reading them.
            let dir = presented.add_under(self.credential_store().root())?;
            // A source credential's own declaration may name deferred values too.
            let cred_refs = self.deferred_refs(&cred_spec, &cred_spec.driver)?;
            crate::engine::deferred::refuse_in_credential(&cred_refs, &cred_addr)?;
            let values = self.deferred_values(rs, &cred_refs, &cred_addr).await?;
            source_mounts.push(
                self.present_material(&cred_addr, present, &acquired, &dir, &values)
                    .with_context(|| format!("present {cred_addr} to a credential command"))?,
            );
        }
        let store_root = self.credential_store().root().to_path_buf();
        let mounts = finish_presented(source_mounts, || presented.add_under(&store_root))
            .context("present AWS and netrc credentials to a credential command")?;
        for mount in mounts {
            for (k, v) in mount.env {
                // The source's `env` and a credential it names both setting
                // one variable is a conflict, refused as it is on a target.
                // The same value is already in `env`.
                if let Some((_, mine)) = own_env.iter().find(|(n, _)| *n == k) {
                    if *mine == v {
                        continue;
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

        let runner_addr = runner
            .map(|r| self.parse_credential_addr(r, addr))
            .transpose()?;
        // The probe answered with `which::which` against *this* PATH, so the
        // spawn has to ask the same question or the two disagree: a bare program
        // name spawned into a cleared environment resolves against `confstr(_CS_PATH)`,
        // which is `/usr/bin:/bin` — where neither `aws` nor `gcloud` nor `vault`
        // is installed on any supported target. Under a runner the runner supplies
        // the PATH and resolves the name itself, so leave it alone there.
        let program_path = match runner_addr {
            None => which::which(program).unwrap_or_else(|_e| PathBuf::from(program)),
            Some(_) => PathBuf::from(program),
        };
        let spec = hproc::proc_exec::Spec {
            program: program_path,
            args: args.iter().map(std::ffi::OsString::from).collect(),
            env,
            cwd: self.cfg.root.clone(),
            stdin: hproc::proc_exec::StdioSpec::Null,
            stdout: hproc::proc_exec::StdioSpec::Piped,
            stderr: hproc::proc_exec::StdioSpec::Piped,
            setsid: false,
            ctty: false,
        };
        let runner_ref = match &runner_addr {
            Some(a) => hexecrunner::RunnerRef::target(rs.request_id(), a),
            None => hexecrunner::RunnerRef::local(),
        };
        // The command's own token: the request's cancel forwarded to it, and
        // cancelled as timed out at `timeout`. Watched from a task of its own
        // rather than raced against the wait, because the wait may hold its
        // thread (the output park on macOS) and a race would not be polled
        // until it let go; cancelling the token is what stops the process.
        // The clock covers the runner's preparation too, which the probe has
        // already done for this request.
        let deadline = hcore::hasync::StdCancellationToken::new();
        let _watchdog = crate::engine::run_timeout::AbortOnDrop(tokio::spawn(enclose::enclose!(
            (rs.ctoken() => parent, deadline => token) async move {
                tokio::select! {
                    biased;
                    () = hcore::hasync::Cancellable::cancelled(&parent) => token.cancel(),
                    () = tokio::time::sleep(timeout) => token.cancel_timed_out(),
                }
            }
        )));
        let out = hexecrunner::output(runner_ref, spec, &deadline).await;
        drop(presented);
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
        let out = out.with_context(|| format!("run {program}"))?;
        if let Some(exit) = CommandExit::of(out.status) {
            // stderr, never stdout: stdout is the credential.
            return Err(CommandFailedError {
                program: program.clone(),
                exit,
                stderr: StderrTail::of(&out.stderr),
            }
            .into());
        }
        String::from_utf8(out.stdout)
            .with_context(|| format!("{program} printed something that is not UTF-8"))
    }

    /// Mint a workload-identity token from the CI provider's own endpoint.
    async fn mint_oidc_token(
        self: &Arc<Self>,
        provider: &str,
        audience: &str,
    ) -> anyhow::Result<String> {
        match provider {
            "github_actions" => {
                let url = host_env(GHA_OIDC_URL).ok_or_else(|| {
                    anyhow::anyhow!(
                        "{GHA_OIDC_URL} is unset — add `permissions: {{ id-token: write }}` to the \
                         job"
                    )
                })?;
                let token = host_env(GHA_OIDC_TOKEN).ok_or_else(|| {
                    anyhow::anyhow!("{GHA_OIDC_TOKEN} is unset — the OIDC endpoint needs it")
                })?;
                let url = if audience.is_empty() {
                    url
                } else {
                    format!(
                        "{url}{}audience={}",
                        if url.contains('?') { "&" } else { "?" },
                        urlencode(audience)
                    )
                };
                let body: String = hcore::blocking::run(move || {
                    let resp = reqwest::blocking::Client::new()
                        .get(&url)
                        .bearer_auth(&token)
                        .send()
                        .context("call the OIDC endpoint")?;
                    let status = resp.status();
                    let text = resp.text().context("read the OIDC response")?;
                    if !status.is_success() {
                        anyhow::bail!("the OIDC endpoint answered {status}");
                    }
                    anyhow::Ok(text)
                })
                .await?;
                let doc: serde_json::Value = serde_json::from_str(&body)
                    .context("the OIDC endpoint did not answer with JSON")?;
                doc.get("value")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .ok_or_else(|| anyhow::anyhow!("the OIDC response carried no `value`"))
            }
            // A token some other CI provider already put where heph can find it.
            // Deliberately generic: the alternative is a provider list with no end.
            "generic" => {
                if let Some(t) = host_env(GENERIC_OIDC_TOKEN) {
                    return Ok(t);
                }
                let path = host_env(GENERIC_OIDC_TOKEN_FILE).ok_or_else(|| {
                    anyhow::anyhow!(
                        "neither {GENERIC_OIDC_TOKEN} nor {GENERIC_OIDC_TOKEN_FILE} is set"
                    )
                })?;
                std::fs::read_to_string(&path)
                    .map(|s| s.trim().to_string())
                    .with_context(|| format!("read {path}"))
            }
            other => anyhow::bail!("unknown oidc provider {other:?}"),
        }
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
                .map_err(|e| {
                    // A stop while a source ran reaches here as that source's
                    // own error (a spawn's "cancelled", a command killed): the
                    // request's token decides, and the error says so by type,
                    // as an execute's does, so nothing records it as this
                    // consumer's failure.
                    if !hplugin::error::is_cancelled(&e)
                        && hcore::hasync::Cancellable::is_cancelled(rs.ctoken())
                    {
                        e.context(hplugin::error::CancelledError)
                    } else {
                        e
                    }
                })?;
            held.push((rc, acquired));
        }
        Ok(HeldCredentials { held })
    }

    /// Present material [`acquire_credentials`](Self::acquire_credentials)
    /// returned into `sandbox_dir`.
    ///
    /// Returns the mounts the driver applies, plus a teardown that deletes the
    /// presented files. Acquires nothing: whatever builds happened before the
    /// run took its pools.
    pub(crate) async fn present_credentials(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        consumer: &Addr,
        sandbox_dir: &Path,
        credentials: &HeldCredentials,
    ) -> anyhow::Result<(Vec<CredentialMount>, CredentialTeardown)> {
        if credentials.held.is_empty() {
            return Ok((Vec::new(), CredentialTeardown::none()));
        }
        let root = credential_dir(sandbox_dir);
        // Armed before the first file is written: a presentation failing
        // half-way (the second credential's template) returns by `?`, and the
        // first credential's files must not outlive it in a failed sandbox
        // kept by `--keep-failed-sandboxes`.
        let teardown = CredentialTeardown::at(root.clone());
        let mut presented = Vec::with_capacity(credentials.held.len());
        for (rc, acquired) in &credentials.held {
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
            match self.present_material(&rc.addr, present, acquired, &dir, &values) {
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
        let mounts = finish_presented(presented, || Ok(root.clone()))
            .with_context(|| format!("present AWS and netrc credentials to {consumer}"))?;
        Ok((mounts, teardown))
    }

    /// Turn material plus a presentation into a mount, writing any files.
    ///
    /// An AWS helper writes no file here: it returns its section, and
    /// [`finish_aws_config`] writes every AWS credential of one consumer into
    /// the one config that consumer sees.
    pub(crate) fn present_material(
        self: &Arc<Self>,
        addr: &Addr,
        present: &Presentation,
        acquired: &Acquired,
        dir: &Path,
        deferred: &BTreeMap<String, String>,
    ) -> anyhow::Result<Presented> {
        let material = &acquired.material;
        let helper_command = helper_command()?;

        // Written before anything that might name it, because every helper
        // document's argv points at it. For every helper, an AWS web identity
        // included: it calls nothing back itself, but its presentation's
        // templates may still name `${helper:command}`/`${helper:args}`, whose
        // argv points here. Nothing without a helper needs the material on
        // disk.
        let pin_path = dir.join(HELPER_PIN_FILE);
        if let Some(helper) = &present.helper {
            let pin = HelperPin {
                addr: addr.format(),
                root: self.cfg.root.clone(),
                source_index: acquired.source_index,
                acquired_at: unix_secs(acquired.acquired_at),
                material: material.clone(),
                dialect: Some(helper.dialect()?.as_str().to_string()),
                config: Some(
                    serde_json::to_value(helper).context("serialize the credential helper")?,
                ),
            };
            crate::engine::credential_store::write_private_file(
                &pin_path,
                &serde_json::to_vec(&pin).context("serialize the credential helper pin")?,
            )
            .with_context(|| format!("write the credential helper pin for {addr}"))?;
        }
        let helper_args = |dialect: Dialect| {
            vec![
                crate::engine::credential::AUTH_HELPER_SUBCOMMAND.to_string(),
                dialect.as_str().to_string(),
                "--pin".to_string(),
                pin_path.to_string_lossy().into_owned(),
            ]
        };

        // Files first: an `env` template may point at one, and a helper document
        // may be one.
        let mut files: BTreeMap<String, PathBuf> = material.files.clone();
        let mut path_prefix: Vec<PathBuf> = Vec::new();
        let mut env: BTreeMap<String, String> = BTreeMap::new();

        // A file's *content* may name another presented file — `heph.auth.gcp`'s
        // `external_account` document points at `${file:token}` — so one pass in
        // map order is not enough. Retry until a round makes no progress, then
        // report the error from the file that is still stuck.
        //
        // Progress-bounded rather than depth-bounded: it terminates because every
        // round either resolves at least one file or stops, and it does not
        // silently cap how deep a legitimate chain may be. Refusing to iterate
        // further than that is what keeps this from becoming a template language.
        let ctx = RenderCtx {
            material,
            dialect: present.helper.as_ref().map(|h| h.dialect()).transpose()?,
            helper_command: &helper_command,
            helper_args: &helper_args,
            deferred,
            pkg: &addr.package,
        };
        let mut pending: Vec<(&String, &Deferred<String>)> = present.files.iter().collect();
        let mut stuck: Option<(String, anyhow::Error)> = None;
        while !pending.is_empty() {
            let before = pending.len();
            let mut retry = Vec::with_capacity(before);
            stuck = None;
            for (name, tmpl) in pending {
                match render(tmpl.raw(), &ctx, &files) {
                    Ok(body) => {
                        let path = dir.join(name);
                        crate::engine::credential_store::write_private_file(&path, body.as_bytes())
                            .with_context(|| format!("write presented file `{name}`"))?;
                        files.insert(name.clone(), path);
                    }
                    Err(e) => {
                        // Keep the first round's real error — "no material field
                        // `tokn`" is the message the author needs, not a generic
                        // "does not resolve".
                        if stuck.is_none() {
                            stuck = Some((name.clone(), e));
                        }
                        retry.push((name, tmpl));
                    }
                }
            }
            // No file resolved this round, so none ever will.
            if retry.len() == before {
                break;
            }
            pending = retry;
        }
        if let Some((name, err)) = stuck {
            return Err(err.context(format!("credential {addr}: presented file `{name}`")));
        }

        // netrc entries: this credential's own file, for a driver that needs
        // to know which credential covers a host, and its part of the merged
        // netrc `finish_presented` writes and points `NETRC` at.
        let mut netrc = None;
        let mut own_netrc = None;
        if let Some(n) = &present.netrc {
            let token = |what: &str, tmpl: &Deferred<String>| -> anyhow::Result<String> {
                let value = render(tmpl.raw(), &ctx, &files)
                    .with_context(|| format!("credential {addr}: the netrc `{what}`"))?;
                // `${netrc:<field>}` checked each field; the whole token is
                // checked too, for the literal text around them.
                if let Some(problem) = NetrcTokenProblem::of(&value) {
                    anyhow::bail!(
                        "credential {addr}: the netrc `{what}` {problem}, so it cannot be one \
                         netrc token"
                    );
                }
                Ok(value)
            };
            let login = token("login", &n.login)?;
            let password = token("password", &n.password)?;
            let entries: Vec<(String, String)> = n
                .machines
                .iter()
                .zip(n.machine_keys())
                .map(|(m, key)| {
                    (
                        key,
                        format!("machine {m} login {login} password {password}\n"),
                    )
                })
                .collect();
            let path = dir.join(NETRC_FILE);
            let own: String = entries.iter().map(|(_, line)| line.as_str()).collect();
            crate::engine::credential_store::write_private_file(&path, own.as_bytes())
                .with_context(|| format!("write the netrc of credential {addr}"))?;
            own_netrc = Some(path);
            netrc = Some(NetrcSection {
                addr: addr.clone(),
                entries,
            });
        }

        // Helper documents, which are files heph writes rather than the author.
        let mut aws = None;
        if let Some(helper) = &present.helper {
            let dialect = helper.dialect()?;
            match dialect {
                // A section, not a file: the consumer's other AWS credentials
                // go in the same document, which `finish_aws_config` writes.
                Dialect::Aws => {
                    let body = match &helper.role {
                        None => ini_line(
                            "credential_process",
                            &shell_join(&helper_command, &helper_args(dialect)),
                        )?,
                        // A web identity: the SDK assumes the role with the
                        // token file itself, and re-reads it on refresh.
                        Some(role) => {
                            let role = render(role.raw(), &ctx, &files)
                                .with_context(|| format!("credential {addr}: the aws `role`"))?;
                            let token = files.get(AWS_WEB_IDENTITY_TOKEN_FILE).ok_or_else(|| {
                                anyhow::anyhow!(
                                    "credential {addr}: an aws web identity needs the presented \
                                     file `{AWS_WEB_IDENTITY_TOKEN_FILE}`"
                                )
                            })?;
                            let token = token.to_str().ok_or_else(|| {
                                anyhow::anyhow!(
                                    "credential {addr}: the token file path {} is not UTF-8",
                                    token.display()
                                )
                            })?;
                            let session = helper.session_name.as_deref().unwrap_or("heph");
                            [
                                ini_line("role_arn", &role)?,
                                ini_line("web_identity_token_file", token)?,
                                ini_line("role_session_name", session)?,
                            ]
                            .concat()
                        }
                    };
                    aws = Some(AwsSection {
                        addr: addr.clone(),
                        names: helper.aws_profiles().map(str::to_string).collect(),
                        body,
                    });
                }
                Dialect::Gcp => {
                    let audience = helper.audience.clone().unwrap_or_default();
                    let mut doc = serde_json::json!({
                        "type": "external_account",
                        "audience": audience,
                        "subject_token_type": "urn:ietf:params:oauth:token-type:jwt",
                        "token_url": "https://sts.googleapis.com/v1/token",
                        "credential_source": {
                            "executable": {
                                "command": shell_join(&helper_command, &helper_args(dialect)),
                                "timeout_millis": 30_000,
                            }
                        },
                    });
                    if let Some(sa) = &helper.impersonate
                        && let Some(obj) = doc.as_object_mut()
                    {
                        obj.insert(
                            "service_account_impersonation_url".to_string(),
                            serde_json::Value::String(format!(
                                "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{sa}:generateAccessToken"
                            )),
                        );
                    }
                    let path = dir.join("gcp-adc.json");
                    crate::engine::credential_store::write_private_file(
                        &path,
                        doc.to_string().as_bytes(),
                    )?;
                    let p = path.to_string_lossy().into_owned();
                    env.insert("GOOGLE_APPLICATION_CREDENTIALS".to_string(), p.clone());
                    env.insert("CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE".to_string(), p);
                    // No Google SDK will run an executable credential source
                    // unless this is set, and forgetting it by hand produces an
                    // error from inside the SDK rather than from heph.
                    env.insert(
                        "GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES".to_string(),
                        "1".to_string(),
                    );
                }
                Dialect::Docker => {
                    let cred_helpers: serde_json::Map<String, serde_json::Value> = helper
                        .registries
                        .iter()
                        .map(|r| (r.clone(), serde_json::Value::String("heph".to_string())))
                        .collect();
                    let doc = serde_json::json!({ "credHelpers": cred_helpers });
                    let cfg_dir = dir.join("docker");
                    crate::engine::credential_store::write_private_file(
                        &cfg_dir.join("config.json"),
                        doc.to_string().as_bytes(),
                    )?;
                    // Docker resolves a helper by executable name, so the shim
                    // has to exist under that exact name somewhere on PATH.
                    let bin = dir.join("bin");
                    let shim = bin.join("docker-credential-heph");
                    let script = format!(
                        "#!/bin/sh\nexec {} \"$@\"\n",
                        shell_join(&helper_command, &helper_args(dialect))
                    );
                    crate::engine::credential_store::write_private_file(&shim, script.as_bytes())?;
                    make_executable(&shim)?;
                    env.insert(
                        "DOCKER_CONFIG".to_string(),
                        cfg_dir.to_string_lossy().into_owned(),
                    );
                    path_prefix.push(bin);
                }
                Dialect::Git => {
                    // Through the environment rather than a gitconfig: it avoids
                    // generating a file, avoids any chance of touching the
                    // developer's real one, and the settings vanish with the
                    // process.
                    let helper_value =
                        format!("!{}", shell_join(&helper_command, &helper_args(dialect)));
                    env.insert(
                        "GIT_CONFIG_COUNT".to_string(),
                        helper.hosts.len().to_string(),
                    );
                    for (i, host) in helper.hosts.iter().enumerate() {
                        env.insert(
                            format!("GIT_CONFIG_KEY_{i}"),
                            format!("credential.https://{host}.helper"),
                        );
                        env.insert(format!("GIT_CONFIG_VALUE_{i}"), helper_value.clone());
                    }
                }
                // The one dialect where heph writes no document: a kubeconfig is
                // not purely a credential format, so the author templates it and
                // places the callback with `${helper:command}` / `${helper:args}`.
                Dialect::Kubernetes => {}
            }
        }

        for (name, tmpl) in &present.env {
            let value = render(tmpl.raw(), &ctx, &files)
                .with_context(|| format!("credential {addr}: environment variable `{name}`"))?;
            if value.len() > CREDENTIAL_ENV_MAX_BYTES {
                anyhow::bail!(
                    "credential {addr}: `{name}` is {} bytes, over the {CREDENTIAL_ENV_MAX_BYTES}-byte \
                     limit for a presented environment value. Something that large is a document, \
                     not a token — present it as a `files` entry and point a variable at the path",
                    value.len()
                );
            }
            // A helper document already claimed some names; an author's own
            // template must not silently lose to one, or win over one.
            if let Some(existing) = env.get(name)
                && existing != &value
            {
                anyhow::bail!(
                    "credential {addr}: `{name}` is set both by the `{}` helper and by this \
                     presentation's `env`. One would shadow the other — drop it from `env`, or \
                     use a different variable",
                    ctx.dialect.map(Dialect::as_str).unwrap_or("?")
                );
            }
            env.insert(name.clone(), value);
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
            // a target which `cat`s its own kubeconfig puts that token in
            // `log.txt` — see `docs/CREDENTIALS.md`, "Redaction".
            //
            // The floor is applied here so a driver receives only what it can
            // safely scrub.
            redact: material
                .secrets()
                .filter(|s| s.len() >= hplugin::driver::REDACT_MIN_LEN)
                .map(str::to_string)
                .collect(),
            netrc: own_netrc,
        };
        Ok(Presented { mount, aws, netrc })
    }

    /// Drop every credential this process has acquired. `heph auth logout`.
    pub fn forget_credentials(&self) {
        self.credential_cache.clear();
    }

    /// Drop everything held for one credential, in this process and on disk.
    /// `heph auth login --force`.
    pub fn forget_credential(&self, addr: &Addr) -> anyhow::Result<()> {
        let addr = addr.format();
        self.credential_cache.forget(&addr);
        self.credential_store()
            .forget(&addr)
            .with_context(|| format!("forget credential {addr}"))
    }

    fn credential_store(&self) -> CredentialStore {
        CredentialStore::new(&self.home)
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
}

/// What the host hands a helper callback, so the callback does not have to
/// rediscover it.
///
/// **This is the fix for the sharpest hole a callback presentation has.** A
/// helper runs inside the *target's* sandbox, where the environment is cleared,
/// `PATH` is the sandbox's, and there is no `HOME` — so a helper that re-walked
/// the chain would probe a different environment and could pick a *different
/// source*, silently acquiring a different identity than the one the host chose.
/// On a GitHub Actions runner that is concretely: the host wins on
/// `oidc(github_actions)`, the callback finds no OIDC endpoint in the sandbox,
/// falls to `exec(aws)`, and the build runs against whatever ambient identity the
/// runner happened to have — the exact accident the chain exists to prevent.
///
/// So the resolution is pinned. The document carries the material itself (the
/// common case answers from it with no engine, no probe and no environment
/// dependency at all) and, for the refresh case, the *index of the winning
/// source*, so a re-acquisition can only ever use the source the host chose.
///
/// It lives at `0600` beside the presented files, inside the sandbox, and is
/// deleted with them at run end.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct HelperPin {
    /// The credential, for diagnostics and for a refresh.
    pub addr: String,
    /// The workspace, because a sandbox has its own cwd.
    pub root: PathBuf,
    /// Which source the host chose. A refresh may use this one and no other.
    pub source_index: usize,
    /// Unix seconds, so `Material::usable_at` means the same thing here.
    pub acquired_at: u64,
    pub material: Material,
    /// The helper dialect this pin was written for. Absent from a pin an older
    /// heph wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect: Option<String>,
    /// That dialect's presenter config (the serialized `helper`), which a
    /// presenter matches requests against. Absent from a pin an older heph
    /// wrote, and then nothing is matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<serde_json::Value>,
}

/// The file a [`HelperPin`] is written to, beside the presented files.
pub const HELPER_PIN_FILE: &str = "pin.json";

/// `heph __auth-helper` — the hidden subcommand a tool calls back into.
///
/// Parsed before the argument parser, since its argv and stdin belong to the
/// calling tool rather than to heph.
pub const AUTH_HELPER_SUBCOMMAND: &str = "__auth-helper";

const GHA_OIDC_URL: &str = "ACTIONS_ID_TOKEN_REQUEST_URL";
const GHA_OIDC_TOKEN: &str = "ACTIONS_ID_TOKEN_REQUEST_TOKEN";
const GENERIC_OIDC_TOKEN: &str = "HEPH_OIDC_TOKEN";
const GENERIC_OIDC_TOKEN_FILE: &str = "HEPH_OIDC_TOKEN_FILE";

/// Deletes a run's presented credential files.
///
/// Fires whatever the outcome. A failed target's sandbox can be kept for
/// inspection (`--keep-failed-sandboxes`), and also lives on while its failure
/// slot is filled; its log is what makes it useful, not the token.
pub struct CredentialTeardown {
    dirs: Vec<PathBuf>,
}

impl CredentialTeardown {
    fn none() -> Self {
        Self { dirs: Vec::new() }
    }

    fn at(dir: PathBuf) -> Self {
        Self { dirs: vec![dir] }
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

impl Drop for CredentialTeardown {
    fn drop(&mut self) {
        for dir in self.dirs.drain(..) {
            drop(std::fs::remove_dir_all(dir));
        }
    }
}

/// An `exec` source's `env`, rendered for this workspace; empty for any other
/// kind. Its command, its login and its in-sandbox refresh all take it from
/// here, so the three cannot disagree about which config the CLI reads.
pub(crate) fn source_env(
    source: &SourceDecl,
    root: &Path,
) -> anyhow::Result<Vec<(String, String)>> {
    match &source.kind {
        SourceKind::Exec { env, .. } if !env.is_empty() => render_exec_env(env, root),
        _ => Ok(Vec::new()),
    }
}

/// One credential presented: its mount, its part of the consumer's AWS
/// config when it speaks the aws helper, and its netrc entries when it
/// presents as netrc.
pub(crate) struct Presented {
    pub(crate) mount: CredentialMount,
    aws: Option<AwsSection>,
    netrc: Option<NetrcSection>,
}

/// One credential's entries in a consumer's merged netrc.
struct NetrcSection {
    /// The credential, for a collision message.
    addr: Addr,
    /// `(machine, line)`: the machine lowercased, which two credentials are
    /// compared by, and its whole `machine … login … password …` line.
    entries: Vec<(String, String)>,
}

/// Why two credentials may not both present one netrc machine.
fn netrc_machine_clash(machine: &str) -> String {
    format!(
        "both present the netrc machine `{machine}` — a request carries one identity, so drop \
         `{machine}` from one of them"
    )
}

/// The file name of a consumer's merged netrc, directly under its credential
/// directory; by [`AWS_CONFIG_NAME`]'s rule it cannot collide with a
/// credential's own directory.
const NETRC_MERGED_NAME: &str = "netrc";

/// Finish one consumer's presentations: the merged netrc, then the AWS
/// config. `dir` is asked for once, and only when either has something to
/// write.
fn finish_presented(
    presented: Vec<Presented>,
    dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<CredentialMount>> {
    if presented
        .iter()
        .all(|p| p.aws.is_none() && p.netrc.is_none())
    {
        return Ok(presented.into_iter().map(|p| p.mount).collect());
    }
    let dir = dir()?;
    let presented = finish_netrc(presented, &dir)?;
    finish_aws_config(presented, || Ok(dir))
}

/// Write the netrc entries of one consumer's credentials into the one netrc
/// it sees, and point each netrc credential's `NETRC` at it.
///
/// One file, because `NETRC` names one file: two credentials each pointing
/// it at their own both claimed the variable, so a target could hold one
/// netrc credential at most. Every netrc mount carries the same `NETRC`,
/// which the drivers' collision check accepts, and keeps its own file in
/// [`CredentialMount::netrc`] for a driver that attributes a host.
///
/// A machine two credentials present is refused, naming both: curl takes the
/// first entry, so one identity would silently lose.
fn finish_netrc(mut presented: Vec<Presented>, dir: &Path) -> anyhow::Result<Vec<Presented>> {
    let mut by_machine: BTreeMap<&str, (&Addr, &str)> = BTreeMap::new();
    for s in presented.iter().filter_map(|p| p.netrc.as_ref()) {
        for (machine, line) in &s.entries {
            if let Some((other, _)) = by_machine.insert(machine, (&s.addr, line))
                && *other != s.addr
            {
                anyhow::bail!("{other} and {} {}", s.addr, netrc_machine_clash(machine));
            }
        }
    }
    if by_machine.is_empty() {
        return Ok(presented);
    }
    // In machine order: the file is a function of the declarations, whatever
    // order the credentials came in.
    let doc: String = by_machine.values().map(|(_, line)| *line).collect();
    let path = dir.join(NETRC_MERGED_NAME);
    crate::engine::credential_store::write_private_file(&path, doc.as_bytes())
        .context("write the merged netrc")?;
    let path = path.to_string_lossy().into_owned();
    for p in presented.iter_mut().filter(|p| p.netrc.is_some()) {
        if let Some(existing) = p.mount.env.get(NETRC_ENV)
            && *existing != path
        {
            anyhow::bail!(
                "credential {}: `{NETRC_ENV}` is set both by its `netrc` and by this \
                 presentation's `env`. Drop it from `env`",
                p.mount.addr
            );
        }
        p.mount.env.insert(NETRC_ENV.to_string(), path.clone());
    }
    Ok(presented)
}

/// One credential's section of a consumer's generated AWS config.
struct AwsSection {
    /// The credential: the comment above its section, and a collision message.
    addr: Addr,
    /// The section names it claims, from [`Helper::aws_profiles`] when it was
    /// built: `default` is `[default]`, any other `[profile <name>]`.
    ///
    /// [`Helper::aws_profiles`]: hbuiltins::plugincredential::Helper::aws_profiles
    names: Vec<String>,
    /// The section's `key = value` lines, without the header.
    body: String,
}

/// `AWS_PROFILE` on a target none of whose credentials is `[default]`.
///
/// A name no section can have (`validate_aws_profile_name` refuses `:`), so a
/// tool that names no profile fails with "profile (heph:no-default) could not
/// be found" instead of falling through the SDK's chain to an identity
/// nothing declared.
pub const AWS_NO_DEFAULT_PROFILE: &str = "heph:no-default";

/// Write the AWS sections of one consumer's credentials into the one config
/// it sees, and point each AWS credential's mount at it.
///
/// One file, because `AWS_CONFIG_FILE` names one file and AWS config has no
/// include: two credentials each writing their own both claimed the variable,
/// so a target could use one AWS account at most. Every AWS mount carries the
/// same three values, which the drivers' collision check accepts:
///
/// - `AWS_CONFIG_FILE`, the generated config, each section under a comment
///   naming its credential;
/// - `AWS_SHARED_CREDENTIALS_FILE`, an empty file beside it, so the user's
///   `~/.aws/credentials` (found through the passwd entry even without
///   `HOME`) cannot shadow a section;
/// - `AWS_PROFILE`: `default` when some credential is `[default]`, and
///   [`AWS_NO_DEFAULT_PROFILE`] otherwise, so a tool that selects no profile
///   fails rather than reach an ambient identity.
///
/// `dir` is asked for only when there is an AWS section to write.
fn finish_aws_config(
    presented: Vec<Presented>,
    dir: impl FnOnce() -> anyhow::Result<PathBuf>,
) -> anyhow::Result<Vec<CredentialMount>> {
    if presented.iter().all(|p| p.aws.is_none()) {
        return Ok(presented.into_iter().map(|p| p.mount).collect());
    }
    let (mut mounts, sections): (Vec<CredentialMount>, Vec<Option<AwsSection>>) =
        presented.into_iter().map(|p| (p.mount, p.aws)).unzip();
    let mut by_name: BTreeMap<&str, &AwsSection> = BTreeMap::new();
    for s in sections.iter().flatten() {
        for name in &s.names {
            if let Some(other) = by_name.insert(name, s) {
                anyhow::bail!("{} and {} {}", other.addr, s.addr, aws_profile_clash(name));
            }
        }
    }
    // `[default]` first, then the named profiles in name order: the file is a
    // function of the declarations, whatever order the credentials came in.
    let has_default = by_name.contains_key(AWS_DEFAULT_PROFILE);
    let mut doc = String::new();
    for (name, s) in by_name
        .get_key_value(AWS_DEFAULT_PROFILE)
        .into_iter()
        .chain(by_name.iter().filter(|(n, _)| **n != AWS_DEFAULT_PROFILE))
    {
        let addr = s.addr.format();
        if addr.contains(['\n', '\r']) {
            anyhow::bail!("credential address {addr:?} cannot be one AWS config comment line");
        }
        doc.push_str("# ");
        doc.push_str(&addr);
        doc.push('\n');
        if *name == AWS_DEFAULT_PROFILE {
            doc.push_str("[default]\n");
        } else {
            // Checked on the declaration already; checked again where it
            // becomes a header, since nothing else stops it closing one.
            validate_aws_profile_name(name)?;
            doc.push_str("[profile ");
            doc.push_str(name);
            doc.push_str("]\n");
        }
        doc.push_str(&s.body);
    }
    let dir = dir()?;
    let config = dir.join(AWS_CONFIG_NAME);
    crate::engine::credential_store::write_private_file(&config, doc.as_bytes())
        .context("write the generated AWS config")?;
    let credentials = dir.join(AWS_CREDENTIALS_NAME);
    crate::engine::credential_store::write_private_file(&credentials, b"")
        .context("write the empty AWS shared-credentials file")?;
    let path = config.to_string_lossy().into_owned();
    let credentials = credentials.to_string_lossy().into_owned();
    let profile = if has_default {
        AWS_DEFAULT_PROFILE
    } else {
        AWS_NO_DEFAULT_PROFILE
    };
    for (mount, s) in mounts.iter_mut().zip(&sections) {
        if s.is_none() {
            continue;
        }
        let mut set = |k: &str, v: &str| {
            if let Some(existing) = mount.env.get(k)
                && existing != v
            {
                anyhow::bail!(
                    "credential {}: `{k}` is set both by the `aws` helper and by this \
                     presentation's `env`. One would shadow the other — drop it from `env`, or \
                     use a different variable",
                    mount.addr
                );
            }
            mount.env.insert(k.to_string(), v.to_string());
            Ok(())
        };
        set("AWS_CONFIG_FILE", &path)?;
        set("AWS_SHARED_CREDENTIALS_FILE", &credentials)?;
        set("AWS_PROFILE", profile)?;
    }
    Ok(mounts)
}

/// The file name of a consumer's generated AWS config, directly under its
/// credential directory. A credential's own directory is its sanitized address,
/// which always starts with `__` (`//` sanitized), so the two cannot collide.
const AWS_CONFIG_NAME: &str = "aws-config";

/// The empty shared-credentials file beside [`AWS_CONFIG_NAME`], by the same
/// rule.
const AWS_CREDENTIALS_NAME: &str = "aws-credentials";

/// One `key = value` line of an AWS config section.
///
/// A value that could end the line is refused: everything here is either
/// heph's own (a path, the helper argv) or a role ARN, and an ARN with a line
/// break in it is a mistake, or an attempt to add a key nobody declared.
fn ini_line(key: &str, value: &str) -> anyhow::Result<String> {
    if value.contains(['\n', '\r']) {
        anyhow::bail!("the AWS config value for `{key}` contains a line break");
    }
    Ok(format!("{key} = {value}\n"))
}

/// The host variables an acquire subprocess is handed, and nothing else.
///
/// An explicit allowlist rather than an empty environment or the whole host's.
/// Empty is what the first version did, and it does not work: `execve` with a
/// cleared environ resolves a bare program name against `confstr(_CS_PATH)`, and
/// every vendor CLI worth acquiring from (`aws`, `gcloud`, `az`, `vault`) reads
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
/// whose commands read two different `AWS_CONFIG_FILE`s must not share
/// material. A source with no `env` keeps the bare declaration as its key, so
/// its cached material outlives the field's introduction. What the command
/// reads from those files is not keyed, as `~/.aws/config` never was.
fn source_config_key(source: &SourceDecl, root: &Path) -> anyhow::Result<String> {
    let mut key = serde_json::to_string(source).context("serialize the source declaration")?;
    let env = source_env(source, root)?;
    if !env.is_empty() {
        key.push('\n');
        key.push_str(&serde_json::to_string(&env).context("serialize the source's `env`")?);
    }
    Ok(key)
}

/// Where a run's presented credential files go: beside the workspace directory,
/// never inside it. See the module docs — output collection walks the workspace
/// directory and packs every regular file it finds.
pub fn credential_dir(sandbox_dir: &Path) -> PathBuf {
    sandbox_dir.join(".heph").join("auth")
}

/// One path component per credential, from its *full* address.
///
/// The address rather than the name, so two credentials called `aws` in different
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

/// The material field name an `env` source yields for a variable: the name,
/// lowercased. `GITHUB_TOKEN` → `${github_token}`.
fn env_field_name(name: &str) -> String {
    name.to_ascii_lowercase()
}

/// Read a host environment variable, treating empty as unset.
///
/// Empty-as-unset because CI systems routinely export a variable with no value
/// for a secret that was not configured, and treating that as "present" makes a
/// probe pick a source that cannot possibly work.
fn host_env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.is_empty())
}

/// `~` expansion, because every vendor CLI writes under it and a declaration that
/// had to spell out `/Users/x` would not be portable between a laptop and CI.
fn expand_home(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// `Some(reason)` when this `when` does not hold here.
fn when_unmet(when: &When) -> Option<String> {
    match when {
        When::Ci => (detected_ci_provider(&|n| host_env(n)).is_none())
            .then(|| "not running in a CI provider heph recognizes".to_string()),
        When::CiProvider(p) => {
            let got = detected_ci_provider(&|n| host_env(n));
            (got != Some(p.as_str())).then(|| match got {
                Some(other) => format!("running in {other}, not {p}"),
                None => format!("not running in {p}"),
            })
        }
        When::Interactive => (!std::io::IsTerminal::is_terminal(&std::io::stderr()))
            .then(|| "no terminal is attached".to_string()),
        When::Env(n) => host_env(n).is_none().then(|| format!("{n} unset")),
        When::Os(o) => {
            let here = if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            };
            (here != o).then(|| format!("running on {here}, not {o}"))
        }
    }
}

/// `Some(reason)` when this OIDC provider is not present here.
fn oidc_unavailable(provider: &str) -> Option<String> {
    match provider {
        "github_actions" => host_env(GHA_OIDC_URL)
            .is_none()
            .then(|| format!("{GHA_OIDC_URL} unset")),
        "generic" => (host_env(GENERIC_OIDC_TOKEN).is_none()
            && host_env(GENERIC_OIDC_TOKEN_FILE).is_none())
        .then(|| format!("neither {GENERIC_OIDC_TOKEN} nor {GENERIC_OIDC_TOKEN_FILE} is set")),
        other => Some(format!("unknown oidc provider {other:?}")),
    }
}

/// Build material from a source's stdout or a file's contents.
///
/// With no field map the whole text is `${value}` — which is what a command
/// printing a bare token needs, and it is deliberately the *only* thing heph
/// guesses about a vendor's output.
pub(crate) fn material_from_text(
    text: &str,
    fields: &BTreeMap<String, String>,
    expires: Option<&str>,
) -> anyhow::Result<Material> {
    if fields.is_empty() && expires.is_none() {
        return Ok(Material {
            fields: BTreeMap::from([("value".to_string(), text.trim().to_string())]),
            ..Material::default()
        });
    }
    let doc: serde_json::Value = serde_json::from_str(text.trim()).context(
        "the source printed something that is not JSON, but `fields`/`expires` name JSON keys",
    )?;
    let mut out = BTreeMap::new();
    for (field, key) in fields {
        let v = json_path(&doc, key)
            .ok_or_else(|| anyhow::anyhow!("the source's JSON has no `{key}`"))?;
        let s = match v {
            serde_json::Value::String(s) => s.clone(),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            // Names the JSON type only: the value is the source's output, and
            // an object or array under a credential key holds material (I7).
            other => anyhow::bail!(
                "`{key}` is {}, which is not a credential field",
                json_type(other)
            ),
        };
        out.insert(field.clone(), s);
    }
    let expires_at = expires
        .and_then(|key| json_path(&doc, key))
        .map(parse_expiry)
        .transpose()?;
    Ok(Material {
        fields: out,
        files: BTreeMap::new(),
        expires_at,
    })
}

/// A JSON value's type, as an error names it in place of the value.
fn json_type(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "a boolean",
        serde_json::Value::Number(_) => "a number",
        serde_json::Value::String(_) => "a string",
        serde_json::Value::Array(_) => "an array",
        serde_json::Value::Object(_) => "an object",
    }
}

/// A dotted path into a JSON document: `data.token`.
fn json_path<'a>(doc: &'a serde_json::Value, key: &str) -> Option<&'a serde_json::Value> {
    key.split('.').try_fold(doc, |d, part| d.get(part))
}

/// An expiry, as vendors actually report them.
///
/// A number is a **duration in seconds** (Vault's `lease_duration`, OAuth's
/// `expires_in`); a string is an absolute RFC 3339 timestamp (AWS's `Expiration`).
/// Told apart by type, because vendors do both and a declaration should not have
/// to say which.
///
/// No error quotes the value: an `expires` path that lands on the wrong field
/// (AWS's `Credentials` rather than `Credentials.Expiration`) holds the
/// source's material (I7). It names the JSON type instead.
fn parse_expiry(v: &serde_json::Value) -> anyhow::Result<u64> {
    let now = unix_secs(SystemTime::now());
    match v {
        serde_json::Value::Number(n) => {
            let secs = n.as_u64().ok_or_else(|| {
                anyhow::anyhow!("the expiry is a number that is not a whole number of seconds")
            })?;
            Ok(now.saturating_add(secs))
        }
        serde_json::Value::String(s) => {
            // A string that is all digits is a Unix timestamp, which some tools
            // emit; anything else must be RFC 3339.
            if let Ok(secs) = s.parse::<u64>() {
                return Ok(secs);
            }
            let ts = chrono::DateTime::parse_from_rfc3339(s).context(
                "the expiry is a string that is neither Unix seconds nor an RFC 3339 timestamp",
            )?;
            Ok(ts.timestamp().max(0).cast_unsigned())
        }
        other => anyhow::bail!(
            "the expiry is {}, which is neither a duration nor a timestamp",
            json_type(other)
        ),
    }
}

/// Everything a presentation template resolves against except the files, which
/// are still being written while the templates naming them render — so they
/// stay a separate argument rather than a borrow frozen into this.
struct RenderCtx<'a> {
    material: &'a Material,
    dialect: Option<Dialect>,
    helper_command: &'a Path,
    helper_args: &'a dyn Fn(Dialect) -> Vec<String>,
    deferred: &'a BTreeMap<String, String>,
    /// The *declaring* package, which is what a relative `${read::v}` is
    /// normalized against.
    pkg: &'a hmodel::htpkg::PkgBuf,
}

/// Substitute a presentation template.
///
/// Single-pass by construction (see [`hcore::template`]): material containing
/// `${` is never re-interpreted.
fn render(
    tmpl: &str,
    ctx: &RenderCtx<'_>,
    files: &BTreeMap<String, PathBuf>,
) -> anyhow::Result<String> {
    let material = ctx.material;
    let unknown = |what: String| anyhow::Error::new(UnknownPresentRef(what));
    let field = |name: &str| {
        material.fields.get(name).ok_or_else(|| {
            unknown(format!(
                "no material field `{name}` — this source yields {}",
                render_names(material.fields.keys())
            ))
        })
    };
    hcore::template::render(tmpl, |r: &Ref<'_>| match r.kind {
        None => field(r.arg).cloned(),
        // A material field written as one netrc token. A netrc line is
        // whitespace-separated, so a value that is empty, holds whitespace or
        // opens with a quote changes what the line means to whichever reader
        // parses it — and that reader's error quotes its own copy of the file.
        // Refused here instead, naming the field and never the value.
        Some(NETRC_KIND) => {
            let value = field(r.arg)?;
            if let Some(problem) = NetrcTokenProblem::of(value) {
                anyhow::bail!(
                    "material field `{}` {problem}, so it cannot be written as a netrc token",
                    r.arg
                );
            }
            Ok(value.clone())
        }
        Some("file") => files
            .get(r.arg)
            .map(|p| p.to_string_lossy().into_owned())
            .ok_or_else(|| {
                unknown(format!(
                    "no presented file `{}` — this credential presents {}",
                    r.arg,
                    render_names(files.keys())
                ))
            }),
        Some("helper") => {
            let dialect = ctx.dialect.ok_or_else(|| {
                unknown(format!(
                    "`${{helper:{}}}` needs a `helper` dialect on this presentation",
                    r.arg
                ))
            })?;
            match r.arg {
                "command" => Ok(ctx.helper_command.to_string_lossy().into_owned()),
                "args" => Ok(serde_json::to_string(&(ctx.helper_args)(dialect))
                    .unwrap_or_else(|_e| "[]".to_string())),
                other => Err(unknown(format!("unknown `${{helper:{other}}}`"))),
            }
        }
        // A deferred value: an ARN, an audience — config whose owner is somewhere
        // else. Resolved by the host before this runs, so the lookup cannot fail
        // for a reference the walk found.
        //
        // The address is normalized against the *declaring* package, the same way
        // the walk normalized it when it keyed the map. Matching on the text
        // instead would resolve `${read::v}` in package `zzz` to whichever key
        // happened to end with `:v` — `//aaa:v`, in sort order — and hand the
        // author a different producer's bytes with no diagnostic.
        Some(crate::engine::deferred::READ) => {
            let want = hmodel::htaddr::parse_addr_with_base(r.arg, ctx.pkg)?;
            ctx.deferred.get(&want.format()).cloned().ok_or_else(|| {
                anyhow::anyhow!(
                    "the host did not resolve `{}` — a deferred value is read before the \
                     presentation is rendered, so this is a bug in heph rather than in the \
                     target's definition",
                    r.raw
                )
            })
        }
        Some(other) => Err(unknown(format!("unknown template kind `{other}`"))),
    })
}

fn render_names<'a>(names: impl Iterator<Item = &'a String>) -> String {
    let v: Vec<&str> = names.map(String::as_str).collect();
    if v.is_empty() {
        "nothing".to_string()
    } else {
        v.join(", ")
    }
}

/// The absolute path of this heph binary, for a config document that calls back.
fn helper_command() -> anyhow::Result<PathBuf> {
    std::env::current_exe()
        .context("cannot determine this heph binary's path, which a credential helper has to name")
}

/// Render an argv the way a config file that is parsed by a shell expects it.
fn shell_join(program: &Path, args: &[String]) -> String {
    std::iter::once(program.to_string_lossy().into_owned())
        .chain(args.iter().cloned())
        .map(|a| {
            if a.chars()
                .all(|c| c.is_ascii_alphanumeric() || "-_./:=@".contains(c))
            {
                a
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn make_executable(path: &Path) -> anyhow::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("chmod 0700 {}", path.display()))?;
    }
    Ok(())
}

/// Percent-encode an audience for the OIDC endpoint's query string.
fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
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

/// Why two credentials may not both present one AWS section, for a message.
fn aws_profile_clash(name: &str) -> String {
    if name == AWS_DEFAULT_PROFILE {
        "both present as `[default]` (a credential with no `profile`, one with `default = True`, \
         or one presenting AWS_* variables) — give one of them a `profile`"
            .to_string()
    } else {
        format!("both present the AWS profile `{name}` — give one of them another `profile`")
    }
}

/// Two credentials on one target presenting the same thing: one environment
/// variable, one AWS profile, or an AWS identity in the environment beside an
/// AWS profile.
///
/// Rejected rather than resolved: silently winning either way leaves one of the
/// two identities inoperative with nothing to see, and "which credential am I
/// actually using?" is the question this whole feature exists to answer.
fn check_presentation_collisions(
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

    // netrc presentations merge into one file `NETRC` names, so they share
    // the variable; a machine is what two of them may not share. A
    // hand-written `NETRC` beside one would shadow the merged file.
    let mut machines: BTreeMap<String, &Addr> = BTreeMap::new();
    for rc in resolved {
        let claimed: std::collections::BTreeSet<String> = every_presentation(rc)
            .filter_map(|p| p.netrc.as_ref())
            .flat_map(|n| n.machine_keys())
            .collect();
        for m in claimed {
            if let Some(other) = machines.get(&m)
                && *other != &rc.addr
            {
                anyhow::bail!(
                    "{consumer} declares both {other} and {}, and {}",
                    rc.addr,
                    netrc_machine_clash(&m)
                );
            }
            machines.insert(m, &rc.addr);
        }
    }
    for own in resolved {
        if !every_presentation(own).any(|p| p.env.contains_key(NETRC_ENV)) {
            continue;
        }
        let merged = resolved
            .iter()
            .find(|o| o.addr != own.addr && every_presentation(o).any(|p| p.netrc.is_some()));
        if let Some(merged) = merged {
            let (a, b) = (&own.addr, &merged.addr);
            anyhow::bail!(
                "{consumer} declares both {a} and {b}, and {a} presents `{NETRC_ENV}` itself, \
                 which would shadow the netrc heph merges for {b}. Present {a} with \
                 `heph.auth.netrc([...])` too, so the two merge"
            );
        }
    }

    // The AWS profiles each credential could claim, by the same rule: every
    // presentation, so a clash that only one environment's source would hit
    // is refused in all of them. One credential claiming a profile through
    // two sources (its CI web identity and its laptop callback) is the point.
    // An identity in the environment claims `[default]`.
    let mut profiles: BTreeMap<&str, &Addr> = BTreeMap::new();
    for rc in resolved {
        let claimed: std::collections::BTreeSet<&str> = every_presentation(rc)
            .flat_map(Presentation::aws_profiles)
            .collect();
        for name in claimed {
            if let Some(other) = profiles.insert(name, &rc.addr)
                && other != &rc.addr
            {
                anyhow::bail!(
                    "{consumer} declares both {other} and {}, and {}",
                    rc.addr,
                    aws_profile_clash(name)
                );
            }
        }
    }

    // An identity in the environment beside any other AWS credential. SDKs
    // read `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` before any
    // profile, so `aws --profile ecr` would assume the variables' role
    // instead of `ecr`'s, with nothing to say so.
    for rc in resolved {
        let Some(var) = every_presentation(rc).find_map(Presentation::aws_identity_env) else {
            continue;
        };
        let other = resolved.iter().find(|o| {
            o.addr != rc.addr && every_presentation(o).any(|p| !p.aws_profiles().is_empty())
        });
        if let Some(other) = other {
            let (a, b) = (&rc.addr, &other.addr);
            anyhow::bail!(
                "{consumer} declares both {a} and {b}, and {a} presents `{var}`, which an AWS SDK \
                 reads before any profile: a tool selecting {b}'s profile would still use {a}'s \
                 identity. Present both as named profiles — `profile = …` on each"
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "aws".to_string(),
            Default::default(),
        );
        let b = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc/auth"),
            "aws".to_string(),
            Default::default(),
        );
        assert_ne!(
            sanitize_addr(&a),
            sanitize_addr(&b),
            "two credentials called `aws` in different packages must not collide"
        );
        assert!(!sanitize_addr(&a).contains('/'));
    }

    #[test]
    fn no_field_map_means_the_whole_text_is_one_field() {
        let m = material_from_text("  tok-123\n", &BTreeMap::new(), None).expect("parse");
        assert_eq!(m.fields.get("value").map(String::as_str), Some("tok-123"));
    }

    #[test]
    fn a_field_map_picks_dotted_json_paths() {
        let m = material_from_text(
            r#"{"data":{"token":"t"},"lease_duration":3600}"#,
            &BTreeMap::from([("token".to_string(), "data.token".to_string())]),
            Some("lease_duration"),
        )
        .expect("parse");
        assert_eq!(m.fields.get("token").map(String::as_str), Some("t"));
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        let at = m.expires_at.expect("expiry");
        assert!(at > now + 3500 && at <= now + 3600, "got {at}");
    }

    #[test]
    fn a_number_is_a_duration_and_a_string_is_a_timestamp() {
        // Vendors do both, so the type is what tells them apart.
        let abs = parse_expiry(&serde_json::json!("2030-01-01T00:00:00Z")).expect("rfc3339");
        assert_eq!(abs, 1_893_456_000);
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("epoch")
            .as_secs();
        let rel = parse_expiry(&serde_json::json!(60)).expect("duration");
        assert!(rel >= now + 59 && rel <= now + 61);
    }

    /// An `expires` path that lands on the wrong field names its type, never
    /// its content: AWS's `Credentials` object holds the secret (I7).
    #[test]
    fn credential_expiry_error_names_type_only() {
        let doc = r#"{"Credentials":{"SecretAccessKey":"s3cr3t-key","Expiration":"x"},
                      "n":-1.5,"s":"s3cr3t-str"}"#;
        for (expires, wants) in [
            ("Credentials", "the expiry is an object"),
            ("n", "a number that is not a whole number"),
            ("s", "a string that is neither Unix seconds nor an RFC 3339"),
        ] {
            let err = material_from_text(
                doc,
                &BTreeMap::from([("token".to_string(), "s".to_string())]),
                Some(expires),
            )
            .expect_err("not an expiry");
            let err = format!("{err:#}");
            assert!(err.contains(wants), "{expires}: {err}");
            assert!(!err.contains("s3cr3t") && !err.contains("-1.5"), "{err}");
        }
    }

    #[test]
    fn a_missing_field_names_what_the_source_did_yield() {
        let err = material_from_text(
            r#"{"AccessKeyId":"a"}"#,
            &BTreeMap::from([("secret".to_string(), "SecretAccessKey".to_string())]),
            None,
        )
        .expect_err("must fail");
        assert!(format!("{err:#}").contains("SecretAccessKey"), "{err:#}");
    }

    /// A field map pointing at a subtree: the error names the subtree's JSON
    /// type, never its content, which is the source's material (I7).
    #[test]
    fn credential_json_subtree_names_type_only() {
        for (doc, ty) in [
            (r#"{"creds":{"secret":"s3cr3t-obj"}}"#, "an object"),
            (r#"{"creds":["s3cr3t-arr"]}"#, "an array"),
            (r#"{"creds":null}"#, "null"),
        ] {
            let err = material_from_text(
                doc,
                &BTreeMap::from([("token".to_string(), "creds".to_string())]),
                None,
            )
            .expect_err("a subtree is not a field");
            let err = format!("{err:#}");
            assert!(
                err.contains(&format!("`creds` is {ty}, which is not a credential field")),
                "{err}"
            );
            assert!(!err.contains("s3cr3t"), "the error quoted material: {err}");
        }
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
    fn template_rendering_resolves_fields_files_and_the_helper_argv() {
        let material = Material {
            fields: BTreeMap::from([("token".to_string(), "tok".to_string())]),
            files: BTreeMap::new(),
            expires_at: None,
        };
        let files = BTreeMap::from([("kc".to_string(), PathBuf::from("/s/.heph/auth/a/kc"))]);
        let args = |d: Dialect| vec!["__auth-helper".to_string(), d.as_str().to_string()];
        let cmd = PathBuf::from("/usr/local/bin/heph");
        let deferred = BTreeMap::from([(
            "//infra:role-arn".to_string(),
            "arn:aws:iam::1:role/deployer".to_string(),
        )]);
        let pkg = hmodel::htpkg::PkgBuf::from("auth");
        let ctx = RenderCtx {
            material: &material,
            dialect: None,
            helper_command: &cmd,
            helper_args: &args,
            deferred: &deferred,
            pkg: &pkg,
        };
        assert_eq!(
            render("Bearer ${token}", &ctx, &files).expect("render"),
            "Bearer tok"
        );
        // A deferred value: config whose owner is the Terraform that created it,
        // resolved by the host before the presentation is rendered.
        assert_eq!(
            render("${read://infra:role-arn}", &ctx, &files).expect("render"),
            "arn:aws:iam::1:role/deployer"
        );
        assert_eq!(
            render("${file:kc}", &ctx, &files).expect("render"),
            "/s/.heph/auth/a/kc"
        );
        let with_dialect = RenderCtx {
            dialect: Some(Dialect::Kubernetes),
            ..ctx
        };
        assert_eq!(
            render("${helper:command}", &with_dialect, &files).expect("render"),
            "/usr/local/bin/heph"
        );
        // An unknown field names what the source did yield, rather than
        // substituting an empty string.
        let err = render("${nope}", &with_dialect, &files).expect_err("must fail");
        assert!(format!("{err:#}").contains("token"), "{err:#}");
    }

    /// 3d: `${netrc:<field>}` renders a field that is one netrc token, and
    /// refuses one that is not, naming the field and never the value.
    #[test]
    fn a_netrc_token_that_is_not_one_is_refused_by_field_name() {
        let secret = "s3cr3t";
        let fields = [
            ("ok", "tok".to_string()),
            ("empty", String::new()),
            ("space", format!("a {secret}")),
            ("newline", format!("{secret}\nmachine evil")),
            ("tab", format!("{secret}\t")),
            ("quote", format!("\"{secret}")),
        ];
        let material = Material {
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
            files: BTreeMap::new(),
            expires_at: None,
        };
        let args = |_d: Dialect| Vec::new();
        let cmd = PathBuf::from("/usr/local/bin/heph");
        let deferred = BTreeMap::new();
        let pkg = hmodel::htpkg::PkgBuf::from("auth");
        let ctx = RenderCtx {
            material: &material,
            dialect: None,
            helper_command: &cmd,
            helper_args: &args,
            deferred: &deferred,
            pkg: &pkg,
        };
        let files = BTreeMap::new();
        assert_eq!(
            render("password ${netrc:ok}", &ctx, &files).expect("render"),
            "password tok"
        );
        for (field, want) in [
            ("empty", "`empty` is empty"),
            ("space", "`space` holds whitespace"),
            ("newline", "`newline` holds whitespace"),
            ("tab", "`tab` holds whitespace"),
            ("quote", "`quote` starts with `\"`"),
        ] {
            let err =
                render(&format!("password ${{netrc:{field}}}"), &ctx, &files).expect_err(field);
            let text = format!("{err:#}");
            assert!(text.contains(want), "{field}: {text}");
            assert!(!text.contains(secret), "{field} quotes its value: {text}");
        }
        // A bare `${field}` is unchanged: only the netrc kind holds the rule.
        assert_eq!(
            render("${space}", &ctx, &files).expect("render"),
            format!("a {secret}")
        );
    }

    #[test]
    fn shell_join_quotes_what_a_shell_would_otherwise_split() {
        assert_eq!(
            shell_join(Path::new("/usr/bin/heph"), &["a".to_string()]),
            "/usr/bin/heph a"
        );
        assert_eq!(
            shell_join(
                Path::new("/Applications/My Tools/heph"),
                &["//auth:aws".to_string()]
            ),
            "'/Applications/My Tools/heph' //auth:aws"
        );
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
            },
            deferred: vec![],
        };
        let consumer = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc"),
            "deploy".to_string(),
            Default::default(),
        );
        assert!(
            check_presentation_collisions(&consumer, &[mk("a", "TOKEN"), mk("b", "OTHER")]).is_ok()
        );
        let err = check_presentation_collisions(&consumer, &[mk("a", "TOKEN"), mk("b", "TOKEN")])
            .expect_err("must fail");
        assert!(format!("{err:#}").contains("shadow"), "{err:#}");
    }

    fn aws_credential(name: &str, sources: &[Option<(&str, bool)>]) -> ResolvedCredential {
        use hbuiltins::plugincredential::{Helper, Presentation};
        let present = |p: &Option<(&str, bool)>| Presentation {
            helper: Some(Helper {
                dialect: Some(Dialect::Aws),
                profile: p.map(|(n, _)| n.to_string()),
                default: p.is_some_and(|(_, d)| d),
                ..Helper::default()
            }),
            ..Presentation::default()
        };
        ResolvedCredential {
            addr: Addr::new(
                hmodel::htpkg::PkgBuf::from("auth"),
                name.to_string(),
                Default::default(),
            ),
            def: CredentialDef {
                sources: sources
                    .iter()
                    .map(|p| SourceDecl {
                        kind: SourceKind::Env {
                            names: vec!["X".to_string()],
                        },
                        when: None,
                        credentials: vec![],
                        present: Some(present(p)),
                        hint: None,
                    })
                    .collect(),
                present: None,
                ttl: None,
            },
            deferred: vec![],
        }
    }

    /// Two AWS credentials on one target are fine as two profiles, and refused
    /// as one — whichever source of each would win here, since a clash only a
    /// laptop's source hits must fail in CI too.
    #[test]
    fn two_credentials_claiming_one_aws_profile_are_refused() {
        let consumer = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc"),
            "deploy".to_string(),
            Default::default(),
        );
        let ecr = aws_credential("ecr", &[Some(("ecr", false)), Some(("ecr", false))]);
        let env = aws_credential("env", &[None]);
        check_presentation_collisions(&consumer, &[ecr, env]).expect("a profile and [default]");

        // The clash is on the second source only.
        let a = aws_credential("a", &[Some(("x", false)), Some(("shared", false))]);
        let b = aws_credential("b", &[Some(("shared", false))]);
        let err = check_presentation_collisions(&consumer, &[a, b])
            .expect_err("one profile, two accounts");
        assert!(
            format!("{err:#}").contains("AWS profile `shared`"),
            "{err:#}"
        );

        // `default = True` claims `[default]` beside its own name.
        let a = aws_credential("a", &[Some(("x", true))]);
        let b = aws_credential("b", &[None]);
        let err = check_presentation_collisions(&consumer, &[a, b]).expect_err("two defaults");
        assert!(
            format!("{err:#}").contains("both present as `[default]`"),
            "{err:#}"
        );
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
            },
            deferred: vec![],
        }
    }

    /// An AWS identity in the environment is `[default]`, and it may share a
    /// target with no other AWS credential: SDKs read `AWS_ROLE_ARN` before any
    /// profile, so `aws --profile ecr` beside it would assume its role.
    #[test]
    fn an_aws_identity_in_the_environment_shares_a_target_with_no_aws_profile() {
        let consumer = Addr::new(
            hmodel::htpkg::PkgBuf::from("svc"),
            "deploy".to_string(),
            Default::default(),
        );
        for creds in [
            [
                env_credential("web", "AWS_ROLE_ARN"),
                aws_credential("ecr", &[Some(("ecr", false))]),
            ],
            [
                aws_credential("ecr", &[Some(("ecr", false))]),
                env_credential("web", "AWS_ROLE_ARN"),
            ],
        ] {
            let err = check_presentation_collisions(&consumer, &creds)
                .expect_err("an env role beside a named profile");
            let msg = format!("{err:#}");
            assert!(msg.contains("//auth:web presents `AWS_ROLE_ARN`"), "{msg}");
            assert!(msg.contains("//auth:ecr"), "{msg}");
            assert!(msg.contains("`profile = …` on each"), "{msg}");
        }

        // Beside a `[default]` callback, both are `[default]`.
        let err = check_presentation_collisions(
            &consumer,
            &[
                env_credential("keys", "AWS_ACCESS_KEY_ID"),
                aws_credential("cb", &[None]),
            ],
        )
        .expect_err("two `[default]`s");
        assert!(
            format!("{err:#}").contains("both present as `[default]`"),
            "{err:#}"
        );

        // Beside a credential that is not AWS at all, nothing clashes.
        check_presentation_collisions(
            &consumer,
            &[
                env_credential("web", "AWS_ROLE_ARN"),
                env_credential("gh", "GH_TOKEN"),
            ],
        )
        .expect("not an AWS credential");
    }

    fn section(addr: &str, profile: Option<&str>, also_default: bool) -> Presented {
        let addr = Addr::new(
            hmodel::htpkg::PkgBuf::from("auth"),
            addr.to_string(),
            Default::default(),
        );
        let helper = hbuiltins::plugincredential::Helper {
            dialect: Some(Dialect::Aws),
            profile: profile.map(str::to_string),
            default: also_default,
            ..Default::default()
        };
        let names = helper.aws_profiles().map(str::to_string).collect();
        Presented {
            mount: CredentialMount {
                addr: addr.clone(),
                env: BTreeMap::new(),
                path_prefix: vec![],
                redact: vec![],
                netrc: None,
            },
            aws: Some(AwsSection {
                addr,
                names,
                body: format!("credential_process = cb {}\n", profile.unwrap_or("default")),
            }),
            netrc: None,
        }
    }

    /// The consumer's one AWS config: `[default]` first, then the named
    /// profiles in name order whatever order the credentials came in, and every
    /// AWS mount pointing at the same file.
    #[test]
    fn every_aws_credential_of_a_target_lands_in_one_config() {
        let root = tempfile::tempdir().expect("tempdir");
        let plain = Presented {
            mount: CredentialMount {
                addr: Addr::new(
                    hmodel::htpkg::PkgBuf::from("auth"),
                    "gh".to_string(),
                    Default::default(),
                ),
                env: BTreeMap::from([("GH_TOKEN".to_string(), "t".to_string())]),
                path_prefix: vec![],
                redact: vec![],
                netrc: None,
            },
            aws: None,
            netrc: None,
        };
        let mounts = finish_aws_config(
            vec![
                section("z", Some("zeta"), false),
                plain,
                section("e", Some("ecr"), true),
            ],
            || Ok(root.path().to_path_buf()),
        )
        .expect("merge");
        let path = root.path().join(AWS_CONFIG_NAME);
        let doc = std::fs::read_to_string(&path).expect("written");
        // Each section under a comment naming its credential, so `cat
        // "$AWS_CONFIG_FILE"` in a target says which account is which.
        assert_eq!(
            doc,
            "# //auth:e\n[default]\ncredential_process = cb ecr\n\
             # //auth:e\n[profile ecr]\ncredential_process = cb ecr\n\
             # //auth:z\n[profile zeta]\ncredential_process = cb zeta\n"
        );
        let want = path.to_string_lossy();
        let creds = root.path().join(AWS_CREDENTIALS_NAME);
        let want_creds = creds.to_string_lossy();
        for i in [0, 2] {
            let env = &mounts.get(i).expect("mount").env;
            assert_eq!(env.get("AWS_CONFIG_FILE").map(String::as_str), Some(&*want));
            assert_eq!(
                env.get("AWS_SHARED_CREDENTIALS_FILE").map(String::as_str),
                Some(&*want_creds)
            );
            assert_eq!(env.get("AWS_PROFILE").map(String::as_str), Some("default"));
        }
        // Empty, so `~/.aws/credentials` cannot shadow a section; private like
        // the config beside it.
        assert_eq!(std::fs::read(&creds).expect("written"), b"");
        {
            use std::os::unix::fs::PermissionsExt as _;
            for f in [&path, &creds] {
                let mode = std::fs::metadata(f).expect("stat").permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "{}", f.display());
            }
        }
        let gh = &mounts.get(1).expect("mount").env;
        assert!(!gh.contains_key("AWS_CONFIG_FILE"), "not an AWS credential");
        assert!(!gh.contains_key("AWS_PROFILE"), "not an AWS credential");

        // Named profiles only: `AWS_PROFILE` names no section, so a tool that
        // names none fails instead of reaching an ambient identity.
        let mounts = finish_aws_config(vec![section("z", Some("zeta"), false)], || {
            Ok(root.path().to_path_buf())
        })
        .expect("merge");
        assert_eq!(
            mounts
                .first()
                .expect("mount")
                .env
                .get("AWS_PROFILE")
                .map(String::as_str),
            Some(AWS_NO_DEFAULT_PROFILE)
        );
        validate_aws_profile_name(AWS_NO_DEFAULT_PROFILE)
            .expect_err("the placeholder is a name no profile can have");

        // The presentation-time backstop for a clash the declaration check
        // could not see (a source's own `credentials`).
        let err = finish_aws_config(
            vec![
                section("a", Some("p"), false),
                section("b", Some("p"), false),
            ],
            || Ok(root.path().to_path_buf()),
        )
        .expect_err("one profile, two credentials");
        assert!(format!("{err:#}").contains("AWS profile `p`"), "{err:#}");
        let err = finish_aws_config(
            vec![section("a", None, false), section("b", Some("p"), true)],
            || Ok(root.path().to_path_buf()),
        )
        .expect_err("two `[default]`s");
        assert!(
            format!("{err:#}").contains("both present as `[default]`"),
            "{err:#}"
        );

        // No AWS credential, no file and no directory asked for.
        let mounts =
            finish_aws_config(vec![], || anyhow::bail!("must not be asked")).expect("none");
        assert!(mounts.is_empty());
    }

    /// Credentials with no AWS section come back exactly as they went in, and
    /// no directory is asked for.
    #[test]
    fn credentials_with_no_aws_section_are_returned_unchanged() {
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
        let want = vec![mount("gh", "GH_TOKEN"), mount("cf", "CLOUDFLARE_API_TOKEN")];
        let got = finish_presented(
            want.iter()
                .cloned()
                .map(|mount| Presented {
                    mount,
                    aws: None,
                    netrc: None,
                })
                .collect(),
            || anyhow::bail!("must not be asked"),
        )
        .expect("no AWS section");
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
                addr: addr.clone(),
                netrc: Some(PathBuf::from(format!("/own/{name}"))),
                ..CredentialMount::default()
            },
            aws: None,
            netrc: Some(NetrcSection {
                addr,
                entries: machines
                    .iter()
                    .map(|m| {
                        (
                            m.to_ascii_lowercase(),
                            format!("machine {m} login {name} password p\n"),
                        )
                    })
                    .collect(),
            }),
        }
    }

    /// 6a: every netrc credential of a target lands in one netrc, in machine
    /// order, each mount's `NETRC` pointing at it and its own file kept; one
    /// machine in two credentials is refused naming both.
    #[test]
    fn every_netrc_credential_of_a_target_lands_in_one_netrc() {
        let root = tempfile::tempdir().expect("tempdir");
        let mounts = finish_presented(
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
        let err = finish_presented(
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
        check_presentation_collisions(&consumer, &[netrc("a", &["a.x"]), netrc("b", &["b.x"])])
            .expect("two machines");
        let err =
            check_presentation_collisions(&consumer, &[netrc("a", &["a.x"]), netrc("b", &["A.X"])])
                .expect_err("one machine");
        assert!(
            format!("{err:#}").contains(
                "//app:use declares both //auth:a and //auth:b, and both present the netrc \
                 machine `a.x`"
            ),
            "{err:#}"
        );
        let err = check_presentation_collisions(
            &consumer,
            &[env_credential("own", NETRC_ENV), netrc("b", &["b.x"])],
        )
        .expect_err("NETRC beside a merged netrc");
        assert!(
            format!("{err:#}").contains("//auth:own presents `NETRC` itself"),
            "{err:#}"
        );
    }

    /// A variable the aws helper sets, already on the mount: the same value
    /// is no conflict, a different one is refused rather than overwritten.
    #[test]
    fn an_aws_variable_already_on_the_mount_must_agree() {
        let root = tempfile::tempdir().expect("tempdir");
        let with = |value: String| {
            let mut p = section("e", Some("ecr"), false);
            p.mount.env.insert("AWS_CONFIG_FILE".to_string(), value);
            p
        };
        let err = finish_aws_config(vec![with("/elsewhere".to_string())], || {
            Ok(root.path().to_path_buf())
        })
        .expect_err("another config");
        assert!(format!("{err:#}").contains("`AWS_CONFIG_FILE`"), "{err:#}");

        let same = root
            .path()
            .join(AWS_CONFIG_NAME)
            .to_string_lossy()
            .into_owned();
        let mounts = finish_aws_config(vec![with(same.clone())], || Ok(root.path().to_path_buf()))
            .expect("the same config");
        assert_eq!(
            mounts.first().expect("mount").env.get("AWS_CONFIG_FILE"),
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
                run: vec!["aws".to_string()],
                fields: BTreeMap::new(),
                expires: None,
                login: vec![],
                runner: None,
                env,
                timeout: hbuiltins::plugincredential::source::EXEC_DEFAULT_TIMEOUT,
            },
            when: None,
            credentials: vec![],
            present: None,
            hint: None,
        };
        let with_env = exec(BTreeMap::from([(
            "AWS_CONFIG_FILE".to_string(),
            "${workspace}/tools/aws/config".to_string(),
        )]));
        let a = source_config_key(&with_env, Path::new("/ws/a")).expect("key");
        let b = source_config_key(&with_env, Path::new("/ws/b")).expect("key");
        assert_ne!(a, b, "two checkouts, two keys");
        assert!(a.contains("/ws/a/tools/aws/config"), "{a}");

        for plain in [
            exec(BTreeMap::new()),
            SourceDecl {
                kind: SourceKind::Env {
                    names: vec!["TOKEN".to_string()],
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

    #[test]
    fn an_aws_config_value_cannot_end_its_line() {
        ini_line("role_arn", "arn:aws:iam::1:role/r").expect("an ARN");
        for bad in ["a\nb", "a\rb", "arn\n[profile evil]"] {
            ini_line("role_arn", bad).expect_err(bad);
        }
    }

    #[test]
    fn an_env_variable_becomes_a_lowercase_field() {
        assert_eq!(env_field_name("GITHUB_TOKEN"), "github_token");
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
}

#[cfg(test)]
#[path = "credential_keys_golden.rs"]
mod keys_golden;
