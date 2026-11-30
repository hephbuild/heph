use crate::driver::outputartifact::{
    Content as OaContent, ContentFile, ContentPath, ContentRaw, OutputArtifact,
    Type as ArtifactType,
};
use hmodel::htaddr::Addr;
use std::fmt;

#[derive(Debug, Clone)]
pub struct TargetNotFoundError {
    pub addr: Addr,
}

impl fmt::Display for TargetNotFoundError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "target not found: {}", self.addr.format())
    }
}

impl std::error::Error for TargetNotFoundError {}

/// Returned the instant a request's cancellation token is observed set, so a
/// cancelled build stops resolving and executing new targets immediately
/// rather than draining the entire matched set. Callers match on this to
/// suppress it from the "N targets failed" tally.
#[derive(Debug, Clone)]
pub struct CancelledError;

impl fmt::Display for CancelledError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "cancelled")
    }
}

impl std::error::Error for CancelledError {}

/// Whether `e` is a cancel: every failure it carries is a `CancelledError`
/// (U39). A `CancelledError` anywhere on its chain counts, a
/// `.context(CancelledError)` over a stopped run's own error included, and
/// so does an aggregate whose members all are; an aggregate holding a cancel
/// beside a genuine failure (a sibling `--fail-fast` stopped) is not. The one
/// rule for the recorded fate, the exit code and every walk that stops on a
/// cancel ([`hcore::hmemoizer::only`]).
pub fn is_cancelled(e: &anyhow::Error) -> bool {
    hcore::hmemoizer::only::<CancelledError>(e)
}

/// A hash-only request reached a target it would have had to *build* to answer.
///
/// Hash-only requests exist to re-read the tree from inside an in-flight
/// resolution (the in_place write-back guard and the fixpoint recompute). They
/// are forbidden from taking the exclusive per-addr result lock, because the
/// request they are nested inside is already holding riding **read** guards that
/// it will not release until the nested call returns — so a write acquire is a
/// self-deadlock, not contention.
///
/// So a cache miss under such a request answers "unknown" instead of building.
/// Callers decide what that means: the fixpoint recompute skips (it is an
/// optimization), the write-back guard refuses to write (it cannot confirm).
#[derive(Debug, Clone)]
pub struct HashUnknownError {
    pub addr: Addr,
}

impl fmt::Display for HashUnknownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is not cached at its current inputs, and this hash-only resolution may not build it",
            self.addr.format()
        )
    }
}

impl std::error::Error for HashUnknownError {}

/// A revision this request had already resolved changed or disappeared while
/// nothing in the request was holding it.
///
/// A request keeps a revision's read lock only while artifacts of it are alive.
/// Between two uses the read can lapse, and another `heph` may then `clean` the
/// revision or `--force` a rebuild of it. When the request needs the revision
/// again it re-acquires the read and checks the on-disk manifest still carries
/// the hashouts it already handed out (and that dependents may already have
/// folded into their own keys). If it does not, handing the memoized artifacts
/// out would mean dangling blobs or bytes that disagree with those hashouts, so
/// the resolution fails with this instead. Re-running resolves afresh.
#[derive(Debug, Clone)]
pub struct RevisionChangedError {
    pub addr: Addr,
    pub hashin: String,
}

impl fmt::Display for RevisionChangedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}: its cached output (revision {}) changed or was removed by another heph \
             process while this build was using it; re-run",
            self.addr.format(),
            self.hashin
        )
    }
}

impl std::error::Error for RevisionChangedError {}

/// How many group members the `--shell` diagnostic lists before eliding.
const SHELL_MEMBERS_SHOWN: usize = 5;

/// `--shell` was refused: the request does not resolve to a single executing
/// target (a multi-target selection, or a transparent group that is not an
/// alias for one target — including a group named directly by
/// `--shell=ADDR`, which never executes and so has no sandbox to enter), or
/// it does, but there is no terminal to hand it to.
///
/// A property of the *request*, not a failure of any target: nothing ran, and
/// nothing was going to. So `classify_failure` propagates it unchanged rather
/// than recording it against whichever frame happened to raise it — a nested
/// group would otherwise render the same user error as a failed-target box for
/// a group that never executed.
///
/// The fields stay structured so a caller can render or serialize them; the
/// `Display` is the human-facing form and always names the next command to run,
/// so the message is recoverable on its own by a human or an agent. The action
/// it names is `--shell=<addr>`, which is the form that actually resolves the
/// ambiguity being reported: it keeps the run the user asked for and only says
/// which of its targets gets the terminal.
#[derive(Debug, Clone)]
pub enum ShellNeedsSingleTarget {
    /// A query or label/package matcher that selects more than one target.
    Selection {
        /// The selection as the user wrote it.
        query: String,
    },
    /// A transparent group whose inputs are not exactly one distinct member, or
    /// any group named directly by `--shell=ADDR`.
    Group {
        addr: Addr,
        /// The group's distinct members, in declaration order.
        members: Vec<Addr>,
    },
    /// `addr` is a single target — the shape is fine — but this run has
    /// nothing to attach a shell to: no tty (CI, a redirected stdin/stdout),
    /// or a client that never offered one.
    NotInteractive { addr: Addr },
}

impl fmt::Display for ShellNeedsSingleTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Selection { query } => write!(
                f,
                "--shell needs exactly one target; {query} selects many\
                 \n  name the one to shell into: heph run --shell=<address> {query}\
                 \n  try: heph query {query}"
            ),
            Self::Group { addr, members } => {
                let n = members.len();
                write!(
                    f,
                    "--shell needs exactly one target; {} is a group with {n} member{}",
                    addr.format(),
                    if n == 1 { "" } else { "s" }
                )?;
                let Some(first) = members.first() else {
                    // No member to name, so the action has to be discovery. Every
                    // `try:` line in this error is runnable verbatim — a template
                    // there is a command an agent will execute for real.
                    return write!(
                        f,
                        "\n  the group is empty — there is nothing to shell into\
                         \n  try: heph query //{}",
                        addr.package
                    );
                };
                f.write_str("\n  members: ")?;
                for (i, member) in members.iter().take(SHELL_MEMBERS_SHOWN).enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    f.write_str(&member.format())?;
                }
                let rest = n.saturating_sub(SHELL_MEMBERS_SHOWN);
                if rest > 0 {
                    write!(f, " … and {rest} more")?;
                }
                write!(
                    f,
                    "\n  name the member to shell into — {1} still builds as asked\
                     \n  try: heph run --shell={0} {1}",
                    first.format(),
                    addr.format()
                )
            }
            Self::NotInteractive { addr } => write!(
                f,
                "--shell needs a terminal to attach to; {} would run in a \
                 non-interactive session (CI, a redirected stdin/stdout, or --no-tui)\n  \
                 try: run `heph run --shell {}` from an interactive terminal",
                addr.format(),
                addr.format(),
            ),
        }
    }
}

impl std::error::Error for ShellNeedsSingleTarget {}

#[derive(Debug, Clone)]
pub struct CycleError {
    pub from: Addr,
    pub to: Addr,
}

impl fmt::Display for CycleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "cyclic dependency detected: {} → {}",
            self.from.format(),
            self.to.format()
        )
    }
}

impl std::error::Error for CycleError {}

/// Lives next to the error walker, which visits its members.
pub use hcore::hmemoizer::MultiError;

/// Lightweight propagation marker meaning "I failed only because a dependency
/// failed." Propagates UP the graph and is **never** rendered. It NEVER wraps a
/// cause — collateral hops replace their incoming error with a fresh
/// `UpstreamFailed`, keeping chain depth O(1) on any graph. `root` identifies the
/// culprit whose `TargetFailure` is recorded in the registry.
#[derive(Debug, Clone)]
pub struct UpstreamFailed {
    pub root: Culprit,
}

impl fmt::Display for UpstreamFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "dependency failed (root: {})", self.root)
    }
}

impl std::error::Error for UpstreamFailed {}

/// What a failure is recorded against: the one thing that is actually wrong.
///
/// A target whose own spec, def or run failed, or that declared a dependency
/// that does not exist, is a [`Culprit::Target`]. A BUILD (or `.bzl`) file
/// that did not evaluate is a [`Culprit::File`]: none of its targets was ever
/// defined, so none of them is to blame. The file is the workspace-relative
/// path, and it never goes into an [`Addr`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Culprit {
    Target(Addr),
    File(std::sync::Arc<str>),
}

