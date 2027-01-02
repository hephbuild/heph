//! The host side of a source that signs in itself. It holds:
//!
//! - the sign-in that a declaration asks for (`SignInDecl`);
//! - the generation, which a run reads once per state;
//! - the context a source acquires and signs in with (its state, its
//!   terminal);
//! - [`Engine::run_source_login`], the only place that makes a
//!   [`LoginContext`].
//!
//! The state itself (its directory, lock, files and choice policy) is
//! [`crate::engine::credential_state`]'s. Nothing here logs a state file, a
//! choice's value or a generation.

use super::{
    AcquireFailed, Acquired, AuthRequiredError, Chain, CommandRun, CredentialDef, EngineSourceCtx,
    FlightEngine, GenerationKey, Origin, Resolution, Skip, SourceDecl, WalkRunners,
    acquire_base_env, declared_names, has_tools, set_tools_path, source_login, unless_cancelled,
};
use crate::engine::Engine;
use crate::engine::credential_flight::NestedAnswers;
use crate::engine::credential_sandbox::{KeptSandbox, command_program};
use crate::engine::credential_state::{
    self, ChoiceContext, Generations, Hold, LoginTerminal, SignInState, StateLocks, TerminalMutex,
};
use crate::engine::error::CancelledError;
use crate::engine::execrunner_host::CredentialCas;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use hcore::hasync::{Cancellable as _, StdCancellationToken};
use hmodel::htaddr::Addr;
use hplugin::credential::guarded_source;
use hplugin::credential::source::{
    ChoiceFrom, ChoiceRequest, Chosen, CommandExit, CommandOutput, CommandRequest,
    CredentialSource, EnvLookup, HostRefusal, LoginContext, LoginRequest, MaterialKindDecl,
    SessionStatus, SignInDecl, SignInReport, SourceContext,
};
use std::collections::{BTreeSet, HashMap};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// One generation read: `None` is signed out.
type GenerationCell = Arc<tokio::sync::OnceCell<Option<Generations>>>;

/// Each sign-in state's generations as one request read them, by state
/// digest. A cell per digest, so concurrent consumers wait on one read.
#[derive(Debug, Default)]
pub struct SignInGenerations(parking_lot::Mutex<HashMap<String, GenerationCell>>);

impl SignInGenerations {
    fn cell(&self, digest: &str) -> GenerationCell {
        Arc::clone(self.0.lock().entry(digest.to_owned()).or_default())
    }

    /// Make the next read of `digest`'s generation go to disk. Called when
    /// this request may have moved it.
    fn forget(&self, digest: &str) {
        self.0.lock().remove(digest);
    }
}

/// One source's answer: `None` is no sign-in.
type SignInCell = Arc<tokio::sync::OnceCell<Option<SignInDecl>>>;

/// What each source answered when asked for its sign-in, by component and
/// config. The answer is a function of the two, so an engine asks once, and
/// concurrent askers wait on that one question. If the asker is dropped, the
/// next one waiting asks. An error is not kept: the next asker asks again.
#[derive(Debug, Default)]
pub(crate) struct DeclaredSignIns(parking_lot::Mutex<HashMap<(String, String), SignInCell>>);

impl DeclaredSignIns {
    fn cell(&self, key: (String, String)) -> SignInCell {
        Arc::clone(self.0.lock().entry(key).or_default())
    }

    /// `None`: no answer yet, or its last one was an error.
    fn known(&self, key: &(String, String)) -> Option<Option<SignInDecl>> {
        self.0.lock().get(key).and_then(|cell| cell.get().cloned())
    }
}

/// The sign-in question for one declared source, put to its component by
/// [`ask`](Self::ask).
struct SignInQuestion<'e> {
    component: &'e str,
    kind: &'e dyn CredentialSource,
    config: serde_json::Value,
    cell: SignInCell,
}

impl SignInQuestion<'_> {
    /// The answer: the known one at once, else the source's. The source gets
    /// no context, so it cannot come back for the answer it is giving.
    async fn ask(&self) -> anyhow::Result<Option<SignInDecl>> {
        let component = self.component;
        let answer = self
            .cell
            .get_or_try_init(|| async {
                let decl = guarded_source(component, || self.kind.sign_in_decl(&self.config))
                    .await
                    .with_context(|| format!("the sign-in of credential source `{component}`"))?;
                if let Some(decl) = &decl {
                    check_decl(component, decl)?;
                }
                anyhow::Ok(decl)
            })
            .await?;
        Ok(answer.clone())
    }
}

/// A declaration's sign-in: what it declared, the state it keys, and the
/// plugin whose choices it asks.
#[derive(Debug, Clone)]
pub struct SourceSignIn {
    pub decl: SignInDecl,
    pub state: SignInState,
    /// The component's plugin: what names a choice's variable.
    pub plugin: String,
}

/// What [`Engine::run_source_login`] did.
#[derive(Debug, Clone)]
pub enum SourceLogin {
    /// The re-check found that the source applies, so no sign-in was needed:
    /// another one finished while this one waited, or nothing was due.
    Applies,
    /// Signed in. The report is also in the state's `meta.json`.
    SignedIn {
        report: SignInReport,
        state_dir: PathBuf,
    },
}

/// One credential's sign-in, as [`Engine::sign_in_status`] reads it. The host
/// answers each choice. The session belongs to the state, which every
/// declaration keyed to it shares.
#[derive(Debug, Clone)]
pub struct CredentialSignInStatus {
    /// What this credential signs in to.
    pub subject: String,
    /// Each choice answered: declared, else the stored answer.
    pub selections: Vec<(String, Chosen)>,
    /// The ids of the choices neither declared nor stored.
    pub unchosen: Vec<String>,
    /// The state's session, as the source reads it now.
    pub session: SessionStatus,
    /// The state's directory: equal for every credential sharing it.
    pub state_dir: PathBuf,
}

/// `heph auth login` signed in to `credential`'s chosen source, but the source
/// still fails, or still returns material that no run would be handed.
///
/// This is the context on that failure. A sign-in hint for `credential` would
/// send the user back to the same command, so
/// [`chain_hints`](crate::engine::chain_hints) drops those and offers
/// [`hint`](Self::hint) instead. A sign-in hint for another credential (a
/// parent the source needs) stays.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedInAndStillFails {
    pub credential: Addr,
    /// The chosen source's label, e.g. `exec(tool)`.
    pub source: String,
}

impl SignedInAndStillFails {
    /// What to do, now that signing in again is known not to help.
    pub fn hint(&self) -> hcore::diagnostic::Hint {
        hcore::diagnostic::Hint::new(
            hcore::diagnostic::HintKind::Other,
            "signing in did not fix it, so signing in again will not either: check the source's \
             own session and configuration outside heph (the account, profile or project its \
             tool is set to), then run the build again",
        )
    }
}