impl Culprit {
    /// The target, for a target culprit.
    pub fn target(&self) -> Option<&Addr> {
        match self {
            Self::Target(addr) => Some(addr),
            Self::File(_) => None,
        }
    }

    /// The workspace-relative path, for a file culprit.
    pub fn file(&self) -> Option<&str> {
        match self {
            Self::Target(_) => None,
            Self::File(file) => Some(file),
        }
    }
}

impl From<Addr> for Culprit {
    fn from(addr: Addr) -> Self {
        Self::Target(addr)
    }
}

impl fmt::Display for Culprit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Target(addr) => write!(f, "{}", addr.format()),
            Self::File(file) => f.write_str(file),
        }
    }
}

/// Context: `declarer` was resolving `input`'s def, named by its option
/// `origin_id` (deps, tools, a runner, a group member, …), and the def failed.
///
/// A context, holding no error: `downcast_chain_ref` looks through contexts
/// and the memoizer's shared wrapper, never into a struct's field, so a
/// `source` field would hide a `CancelledError` or `CycleError` beneath it.
/// The failure classifier blames the innermost such frame's `input` (or a
/// deeper `get spec:`/`get_def:` [`StageFrame`]'s address), never the
/// declarer.
///
/// Data riding the chain, not text: its `Display` is empty, as
/// [`FileEvalFailed`]'s is. `origin_id` is the declarer's internal option
/// id (`dep||0`), never shown to a user, and the edge it records is the
/// failure's path (`reached by:`), which the record carries typed. The
/// classifier reads the fields.
///
/// [`StageFrame`]: crate::diagnostic::StageFrame
#[derive(Debug, Clone)]
pub struct InputDefFailed {
    pub input: Addr,
    pub declarer: Addr,
    pub origin_id: String,
}

impl fmt::Display for InputDefFailed {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for InputDefFailed {}

/// Context over a [`TargetNotFoundError`]: `declarer` names `dep` in
/// `origin_id`, and no provider defines a target `dep` (every one was
/// asked). The declarer is the culprit.
///
/// Raised at a site that resolves a declared ref only when the not-found
/// names that very ref (output group aside): a not-found for a deeper
/// address passes through and is blamed where *that* ref is declared. The
/// `TargetNotFoundError` stays underneath, downcastable; its words are this
/// frame's, so a rendered message leaves that frame out
/// ([`MissingDep::says`]).
#[derive(Debug, Clone)]
pub struct MissingDep {
    pub dep: Addr,
    pub declarer: Addr,
    pub origin_id: String,
    /// The target that declared `dep` is not known, and `declarer` is not
    /// it: `dep` reached `declarer` merged from a dependency's `transitive`,
    /// and the request resolved `declarer` (or a target between it and the
    /// declaration) while a query inspected candidates, which records no
    /// dependency edges to follow back. `declarer` is then the target `dep`
    /// was merged into.
    pub declarer_untracked: bool,
}

impl fmt::Display for MissingDep {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.declarer_untracked {
            let (consumer, dep) = (self.declarer.format(), self.dep.format());
            return write!(
                f,
                "{consumer} inherits {dep} from a dependency's `{}`, and {dep} does not \
                 exist; the target that declares it is not tracked, because {consumer} \
                 was resolved while a query inspected candidates",
                self.origin_id,
            );
        }
        // Until targets carry their source location, the package is the
        // closest the message can point to: the BUILD file that declares it.
        let pkg = self.declarer.package.as_str();
        write!(
            f,
            "{} depends on {}, which no provider defines (`{}`, declared in ",
            self.declarer.format(),
            self.dep.format(),
            self.origin_id,
        )?;
        if pkg.is_empty() {
            f.write_str("the BUILD file at the workspace root)")
        } else {
            write!(f, "the BUILD file in {pkg}/)")
        }
    }
}

impl std::error::Error for MissingDep {}

impl MissingDep {
    /// Whether `e` is a not-found of `dep` itself, as a site resolving the
    /// ref `dep` must check before raising a [`MissingDep`]. A not-found for
    /// any other address (`//p:a` while resolving `//p:ab`, a dep of `dep`)
    /// is not.
    pub fn names(e: &anyhow::Error, dep: &Addr) -> bool {
        hcore::hmemoizer::downcast_chain_ref::<TargetNotFoundError>(e)
            .is_some_and(|nf| nf.addr == *dep)
    }

    /// Whether `f`, a frame of `e`, is the not-found a [`MissingDep`] on
    /// `e` already says: a [`TargetNotFoundError`] of that very `dep`. A
    /// renderer leaves such a frame out, by its type; it stays on the
    /// chain, downcastable. A not-found of any other address is its own.
    ///
    /// The frames are `e`'s as [`hcore::hmemoizer::frames`] walks them (an
    /// aggregate's members are not entered), and a not-found holds no
    /// source, so a `MissingDep` among them is above it.
    pub fn says(e: &anyhow::Error, f: &hcore::hmemoizer::ErrorFrame<'_>) -> bool {
        f.downcast_ref::<TargetNotFoundError>().is_some_and(|nf| {
            hcore::hmemoizer::frames(e)
                .iter()
                .any(|g| g.downcast_ref::<Self>().is_some_and(|m| m.dep == nf.addr))
        })
    }

    /// `e` with a [`MissingDep`] when it is a not-found of `dep`, else `e` as
    /// `otherwise` wraps it (a context, or a [`StageFrame`] through
    /// [`with_stage`](crate::diagnostic::with_stage)).
    ///
    /// [`StageFrame`]: crate::diagnostic::StageFrame
    pub fn wrap_or(
        e: anyhow::Error,
        dep: &Addr,
        declarer: &Addr,
        origin_id: impl FnOnce() -> String,
        otherwise: impl FnOnce(anyhow::Error) -> anyhow::Error,
    ) -> anyhow::Error {
        if Self::names(&e, dep) {
            return e.context(Self {
                dep: dep.clone(),
                declarer: declarer.clone(),
                origin_id: origin_id(),
                declarer_untracked: false,
            });
        }
        otherwise(e)
    }

    /// A merged transitive `dep` of `consumer` that does not exist, whose
    /// declarer the request did not track ([`MissingDep::declarer_untracked`]).
    pub fn untracked(dep: &Addr, consumer: &Addr, origin_id: String) -> Self {
        Self {
            dep: dep.clone(),
            declarer: consumer.clone(),
            origin_id,
            declarer_untracked: true,
        }
    }
}

/// Context: the evaluation of this file failed. `file` is workspace-relative.
///
/// Data riding the chain, not text: its `Display` is empty, so the message
/// reads as the file's own [`Diagnostic`](crate::diagnostic::Diagnostic)
/// does (which already names the file, workspace-relative).
///
/// A file that loads a broken file adds none of its own, so the one
/// `FileEvalFailed` on a chain is the innermost: the file that is actually
/// broken.
#[derive(Debug, Clone)]
pub struct FileEvalFailed {
    pub file: std::sync::Arc<str>,
}

impl fmt::Display for FileEvalFailed {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for FileEvalFailed {}

/// A target's own process exited non-zero. Carries the exit status only: the
/// process's log rides the same error as a [`FailureArtifacts`] context (see
/// [`ProcessFailed::from_output`] and [`with_failure_artifacts`]), which the
/// diagnostic reads the last N lines of on demand. Surfaced as the `source` of
/// a [`TargetFailure`].
///
/// `status` is the human text (std's `ExitStatus` display, which is not a
/// contract and must never be parsed); `exit` is the same status as data, for
/// a caller that mirrors it (an entrypoint's code becomes heph's exit code, its
/// signal is re-raised). `None` when the driver did not report one — every
/// driver before the field existed, and a failure that is not a child's exit.
///
/// `#[non_exhaustive]`: built with [`ProcessFailed::new`] outside this crate,
/// so a later field is not a source break.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ProcessFailed {
    pub status: String,
    pub exit: Option<Exit>,
}

impl fmt::Display for ProcessFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "process exited with status: {}", self.status)
    }
}

impl std::error::Error for ProcessFailed {}

pub use hcore::process::Exit;

/// A run failure that crossed the plugin seam with a structured exit status
/// ([`ProcessFailed::exit`] on the plugin's side).
///
/// The wire carries the failure (`RunFailure`) as its rendered message, the
/// status and the failure's artifacts, so the host does not rebuild the
/// plugin's [`ProcessFailed`]: its `status` text is already folded into the
/// message, which is shown unchanged. The artifacts are rebuilt as the same
/// [`FailureArtifacts`] context they were on the plugin's side. The status
/// stays readable through [`process_exit`].
///
/// `#[non_exhaustive]`: built with [`RemoteProcessFailed::new`] outside this
/// crate, so a later field is not a source break.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RemoteProcessFailed {
    pub message: String,
    pub exit: Exit,
}

impl RemoteProcessFailed {
    pub fn new(message: String, exit: Exit) -> Self {
        Self { message, exit }
    }
}

impl ProcessFailed {
    pub fn new(status: impl Into<String>, exit: Option<Exit>) -> Self {
        Self {
            status: status.into(),
            exit,
        }
    }

    /// The failure of a child that exited with `status`.
    pub fn from_status(status: std::process::ExitStatus) -> Self {
        Self::new(status.to_string(), Exit::from_std(status))
    }

    /// The failure of a child whose output was captured whole rather than
    /// streamed: appends its stdout then stderr to `log_path` (the target's
    /// `log.txt`) and returns the failure with that log attached as a `Log`
    /// [`FailureArtifacts`] entry, so the output is rendered as the target's
    /// log tail instead of being pasted into the message.
    ///
    /// The log is best-effort: if it cannot be written, the output is attached
    /// inline (`Content::Raw`) instead, so it is not lost.
    pub fn from_output(log_path: &std::path::Path, output: &std::process::Output) -> anyhow::Error {
        use std::io::Write as _;
        let written = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .and_then(|mut f| {
                f.write_all(&output.stdout)?;
                f.write_all(&output.stderr)
            });
        let log = match written.ok().and_then(|()| log_file_artifact(log_path)) {
            Some(log) => log,
            None => {
                let mut data = Vec::with_capacity(output.stdout.len() + output.stderr.len());
                data.extend_from_slice(&output.stdout);
                data.extend_from_slice(&output.stderr);
                log_artifact(OaContent::Raw(ContentRaw {
                    data,
                    path: LOG_NAME.to_string(),
                    x: false,
                }))
            }
        };
        with_failure_artifacts(
            anyhow::Error::new(Self::from_status(output.status)),
            vec![log],
        )
    }

    /// [`from_output`](Self::from_output) for a driver that has the run's
    /// request: under [`RunRequest::log_capture`] the output goes to the run's
    /// own log — stdout to `req.stdout`, stderr to `req.stderr`, where the
    /// host scrubs and stores it — and the failure carries no `Log` artifact.
    /// Otherwise it is `from_output(log_path, output)`, whose log (a file, or
    /// inline bytes when the file cannot be written) the host scrubs like any
    /// returned `Log` artifact.
    ///
    /// A write to the request's writers that fails falls back to an inline
    /// `Log` artifact holding the whole output, so the output is not lost.
    pub async fn from_run_output(
        req: &mut crate::driver::RunRequest<'_, '_>,
        log_path: &std::path::Path,
        output: &std::process::Output,
    ) -> anyhow::Error {
        use tokio::io::AsyncWriteExt as _;
        if !req.log_capture {
            return Self::from_output(log_path, output);
        }
        let mut streamed = true;
        for (writer, bytes) in [
            (req.stdout.as_deref_mut(), &output.stdout),
            (req.stderr.as_deref_mut(), &output.stderr),
        ] {
            if bytes.is_empty() {
                continue;
            }
            let Some(w) = writer else {
                streamed = false;
                break;
            };
            let wrote = match w.write_all(bytes).await {
                Ok(()) => w.flush().await,
                Err(e) => Err(e),
            };
            if wrote.is_err() {
                streamed = false;
                break;
            }
        }
        let err = anyhow::Error::new(Self::from_status(output.status));
        if streamed {
            return err;
        }
        let mut data = Vec::with_capacity(output.stdout.len() + output.stderr.len());
        data.extend_from_slice(&output.stdout);
        data.extend_from_slice(&output.stderr);
        with_failure_artifacts(
            err,
            vec![log_artifact(OaContent::Raw(ContentRaw {
                data,
                path: LOG_NAME.to_string(),
                x: false,
            }))],
        )
    }
}

/// The name a run's log artifact has: the target's `log.txt`.
const LOG_NAME: &str = "log.txt";

fn log_artifact(content: OaContent) -> OutputArtifact {
    OutputArtifact {
        group: String::new(),
        name: LOG_NAME.to_string(),
        r#type: ArtifactType::Log,
        content,
        hashout: String::new(),
    }
}

/// The `Log` artifact for the run log at `path` (normally `<sandbox>/log.txt`),
/// for a driver to attach to its failure with [`with_failure_artifacts`].
/// `None` when the path is not UTF-8, which an artifact cannot name.
pub fn log_file_artifact(path: &std::path::Path) -> Option<OutputArtifact> {
    Some(log_artifact(OaContent::File(ContentFile {
        source_path: path.to_str()?.to_string(),
        out_path: LOG_NAME.to_string(),
        x: false,
        // The log lives in the sandbox: never a durable workspace file.
        passthrough: false,
    })))
}

/// What a failed run left behind for the diagnostic — normally its `Log`
/// artifact — riding the error as a context.
///
/// Data, not a cause: its `Display` is empty, and every renderer of a chain
/// (`hcore::hmemoizer::write_chain`, the CLI's cause chain) skips an empty
/// frame. Attach it with [`with_failure_artifacts`] and read it with
/// [`failure_artifacts`]; a plain `err.chain().find_map(downcast_ref)` never
/// finds a context.
pub struct FailureArtifacts(pub Vec<OutputArtifact>);

impl fmt::Debug for FailureArtifacts {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.0
                    .iter()
                    .map(|a| (a.group.as_str(), a.name.as_str(), &a.r#type)),
            )
            .finish()
    }
}