impl std::fmt::Display for SignedInAndStillFails {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "credential {}: signed in to {}, and it still does not work",
            self.credential, self.source
        )
    }
}

impl std::error::Error for SignedInAndStillFails {}

/// Host variables a sign-in command needs to reach the user's display and
/// browser, beside the acquire allowlist. `XDG_CONFIG_HOME` and
/// `XDG_DATA_HOME` default to the real home's, because the command's `HOME`
/// may be the state. `xdg-open` then still finds the user's browser.
const DISPLAY_VARS: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "BROWSER",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
    "XDG_DATA_DIRS",
    "XDG_CURRENT_DESKTOP",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
];

/// The exit code a program reports for its own death by Ctrl-C: 128 +
/// SIGINT, the same number on Linux and macOS.
const SIGINT_EXIT: i32 = 128 + libc::SIGINT;

/// Whether a sign-in's command ended by the user's Ctrl-C: by the signal, or
/// by the shell's convention for it.
pub(super) fn ended_by_ctrl_c(exit: CommandExit) -> bool {
    matches!(
        exit,
        CommandExit::Signal(libc::SIGINT) | CommandExit::Code(SIGINT_EXIT)
    )
}

/// What a sign-in adds to a store resolution key, beside the parents' keys.
/// Its prefix keeps it from reading as a parent's key.
///
/// It holds the session's generation, then each scope the declaration lists
/// with its generation, in the declaration's order. A scope that no login has
/// moved yet has `-`.
fn generation_key(generations: &Generations, scopes: &[String]) -> String {
    let mut key = format!("sign-in-generation:{}", generations.session);
    for scope in scopes {
        let generation = generations.scopes.get(scope).map_or("-", String::as_str);
        key.push(';');
        key.push_str(scope);
        key.push('=');
        key.push_str(generation);
    }
    key
}

/// Refuse a declaration's sign-in the host cannot honour: a `pass_env` name
/// that is not a variable name, or a scope that is not a choice scope.
fn check_decl(component: &str, decl: &SignInDecl) -> anyhow::Result<()> {
    for scope in &decl.scopes {
        credential_state::check_word("scope", scope, credential_state::SCOPE_MAX).map_err(|e| {
            anyhow::Error::new(e).context(format!(
                "credential source `{component}` declares a scope the host cannot key"
            ))
        })?;
    }
    for name in &decl.pass_env {
        let mut bytes = name.bytes();
        let ok = bytes
            .next()
            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
            && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_');
        anyhow::ensure!(
            ok,
            "credential source `{component}` passes `{}` through, which is not a variable \
             name ([A-Za-z_][A-Za-z0-9_]*)",
            hplugin::credential::sign_in::escape_control(name)
        );
    }
    Ok(())
}

/// Add the host's values of `pass_env` to `own`. A name that `own` already
/// sets keeps its value. Unset and non-UTF-8 values are left out.
pub(crate) fn add_pass_env(
    own: &mut Vec<(String, String)>,
    pass_env: &[String],
    host: impl Fn(&str) -> Option<OsString>,
) {
    let passed: Vec<(String, String)> = pass_env
        .iter()
        .filter(|name| !own.iter().any(|(n, _)| n == *name))
        .filter_map(|name| {
            let value = host(name)?.into_string().ok()?;
            Some((name.clone(), value))
        })
        .collect();
    if !passed.is_empty() {
        own.splice(0..0, passed);
    }
}