impl fmt::Display for FailureArtifacts {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for FailureArtifacts {}

/// Attach `artifacts` to `err` as a [`FailureArtifacts`] context.
///
/// Merges with the artifacts already on the chain: one with the same path
/// (`group` and `name`) as a new one is replaced — the outermost attachment is
/// authoritative — and the rest are kept after the new ones.
pub fn with_failure_artifacts(err: anyhow::Error, artifacts: Vec<OutputArtifact>) -> anyhow::Error {
    if artifacts.is_empty() {
        return err;
    }
    let merged = merge_artifacts(artifacts, failure_artifacts(&err).map(|p| p.0.as_slice()));
    err.context(FailureArtifacts(merged))
}

/// `new`, then each of `prev` whose path (`group` and `name`) no artifact in
/// `new` names: the outermost attachment is authoritative.
fn merge_artifacts(
    mut new: Vec<OutputArtifact>,
    prev: Option<&[OutputArtifact]>,
) -> Vec<OutputArtifact> {
    let Some(prev) = prev else {
        return new;
    };
    let kept: Vec<OutputArtifact> = prev
        .iter()
        .filter(|p| !new.iter().any(|m| m.group == p.group && m.name == p.name))
        .cloned()
        .collect();
    new.extend(kept);
    new
}

/// The outermost [`FailureArtifacts`] on `err`'s chain, through memoizer
/// wrappers too — which, by [`with_failure_artifacts`]'s merge, holds them all.
pub fn failure_artifacts(err: &anyhow::Error) -> Option<&FailureArtifacts> {
    hcore::hmemoizer::downcast_chain_ref::<FailureArtifacts>(err)
}

/// The fixes a failed `in_place` run left behind, for the engine to write back
/// over the tree while the target still fails — riding the error as a context
/// beside, never inside, [`FailureArtifacts`].
///
/// Its own context rather than another artifact type, so nothing can mistake
/// a fix for the diagnostics, and neither can reach a cache manifest: what a
/// failed run produced is never cached. Data, not a cause: its `Display` is
/// empty, like [`FailureArtifacts`]'s. Attach it with
/// [`with_failure_write_back`] and read it with [`failure_write_back`].
pub struct FailureWriteBack(pub Vec<OutputArtifact>);

impl fmt::Debug for FailureWriteBack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list()
            .entries(
                self.0
                    .iter()
                    .map(|a| (a.group.as_str(), a.name.as_str(), &a.r#type)),
            )
            .finish()
    }
}

impl fmt::Display for FailureWriteBack {
    fn fmt(&self, _f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Ok(())
    }
}

impl std::error::Error for FailureWriteBack {}

/// Attach `artifacts` to `err` as a [`FailureWriteBack`] context, merged with
/// the ones already on the chain exactly as [`with_failure_artifacts`] merges:
/// a new artifact replaces one with the same `group` and `name`, the rest are
/// kept after the new ones. Nothing to attach adds no frame.
pub fn with_failure_write_back(
    err: anyhow::Error,
    artifacts: Vec<OutputArtifact>,
) -> anyhow::Error {
    if artifacts.is_empty() {
        return err;
    }
    let merged = merge_artifacts(artifacts, failure_write_back(&err).map(|p| p.0.as_slice()));
    err.context(FailureWriteBack(merged))
}

/// The outermost [`FailureWriteBack`] on `err`'s chain, through memoizer
/// wrappers too — which, by [`with_failure_write_back`]'s merge, holds them all.
pub fn failure_write_back(err: &anyhow::Error) -> Option<&FailureWriteBack> {
    hcore::hmemoizer::downcast_chain_ref::<FailureWriteBack>(err)
}

/// The failure's `Log` artifact, if it carries one.
pub fn failure_log(err: &anyhow::Error) -> Option<&OutputArtifact> {
    failure_artifacts(err)?
        .0
        .iter()
        .find(|a| a.r#type == ArtifactType::Log)
}

/// The name of the [`FailureArtifacts`] entry that carries a failed run's
/// `failure_out` matches: a tar packed in the sandbox, its members
/// workspace-relative paths.
pub const FAILURE_OUT_NAME: &str = "failure_out";

/// The [`FailureArtifacts`] entry for the `failure_out` tar at `tar_path`:
/// an `Output` artifact named [`FAILURE_OUT_NAME`] whose content is the tar,
/// owned (the engine unpacks it into the failure slot and removes it). No new
/// artifact type and no new wire kind — an `OutputArtifact` with `TarPath`
/// content already crosses the plugin ABI on a `RunFailure`, and only
/// [`failure_out_tar`] reads it back.
pub fn failure_out_artifact(tar_path: String, hashout: String) -> OutputArtifact {
    OutputArtifact {
        group: String::new(),
        name: FAILURE_OUT_NAME.to_string(),
        r#type: ArtifactType::Output,
        content: OaContent::TarPath(ContentPath::owned(tar_path)),
        hashout,
    }
}

/// The `failure_out` tar the failure carries, if any (see
/// [`failure_out_artifact`]).
pub fn failure_out_tar(err: &anyhow::Error) -> Option<&OutputArtifact> {
    failure_artifacts(err)?.0.iter().find(|a| {
        a.r#type == ArtifactType::Output
            && a.name == FAILURE_OUT_NAME
            && matches!(a.content, OaContent::TarPath(_))
    })
}

impl fmt::Display for RemoteProcessFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemoteProcessFailed {}

/// Where frames of a chain that crossed the plugin seam were left out: the
/// chain was over the count or byte cap its receiver keeps, so it kept the
/// outermost and the innermost frames and this one in their place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FramesElided {
    /// How many frames were left out here.
    pub count: usize,
}

impl fmt::Display for FramesElided {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "… {} frames elided", self.count)
    }
}

impl std::error::Error for FramesElided {}

/// The structured exit status anywhere in `err`'s chain: a [`ProcessFailed`]
/// from an in-process driver, or a [`RemoteProcessFailed`] from a cdylib.
/// `None` when no process exit is behind the failure, or the driver that
/// produced it predates [`ProcessFailed::exit`].
pub fn process_exit(err: &anyhow::Error) -> Option<Exit> {
    // Through the walker: a failure a memoizer shared, or one under a stage
    // frame, has its process behind a `SharedAnyhow` that `chain()` stops at.
    hcore::hmemoizer::walk(err, &mut |f| {
        let exit = match f.downcast_ref::<ProcessFailed>() {
            Some(pf) => pf.exit,
            None => f.downcast_ref::<RemoteProcessFailed>().map(|r| r.exit),
        };
        match exit {
            Some(exit) => std::ops::ControlFlow::Break(exit),
            None => std::ops::ControlFlow::Continue(()),
        }
    })
    .break_value()
}

/// The rich, human-facing diagnostic for a genuinely-failing target. Recorded
/// once per addr in the per-request failure registry and rendered (custom, see
/// `commands::errors`) at the end of execution.
///
/// `source` is held behind an `Arc` so the whole diagnostic is `Clone`: the
/// outermost `result_addr` frame surfaces a clone of the recorded failure to its
/// direct caller (in place of the lightweight `UpstreamFailed` marker that
/// propagates internally), while the registry keeps the original for rendering.
#[derive(Debug, Clone)]
pub struct TargetFailure {
    /// The culprit target; for a file culprit, the address whose lookup
    /// evaluated the file.
    pub addr: Addr,
    /// The workspace-relative BUILD/`.bzl` file that did not evaluate, when
    /// the culprit is that file rather than a target ([`Culprit::File`]).
    pub file: Option<std::sync::Arc<str>>,
    /// The shortest path from a requested target to [`addr`](Self::addr),
    /// inclusive (`[addr]` when it was itself requested), read off the
    /// request's dependency graph when the failure was recorded, and read
    /// again off the complete graph when the request hands its failures out
    /// (`take_failures` / `failures`), so the reported path does not depend
    /// on scheduling. Empty when no requested target reaches it, or when
    /// nobody computed it.
    pub path: Vec<Addr>,
    /// The last lines of the target's process log (the full log is still saved
    /// as the `log.txt` artifact), with the real starting line number so the box
    /// renders true file positions. Rendered as a framed `log` box.
    pub log_tail: Option<LogTail>,
    /// The log `log_tail` was read from: the engine's copy in the target's
    /// failure slot (open, with its path for the box's `full log:` footer), or
    /// the tail in memory when no copy is kept.
    pub log: Option<FailureLog>,
    /// The `out/` directory of the target's failure slot, when the failed run
    /// kept `failure_out` matches there: what the box prints as `outputs:`.
    pub outputs: Option<std::path::PathBuf>,
    /// What the `in_place` write-back on failure did, for a target with a
    /// `write_on_failure` output that failed with a process exit: the fixes
    /// it wrote, or why it wrote none. `None` for every other failure.
    pub fixes: Option<FailureFixes>,
    /// What became of the failed run's sandbox: the box's `sandbox:` line.
    /// `None` when there is nothing to say — the run had no sandbox (a plain
    /// driver, a failure before its tree existed), or its removal was not a
    /// choice (credential material without `--keep-failed-sandboxes`).
    pub sandbox: Option<SandboxFate>,
    /// Whether the engine can open a log for this target without fetching
    /// (its log API over local sources), asked once when the run ends: what
    /// decides between `heph log <addr>` and "none kept". `None` when nobody
    /// asked; a renderer then falls back to whether `log` has a path.
    pub log_readable: Option<bool>,
    /// The run's output reached a terminal while it ran: heph wrote at least
    /// one byte of it to a TTY. The log and its tail are kept regardless; a
    /// renderer leaves the tail out of the box and points at the log instead
    /// (D6.1). False for a target that printed nothing, and for output that
    /// went to a file or a pipe.
    pub streamed: bool,
    pub source: std::sync::Arc<anyhow::Error>,
}

/// What became of a failed run's sandbox, as the failure box reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SandboxFate {
    /// Removed once the failure slot was filled: the default, which
    /// `--keep-failed-sandboxes` would have changed. Neither the box nor the
    /// report says anything about it.
    Removed,
    /// Left on disk under `--keep-failed-sandboxes`, at this path, until the
    /// target's next run.
    Kept(std::path::PathBuf),
    /// Removed in spite of `--keep-failed-sandboxes`: the run's outputs are
    /// credential material, which no diagnostic is worth leaving on disk.
    RemovedMaterial,
    /// Left on disk because the run timed out and was abandoned: its process
    /// may still be writing to the tree, so nothing removes it under that
    /// writer. The target's next run reclaims it.
    LeftAbandoned,
}

impl fmt::Display for SandboxFate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Removed => f.write_str("removed"),
            Self::Kept(path) => write!(f, "{} (kept)", path.display()),
            Self::RemovedMaterial => f.write_str("removed (credential material)"),
            Self::LeftAbandoned => f.write_str("left (run abandoned after timeout)"),
        }
    }
}

/// What a failed `in_place` run's write-back did to the tree (D20, D21).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FailureFixes {
    /// The fixes written back over the tree while the target still failed.
    Written {
        /// The workspace root the fixes were written under: what `paths` are
        /// relative to, and where the box's restore hint runs git.
        root: std::path::PathBuf,
        /// Every path written, workspace-relative, sorted. Empty when the
        /// run's fixes matched the tree already.
        paths: Vec<String>,
        /// The slot's `fixes.txt` listing `paths`, one per line, when it was
        /// kept: the full list, past the box's truncation.
        list: Option<std::path::PathBuf>,
    },
    /// Nothing was written, and why.
    NotWritten(FixesNotWritten),
}