/// A sign-in command's environment. Each layer wins over the ones before it:
///
/// 1. the acquire allowlist;
/// 2. the display set, with the `XDG_*` homes defaulted to the real `HOME`'s;
/// 3. the tools' `transitive` env, from the kept sandbox, as acquire's
///    `layer_env` sets it;
/// 4. the declaration's `pass_env`;
/// 5. the command's own `env`.
///
/// It gets nothing else of the host's: an ambient `TOOL_PROFILE` never
/// reaches it.
pub(crate) fn login_env(
    base: Vec<(OsString, OsString)>,
    transitive: &[(OsString, OsString)],
    pass_env: &[String],
    own: &[(String, String)],
    host: impl Fn(&str) -> Option<OsString>,
) -> Vec<(OsString, OsString)> {
    let mut env = base;
    let real_home = host("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
    for name in DISPLAY_VARS {
        let value = host(name).or_else(|| {
            let home = real_home.as_ref()?;
            match *name {
                "XDG_CONFIG_HOME" => Some(home.join(".config").into_os_string()),
                "XDG_DATA_HOME" => Some(home.join(".local").join("share").into_os_string()),
                _ => None,
            }
        });
        if let Some(value) = value {
            env.push((OsString::from(*name), value));
        }
    }
    env.retain(|(k, _)| !transitive.iter().any(|(n, _)| k == n));
    env.extend(transitive.iter().cloned());
    for name in pass_env {
        if let Some(value) = host(name) {
            env.retain(|(k, _)| k.as_os_str() != OsStr::new(name));
            env.push((OsString::from(name), value));
        }
    }
    env.retain(|(k, _)| !own.iter().any(|(n, _)| k.as_os_str() == OsStr::new(n)));
    env.extend(
        own.iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );
    env
}

fn host_var(name: &str) -> Option<OsString> {
    std::env::var_os(name)
}

impl Engine {
    /// The sign-in `src` declares, from its config alone (no state read).
    /// `None` for every source but a registered component whose kind signs
    /// in itself. An error is the declaration's, raised at parse by
    /// [`check_declared_kinds`](Self::check_declared_kinds).
    ///
    /// The source is asked once per config ([`DeclaredSignIns`]). A cancel of
    /// `rs` ends the wait for it, but a known answer is returned even when
    /// `rs` is cancelled.
    pub async fn sign_in_decl(
        &self,
        rs: &RequestState,
        src: &SourceDecl,
    ) -> anyhow::Result<Option<SignInDecl>> {
        let Some(question) = self.sign_in_question(src)? else {
            return Ok(None);
        };
        if let Some(answer) = question.cell.get() {
            return Ok(answer.clone());
        }
        unless_cancelled(rs.ctoken(), question.ask()).await
    }

    /// [`sign_in_decl`](Self::sign_in_decl) for a caller whose own caller
    /// ends the wait: the parse-time check.
    pub(super) async fn ask_sign_in(&self, src: &SourceDecl) -> anyhow::Result<Option<SignInDecl>> {
        match self.sign_in_question(src)? {
            Some(question) => question.ask().await,
            None => Ok(None),
        }
    }

    /// `None` for a source that has nobody to ask: a target, or a component
    /// that is not registered.
    fn sign_in_question<'s>(
        &'s self,
        src: &'s SourceDecl,
    ) -> anyhow::Result<Option<SignInQuestion<'s>>> {
        let Some(component) = src.component() else {
            return Ok(None);
        };
        let Some(kind) = self.credential_sources.get(component) else {
            return Ok(None);
        };
        let config = src.config()?;
        let cell = self
            .declared_sign_ins
            .cell((component.to_owned(), config.to_string()));
        Ok(Some(SignInQuestion {
            component,
            kind: kind.as_ref(),
            config,
            cell,
        }))
    }

    /// The known answer of [`has_sign_in`](Self::has_sign_in). It asks and
    /// waits for nothing, and is `false` for a component source nobody asked.
    ///
    /// Two things ask a source: the parse-time check
    /// ([`check_declared_kinds`](Self::check_declared_kinds)) and a walk that
    /// probes its chain. Call this only after one of them.
    pub fn known_sign_in(&self, src: &SourceDecl) -> bool {
        if !source_login(src).is_empty() {
            return true;
        }
        let (Some(component), Ok(config)) = (src.component(), src.config()) else {
            return false;
        };
        let key = (component.to_owned(), config.to_string());
        matches!(self.declared_sign_ins.known(&key), Some(Some(_)))
    }

    /// Whether `heph auth login` can repair `src`: it declares `login`
    /// commands, or it signs in itself. Every decision on whether a source
    /// has a sign-in asks this, or [`known_sign_in`](Self::known_sign_in)
    /// once it is answered. `Err` only for a cancel of `rs`, which says
    /// nothing about the source.
    pub async fn has_sign_in(&self, rs: &RequestState, src: &SourceDecl) -> anyhow::Result<bool> {
        if !source_login(src).is_empty() {
            return Ok(true);
        }
        match self.sign_in_decl(rs, src).await {
            Ok(decl) => Ok(decl.is_some()),
            Err(e) if hplugin::error::is_cancelled(&e) => Err(e),
            Err(_) => Ok(false),
        }
    }

    /// `~/.heph/auth-state`, from the configured home or else `HOME`.
    pub fn sign_in_root(&self) -> anyhow::Result<PathBuf> {
        let home = match &self.cfg.user_home {
            Some(home) => Some(home.clone().into_os_string()),
            None => std::env::var_os("HOME"),
        };
        credential_state::state_root(home.as_deref())
    }

    fn sign_in_lock_dir(&self) -> anyhow::Result<PathBuf> {
        let home = match &self.cfg.user_home {
            Some(home) => Some(home.clone().into_os_string()),
            None => std::env::var_os("HOME"),
        };
        credential_state::state_lock_dir(home.as_deref())
    }

    /// The locks on sign-in states, one instance per engine.
    pub fn sign_in_locks(&self) -> anyhow::Result<&StateLocks> {
        if let Some(locks) = self.sign_in_locks.get() {
            return Ok(locks);
        }
        let locks = StateLocks::with_backend(self.cfg.lock_backend, self.sign_in_lock_dir()?);
        Ok(self.sign_in_locks.get_or_init(|| locks))
    }

    /// `src`'s sign-in and the state it keys, or `None` for a source that
    /// does not sign in itself.
    pub async fn source_sign_in(
        &self,
        rs: &RequestState,
        src: &SourceDecl,
    ) -> anyhow::Result<Option<SourceSignIn>> {
        let Some(decl) = self.sign_in_decl(rs, src).await? else {
            return Ok(None);
        };
        let component = src.component().unwrap_or_default();
        let state = SignInState::new(&self.sign_in_root()?, component, &decl.state)
            .with_context(|| format!("the sign-in state of `{component}`"))?;
        let plugin = component
            .split_once('.')
            .map_or(component, |(plugin, _)| plugin)
            .to_owned();
        Ok(Some(SourceSignIn {
            decl,
            state,
            plugin,
        }))
    }

    /// `state`'s generations (the session's and its scopes') as `rs` reads
    /// them: from disk the first time, and the same answer every time after,
    /// until a login or logout in this request. `None` is signed out.
    pub(crate) async fn sign_in_generation(
        &self,
        rs: &RequestState,
        state: &SignInState,
    ) -> anyhow::Result<Option<Generations>> {
        let cell = rs.data.sign_in_generations.cell(state.digest());
        let generation = cell
            .get_or_try_init(|| async {
                self.sign_in_generation_reads
                    .fetch_add(1, Ordering::Relaxed);
                let state = state.clone();
                hcore::blocking::run(move || state.generations()).await
            })
            .await
            .with_context(|| {
                format!(
                    "reading the sign-in generation in {}",
                    state.dir().display()
                )
            })?;
        Ok(generation.clone())
    }

    /// What `src`'s state says about `addr`'s sign-in, for `heph auth
    /// status`. `None` for a source that does not sign in itself, or whose
    /// state is signed out.
    ///
    /// The source reports its own part and its session's, and names its
    /// choices. The host answers each choice from the declaration or
    /// `choices.json`. A credential thus reports its own answer, never the
    /// one that the last sign-in to the shared state made.
    ///
    /// It has a probe's time limit, is dropped when `rs` is cancelled, and
    /// runs no command.
    pub async fn sign_in_status(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        src: &SourceDecl,
    ) -> anyhow::Result<Option<CredentialSignInStatus>> {
        let Some(sign_in) = self.source_sign_in(rs, src).await? else {
            return Ok(None);
        };
        if self.sign_in_generation(rs, &sign_in.state).await?.is_none() {
            return Ok(None);
        }
        let Some((component, kind)) = self.source_component(src)? else {
            return Ok(None);
        };
        let signer = kind.sign_in().ok_or_else(|| {
            anyhow::anyhow!(
                "credential source `{component}` declares a sign-in and implements none"
            )
        })?;
        let config = src.config()?;
        // A probe's context: it resolved no runner, so it runs no command.
        let runners = WalkRunners::default();
        let ctx = EngineSourceCtx {
            engine: self,
            rs,
            addr,
            source: src,
            runners: &runners,
            sign_in: Some(&sign_in),
        };
        let bound = super::PROBE_BOUND;
        let asked = guarded_source(component, || signer.status(&ctx, &config));
        let asked = async {
            tokio::time::timeout(bound, asked)
                .await
                .map_err(|_elapsed| {
                    anyhow::anyhow!(
                        "credential source `{component}` did not report its sign-in within {}s",
                        bound.as_secs()
                    )
                })?
                .with_context(|| format!("the sign-in status of `{component}`"))
        };
        let status = unless_cancelled(rs.ctoken(), asked).await?;

        let state = sign_in.state.clone();
        let slots = status.choices;
        let answered = hcore::blocking::run(move || -> anyhow::Result<_> {
            slots
                .into_iter()
                .map(|slot| {
                    let stored = match slot.declared {
                        Some(_) => None,
                        None => state.stored_choice(&slot.id, &slot.scope)?,
                    };
                    Ok((slot, stored))
                })
                .collect::<anyhow::Result<Vec<_>>>()
        })
        .await
        .with_context(|| format!("reading the stored choices of {addr}"))?;
        let mut selections = Vec::with_capacity(answered.len());
        let mut unchosen = Vec::new();
        for (slot, stored) in answered {
            match (slot.declared, stored) {
                (Some(value), _) => selections.push((
                    slot.id,
                    Chosen {
                        value,
                        from: ChoiceFrom::Declared,
                    },
                )),
                (None, Some(stored)) => selections.push((
                    slot.id,
                    Chosen {
                        value: stored.value,
                        from: stored.from,
                    },
                )),
                (None, None) => unchosen.push(slot.id),
            }
        }
        Ok(Some(CredentialSignInStatus {
            subject: status.subject,
            selections,
            unchosen,
            session: status.session,
            state_dir: sign_in.state.dir().to_path_buf(),
        }))
    }

    /// How many generations this engine read from disk.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sign_in_generation_reads_for_tests(&self) -> usize {
        self.sign_in_generation_reads.load(Ordering::Relaxed)
    }

    /// What a source that signs in itself adds to its store key: its state's
    /// session generation, and those of the scopes its declaration lists.
    /// `None` for every other source, whose key gets nothing extra. Signed
    /// out is an [`AuthRequiredError`], raised before any store lookup.
    pub(super) async fn signed_in_generation(
        &self,
        rs: &RequestState,
        addr: &Addr,
        source: &SourceDecl,
        sign_in: Option<&SourceSignIn>,
    ) -> anyhow::Result<Option<String>> {
        let Some(sign_in) = sign_in else {
            return Ok(None);
        };
        match self.sign_in_generation(rs, &sign_in.state).await? {
            Some(generations) => Ok(Some(generation_key(&generations, &sign_in.decl.scopes))),
            None => Err(AuthRequiredError {
                addr: addr.clone(),
                source: source.label(),
                login: Vec::new(),
                remember: false,
                reason: Some("not signed in".to_owned()),
            }
            .into()),
        }
    }

    /// The generation check of a probe: a signed-out state skips its source,
    /// and a sign-in repairs it.
    pub(super) async fn signed_out_skip(
        &self,
        rs: &RequestState,
        sign_in: Option<&SourceSignIn>,
    ) -> anyhow::Result<Option<Skip>> {
        let Some(sign_in) = sign_in else {
            return Ok(None);
        };
        Ok(self
            .sign_in_generation(rs, &sign_in.state)
            .await?
            .is_none()
            .then(|| Skip {
                reason: "not signed in".to_owned(),
                sign_in_repairs: true,
            }))
    }

    /// Remove every sign-in state of this user, each under its lock
    /// (`heph auth logout`). `on_wait` is told which state it waits for.
    pub async fn logout_sign_in_states(
        &self,
        rs: &RequestState,
        on_wait: impl FnMut(&str) + Send,
    ) -> anyhow::Result<credential_state::LoggedOutStates> {
        let root = self.sign_in_root()?;
        credential_state::logout_states(&root, self.sign_in_locks()?, on_wait, rs.ctoken()).await
    }

    /// Remove one sign-in state, under its lock (`heph auth logout <addr>`).
    /// The state is the session, not the credential, so this signs out every
    /// credential that signs in through it, in every checkout. `on_wait` is
    /// told when a login in progress holds the lock. `false` when it was
    /// signed out already.
    pub async fn logout_sign_in_state(
        &self,
        rs: &RequestState,
        state: &SignInState,
        on_wait: impl FnOnce() + Send,
    ) -> anyhow::Result<bool> {
        let removed =
            credential_state::logout_state(state, self.sign_in_locks()?, on_wait, rs.ctoken())
                .await?;
        // The generation this request read earlier is stale.
        rs.data.sign_in_generations.forget(state.digest());
        Ok(removed)
    }

    /// Sign in the source at `index` of `addr`'s chain through its own
    /// sign-in (`heph auth login`). This is the only place that makes a
    /// [`LoginContext`].
    ///
    /// **Re-check.** Without a flag in `req`, the source is checked again
    /// first, and the call stops if it applies. If the source's own command
    /// failed there, or its material had lapsed, the source is asked to
    /// `reauth`.
    ///
    /// **Lock.** The sign-in itself holds the state's lock from start to end,
    /// the human's time included. While the call waits for the lock, it says
    /// so to `terminal`.
    ///
    /// **State.** A state with no generation is signed out, whatever else it
    /// holds, so it is emptied first. `tmp/` is emptied before the sign-in
    /// and however it ends. The report goes to `meta.json`.
    ///
    /// **Generations.** They are bumped, and the credential forgotten, before
    /// the source's first state change. The same happens again however the
    /// call ends: success, error or cancel. The declared scopes' generations
    /// always move. The session's generation re-keys every credential on the
    /// state, and moves when the login may have changed whose session it is:
    /// it re-authenticated, started from signed out, ran an interactive
    /// command, or did not finish.
    pub async fn run_source_login(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &CredentialDef,
        index: usize,
        req: LoginRequest,
        terminal: &dyn LoginTerminal,
    ) -> anyhow::Result<SourceLogin> {
        let source = def.sources.get(index).ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: no source {} in its chain", index + 1)
        })?;
        let label = source.label();
        let Some((component, kind)) = self.source_component(source)? else {
            anyhow::bail!("credential {addr}: source {label} is not a component source");
        };
        let sign_in = self.source_sign_in(rs, source).await?.ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: source {label} does not sign in itself")
        })?;
        let signer = kind.sign_in().ok_or_else(|| {
            anyhow::anyhow!(
                "credential source `{component}` declares a sign-in and implements none"
            )
        })?;
        let config = source.config()?;
        // Build the tools before any lock is taken, so that no lock is held
        // during the build.
        let sandbox = if has_tools(source) {
            Some(
                self.kept_fetch_sandbox(rs, addr, source)
                    .await
                    .with_context(|| format!("prepare the tools of {addr}'s sign-in"))?,
            )
        } else {
            None
        };

        let def = Arc::new(def.clone());
        // Resolve this source and take its own credentials before the state's
        // lock, so that no lock is held while a flight of theirs is joined.
        // Under the lock, its commands run with these and nothing else.
        let commands = self
            .prepare_sign_in_commands(rs, addr, &def, index)
            .await
            .with_context(|| format!("prepare the sign-in of {addr} via {label}"))?;

        let state = &sign_in.state;
        let locks = self.sign_in_locks()?;
        let waiting = || {
            terminal.notice(&format!(
                "{addr}: waiting for another sign-in to the same session ({})",
                state.dir().display()
            ));
        };

        // Another sign-in that finished meanwhile does not prove that this
        // source applies, so the source itself is checked again, with a fresh
        // generation read.
        //
        // The re-check runs this source's flight, so it runs with the lock
        // *not* held. The lock is taken before it only to wait for a sign-in
        // in progress and to read the generation that one left. It is taken
        // again after the re-check. If the generation moved in between,
        // another sign-in finished and the answer is stale: check again, at
        // most `RECHECK_ROUNDS` times.
        let mut req = req;
        let locked = if req.reauth || req.rechoose {
            state.lock(locks, waiting, rs.ctoken()).await?
        } else {
            let mut rounds = 0usize;
            loop {
                let before = {
                    let _waited = state.lock(locks, waiting, rs.ctoken()).await?;
                    read_generation(state, &sign_in.decl.scopes).await?
                };
                rs.data.sign_in_generations.forget(state.digest());
                let checked = self.recheck(rs, addr, &def, index).await;
                let locked = state.lock(locks, waiting, rs.ctoken()).await?;
                if read_generation(state, &sign_in.decl.scopes).await? == before {
                    match checked {
                        Recheck::Applies => return Ok(SourceLogin::Applies),
                        // The source's own command failed on what the state
                        // holds, or returned material that had lapsed. So the
                        // session failed, although it can look fresh to the
                        // source (a token revoked at the portal). A probe's
                        // skip ("no role chosen") keeps `reauth` off: the
                        // session is fine, and a choice is missing.
                        Recheck::CommandFailed | Recheck::Lapsed => req.reauth = true,
                        Recheck::ProbeSkipped | Recheck::Failed => {}
                    }
                    break locked;
                }
                drop(locked);
                rounds = rounds.saturating_add(1);
                if rounds >= RECHECK_ROUNDS {
                    return Err(SignInRecheckRaced {
                        addr: addr.clone(),
                        rounds,
                    }
                    .into());
                }
            }
        };
        // From here every clone of the state carries the lock. Every blocking
        // job that writes the state takes a clone: the steps below, the
        // source's `state_write`, a stored choice. So the lock is released
        // when the last of them ends, not when this future is dropped. A
        // cancelled login keeps the lock until its last write has ended, and
        // no logout's rename or other login's wipe lands in between.
        //
        // Nothing that holds the lock waits on a flight or a permit. The
        // re-check above ran without it, and the commands below use what was
        // taken before it.
        let sign_in = SourceSignIn {
            state: sign_in.state.holding(locked),
            ..sign_in
        };
        let state = &sign_in.state;

        // Declared before the step that bumps the generation. Its state
        // clone carries the lock, so its drop runs under it.
        let mut rekey = RekeyOnExit {
            engine: self,
            rs,
            addr,
            state: state.clone(),
            armed: true,
        };
        let sweep = TmpSweep(state.clone());
        let prepared = state.clone();
        // The login's own scopes always re-key here. Every credential on the
        // state re-keys too when the login may change whose session it is: it
        // re-authenticates, or the state was signed out. An interactive
        // command may also change it. That is not known yet, so the command's
        // start and the end of the login bump the session for it.
        let scopes = sign_in.decl.scopes.clone();
        let reauth = req.reauth;
        let signed_out = hcore::blocking::run(move || -> anyhow::Result<bool> {
            let signed_out = prepared.generation()?.is_none();
            if signed_out {
                prepared.wipe_contents()?;
            }
            prepared.empty_tmp()?;
            prepared.bump(signed_out || reauth, &scopes)?;
            Ok(signed_out)
        })
        .await
        .with_context(|| format!("preparing the sign-in state of {addr}"))?;
        rs.data.sign_in_generations.forget(state.digest());
        self.forget_credential(addr)?;

        let ctx = EngineLoginCtx {
            inner: EngineSourceCtx {
                engine: self,
                rs,
                addr,
                source,
                runners: &commands.res.runners,
                sign_in: Some(&sign_in),
            },
            commands: CommandRun {
                fe: &commands.fe,
                addr,
                res: &commands.res,
                nested: &commands.nested,
                answers: &commands.answers,
                sign_in: true,
                token: rs.ctoken(),
            },
            sandbox: sandbox.as_deref(),
            terminal,
            turn: TerminalMutex::new(),
            rechoose: req.rechoose,
            refused: parking_lot::Mutex::new(None),
            interactive: AtomicBool::new(false),
        };
        let outcome = guarded_source(component, || signer.login(&ctx, &config, req)).await;
        // The login ends with the host's refusal, even when the source
        // ignored it. Only an in-process source can ignore one: a loaded
        // plugin's call has already ended with it.
        let outcome = match (outcome, ctx.refused.lock().take()) {
            (Err(e), _) if hcore::hmemoizer::find::<HostRefusal>(&e).is_some() => Err(e),
            (_, Some(refusal)) => Err(anyhow::Error::new(refusal)),
            (outcome, None) => outcome,
        };
        let report = outcome.with_context(|| format!("signing {addr} in via {label}"))?;

        let done = state.clone();
        let written = report.clone();
        // Read after `login` returned: every command it ran has ended.
        let session = reauth || signed_out || ctx.interactive.load(Ordering::Acquire);
        let scopes = sign_in.decl.scopes.clone();
        hcore::blocking::run(move || -> anyhow::Result<()> {
            done.bump(session, &scopes)?;
            done.write_meta(&written)
        })
        .await
        .with_context(|| format!("recording the sign-in of {addr}"))?;
        rekey.armed = false;
        rs.data.sign_in_generations.forget(state.digest());
        self.forget_credential(addr)?;
        drop(sweep);
        Ok(SourceLogin::SignedIn {
            report,
            state_dir: state.dir().to_path_buf(),
        })
    }

    /// Whether the source at `index` applies, and if not, why. It probes the
    /// source, resolves it and runs it (from the store, or through its
    /// flight). It resolves with the generation read afresh, and never uses
    /// the request's memoized walk. Call it with the state's lock *not* held:
    /// the run may join a flight.
    async fn recheck(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        index: usize,
    ) -> Recheck {
        let Some(source) = def.sources.get(index) else {
            return Recheck::Failed;
        };
        let crs = rs.with_parent(addr.clone());
        let runners = Arc::new(WalkRunners::default());
        match self.probe_source(&crs, addr, source, &runners).await {
            Ok(None) => {}
            Ok(Some(_)) => return Recheck::ProbeSkipped,
            Err(e) => {
                tracing::debug!(%addr, error = %format!("{e:#}"), "sign-in re-check: probe failed");
                return Recheck::Failed;
            }
        }
        let chain = Chain::root();
        let acquired = async {
            let res = Arc::new(
                self.resolve_source(&crs, addr, def, index, &chain, runners)
                    .await?,
            );
            let cell = self.credential_cache.cell(&addr.format(), chain.keys());
            self.run_resolution(&crs, &cell, addr, &res, Origin::Fetch)
                .await
        };
        match acquired.await {
            // Judged as a run judges it: if a run would not be handed the
            // material, the session failed and the source does not apply.
            Ok(acquired) => match self.judge_got(addr, def, acquired, self.wall_clock.now()) {
                Ok(_) => Recheck::Applies,
                Err(e) => {
                    tracing::debug!(%addr, error = %e, "sign-in re-check: material lapsed");
                    Recheck::Lapsed
                }
            },
            Err(e) => {
                tracing::debug!(%addr, error = %format!("{e:#}"), "sign-in re-check: acquire failed");
                // This type means that the host saw the source's command
                // fail, in process or in a loaded plugin. A network or IO
                // error of heph's own is not one.
                if hcore::hmemoizer::find::<AcquireFailed>(&e).is_some_and(|f| f.sign_in) {
                    Recheck::CommandFailed
                } else {
                    Recheck::Failed
                }
            }
        }
    }

    /// What a sign-in's own non-interactive commands run with. It resolves the
    /// source at `index`: it prepares the runner and resolves the source's own
    /// credentials, but neither reads nor keys the generation. Then it takes
    /// those credentials again. Call it before the state's lock is taken, so
    /// that it joins every flight with no lock held.
    async fn prepare_sign_in_commands(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &Addr,
        def: &Arc<CredentialDef>,
        index: usize,
    ) -> anyhow::Result<SignInCommands> {
        let source = def.sources.get(index).ok_or_else(|| {
            anyhow::anyhow!("credential {addr}: no source {} in its chain", index + 1)
        })?;
        let crs = rs.with_parent(addr.clone());
        let runners = Arc::new(WalkRunners::default());
        if let Some(runner) = source.runner() {
            let runner_addr = self.parse_credential_addr(runner, addr)?;
            runners
                .prepare(self, &crs, &runner_addr)
                .await
                .with_context(|| format!("resolve runner {runner_addr}"))?;
        }
        let res = self
            .resolve_source_keyed(
                &crs,
                addr,
                def,
                index,
                &Chain::root(),
                runners,
                GenerationKey::NotRead,
            )
            .await?;
        let nested = self.take_nested(&crs, addr, &res).await?;
        Ok(SignInCommands {
            fe: FlightEngine::of(self),
            res,
            nested,
            answers: Arc::default(),
        })
    }

    /// Spawn a sign-in command with the terminal's stdio and wait for it on
    /// a task of its own (a browser sign-in takes as long as the human).
    /// `cancel` stops it.
    pub(super) async fn spawn_login(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        program: &str,
        spec: hproc::proc_exec::Spec,
        declared: &BTreeSet<String>,
        runner_addr: Option<&Addr>,
        cancel: Arc<StdCancellationToken>,
    ) -> anyhow::Result<std::process::ExitStatus> {
        let wait = self
            .start_login(rs, program, spec, declared, runner_addr, cancel)
            .await?;
        finish_login(wait, program).await
    }

    /// Spawn a sign-in command, and return the task that waits for it. The
    /// task kills the command when `cancel` is cancelled, and outlives a
    /// caller that is dropped.
    ///
    /// The runner is resolved on `rs` and prepared here, because a sign-in
    /// belongs to no target's run.
    ///
    /// The command gets the CAs added to this machine. The variables in `declared`
    /// keep their values.
    async fn start_login(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        program: &str,
        mut spec: hproc::proc_exec::Spec,
        declared: &BTreeSet<String>,
        runner_addr: Option<&Addr>,
        cancel: Arc<StdCancellationToken>,
    ) -> anyhow::Result<LoginWait> {
        let prepared = match runner_addr {
            Some(a) => Some(
                self.prepare_runner(Arc::clone(rs), a)
                    .await
                    .with_context(|| format!("run {program}"))?,
            ),
            None => None,
        };
        CredentialCas::of(self)
            .add_to(&mut spec.env, declared, prepared.as_ref(), rs.ctoken())
            .await
            .with_context(|| format!("run {program}"))?;
        let runner_ref = match &prepared {
            Some(p) => hexecrunner::RunnerRef::prepared(p),
            None => hexecrunner::RunnerRef::local(),
        };
        let handle = hexecrunner::spawn(runner_ref, spec, rs.ctoken())
            .await
            .with_context(|| format!("run {program}"))?;
        Ok(handle.spawn_wait(cancel))
    }
}