/// Why a failed `in_place` run wrote nothing back (D20).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixesNotWritten {
    /// The run was killed by a signal: a fixer cut off mid-write.
    Signal(i32),
    /// The run exited 128 or above, a shell's report of a killed child
    /// (137 for an OOM kill, 143 for a timeout).
    HighExit(i32),
    /// An `in_place` source moved while the run read it (I5): writing would
    /// discard the newer bytes. A guard that could not run at all is not
    /// this; it is reported as a failed write on the error instead.
    MovedSource,
    /// `--frozen`: the run verifies the tree, it never writes it.
    Frozen,
}

/// Why nothing was written, as the box and the report say it.
impl fmt::Display for FixesNotWritten {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signal(sig) => write!(f, "killed by signal {sig}"),
            Self::HighExit(code) => write!(f, "exit {code} (128+, treated as a signal)"),
            Self::MovedSource => f.write_str("an in_place source changed while the target ran"),
            Self::Frozen => f.write_str("--frozen checks the tree, it never writes it"),
        }
    }
}

impl TargetFailure {
    pub fn new(addr: Addr, log_tail: Option<LogTail>, source: anyhow::Error) -> Self {
        Self {
            addr,
            file: None,
            path: Vec::new(),
            log_tail,
            log: None,
            outputs: None,
            fixes: None,
            sandbox: None,
            log_readable: None,
            streamed: false,
            source: std::sync::Arc::new(source),
        }
    }

    /// The same failure, saying whether its output streamed to a terminal.
    pub fn with_streamed(mut self, streamed: bool) -> Self {
        self.streamed = streamed;
        self
    }

    /// The same failure, blamed on `file` (which did not evaluate) rather
    /// than on [`addr`](Self::addr), the address that led into it.
    pub fn with_file(mut self, file: Option<std::sync::Arc<str>>) -> Self {
        self.file = file;
        self
    }

    /// The same failure, reached from a requested target along `path`.
    pub fn with_path(mut self, path: Vec<Addr>) -> Self {
        self.path = path;
        self
    }

    /// What this failure is recorded against.
    pub fn culprit(&self) -> Culprit {
        match &self.file {
            Some(file) => Culprit::File(std::sync::Arc::clone(file)),
            None => Culprit::Target(self.addr.clone()),
        }
    }

    /// The same failure, saying whether the engine can open its log.
    pub fn with_log_readable(mut self, readable: bool) -> Self {
        self.log_readable = Some(readable);
        self
    }

    /// Whether to point at `heph log <addr>`: the engine's answer when it
    /// gave one, else whether the slot kept the log on disk.
    pub fn points_at_log(&self) -> bool {
        self.log_readable
            .unwrap_or_else(|| self.log.as_ref().and_then(|l| l.path()).is_some())
    }

    /// The same failure, saying what became of its sandbox.
    pub fn with_sandbox(mut self, sandbox: Option<SandboxFate>) -> Self {
        self.sandbox = sandbox;
        self
    }

    /// The same failure with what its `in_place` write-back did.
    pub fn with_fixes(mut self, fixes: Option<FailureFixes>) -> Self {
        self.fixes = fixes;
        self
    }

    /// The same failure with the log its tail came from.
    pub fn with_log(mut self, log: Option<FailureLog>) -> Self {
        self.log = log;
        self
    }

    /// The same failure with the slot's `out/` directory, when one was kept.
    pub fn with_outputs(mut self, outputs: Option<std::path::PathBuf>) -> Self {
        self.outputs = outputs;
        self
    }

    /// What this failure left behind, as the failure box's last rows read it.
    pub fn left_behind(&self) -> hcore::events::LeftBehindData {
        left_behind(
            self.log.as_ref(),
            self.sandbox.as_ref(),
            self.outputs.as_deref(),
            self.fixes.as_ref(),
            self.log_readable,
        )
    }
}

/// What a failed run left behind, in the event's terms: the one conversion
/// both the recorded failure ([`TargetFailure::left_behind`]) and the
/// engine's `ResultEnd` (from the failure slot) go through, so the box and a
/// live printer say the same thing.
pub fn left_behind(
    log: Option<&FailureLog>,
    sandbox: Option<&SandboxFate>,
    outputs: Option<&std::path::Path>,
    fixes: Option<&FailureFixes>,
    log_readable: Option<bool>,
) -> hcore::events::LeftBehindData {
    hcore::events::LeftBehindData {
        log_path: log
            .and_then(FailureLog::path)
            .map(|p| p.display().to_string()),
        sandbox: sandbox.and_then(|s| match s {
            // The default: neither the box nor the report says anything.
            SandboxFate::Removed => None,
            other => Some(other.to_string()),
        }),
        outputs: outputs.map(|p| p.display().to_string()),
        fixes: fixes.map(|f| match f {
            FailureFixes::Written { root, paths, list } => hcore::events::FixesData::Written {
                root: root.to_string_lossy().into_owned(),
                paths: paths.clone(),
                list: list.as_ref().map(|l| l.to_string_lossy().into_owned()),
            },
            FailureFixes::NotWritten(reason) => hcore::events::FixesData::NotWritten {
                reason: reason.to_string(),
            },
        }),
        log_readable,
    }
}

impl fmt::Display for TargetFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.file {
            Some(file) => write!(f, "{file} could not be evaluated"),
            None => write!(f, "target failed: {}", self.addr.format()),
        }
    }
}

impl std::error::Error for TargetFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref().as_ref())
    }
}

/// Raised by `--frozen` codegen verification when a target's generated output
/// does not match what is currently on disk in the workspace tree. Carries the
/// offending target's addr and a concatenated unified-diff body (one diff per
/// differing file, tree=old / generated=new). Nothing is written in frozen mode.
#[derive(Debug)]
pub struct FrozenCheckError {
    pub addr: Addr,
    pub diff: String,
}

impl fmt::Display for FrozenCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "frozen check failed: {} — generated output differs from tree:",
            self.addr.format()
        )?;
        write!(f, "{}", self.diff)
    }
}

impl std::error::Error for FrozenCheckError {}

/// A target gated by `approval` was denied: the user rejected it interactively,
/// or (in a non-interactive context with no `--auto-approve`) no decision could
/// be obtained. Surfaced as the target's failure so the run exits non-zero.
#[derive(Debug, Clone)]
pub struct ApprovalDeniedError {
    pub addr: Addr,
}

impl fmt::Display for ApprovalDeniedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "approval denied for {}", self.addr.format())
    }
}

impl std::error::Error for ApprovalDeniedError {}

/// A bounded slice of a process log prepared for display: the last lines of the
/// full log, plus the real 1-based line number its first line had in the full log
/// so the renderer can show true file positions (e.g. 91–100 for the last 10 of a
/// 100-line log) instead of renumbering from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogTail {
    pub text: String,
    /// 1-based line number of `text`'s first line within the full log.
    pub start_line: usize,
}

/// Returns the last `n` lines of `s`, joined with `\n`. A trailing newline does
/// not count as an extra empty line (`str::lines` already drops it).
pub fn last_n_lines(s: &str, n: usize) -> String {
    last_n_lines_with_start(s, n).0
}

/// Like [`last_n_lines`] but also returns the 1-based line number of the first
/// returned line within `s`, so callers can render real file positions rather
/// than renumbering the tail from 1.
pub fn last_n_lines_with_start(s: &str, n: usize) -> (String, usize) {
    let lines: Vec<&str> = s.lines().collect();
    let start = lines.len().saturating_sub(n);
    let text = lines.get(start..).unwrap_or(&[]).join("\n");
    (text, start + 1)
}

/// How much of a log [`read_tail_at`] reads per backward step.
const TAIL_CHUNK: u64 = 8 * 1024;

/// How much of the part before the tail [`read_tail_at`] reads per step to
/// count its lines.
const COUNT_CHUNK: usize = 64 * 1024;

/// The most bytes of a log's end a tail holds, whatever its line count (D6.1b):
/// a thousand lines of a minified bundle would otherwise be most of the file,
/// in memory and on every event that carries the tail.
pub const TAIL_MAX_BYTES: usize = 256 * 1024;