/// The task waiting for a sign-in command.
type LoginWait = tokio::task::JoinHandle<std::io::Result<std::process::ExitStatus>>;

async fn finish_login(
    wait: impl std::future::Future<
        Output = Result<std::io::Result<std::process::ExitStatus>, tokio::task::JoinError>,
    >,
    program: &str,
) -> anyhow::Result<std::process::ExitStatus> {
    wait.await
        .context("the sign-in task panicked")?
        .with_context(|| format!("wait for {program}"))
}

/// An interactive command that holds the terminal. If this is dropped before
/// the command ended, it stops the command, and gives the terminal back only
/// once the command is gone. Otherwise the TUI would resume while the command
/// still reads the keyboard.
struct InteractiveRun {
    /// `None` once the command ended.
    wait: Option<LoginWait>,
    held: Option<Box<dyn Send>>,
    stop: StdCancellationToken,
}

impl InteractiveRun {
    /// Wait for the command to end, then give the terminal back.
    async fn finish(mut self, program: &str) -> anyhow::Result<std::process::ExitStatus> {
        let Some(wait) = self.wait.as_mut() else {
            anyhow::bail!("waited twice for {program}");
        };
        let ended = finish_login(wait, program).await;
        self.wait = None;
        ended
    }
}

impl Drop for InteractiveRun {
    fn drop(&mut self) {
        let Some(wait) = self.wait.take() else {
            return;
        };
        let held = self.held.take();
        // The waiting task kills the command on `stop`, and the terminal goes
        // back after that. Without a runtime there is nothing to wait on.
        self.stop.cancel();
        if wait.is_finished() {
            return;
        }
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ended = wait.await;
                drop(held);
            });
        }
    }
}