/// What a tail starts with when [`TAIL_MAX_BYTES`] cut it inside a line.
pub const TAIL_CUT_MARK: &str = "…";

/// The last `n` lines of a log of `len` bytes, read through `read_at` (a
/// positional read: `read_at(buf, offset)`), with the same text and start
/// line [`last_n_lines_with_start`] gives for the whole log, lossily decoded.
///
/// At most [`TAIL_MAX_BYTES`] of the log are kept, whichever limit comes
/// first. A cut inside a line resumes at a char boundary and starts with
/// [`TAIL_CUT_MARK`]; `start_line` is then the number of the line it cut.
///
/// Seek-based: it reads backwards from the end in [`TAIL_CHUNK`] steps until
/// it holds `n` line breaks, so only the tail is ever held in memory. The
/// start line still needs the number of lines before the tail, which is
/// counted in [`COUNT_CHUNK`] reads that are never kept — constant memory,
/// one pass over the head of the file.
pub fn read_tail_at(
    len: u64,
    mut read_at: impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    n: usize,
) -> std::io::Result<LogTail> {
    let (cut, window) = tail_window(len, &mut read_at, n)?;
    let mut prefix_lines = 0usize;
    let mut buf = vec![0u8; COUNT_CHUNK];
    let mut off = 0u64;
    while off < cut {
        let want = usize::try_from((cut - off).min(COUNT_CHUNK as u64)).unwrap_or(COUNT_CHUNK);
        let got = buf.get_mut(..want).unwrap_or_default();
        read_exact_at(&mut read_at, got, off)?;
        prefix_lines += got.iter().filter(|&&b| b == b'\n').count();
        off += want as u64;
    }
    if n == 0 {
        // No lines shown; the "next" line is one past the last, which an
        // unterminated last line counts as.
        let mut last = [0u8; 1];
        let open = len > 0 && {
            read_exact_at(&mut read_at, &mut last, len - 1)?;
            last != *b"\n"
        };
        return Ok(LogTail {
            text: String::new(),
            start_line: prefix_lines + usize::from(open) + 1,
        });
    }
    let text = String::from_utf8_lossy(&window);
    let (text, local_start) = last_n_lines_with_start(&text, n);
    Ok(LogTail {
        text,
        start_line: prefix_lines + local_start,
    })
}

/// The backward half of [`read_tail_at`]: the offset the tail starts at (just
/// past a line break, or 0) and the bytes from there to `len`, at most
/// [`TAIL_MAX_BYTES`] of them. A cut inside a line is the exception: the
/// offset is where the kept part of that line starts, and the bytes start
/// with [`TAIL_CUT_MARK`].
pub fn tail_window(
    len: u64,
    read_at: &mut impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    n: usize,
) -> std::io::Result<(u64, Vec<u8>)> {
    if n == 0 {
        return Ok((len, Vec::new()));
    }
    let mut window: Vec<u8> = Vec::new();
    let mut start = len;
    loop {
        // A line break that ends the log closes its last line rather than
        // starting another, as `str::lines` has it.
        let trailing = usize::from(window.last() == Some(&b'\n'));
        let body = window.get(..window.len() - trailing).unwrap_or_default();
        // The n-th break from the end precedes the first line of the tail.
        if let Some((i, _)) = body
            .iter()
            .enumerate()
            .rev()
            .filter(|&(_, &b)| b == b'\n')
            .nth(n - 1)
        {
            let tail = window.split_off(i + 1);
            return Ok(cap_window(start + i as u64 + 1, tail));
        }
        // Past the cap with the byte before the cut in hand, which tells a
        // cut at a line break from one inside a line.
        if start == 0 || window.len() > TAIL_MAX_BYTES {
            return Ok(cap_window(start, window));
        }
        let take = start.min(TAIL_CHUNK);
        let off = start - take;
        let mut chunk = vec![0u8; usize::try_from(take).unwrap_or(0)];
        read_exact_at(read_at, &mut chunk, off)?;
        chunk.extend_from_slice(&window);
        window = chunk;
        start = off;
    }
}

/// `window`, which starts at `start` in the log, cut to its last
/// [`TAIL_MAX_BYTES`]. A cut right after a line break keeps whole lines; one
/// inside a line moves forward to a char boundary and is marked.
fn cap_window(start: u64, mut window: Vec<u8>) -> (u64, Vec<u8>) {
    let Some(drop) = window
        .len()
        .checked_sub(TAIL_MAX_BYTES)
        .filter(|&drop| drop > 0)
    else {
        return (start, window);
    };
    let at_break = window.get(drop - 1) == Some(&b'\n');
    let mut cut = drop;
    if !at_break {
        // A UTF-8 char is at most 4 bytes: at most 3 continuation bytes to skip.
        while cut < drop + 3 && window.get(cut).is_some_and(|b| b & 0xC0 == 0x80) {
            cut += 1;
        }
    }
    let kept = window.split_off(cut);
    if at_break {
        return (start + cut as u64, kept);
    }
    let mut marked = Vec::with_capacity(TAIL_CUT_MARK.len() + kept.len());
    marked.extend_from_slice(TAIL_CUT_MARK.as_bytes());
    marked.extend_from_slice(&kept);
    (start + cut as u64, marked)
}

fn read_exact_at(
    read_at: &mut impl FnMut(&mut [u8], u64) -> std::io::Result<usize>,
    mut buf: &mut [u8],
    mut off: u64,
) -> std::io::Result<()> {
    while !buf.is_empty() {
        match read_at(buf, off) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "log shrank while its tail was read",
                ));
            }
            Ok(k) => {
                buf = buf.get_mut(k..).unwrap_or_default();
                off += k as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// A failed run's log as the diagnostic holds it: the engine's copy in the
/// target's failure slot, kept **open** so a later rerun replacing the slot
/// cannot swap the log this run's box shows; or, for a target whose log may
/// not be kept on disk (its outputs are credential material) or whose copy
/// could not be made, the tail already read into memory.
#[derive(Clone)]
pub struct FailureLog {
    path: Option<std::path::PathBuf>,
    source: FailureLogSource,
    lines: usize,
}

#[derive(Clone)]
enum FailureLogSource {
    Open(std::sync::Arc<std::fs::File>),
    Tail(LogTail),
}

impl fmt::Debug for FailureLog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let kind = match self.source {
            FailureLogSource::Open(_) => "open",
            FailureLogSource::Tail(_) => "tail",
        };
        f.debug_struct("FailureLog")
            .field("path", &self.path)
            .field("source", &kind)
            .finish()
    }
}

impl FailureLog {
    /// The slot's log at `path`, through `file` opened on it; its tail is the
    /// last `lines` lines.
    pub fn open(path: std::path::PathBuf, file: std::fs::File, lines: usize) -> Self {
        Self {
            path: Some(path),
            source: FailureLogSource::Open(std::sync::Arc::new(file)),
            lines,
        }
    }

    /// A tail with no file behind it.
    pub fn in_memory(tail: LogTail) -> Self {
        Self {
            path: None,
            source: FailureLogSource::Tail(tail),
            lines: 0,
        }
    }

    /// Where the full log is, when there is one on disk.
    pub fn path(&self) -> Option<&std::path::Path> {
        self.path.as_deref()
    }

    /// The last lines of the log, read from the open file (seek-based, see
    /// [`read_tail_at`]) or the tail held in memory.
    pub fn tail(&self) -> std::io::Result<LogTail> {
        match &self.source {
            FailureLogSource::Tail(t) => Ok(t.clone()),
            FailureLogSource::Open(file) => {
                use std::os::unix::fs::FileExt as _;
                let len = file.metadata()?.len();
                read_tail_at(len, |buf, off| file.read_at(buf, off), self.lines)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tail_of_bytes(bytes: &[u8], n: usize) -> LogTail {
        read_tail_at(
            bytes.len() as u64,
            |buf, off| {
                let src = bytes
                    .get(usize::try_from(off).unwrap_or(usize::MAX)..)
                    .unwrap_or_default();
                let k = src.len().min(buf.len());
                buf.get_mut(..k)
                    .unwrap_or_default()
                    .copy_from_slice(src.get(..k).unwrap_or_default());
                Ok(k)
            },
            n,
        )
        .expect("tail")
    }

    /// 1000 lines of 1 KiB are ~1 MiB: the tail keeps the last 256 KiB. A cut
    /// inside a line resumes at a char boundary (a 3-byte `€` is never split)
    /// and is marked, and `start_line` is the number of the line it cut. A cut
    /// that lands right after a break keeps whole lines and has no mark.
    #[test]
    fn tail_byte_cap_256k_with_long_lines() {
        let line = "€".repeat(340); // 1020 bytes, +1 for the break.
        let log: String = (0..1000).map(|_| format!("{line}\n")).collect();
        let tail = tail_of_bytes(log.as_bytes(), 1000);
        assert!(tail.text.starts_with(TAIL_CUT_MARK), "the cut is marked");
        // The cap falls 253 bytes into line 744, mid-`€`: two continuation
        // bytes are skipped (and the text drops the log's final break).
        assert_eq!(
            tail.text.len() - TAIL_CUT_MARK.len(),
            TAIL_MAX_BYTES - 2 - 1
        );
        assert_eq!(tail.start_line, 744);
        assert!(!tail.text.contains('\u{fffd}'), "no char was split");
        assert!(tail.text.ends_with(&line), "the last line is whole");

        // Lines of exactly 1 KiB: 256 of them are the cap, cut at a break.
        let line = "x".repeat(1023);
        let log: String = (0..1000).map(|_| format!("{line}\n")).collect();
        let tail = tail_of_bytes(log.as_bytes(), 1000);
        assert!(
            !tail.text.starts_with(TAIL_CUT_MARK),
            "whole lines: no mark"
        );
        assert_eq!(tail.text.lines().count(), 256);
        assert_eq!(tail.start_line, 1000 - 256 + 1);

        // One line past the cap and no break at all.
        let log = "y".repeat(TAIL_MAX_BYTES + 10);
        let tail = tail_of_bytes(log.as_bytes(), 1000);
        assert_eq!(tail.text.len(), TAIL_CUT_MARK.len() + TAIL_MAX_BYTES);
        assert_eq!(tail.start_line, 1);

        // Exactly the cap is kept whole; one byte over is cut and marked.
        let log = "y".repeat(TAIL_MAX_BYTES);
        let tail = tail_of_bytes(log.as_bytes(), 1000);
        assert_eq!((tail.text.as_str(), tail.start_line), (log.as_str(), 1));
        let log = "y".repeat(TAIL_MAX_BYTES + 1);
        let tail = tail_of_bytes(log.as_bytes(), 1000);
        assert_eq!(tail.text.len(), TAIL_CUT_MARK.len() + TAIL_MAX_BYTES);
        assert!(tail.text.starts_with(TAIL_CUT_MARK));

        // The n-th break found, and the tail after it still over the cap:
        // cut inside its first line, which is line 2.
        let log = format!("a\n{}\nc\n", "b".repeat(TAIL_MAX_BYTES + 100));
        let tail = tail_of_bytes(log.as_bytes(), 2);
        assert!(tail.text.starts_with(TAIL_CUT_MARK), "the cut is marked");
        assert!(tail.text.ends_with("b\nc"), "the last line is whole");
        assert_eq!(tail.text.len(), TAIL_CUT_MARK.len() + TAIL_MAX_BYTES - 1);
        assert_eq!(tail.start_line, 2);
    }

    /// A captured child's failure lands in the log (appended, both streams),
    /// and the error carries that log and the exit — not the output itself.
    #[test]
    fn from_output_writes_the_log_and_carries_it() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        std::fs::write(&log_path, "earlier step\n").expect("seed log");
        let output = std::process::Command::new("sh")
            .args(["-c", "echo on-stdout; echo on-stderr >&2; exit 3"])
            .output()
            .expect("run sh");

        let err = ProcessFailed::from_output(&log_path, &output).context("go compile failed");
        assert_eq!(process_exit(&err), Some(Exit::Code(3)));
        assert_eq!(
            hcore::hmemoizer::chain_message(&err),
            "go compile failed: process exited with status: exit status: 3"
        );
        let log = std::fs::read_to_string(&log_path).expect("read log");
        assert_eq!(log, "earlier step\non-stdout\non-stderr\n");
        let artifact = failure_log(&err).expect("a log artifact");
        assert_eq!(artifact.name, "log.txt");
        assert!(
            matches!(&artifact.content, OaContent::File(f)
                if f.source_path == log_path.to_str().expect("utf-8")),
            "the log is the file"
        );
    }

    /// A log that cannot be written does not lose the output.
    #[test]
    fn from_output_keeps_the_output_when_the_log_cannot_be_written() {
        let dir = tempfile::tempdir().expect("tempdir");
        let output = std::process::Command::new("sh")
            .args(["-c", "echo kept >&2; exit 1"])
            .output()
            .expect("run sh");
        let err = ProcessFailed::from_output(&dir.path().join("missing/log.txt"), &output);
        let log = failure_log(&err).expect("a log artifact");
        assert!(matches!(log.content, OaContent::Raw(_)), "inline fallback");
        let mut text = String::new();
        std::io::Read::read_to_string(
            &mut hcore::hartifactcontent::Content::reader(log).expect("reader"),
            &mut text,
        )
        .expect("read");
        assert_eq!(text, "kept\n");
    }

    fn sh_output(script: &str) -> std::process::Output {
        std::process::Command::new("sh")
            .args(["-c", script])
            .output()
            .expect("run sh")
    }

    /// Under `log_capture` the output is the run's log: each stream goes to its
    /// own writer, the failure carries no `Log` artifact, and no file is written.
    #[tokio::test]
    async fn from_run_output_under_log_capture_writes_the_writers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        let output = sh_output("echo on-stdout; echo on-stderr >&2; exit 3");
        let (id, target) = (
            String::from("r"),
            crate::driver::targetdef::TargetDef::default(),
        );
        let (mut out, mut errw) = (Vec::<u8>::new(), Vec::<u8>::new());
        let mut req = crate::driver::RunRequest::new(&id, &target, dir.path());
        req.stdout = Some(&mut out);
        req.stderr = Some(&mut errw);
        req.log_capture = true;

        let err = ProcessFailed::from_run_output(&mut req, &log_path, &output).await;
        drop(req);
        assert_eq!(process_exit(&err), Some(Exit::Code(3)));
        assert!(failure_log(&err).is_none(), "the writers are the log");
        assert!(!log_path.exists(), "no own log file under log_capture");
        assert_eq!(out, b"on-stdout\n");
        assert_eq!(errw, b"on-stderr\n");
    }

    /// Without `log_capture` it is `from_output`: the log file, attached.
    #[tokio::test]
    async fn from_run_output_without_log_capture_writes_its_own_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let log_path = dir.path().join("log.txt");
        let output = sh_output("echo kept; exit 2");
        let (id, target) = (
            String::from("r"),
            crate::driver::targetdef::TargetDef::default(),
        );
        let mut out = Vec::<u8>::new();
        let mut req = crate::driver::RunRequest::new(&id, &target, dir.path());
        req.stdout = Some(&mut out);

        let err = ProcessFailed::from_run_output(&mut req, &log_path, &output).await;
        drop(req);
        assert!(out.is_empty(), "the writers are not the log");
        assert_eq!(std::fs::read_to_string(&log_path).expect("log"), "kept\n");
        assert!(matches!(
            failure_log(&err).map(|a| &a.content),
            Some(OaContent::File(_))
        ));
    }