/// How many times a sign-in checks its source again, when each time another
/// sign-in moves the generation during the check.
const RECHECK_ROUNDS: usize = 3;

/// What `state`'s generations on disk add to the key of a source that
/// declares `scopes` ([`generation_key`]). `None` is signed out. This is a
/// plain file read, and takes no lock. A login to another scope of the same
/// session leaves the result unchanged, so it does not make a re-check stale.
async fn read_generation(state: &SignInState, scopes: &[String]) -> anyhow::Result<Option<String>> {
    let read = state.clone();
    let generations = hcore::blocking::run(move || read.generations())
        .await
        .with_context(|| {
            format!(
                "reading the sign-in generation in {}",
                state.dir().display()
            )
        })?;
    Ok(generations.map(|g| generation_key(&g, scopes)))
}

/// During every re-check of a sign-in's source, another sign-in to the same
/// state finished, so no answer was usable.
#[derive(Debug, thiserror::Error)]
#[error(
    "credential {addr}: another sign-in to the same session finished during each of {rounds} \
     re-checks of its source; sign in again once it is done"
)]
pub struct SignInRecheckRaced {
    pub addr: Addr,
    pub rounds: usize,
}

/// What a sign-in's own non-interactive commands run with, resolved and
/// taken before the state's lock ([`Engine::prepare_sign_in_commands`]).
struct SignInCommands {
    fe: FlightEngine,
    res: Resolution,
    nested: Vec<Acquired>,
    answers: Arc<NestedAnswers>,
}