    /// A writer that fails does not lose the output: it rides inline instead.
    #[tokio::test]
    async fn from_run_output_falls_back_inline_when_a_writer_fails() {
        struct Broken;
        impl tokio::io::AsyncWrite for Broken {
            fn poll_write(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &[u8],
            ) -> std::task::Poll<std::io::Result<usize>> {
                std::task::Poll::Ready(Err(std::io::ErrorKind::StorageFull.into()))
            }
            fn poll_flush(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
            fn poll_shutdown(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Ok(()))
            }
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let output = sh_output("echo a; echo b >&2; exit 1");
        let (id, target) = (
            String::from("r"),
            crate::driver::targetdef::TargetDef::default(),
        );
        let (mut out, mut errw) = (Vec::<u8>::new(), Broken);
        let mut req = crate::driver::RunRequest::new(&id, &target, dir.path());
        req.stdout = Some(&mut out);
        req.stderr = Some(&mut errw);
        req.log_capture = true;

        let err =
            ProcessFailed::from_run_output(&mut req, &dir.path().join("log.txt"), &output).await;
        let log = failure_log(&err).expect("an inline log");
        assert!(matches!(&log.content, OaContent::Raw(r) if r.data == b"a\nb\n"));
    }

    fn raw(name: &str, data: &str) -> OutputArtifact {
        OutputArtifact {
            group: String::new(),
            name: name.to_string(),
            r#type: ArtifactType::Log,
            content: OaContent::Raw(ContentRaw {
                data: data.as_bytes().to_vec(),
                path: name.to_string(),
                x: false,
            }),
            hashout: String::new(),
        }
    }

    fn data(a: &OutputArtifact) -> &[u8] {
        match &a.content {
            OaContent::Raw(r) => &r.data,
            _ => &[],
        }
    }

    /// A `FailureArtifacts` frame renders as nothing: no `: :` in any message,
    /// wherever it sits in the chain, and through a memoizer's shared wrapper.
    #[test]
    fn empty_context_not_rendered() {
        let inner = with_failure_artifacts(
            anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1)))),
            vec![raw("log.txt", "x")],
        )
        .context("go compile failed");
        let outer = with_failure_artifacts(inner, vec![raw("other.txt", "y")]).context("run");
        let want = "run: go compile failed: process exited with status: exit status: 1";
        assert_eq!(hcore::hmemoizer::chain_message(&outer), want);

        let arc = std::sync::Arc::new(outer);
        let shared =
            hcore::hmemoizer::unwrap_arc_err(std::sync::Arc::clone(&arc)).context("execute //p:t");
        assert_eq!(
            hcore::hmemoizer::chain_message(&shared),
            format!("execute //p:t: {want}")
        );
        // Outermost, with nothing above it: skipped, no separator invented.
        let bare = with_failure_artifacts(anyhow::anyhow!("boom"), vec![raw("log.txt", "x")]);
        assert_eq!(hcore::hmemoizer::chain_message(&bare), "boom");
    }

    /// Attaching twice merges: the outer attachment wins a path both name,
    /// the inner one's other artifacts are kept, and the accessor finds the
    /// merged set through contexts and a memoizer wrapper.
    #[test]
    fn with_failure_artifacts_merges() {
        let inner = with_failure_artifacts(
            anyhow::anyhow!("boom"),
            vec![raw("log.txt", "inner"), raw("trace.txt", "t")],
        )
        .context("step");
        let outer = with_failure_artifacts(inner, vec![raw("log.txt", "outer")]);
        let arc = std::sync::Arc::new(outer);
        let shared =
            hcore::hmemoizer::unwrap_arc_err(std::sync::Arc::clone(&arc)).context("execute");
        let got = failure_artifacts(&shared).expect("found");
        let names: Vec<&str> = got.0.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["log.txt", "trace.txt"]);
        assert_eq!(data(failure_log(&shared).expect("log")), b"outer");
        assert!(failure_artifacts(&anyhow::anyhow!("none")).is_none());
        // Nothing to attach adds no frame.
        let untouched = with_failure_artifacts(anyhow::anyhow!("plain"), vec![]);
        assert!(failure_artifacts(&untouched).is_none());
    }

    /// D6: a `FailureWriteBack` frame renders as nothing, like
    /// `FailureArtifacts`; it is found through contexts and a memoizer wrapper,
    /// merges like `FailureArtifacts`, and never reaches `failure_artifacts` or
    /// `failure_log` — a fix is not a diagnostic, and the log stays the log.
    #[test]
    fn failure_write_back_is_its_own_silent_context() {
        let failed = with_failure_artifacts(
            anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1)))),
            vec![raw("log.txt", "the log")],
        );
        let inner = with_failure_write_back(failed, vec![raw("a.go", "inner"), raw("b.go", "b")])
            .context("go fmt failed");
        let outer = with_failure_write_back(inner, vec![raw("a.go", "outer")]).context("run");
        let want = "run: go fmt failed: process exited with status: exit status: 1";
        assert_eq!(hcore::hmemoizer::chain_message(&outer), want);

        let arc = std::sync::Arc::new(outer);
        let shared =
            hcore::hmemoizer::unwrap_arc_err(std::sync::Arc::clone(&arc)).context("execute //p:t");
        assert_eq!(
            hcore::hmemoizer::chain_message(&shared),
            format!("execute //p:t: {want}")
        );

        let wb = failure_write_back(&shared).expect("found");
        let names: Vec<&str> = wb.0.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["a.go", "b.go"]);
        assert_eq!(data(&wb.0[0]), b"outer");

        // The diagnostics are untouched by the write-back beside them.
        let fa = failure_artifacts(&shared).expect("diagnostics");
        let names: Vec<&str> = fa.0.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["log.txt"]);
        assert_eq!(data(failure_log(&shared).expect("log")), b"the log");

        // A write-back alone is no log, even an artifact typed `Log` (all of
        // `raw`'s are): the context, not the type, tells them apart. Nothing
        // to attach adds no frame.
        let only_fixes = with_failure_write_back(anyhow::anyhow!("boom"), vec![raw("a.go", "x")]);
        assert_eq!(hcore::hmemoizer::chain_message(&only_fixes), "boom");
        assert!(failure_log(&only_fixes).is_none());
        assert!(failure_artifacts(&only_fixes).is_none());
        let untouched = with_failure_write_back(anyhow::anyhow!("plain"), vec![]);
        assert!(failure_write_back(&untouched).is_none());
    }

    /// E5: the status is data next to an unchanged message.
    #[test]
    fn process_failed_exit_is_structured() {
        for (status, exit) in [
            ("exit status: 3", Some(Exit::Code(3))),
            ("signal: 15 (SIGTERM)", Some(Exit::Signal(15))),
            ("exit status: 1", None),
        ] {
            let pf = ProcessFailed::new(status, exit);
            // Byte-identical to the message before the field existed.
            assert_eq!(
                pf.to_string(),
                format!("process exited with status: {status}")
            );
            let wrapped = anyhow::Error::new(pf)
                .context("driver run")
                .context("execute //pkg:a");
            assert_eq!(process_exit(&wrapped), exit, "{status}");
        }

        let remote = anyhow::Error::new(RemoteProcessFailed::new(
            "running //p:t: process exited with status: exit status: 3".to_string(),
            Exit::Code(3),
        ))
        .context("driver run");
        assert_eq!(process_exit(&remote), Some(Exit::Code(3)));
        assert_eq!(
            format!("{:#}", remote),
            "driver run: running //p:t: process exited with status: exit status: 3",
            "the remote failure renders as its message, nothing added"
        );
        assert_eq!(process_exit(&anyhow::anyhow!("boom")), None);
    }

    #[test]
    fn last_n_lines_empty() {
        assert_eq!(last_n_lines("", 10), "");
    }

    #[test]
    fn last_n_lines_fewer_than_n() {
        assert_eq!(last_n_lines("a\nb", 10), "a\nb");
    }

    #[test]
    fn last_n_lines_more_than_n() {
        assert_eq!(last_n_lines("a\nb\nc\nd\ne", 3), "c\nd\ne");
    }

    #[test]
    fn last_n_lines_trailing_newline() {
        // The trailing newline is dropped by `lines()`, so the last real line wins.
        assert_eq!(last_n_lines("a\nb\nc\n", 2), "b\nc");
    }

    #[test]
    fn last_n_lines_with_start_reports_real_first_line() {
        // 5 lines, last 3 → first shown line is line 3 (1-based).
        assert_eq!(
            last_n_lines_with_start("a\nb\nc\nd\ne", 3),
            ("c\nd\ne".to_string(), 3)
        );
    }

    #[test]
    fn last_n_lines_with_start_fewer_than_n_starts_at_one() {
        assert_eq!(last_n_lines_with_start("a\nb", 10), ("a\nb".to_string(), 1));
    }

    #[test]
    fn last_n_lines_with_start_empty_starts_at_one() {
        assert_eq!(last_n_lines_with_start("", 10), (String::new(), 1));
    }

    /// A merged transitive whose declarer was not tracked: the consumer is
    /// named as the target the dep reached, never as the one that declared
    /// it, and the message says why the declarer is not known.
    #[test]
    fn untracked_missing_dep_does_not_name_the_consumer_as_declarer() {
        let addr = |s| hmodel::htaddr::parse_addr(s).expect("addr");
        let m = MissingDep::untracked(
            &addr("//d:gone"),
            &addr("//b:x"),
            "transitive.deps".to_owned(),
        );
        assert!(m.declarer_untracked);
        assert_eq!(
            m.to_string(),
            "//b:x inherits //d:gone from a dependency's `transitive.deps`, and //d:gone \
             does not exist; the target that declares it is not tracked, because //b:x \
             was resolved while a query inspected candidates"
        );
    }
}