/// What a re-check found: the source applies, or why it does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Recheck {
    Applies,
    /// The probe skipped it (signed out, a choice missing).
    ProbeSkipped,
    /// The acquire ran a command of the source's own, and it failed.
    CommandFailed,
    /// The acquire succeeded with material a run would not be handed
    /// (`CredentialLapsed`): the session behind it has ended.
    Lapsed,
    /// Anything else: a probe or acquire error of heph's own, or a source
    /// that needs tools first.
    Failed,
}

/// Bumps the generation again when a login does not succeed. A successful
/// login bumps it itself and disarms this.
///
/// During the login, a concurrent run can mint material under the interim
/// generation from the state as it was before (the previous person, the old
/// role). Without this second bump, that material would be served after the
/// failed or cancelled login.
///
/// A state with no generation (preparing it failed before the bump) stays
/// signed out. A SIGKILL skips this bump, which is a known limitation.
struct RekeyOnExit<'a> {
    engine: &'a Engine,
    rs: &'a RequestState,
    addr: &'a Addr,
    state: SignInState,
    armed: bool,
}

impl Drop for RekeyOnExit<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let dir = self.state.dir().display();
        match self.state.generation() {
            Ok(Some(_)) => {
                if let Err(e) = self.state.bump_generation() {
                    tracing::warn!(state = %dir, error = %format!("{e:#}"), "re-keying a sign-in state after a login that did not finish");
                }
            }
            Ok(None) => {}
            Err(e) => {
                tracing::warn!(state = %dir, error = %format!("{e:#}"), "reading a sign-in state's generation after a login that did not finish");
            }
        }
        self.rs.data.sign_in_generations.forget(self.state.digest());
        if let Err(e) = self.engine.forget_credential(self.addr) {
            tracing::warn!(addr = %self.addr, error = %format!("{e:#}"), "forgetting a credential after a login that did not finish");
        }
    }
}

/// Empties a state's `tmp/` when dropped: however a login ends, by error,
/// cancel or panic.
struct TmpSweep(SignInState);

impl Drop for TmpSweep {
    fn drop(&mut self) {
        if let Err(e) = self.0.empty_tmp() {
            tracing::warn!(state = %self.0.dir().display(), error = %format!("{e:#}"), "emptying a sign-in state's tmp/");
        }
    }
}

/// The context a source signs in with: everything its acquire has, plus the
/// terminal and the choice policy. Made only by
/// [`Engine::run_source_login`].
struct EngineLoginCtx<'a> {
    /// The source's root, environment, kinds and state.
    inner: EngineSourceCtx<'a>,
    /// Runs its non-interactive commands with what was resolved before the
    /// lock. They have no flight entry and no permit, and their helper
    /// refreshes nothing.
    commands: CommandRun<'a>,
    sandbox: Option<&'a KeptSandbox>,
    terminal: &'a dyn LoginTerminal,
    /// The one terminal, shared by the interactive commands and the
    /// choices of this login.
    turn: TerminalMutex,
    rechoose: bool,
    /// The first refusal that any call of this login returned. The login ends
    /// with it, even when the source ignores it.
    refused: parking_lot::Mutex<Option<HostRefusal>>,
    /// Set, and the session's generation moved, before the first interactive
    /// command starts. The human may sign in as someone else, so the login
    /// re-keys every credential on the state, not only its own scopes'.
    interactive: AtomicBool,
}

/// Refuse a choice in a scope that `sign_in`'s declaration does not list. The
/// credential's key would not hold that scope, so a changed choice would not
/// re-key its material.
#[expect(clippy::result_large_err, reason = "a refusal is the cold path")]
pub(crate) fn check_declared_scope(sign_in: &SourceSignIn, scope: &str) -> Result<(), HostRefusal> {
    if sign_in.decl.scopes.iter().any(|s| s == scope) {
        return Ok(());
    }
    Err(HostRefusal::Choice {
        reason: format!(
            "choice scope `{}` refused: the source's sign-in declares {}",
            hplugin::credential::sign_in::escape_control(scope),
            if sign_in.decl.scopes.is_empty() {
                "no scope".to_owned()
            } else {
                format!("only {}", sign_in.decl.scopes.join(", "))
            }
        ),
    })
}

impl EngineLoginCtx<'_> {
    fn sign_in(&self) -> anyhow::Result<&SourceSignIn> {
        self.inner
            .sign_in
            .ok_or_else(|| anyhow::anyhow!("a sign-in context without a sign-in"))
    }

    /// Returns `out`, and records a refusal in it.
    fn noted<T>(&self, out: anyhow::Result<T>) -> anyhow::Result<T> {
        if let Err(e) = &out
            && let Some(refusal) = hcore::hmemoizer::find::<HostRefusal>(e)
        {
            self.refused.lock().get_or_insert_with(|| refusal.clone());
        }
        out
    }
}

#[async_trait::async_trait]
impl SourceContext for EngineLoginCtx<'_> {
    fn root(&self) -> &Path {
        self.inner.root()
    }

    fn env_lookup(&self) -> Arc<dyn EnvLookup> {
        self.inner.env_lookup()
    }

    fn kinds(&self) -> &[MaterialKindDecl] {
        self.inner.kinds()
    }

    async fn resolves(
        &self,
        program: &str,
        runner: Option<&str>,
    ) -> anyhow::Result<Option<String>> {
        self.commands
            .resolves(self.inner.source, program, runner)
            .await
    }

    async fn run_command(&self, mut req: CommandRequest) -> anyhow::Result<CommandOutput> {
        // The transport settings that the declaration passes through, as a
        // flight's command gets them. The command's own `env` wins.
        add_pass_env(&mut req.env, &self.sign_in()?.decl.pass_env, |name| {
            std::env::var_os(name)
        });
        let stdout = Engine::run_flight_command(self.commands, self.inner.source, req).await?;
        Ok(CommandOutput { stdout })
    }

    fn state_dir(&self) -> Option<&Path> {
        self.inner.state_dir()
    }

    async fn state_read(&self, rel: &str) -> anyhow::Result<Option<Vec<u8>>> {
        self.noted(self.inner.state_read(rel).await)
    }

    async fn state_write(&self, rel: &str, bytes: &[u8]) -> anyhow::Result<()> {
        self.noted(self.inner.state_write(rel, bytes).await)
    }

    async fn state_remove(&self, rel: &str) -> anyhow::Result<()> {
        self.noted(self.inner.state_remove(rel).await)
    }

    async fn choice(&self, id: &str, scope: &str) -> anyhow::Result<Option<String>> {
        self.noted(self.inner.choice(id, scope).await)
    }
}

#[async_trait::async_trait]
impl LoginContext for EngineLoginCtx<'_> {
    async fn run_interactive(&self, req: CommandRequest) -> anyhow::Result<CommandExit> {
        let sign_in = self.sign_in()?;
        let engine = self.inner.engine;
        let (rs, addr) = (self.inner.rs, self.inner.addr);
        let CommandRequest {
            argv,
            env: own_env,
            runner,
            timeout,
        } = req;
        let (program, args) = argv
            .split_first()
            .ok_or_else(|| anyhow::anyhow!("empty sign-in command"))?;
        let runner_addr = runner
            .as_deref()
            .map(|r| engine.parse_credential_addr(r, addr))
            .transpose()?;
        let mut env = login_env(
            acquire_base_env(),
            self.sandbox.map_or(&[][..], KeptSandbox::env),
            &sign_in.decl.pass_env,
            &own_env,
            host_var,
        );
        let mut declared = declared_names(self.sandbox, &own_env);
        let passed = sign_in.decl.pass_env.iter();
        declared.extend(passed.filter(|k| host_var(k).is_some()).cloned());
        if let Some(sb) = self.sandbox {
            set_tools_path(&mut env, sb)?;
        }
        let program_path = command_program(self.sandbox, runner_addr.is_some(), program)
            .with_context(|| format!("credential {addr}: the sign-in command"))?;
        // A stray write lands in the state, never in the workspace. The
        // generation written before `login` made the directory.
        let cwd = sign_in.state.dir().to_path_buf();
        let tty = self.terminal.is_terminal();
        // Always heph's stderr, never its stdout, so that `--json` stdout stays
        // JSON. A terminal on stdin and stderr says nothing about stdout. The
        // device code reaches whoever reads stderr, which is the terminal
        // when there is one.
        let stdout = {
            use std::os::fd::AsFd as _;
            hproc::proc_exec::StdioSpec::Fd(
                std::io::stderr()
                    .as_fd()
                    .try_clone_to_owned()
                    .context("duplicating stderr for a sign-in command")?,
            )
        };
        let spec = hproc::proc_exec::Spec {
            program: program_path,
            args: args.iter().map(OsString::from).collect(),
            env,
            cwd,
            stdin: if tty {
                hproc::proc_exec::StdioSpec::Inherit
            } else {
                hproc::proc_exec::StdioSpec::Null
            },
            stdout,
            stderr: hproc::proc_exec::StdioSpec::Inherit,
            setsid: false,
            ctty: false,
        };

        let _turn = self.turn.turn().await;
        let held = self.terminal.hold(Hold::Input).await;
        // Re-key every credential on the state before the command can sign
        // anyone in, as a login that re-authenticates does at its start.
        // Without this, a login killed during the command would leave
        // material of the previous session served under the current
        // generation. The end of the login moves the generation again. This
        // login holds the state's lock, and the write takes no other.
        if !self.interactive.swap(true, Ordering::AcqRel) {
            let state = sign_in.state.clone();
            hcore::blocking::run(move || state.bump_generation())
                .await
                .with_context(|| format!("re-keying {addr}'s sign-in state"))?;
            rs.data.sign_in_generations.forget(sign_in.state.digest());
        }
        let stop = StdCancellationToken::new();
        let _watchdog = crate::engine::run_timeout::AbortOnDrop(tokio::spawn(enclose::enclose!(
            (rs.ctoken() => parent, stop => token) async move {
                tokio::select! {
                    biased;
                    () = parent.cancelled() => token.cancel(),
                    () = tokio::time::sleep(timeout) => token.cancel_timed_out(),
                }
            }
        )));
        let status = match engine
            .start_login(
                rs,
                program,
                spec,
                &declared,
                runner_addr.as_ref(),
                Arc::new(stop.clone()),
            )
            .await
        {
            Ok(wait) => {
                // If this is dropped during the command, it stops the command
                // before the terminal goes back.
                let run = InteractiveRun {
                    wait: Some(wait),
                    held: Some(held),
                    stop: stop.clone(),
                };
                run.finish(program).await
            }
            Err(e) => Err(e),
        };
        if stop.timed_out() {
            return Ok(CommandExit::TimedOut(timeout));
        }
        if rs.ctoken().is_cancelled() {
            return Err(anyhow::Error::new(CancelledError));
        }
        let exit = CommandExit::of(status?).unwrap_or(CommandExit::Code(0));
        // Ctrl-C goes to the command while it holds the terminal. It ends by
        // the signal, or exits 128 + SIGINT as shells do. That is a cancelled
        // login (exit 130), not a failed command.
        if ended_by_ctrl_c(exit) {
            return Err(anyhow::Error::new(CancelledError));
        }
        Ok(exit)
    }

    async fn choose(&self, req: ChoiceRequest) -> anyhow::Result<Chosen> {
        let sign_in = self.sign_in()?;
        self.noted(check_declared_scope(sign_in, &req.scope).map_err(anyhow::Error::new))?;
        let turn = self.turn.turn().await;
        let addr = self.inner.addr.format();
        let env = host_var;
        let cx = ChoiceContext {
            addr: &addr,
            plugin: &sign_in.plugin,
            state: &sign_in.state,
            rechoose: self.rechoose,
            env: &env,
            terminal: self.terminal,
            ctoken: self.inner.rs.ctoken(),
        };
        self.noted(credential_state::choose(&cx, &turn, &req).await)
    }
}

#[cfg(test)]
#[path = "credential_sign_in_tests.rs"]
mod tests;
