use anyhow::Context;
use async_trait::async_trait;
use hcore::hartifactcontent::tar_index::{IndexEntry, IndexEntryKind, TarIndex};
use hcore::hartifactcontent::{self, WalkEntryKind};
use hcore::hasync::{self, Cancellable};
use hmodel::htaddr::Addr;
use hplugin::diagnostic::DriverCall;
use hplugin::driver::inputartifact;
use hplugin::driver::outputartifact::Content::TarPath;
use hplugin::driver::outputartifact::ContentPath;
use hplugin::driver::targetdef::path::{self, Content};
use hplugin::driver::targetdef::wants_source_map;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, DeferredValue,
    ParseRequest, ParseResponse, RunInput, RunRequest, outputartifact,
};
use hplugin::provider::TargetSpec;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::{fs, io};
use xxhash_rust::xxh3::Xxh3;

// ---------------------------------------------------------------------
// Shared types: trait + request/response shapes
// ---------------------------------------------------------------------

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ManagedRunInput {
    pub input: RunInput,
    /// `None` for Support inputs — they are materialized into the sandbox
    /// but intentionally produce no list file so they stay out of SRC/list
    /// env routing in downstream drivers.
    pub list_path: Option<InputList>,
    pub unpack_root: PathBuf,
    /// heph's stage of the artifact, which it linked the input from: the
    /// artifact's own content, whatever the sandbox has at its paths. `None`:
    /// copied or mounted, and always in a plugin.
    pub stage: Option<PathBuf>,
}

/// Which paths the inputs of one origin have in the sandbox: a list file, or,
/// for a plugin over the numbered protocol, the content of each of the
/// origin's Dep inputs.
#[derive(Clone)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum InputList {
    /// One absolute materialized path per line.
    File(PathBuf),
    /// Where each Dep input of the origin was unpacked, and what it has.
    Contents(Arc<[(PathBuf, Arc<dyn hartifactcontent::Content>)]>),
}

impl From<PathBuf> for InputList {
    fn from(list: PathBuf) -> Self {
        Self::File(list)
    }
}

/// Names the contents by where they lie: they are read by [`InputList::texts`].
impl std::fmt::Debug for InputList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(list) => f.debug_tuple("File").field(list).finish(),
            Self::Contents(all) => f
                .debug_tuple("Contents")
                .field(&all.iter().map(|(root, _)| root).collect::<Vec<_>>())
                .finish(),
        }
    }
}

impl InputList {
    /// The paths as text. They are in no order, and one that two inputs have
    /// is there twice. Blocking IO.
    ///
    /// The error never names the list, which is internal to the sandbox and
    /// says nothing about the dep (O1). A caller names the producer.
    pub fn texts(&self) -> anyhow::Result<Vec<String>> {
        match self {
            Self::File(list) => {
                let content = fs::read_to_string(list).context("read the staged file list")?;
                let lines = content.lines().filter(|l| !l.is_empty());
                Ok(lines.map(str::to_owned).collect())
            }
            Self::Contents(all) => {
                let mut texts = Vec::new();
                for (root, content) in all.iter() {
                    for path in content.entry_paths()? {
                        let path = root.join(path).into_os_string().into_string();
                        texts.push(path.map_err(|path| {
                            anyhow::anyhow!("the staged path {path:?} is not UTF-8")
                        })?);
                    }
                }
                Ok(texts)
            }
        }
    }

    /// [`Self::texts`] as paths.
    pub fn paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.texts()?.into_iter().map(PathBuf::from).collect())
    }

    /// The list file, if the list is one.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Self::File(list) => Some(list),
            Self::Contents(_) => None,
        }
    }

    /// Whether both are the list of one origin's inputs, so that reading
    /// either says the same.
    pub fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File(a), Self::File(b)) => a == b,
            (Self::Contents(a), Self::Contents(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    /// The same list as a plugin over the numbered protocol has it: each file
    /// apart where a list file names the directory it lies in, and in another
    /// order. For the tests that hold a driver to one answer over both.
    #[cfg(any(test, feature = "test-support"))]
    pub fn by_file(&self) -> anyhow::Result<Self> {
        let mut files = Vec::new();
        for path in self.paths()?.into_iter().rev() {
            if !path.is_dir() {
                files.push(path);
                continue;
            }
            for entry in walkdir::WalkDir::new(&path).follow_links(true) {
                let entry = entry.with_context(|| format!("walk {}", path.display()))?;
                if !entry.file_type().is_dir() {
                    files.push(entry.into_path());
                }
            }
        }
        let content: Arc<dyn hartifactcontent::Content> = Arc::new(Paths(files));
        Ok(Self::Contents(vec![(PathBuf::new(), content)].into()))
    }
}

/// A content of which only the paths are known.
#[cfg(any(test, feature = "test-support"))]
struct Paths(Vec<PathBuf>);

#[cfg(any(test, feature = "test-support"))]
impl hartifactcontent::Content for Paths {
    fn reader(&self) -> anyhow::Result<Box<dyn io::Read>> {
        anyhow::bail!("only the paths are asked for")
    }

    fn walk(
        &self,
    ) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<hartifactcontent::WalkEntry>> + '_>>
    {
        anyhow::bail!("only the paths are asked for")
    }

    fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        Ok(self.0.clone())
    }

    fn hashout(&self) -> anyhow::Result<String> {
        Ok(String::new())
    }
}

impl ManagedRunInput {
    /// An input without a list, as a Support input is.
    pub fn new(input: RunInput, unpack_root: PathBuf) -> Self {
        Self {
            input,
            list_path: None,
            unpack_root,
            stage: None,
        }
    }

    /// The list of a Dep input. Errors when called on a Support input —
    /// a driver iterating its own Dep inputs by `origin_id` should never see one.
    pub fn require_list_path(&self) -> anyhow::Result<&InputList> {
        self.list_path.as_ref().ok_or_else(|| {
            anyhow::anyhow!(
                "no list file for the input from {} (support inputs have no list file)",
                self.input.source_addr.format(),
            )
        })
    }

    /// The absolute materialized paths that this Dep input's list names. Every
    /// input of one origin shares that list. A path is not always a file: in
    /// a list file, an unfiltered read-only input that is not `stage_per_file`
    /// is there by its subtree roots, each a symlink to a directory (or, once
    /// a later input split it, a real directory; see
    /// [`crate::stage::STAGE_PER_FILE_ANNOTATION`]). A plugin over the
    /// numbered protocol gets each file. Blocking IO: a driver calls it inside
    /// its run's blocking job, or reads the list there through [`DepList`].
    pub fn listed_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        self.require_list_path()?
            .paths()
            .with_context(|| format!("dep {}", self.input.source_addr.format()))
    }
}

/// The Dep inputs of `origin`, in input order. They share one list (a
/// group expands into several inputs of its origin).
pub fn dep_inputs<'r>(
    inputs: &'r [ManagedRunInput],
    origin: &'r str,
) -> impl Iterator<Item = &'r ManagedRunInput> {
    inputs.iter().filter(move |m| {
        m.input.origin_id == origin && matches!(m.input.artifact.r#type, inputartifact::Type::Dep)
    })
}

/// The list of the Dep input `origin`, owned, so the blocking job that
/// reads it can take it along: `single_dep_file(&req.inputs, ORIGIN)?` on
/// the async side, [`DepList::single_file`] inside the job.
#[derive(Debug, Clone)]
pub struct DepList {
    list: InputList,
    /// The target that produced the input, named in the errors.
    producer: String,
}

/// The [`DepList`] of `origin`, for a driver option that names exactly one
/// file. Errors when no Dep input of `origin` was staged.
pub fn single_dep_file(inputs: &[ManagedRunInput], origin: &str) -> anyhow::Result<DepList> {
    let input = dep_inputs(inputs, origin)
        .next()
        .ok_or_else(|| anyhow::anyhow!("no dep input was staged in the sandbox"))?;
    Ok(DepList {
        list: input.require_list_path()?.clone(),
        producer: input.input.source_addr.format(),
    })
}

impl DepList {
    /// Every path the list names (see [`ManagedRunInput::listed_paths`]).
    pub fn paths(&self) -> anyhow::Result<Vec<PathBuf>> {
        self.list
            .paths()
            .with_context(|| format!("dep {}", self.producer))
    }

    /// The one file the list names. None, or several, have no defensible
    /// answer (which one is meant would depend on walk order), so both are
    /// refused with the producer and the count.
    pub fn single_file(&self) -> anyhow::Result<PathBuf> {
        let mut files = self.paths()?.into_iter();
        let producer = &self.producer;
        let Some(first) = files.next() else {
            anyhow::bail!(
                "{producer} must produce exactly one file, but it produced none; name a single \
                 file target"
            );
        };
        let extra = files.count();
        if extra > 0 {
            anyhow::bail!(
                "{producer} must produce exactly one file, but it produced {} ({:?} and {extra} \
                 more); name a single file target",
                extra + 1,
                first.display(),
            );
        }
        Ok(first)
    }
}

#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ManagedRunRequest<'a, 'io> {
    pub request: RunRequest<'a, 'io>,
    pub sandbox_dir: PathBuf,
    pub sandbox_ws_dir: PathBuf,
    pub sandbox_pkg_dir: PathBuf,
    pub inputs: Vec<ManagedRunInput>,
}

impl<'a, 'io> ManagedRunRequest<'a, 'io> {
    pub fn new(
        request: RunRequest<'a, 'io>,
        sandbox_dir: PathBuf,
        sandbox_ws_dir: PathBuf,
        sandbox_pkg_dir: PathBuf,
        inputs: Vec<ManagedRunInput>,
    ) -> Self {
        Self {
            request,
            sandbox_dir,
            sandbox_ws_dir,
            sandbox_pkg_dir,
            inputs,
        }
    }
}

#[derive(Default)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct ManagedRunResponse {
    pub artifacts: Vec<outputartifact::OutputArtifact>,
    /// As [`RunResponse::host_paths`](hplugin::driver::RunResponse::host_paths).
    pub host_paths: Vec<hplugin::driver::HostPath>,
}

impl ManagedRunResponse {
    pub fn with_artifacts(mut self, artifacts: Vec<outputartifact::OutputArtifact>) -> Self {
        self.artifacts = artifacts;
        self
    }

    pub fn with_host_paths(mut self, host_paths: Vec<hplugin::driver::HostPath>) -> Self {
        self.host_paths = host_paths;
        self
    }
}

/// For a driver that captures its tool's output whole instead of streaming it:
/// when the run failed with a `Log` artifact on the error
/// ([`hplugin::error::failure_log`]), copy that log to the run's live stderr.
///
/// An interactive run (a target named at a terminal) has its live sinks set,
/// and the engine leaves the log tail out of the failure box there because it
/// assumes the output was already printed as it ran. A captured tool printed
/// nothing, so without this the user sees the failure and none of its output.
/// Outside an interactive run there is no sink and this does nothing.
pub async fn echo_failure_log(req: &mut RunRequest<'_, '_>, e: &anyhow::Error) {
    use tokio::io::AsyncWriteExt as _;
    let Some(stderr) = req.stderr.as_deref_mut() else {
        return;
    };
    let Some(log) = hplugin::error::failure_log(e).cloned() else {
        return;
    };
    // The log is a file: read it off the async path.
    let read = hcore::blocking::run(move || -> anyhow::Result<Vec<u8>> {
        use hcore::hartifactcontent::Content as _;
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut log.reader()?, &mut bytes)?;
        Ok(bytes)
    })
    .await;
    let Ok(bytes) = read else {
        return;
    };
    // Best-effort: a sink that went away must not mask the failure itself.
    drop(stderr.write_all(&bytes).await);
    drop(stderr.flush().await);
}

#[async_trait]
pub trait ManagedDriver: Send + Sync {
    /// The driver's name, and the only place that says it. A driver of a plugin is reached as
    /// `<plugin>.<name>`, or as `<plugin>` if it has the plugin's own name.
    fn config(&self, req: ConfigRequest) -> anyhow::Result<ConfigResponse>;
    /// Config schema, forwarded by the bridge's [`Driver::schema`]. A config-less
    /// driver returns `DriverSchema::default()`. See
    /// [`hplugin::driver::Driver::schema`].
    fn schema(&self) -> hplugin::driver::DriverSchema;
    async fn parse(
        &self,
        req: ParseRequest,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse>;
    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse>;
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse>;
    /// Whether this driver implements its own `run_shell`. Default false:
    /// the bridge substitutes a synthetic shell `TargetSpec`, parses it
    /// on the configured shell fallback driver, and dispatches that
    /// driver's `run_shell` inside the already-materialized sandbox.
    fn supports_shell(&self) -> bool {
        false
    }
    /// [`hplugin::driver::Driver::streams_log`], for a managed driver.
    fn streams_log(&self) -> bool {
        true
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: ManagedRunRequest<'a, 'io>,
        _ctoken: &(dyn hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        anyhow::bail!(
            "run_shell called on a ManagedDriver with supports_shell()=false; the bridge must dispatch to the shell fallback"
        )
    }
    /// Whether `run` starts and stops `req.request.clock` around the
    /// target's process. Forwarded by the bridge's
    /// [`Driver::arms_run_clock`](hplugin::driver::Driver::arms_run_clock),
    /// which has the contract. Default false: the whole `run`, staging and
    /// collection included, is timed.
    fn arms_run_clock(&self) -> bool {
        false
    }
    /// Whether a consumer of this driver's targets gets the `transitive` of
    /// their deps. Forwarded by the bridge's
    /// [`Driver::forwards_transitive`](hplugin::driver::Driver::forwards_transitive),
    /// which has the contract.
    fn forwards_transitive(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------
// Shell fallback wiring (consumed by the bridge in `heph-driver-bridge`
// and by the OS/FUSE sandbox runners)
// ---------------------------------------------------------------------

/// Fallback used when the wrapped `ManagedDriver` returns false from
/// `supports_shell()`. The bridge swaps in `spec_template` (with the
/// original target's addr) and dispatches `run_shell` on `driver`
/// inside the already-materialized sandbox.
pub struct ShellFallback {
    pub driver: Arc<dyn ManagedDriver>,
    pub spec_template: Arc<TargetSpec>,
}

// ---------------------------------------------------------------------
// Shared helpers (used by ManagedDriverOs here + ManagedDriverFuse in
// `heph-driver-bridge`)
// ---------------------------------------------------------------------

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threading state from run_inner; not part of public API"
)]
pub async fn invoke_inner<'a, 'io>(
    driver: &dyn ManagedDriver,
    mut req: RunRequest<'a, 'io>,
    ctoken: &(dyn Cancellable + Send + Sync),
    shell: bool,
    sandbox_dir: PathBuf,
    ws_dir: PathBuf,
    sandbox_pkg_dir: PathBuf,
    inputs: Vec<ManagedRunInput>,
    shell_fallback: &ShellFallback,
) -> anyhow::Result<ManagedRunResponse> {
    // Some inner drivers (e.g. pluginexec writing `init.sh`) read
    // `req.request.sandbox_dir` for filesystem ops. Keep both consistent
    // with the (maybe-redirected) sandbox_dir we just built.
    req.sandbox_dir = sandbox_dir.clone();
    // Scratch mounts go in after every input is materialized and before the
    // driver runs. Here rather than in the engine because *this* layer owns
    // sandbox creation — the FUSE path may redirect `sandbox_pkg_dir` into a
    // mount, so there is no earlier moment at which the directory reliably
    // exists — and because putting it here covers both sandbox modes at once.
    mount_scratch(&sandbox_pkg_dir, &req.scratch)?;
    // `${src://…}` values, finished here because this is the first moment the
    // answer exists: the artifact has just been staged, and `sandbox_dir` above
    // is the *redirected* one under FUSE. Host-side and shared, so no driver
    // participates and no plugin ships its own copy of the rule.
    complete_deferred(&mut req, &inputs)
        .with_context(|| format!("deferred `${{src://…}}` for {}", req.target.addr.format()))?;
    // Everything heph does before the program exists is done: a run in the
    // caller's terminal is handed over from here (the binary stops reading
    // Ctrl-C as "cancel"). Host-side, so it covers a cdylib driver too.
    req.options
        .fire_handover()
        .context("handing over the terminal")?;
    let mreq = ManagedRunRequest {
        sandbox_dir,
        sandbox_ws_dir: ws_dir,
        sandbox_pkg_dir,
        request: req,
        inputs,
    };
    let res = if shell {
        if driver.supports_shell() {
            driver
                .run_shell(mreq, ctoken)
                .await
                .context(DriverCall("driver run_shell"))?
        } else {
            run_shell_fallback(mreq, ctoken, shell_fallback)
                .await
                .context(DriverCall("shell fallback"))?
        }
    } else {
        driver
            .run(mreq, ctoken)
            .await
            .context(DriverCall("driver run"))?
    };
    Ok(res)
}

/// Symlink each resolved scratch cache into the sandbox at its declared path.
///
/// One `symlink(2)` per mount, pointing *out* of the sandbox at the canonical
/// slot directory. That is the whole mechanism, and it is why a scratch costs an
/// inode per target rather than a copy: teardown removes the link, not the tree
/// (`remove_dir_all` does not follow symlinks), exactly as read-only input
/// staging already does for the Go SDK.
///
/// The link target is the canonical path rather than something sandbox-local
/// deliberately — tools bake absolute paths into their cache entries, so if every
/// consumer saw its own path the cache would be present and inert.
fn mount_scratch(pkg_dir: &Path, mounts: &[hplugin::driver::ScratchMount]) -> anyhow::Result<()> {
    for m in mounts {
        // Env-var-only: the directory is announced through the environment and
        // never placed in the tree. Nothing to link, and by construction nothing
        // an output glob can collect or a dependency can be shadowed by.
        if m.path.is_empty() {
            continue;
        }
        let at = pkg_dir.join(&m.path);

        // A scratch must not land where an input already did. Silently replacing
        // it would mean the target reads cache bytes where it believes it reads a
        // declared dependency — bytes no `hashin` describes, which is the one way
        // a scratch can cause a *wrong build* rather than a slow one. Refuse.
        if let Ok(md) = fs::symlink_metadata(&at) {
            anyhow::bail!(
                "scratch {} cannot mount at {:?}: something is already there ({}). A scratch \
                 must not overlap a dependency or an output — mounting over it would let the \
                 target read cache contents where it expects declared inputs",
                m.addr,
                m.path,
                if md.is_dir() { "a directory" } else { "a file" }
            );
        }

        if let Some(parent) = at.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("create parent of scratch mount {:?} for {}", m.path, m.addr)
            })?;
        }
        std::os::unix::fs::symlink(&m.dir, &at)
            .with_context(|| format!("symlink scratch {} at {:?} -> {:?}", m.addr, at, m.dir))?;
    }
    Ok(())
}

/// Run an interactive shell on `shell_fallback` inside the
/// already-materialized sandbox. The fallback parses a synthetic
/// `TargetSpec` (the configured template stamped with the original
/// target's `addr`), then runs its own `run_shell` against that def
/// reusing every sandbox path and input the original driver was given.
async fn run_shell_fallback<'a, 'io>(
    mreq: ManagedRunRequest<'a, 'io>,
    ctoken: &(dyn Cancellable + Send + Sync),
    shell_fallback: &ShellFallback,
) -> anyhow::Result<ManagedRunResponse> {
    let ManagedRunRequest {
        request,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
    } = mreq;
    let target = request.target.whole()?;
    let mut synthetic = (*shell_fallback.spec_template).clone();
    synthetic.addr = target.addr.clone();

    let parse_resp = shell_fallback
        .driver
        .parse(
            ParseRequest::new(request.request_id.clone(), Arc::new(synthetic)),
            ctoken,
        )
        .await
        .with_context(|| "parse synthetic shell spec on fallback driver")?;

    // Reuse the original `TargetDef` (preserves addr/inputs/outputs/hash
    // metadata the fallback's `run_shell` may read off of `req.target`)
    // but swap `raw_def` so pluginexec's `def::<TargetDef>()` downcast
    // sees its own type.
    let mut new_target = target.clone();
    new_target.raw_def = parse_resp.target_def.raw_def;

    // Everything but the def moves across, stdio and run options included:
    // `with_target` names every field, so a new one cannot be dropped here.
    let new_req = request.with_target(&new_target);
    let new_mreq = ManagedRunRequest {
        request: new_req,
        sandbox_dir,
        sandbox_ws_dir,
        sandbox_pkg_dir,
        inputs,
    };
    shell_fallback.driver.run_shell(new_mreq, ctoken).await
}

/// Finish the deferred fields that needed the sandbox.
///
/// One substitution pass over the author's own text, with `read` values the host
/// already resolved and `src` paths read off the staged inputs. Single-pass
/// deliberately: substituting the `read` values first and re-scanning would let
/// a producer's *output* be read as a reference.
fn complete_deferred(
    req: &mut RunRequest<'_, '_>,
    inputs: &[ManagedRunInput],
) -> anyhow::Result<()> {
    let mut runtime = hplugin::driver::RuntimeValues::new(&req.endpoints);
    runtime.allotment = req.allotment.as_ref();
    let addr = &req.target.addr;
    for (raw, slot) in req.deferred.iter_mut() {
        let DeferredValue::NeedsSandbox { reads, srcs } = slot else {
            continue;
        };
        let value = hcore::template::substitute(
            raw,
            hcore::template::DEFERRED_KINDS,
            |r| -> anyhow::Result<String> {
                // Not an address: this run's allotment or endpoint binding,
                // through the one resolver the host substitutes a field that
                // needs no sandbox with (ED15).
                if let Some(v) = runtime.resolve(r, addr)? {
                    return Ok(v);
                }
                // The host keyed both maps by the address exactly as the author
                // wrote it, so no re-parse and no normalization happens here.
                // The word says which map: one field may read a target and
                // name its file.
                if r.kind.is_some_and(hcore::template::is_value_kind)
                    && let Some(v) = reads.get(r.arg)
                {
                    return Ok(v.clone());
                }
                let origin_id = srcs.get(r.arg).ok_or_else(|| {
                    anyhow::anyhow!(
                        "the host did not resolve `{}` — a deferred value is filled in before the \
                         command runs, so this is a bug in heph rather than in the target's \
                         definition",
                        r.raw
                    )
                })?;
                staged_path(inputs, origin_id, r.arg)
            },
        )?;
        *slot = DeferredValue::Ready(value);
    }
    Ok(())
}

/// The single staged path of the input `origin_id` names.
///
/// The count is checked here rather than assumed: a reference pointed at a
/// producer that emits a binary *and* a man page has no single path, and saying
/// so with the file list beats substituting the first one in sort order.
fn staged_path(inputs: &[ManagedRunInput], origin_id: &str, arg: &str) -> anyhow::Result<String> {
    let input = inputs
        .iter()
        .find(|m| m.input.origin_id == origin_id)
        .ok_or_else(|| anyhow::anyhow!("`${{src:{arg}}}` was not staged"))?;
    let mut listed = input.listed_paths()?;
    match listed.len() {
        0 => anyhow::bail!(
            "`${{src:{arg}}}` staged no files, so there is no path to substitute. A `${{src:}}` \
             producer emits one file — narrow its `out`, or name a group with `|<group>`"
        ),
        1 => Ok(listed.swap_remove(0).to_string_lossy().into_owned()),
        n => {
            listed.sort_unstable();
            let all: Vec<_> = listed.iter().map(|p| p.to_string_lossy()).collect();
            anyhow::bail!(
                "`${{src:{arg}}}` staged {n} files ({}), so there is no single path to \
                 substitute. Name one with `${{src:{arg}|<group>}}`, or narrow the producer's \
                 `out`",
                all.join(", ")
            );
        }
    }
}

/// Tar, hash and stage every collectable output of a finished run, through
/// `hcore::blocking::run`.
///
/// This reads, tars and xxh3-hashes **every output byte** the target produced.
/// Run inline in an `async fn` it holds a tokio worker for that whole time, and
/// with `2 * ncpu` execute permits against `ncpu` workers, enough targets landing
/// at once park every one of them — the reactor, the timer wheel and every
/// in-flight transfer stop with them. A worker-second lost here is lost to the
/// entire runtime, not just to this target.
///
/// The clones are of the output *declarations* (a handful of small structs), not
/// of anything they name, and they buy the `'static` the pool needs.
///
/// Stops early, with a cancellation error, once `ctoken` is cancelled or this
/// future is dropped (see [`crate::stop`]): between output paths, between the
/// entries of a walked directory, and per chunk while packing.
///
/// `stage_dir` is heph's shared stage when the sandbox links read-only inputs
/// into it (the OS sandbox, see [`crate::stage`]): output globs and declared
/// paths follow those links, and no other directory link (see
/// [`crate::output_glob`]). `None` where inputs are real directories (FUSE).
///
/// `staged` is what [`OutputClaims::check_outputs`] returned: with it, as on a
/// Mac, a file whose name clashes with an input's is refused.
pub async fn collect_outputs(
    target: &hplugin::driver::targetdef::TargetDef,
    hashin: Option<&str>,
    ws_dir: &Path,
    sandbox_dir: &Path,
    stage_dir: Option<&Path>,
    staged: Option<StagedNames>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Vec<outputartifact::OutputArtifact>> {
    let outputs = target.outputs.clone();
    let support_files = target.support_files.clone();
    let hashin = tar_key(hashin).to_owned();
    let (ws_dir, sandbox_dir) = (ws_dir.to_path_buf(), sandbox_dir.to_path_buf());
    let stage_dir = stage_dir.map(Path::to_path_buf);
    crate::stop::run_blocking(ctoken, move |stop| {
        collect_outputs_inner(
            &outputs,
            &support_files,
            &hashin,
            &ws_dir,
            &sandbox_dir,
            stage_dir.as_deref(),
            staged.as_ref(),
            stop,
        )
    })
    .await
    // Called once the process exited zero, so whatever fails here failed
    // past it.
    .map_err(hplugin::error::AfterProcess::mark)
}

/// What the name of a run's collected tar has where the run's key goes. It is
/// for whoever looks into a sandbox: [`pack_to_artifact_tar`] makes each name
/// unique, with or without a key.
pub(crate) fn tar_key(hashin: Option<&str>) -> &str {
    hashin.unwrap_or("unkeyed")
}

/// The type and the name of each artifact that [`collect_outputs`] makes for
/// `target`.
pub fn collected_names(
    target: &hplugin::driver::targetdef::TargetDef,
) -> Vec<(outputartifact::Type, String)> {
    let groups = target.outputs.iter();
    let groups = groups.filter(|output| output.paths.iter().any(|path| path.collect));
    let support = (!target.support_files.is_empty())
        .then(|| (outputartifact::Type::SupportFile, SUPPORT_TAR.to_owned()));
    groups
        .map(|output| (outputartifact::Type::Output, group_tar(&output.group)))
        .chain(support)
        .collect()
}

const SUPPORT_TAR: &str = "support.tar";

fn group_tar(group: &str) -> String {
    format!("{group}.tar")
}

/// The synchronous body of [`collect_outputs`], split out so it can be handed to
/// `hcore::blocking::run` whole.
#[expect(
    clippy::too_many_arguments,
    reason = "the parameters of its one caller, and the stop"
)]
fn collect_outputs_inner(
    target_outputs: &[hplugin::driver::targetdef::Output],
    support_files: &[hplugin::driver::targetdef::path::Path],
    hashin: &str,
    ws_dir: &Path,
    sandbox_dir: &Path,
    stage_dir: Option<&Path>,
    staged: Option<&StagedNames>,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<Vec<outputartifact::OutputArtifact>> {
    let check = |members: &Members| match staged {
        Some(staged) => staged.refuse_outputs(members.0.iter().map(|(name, _)| (&**name, &**name))),
        None => Ok(()),
    };
    let mut artifacts = Vec::new();
    for output in target_outputs {
        if !output.paths.iter().any(|path| path.collect) {
            continue;
        }
        let mut members = Members::default();
        for path in &output.paths {
            if !path.collect {
                continue;
            }
            add_path(&mut members, ws_dir, stage_dir, path, &output.group, stop)?;
        }
        check(&members)?;
        let tar = members.into_tar();
        let tarpath = pack_to_artifact_tar(sandbox_dir, hashin, &output.group, tar, stop)?;
        // Owned: this tar exists only to be handed to the local cache, and
        // the sandbox it lives in is torn down right after that write.
        let content = TarPath(ContentPath::owned(tarpath.0));
        artifacts.push(
            outputartifact::OutputArtifact::new(outputartifact::Type::Output, content, tarpath.1)
                .with_group(output.group.as_str())
                .with_name(group_tar(&output.group)),
        );
    }
    if !support_files.is_empty() {
        let mut members = Members::default();
        for path in support_files {
            add_path(&mut members, ws_dir, stage_dir, path, "support", stop)?;
        }
        check(&members)?;
        let tar = members.into_tar();
        let (tarpath, hashout) = pack_to_artifact_tar(sandbox_dir, hashin, "support", tar, stop)?;
        let content = TarPath(ContentPath::owned(tarpath));
        artifacts.push(
            outputartifact::OutputArtifact::new(
                outputartifact::Type::SupportFile,
                content,
                hashout,
            )
            .with_name(SUPPORT_TAR),
        );
    }
    Ok(artifacts)
}

/// The name prefix of a write-back tar (`writeback-<hashin>-<group>.tar`).
/// An `out` tar's name starts with its hex `hashin` or `unkeyed`, so the two
/// namespaces never meet, whatever the groups are called.
pub const WRITE_BACK_TAR_PREFIX: &str = "writeback-";

/// The directory, directly under a run's sandbox, every collected tar is
/// packed into.
pub const COLLECT_ARTIFACTS_DIR: &str = "heph-collect-artifacts";

/// Pack the `in_place` paths a failed run writes back (D16, D18): every
/// collected path whose mode is `InPlace { write_on_failure: true }`, one tar
/// per group, named under [`WRITE_BACK_TAR_PREFIX`].
///
/// **Lenient**, unlike [`collect_outputs`]: a declared file or directory the
/// run never wrote is skipped, so a fixer that died before one file keeps
/// every other fix. A path that exists with the wrong kind is still an error.
///
/// A group that adds no file — none of its paths exist, or every file is
/// `excluded` — packs no tar and returns no artifact for it. Nothing is
/// written under the sandbox for that group, so [`pack_to_artifact_tar`]'s
/// guard against a removed sandbox (its `create_dir`) never runs for it.
///
/// A file `excluded` matches (the target's `failure_out`) is never packed: a
/// diagnostic is kept in the failure slot, and must not land in the tree as
/// an input other targets key on. `stop` is polled per file, as
/// [`collect_outputs`] polls it.
pub(crate) fn collect_write_back_inner(
    target_outputs: &[hplugin::driver::targetdef::Output],
    excluded: &crate::failure_out::FailureOutMatch,
    hashin: &str,
    ws_dir: &Path,
    sandbox_dir: &Path,
    stage_dir: Option<&Path>,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<Vec<outputartifact::OutputArtifact>> {
    let reading = Reading::Build {
        missing_ok: true,
        skip: &|rel: &Path| excluded.matches(rel),
        stage_dir,
    };
    let prefixed = format!("{WRITE_BACK_TAR_PREFIX}{hashin}");
    let mut artifacts = Vec::new();
    for output in target_outputs {
        let mut tar: Option<hartifactcontent::tar::TarPacker> = None;
        for path in output
            .paths
            .iter()
            .filter(|p| p.collect && crate::failure_out::writes_back_on_failure(&p.codegen_tree))
        {
            add_content(
                &mut |source, member| {
                    tar.get_or_insert_with(hartifactcontent::tar::TarPacker::new)
                        .create_file(source, member);
                },
                ws_dir,
                &path.content,
                &output.group,
                stop,
                reading,
            )?;
        }
        let Some(tar) = tar else {
            continue;
        };
        let (tarpath, hashout) =
            pack_to_artifact_tar(sandbox_dir, &prefixed, &output.group, tar, stop)?;
        // Borrowed: a write-back is read over the tree, never moved into the
        // cache.
        let content = TarPath(ContentPath::borrowed(tarpath));
        artifacts.push(
            outputartifact::OutputArtifact::new(outputartifact::Type::Output, content, hashout)
                .with_group(output.group.as_str())
                .with_name(format!("{}.tar", output.group)),
        );
    }
    Ok(artifacts)
}

/// Which target each file below `ws_dir` came from, by its path there. Only
/// inputs carrying the `source_map=true` annotation contribute; everything else
/// is skipped so the map stays empty by default.
///
/// A file two sources expose (which only the fs provider's may, see
/// [`check_shared`]) maps to the first address in sorted order: the key
/// holds both addresses, not the order of the inputs.
pub fn source_map<'a>(
    inputs: &'a [ManagedRunInput],
    ws_dir: &Path,
) -> anyhow::Result<BTreeMap<PathBuf, &'a Addr>> {
    let mut source_map = BTreeMap::new();
    for managed_input in inputs {
        if !wants_source_map(&managed_input.input.annotations) {
            continue;
        }
        if managed_input.unpack_root != ws_dir {
            continue;
        }
        if matches!(
            managed_input.input.artifact.r#type,
            inputartifact::Type::Support
        ) {
            continue;
        }
        let source_addr = &managed_input.input.source_addr;
        // Compiled once per input, outside the per-path loop below.
        let filters = hartifactcontent::PathFilter::new(&managed_input.input.filters);
        // Enumerate the artifact's own paths directly instead of reading
        // list_path: after group expansion, multiple inputs share parent
        // origin_id → `ListPaths` gives them one shared file (opened append).
        // Reading that shared list per-input would let the last-iterated input's
        // source_addr overwrite earlier ones for paths only the earlier inputs
        // produced. `entry_paths` is header-only for tar-backed content, so this
        // maps paths without reading the file bytes.
        let content = managed_input.input.artifact.content.as_ref();
        for rel in content.entry_paths().with_context(|| {
            format!(
                "enumerate content for source_map (source={})",
                source_addr.format()
            )
        })? {
            if filters.matches(&rel) {
                hold_first(&mut source_map, rel, source_addr);
            }
        }
    }
    Ok(source_map)
}

/// Keeps for `path` the address whose text sorts first.
fn hold_first<'a, P: Ord>(map: &mut BTreeMap<P, &'a Addr>, path: P, addr: &'a Addr) {
    map.entry(path)
        .and_modify(|held| {
            if addr != *held && addr.format() < held.format() {
                *held = addr;
            }
        })
        .or_insert(addr);
}

/// Build the source_map.json contents from the opted-in inputs. Returns an empty
/// map when no input opts in — callers skip writing the file in that case.
///
/// Paths that are the same text once what isn't UTF-8 is replaced are one here.
pub(crate) fn build_source_map(
    inputs: &[ManagedRunInput],
    ws_dir: &Path,
) -> anyhow::Result<BTreeMap<String, String>> {
    let mut by_text = BTreeMap::new();
    for (path, addr) in source_map(inputs, ws_dir)? {
        hold_first(&mut by_text, path.to_string_lossy().into_owned(), addr);
    }
    let texts = by_text.into_iter();
    Ok(texts.map(|(path, addr)| (path, addr.format())).collect())
}

/// Write `source_map.json` into the sandbox package dir, but only when at
/// least one input opted in. With no opted-in inputs the map is empty and the
/// file is skipped entirely — consumers (e.g. golist) treat a missing file as
/// an empty map.
/// [`write_source_map`] through `hcore::blocking::run`, taking and returning the inputs so
/// the job can own them.
///
/// Cheap when nothing opts in — but an input that does costs an `entry_paths()`
/// per artifact, which for tar-backed cache content is a header scan over a
/// sqlite blob. That is real I/O and it does not belong on a tokio worker.
///
/// A job stopped by `ctoken` or by this future being dropped (see
/// [`crate::stop`]) writes no file: it would land in a sandbox the next run of
/// the target may already own.
pub async fn write_source_map_blocking(
    inputs: Vec<ManagedRunInput>,
    ws_dir: &Path,
    sandbox_pkg_dir: &Path,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<Vec<ManagedRunInput>> {
    let (ws_dir, sandbox_pkg_dir) = (ws_dir.to_path_buf(), sandbox_pkg_dir.to_path_buf());
    crate::stop::run_blocking(ctoken, move |stop| {
        write_source_map(&inputs, &ws_dir, &sandbox_pkg_dir, stop)?;
        anyhow::Ok(inputs)
    })
    .await
}

pub fn write_source_map(
    inputs: &[ManagedRunInput],
    ws_dir: &Path,
    sandbox_pkg_dir: &Path,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    let source_map = build_source_map(inputs, ws_dir)?;
    if source_map.is_empty() {
        return Ok(());
    }
    if stop() {
        return Err(crate::stop::cancelled());
    }
    let source_map_json =
        serde_json::to_string(&source_map).with_context(|| "serialize source_map")?;
    fs::write(sandbox_pkg_dir.join("source_map.json"), source_map_json)
        .with_context(|| "write source_map.json")?;
    Ok(())
}

/// Where `input` materializes: `<sandbox>/exec_<root>` when it carries an
/// `unpack_root` annotation, else the sandbox workspace dir.
///
/// A support input carries its dep's annotations, so it lands in the same tree
/// as that dep's outputs. A tool's `sdk/bin/x` and its support `sdk/lib/` then
/// keep the relative layout they had in the producer's sandbox, which is what
/// a launcher that finds its files from its own path relies on.
pub fn resolve_unpack_root(input: &RunInput, sandbox_dir: &Path, ws_dir: &Path) -> PathBuf {
    input
        .annotations
        .get("unpack_root")
        .map(|root| sandbox_dir.join(format!("exec_{root}")))
        .unwrap_or_else(|| ws_dir.to_path_buf())
}

/// The workspace dir of the sandbox at `sandbox_dir`: where an input without
/// an `unpack_root` lands, at its workspace-relative path. The one place the
/// layout is spelled: both sandbox runners create it ([`group_inputs`]), and
/// `heph run --prepare` predicts an invocation's paths from it.
pub fn ws_dir(sandbox_dir: &Path) -> PathBuf {
    sandbox_dir.join("ws")
}

/// Where each Dep input's list file goes: `list/input_<n>.list`, one per
/// `origin_id`, numbered in the order of the ids: the run can list the
/// directory, and no cache key holds the order the inputs arrive in. The
/// `origin_id` itself stays out of the name, since it is the driver's own.
///
/// The order of the lines inside a list is not part of any contract: the
/// inputs of one origin append to it as they are staged, which the key does
/// not hold either. A driver sorts what it shows its run.
#[derive(Debug, Clone)]
pub struct ListPaths {
    dir: PathBuf,
    by_origin: HashMap<String, usize>,
}

impl ListPaths {
    pub fn new<'i>(dir: PathBuf, inputs: impl IntoIterator<Item = &'i RunInput>) -> Self {
        let origins: BTreeSet<&str> = inputs
            .into_iter()
            .filter(|i| matches!(i.artifact.r#type, inputartifact::Type::Dep))
            .map(|i| i.origin_id.as_str())
            .collect();
        let by_origin = origins
            .into_iter()
            .enumerate()
            .map(|(n, id)| (id.to_owned(), n))
            .collect();
        Self { dir, by_origin }
    }

    /// `input`'s list file, shared by every input of its origin; `None` for a
    /// Support input, which has none.
    pub fn path_for(&self, input: &RunInput) -> anyhow::Result<Option<PathBuf>> {
        match input.artifact.r#type {
            inputartifact::Type::Support => Ok(None),
            inputartifact::Type::Dep => {
                let n = self.by_origin.get(&input.origin_id).with_context(|| {
                    format!(
                        "no list file was laid out for the input from {}",
                        input.source_addr.format()
                    )
                })?;
                Ok(Some(self.dir.join(format!("input_{n}.list"))))
            }
            #[cfg(not(feature = "in-tree"))]
            other => anyhow::bail!("an input of the type {other:?}, which is not known here"),
        }
    }
}

/// A run's sandbox skeleton, as both sandbox runners lay it out: the `ws` and
/// `list` dirs, created, and the inputs grouped by unpack root.
#[derive(Debug)]
pub struct GroupedInputs {
    pub ws_dir: PathBuf,
    pub lists: ListPaths,
    /// Each input under its [`resolve_unpack_root`], in input order within a
    /// root; the map orders the roots.
    pub groups: BTreeMap<PathBuf, Vec<RunInput>>,
}

/// Creates `<sandbox_dir>/ws` and `<sandbox_dir>/list` and groups `inputs` by
/// where each materializes. Shared by the OS and FUSE runners, so the grouping
/// both the collision check and the unpack rely on has one definition.
pub fn group_inputs(inputs: Vec<RunInput>, sandbox_dir: &Path) -> anyhow::Result<GroupedInputs> {
    let ws_dir = ws_dir(sandbox_dir);
    fs::create_dir_all(&ws_dir).with_context(|| format!("create ws dir {:?}", ws_dir))?;

    let list_dir = sandbox_dir.join("list");
    fs::create_dir_all(&list_dir).with_context(|| format!("create list dir {:?}", list_dir))?;

    let lists = ListPaths::new(list_dir, &inputs);
    let mut groups: BTreeMap<PathBuf, Vec<RunInput>> = BTreeMap::new();
    for input in inputs {
        let unpack_root = resolve_unpack_root(&input, sandbox_dir, &ws_dir);
        groups.entry(unpack_root).or_default().push(input);
    }
    Ok(GroupedInputs {
        ws_dir,
        lists,
        groups,
    })
}

/// Writes `input`'s tree into `unpack_root` through [`unpack_blocking`] (off the
/// worker, stopped by the run's cancellation), with the error context both
/// sandbox runners give a failed unpack.
async fn unpack_input(
    input: &RunInput,
    unpack_root: &Path,
    list_path: Option<PathBuf>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    unpack_blocking(
        Arc::clone(&input.artifact.content),
        unpack_root.to_path_buf(),
        list_path,
        input.filters.clone(),
        ctoken,
    )
    .await
    .with_context(|| {
        format!(
            "unpack the input from {} into {:?}",
            input.source_addr.format(),
            unpack_root,
        )
    })
}

/// What an input puts at its unpack root. Two inputs of one run with equal
/// trees and one root put the same files at the same paths: a target named in
/// two places of a declaration is an input for each of them.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct InputTree {
    producer: Addr,
    hashout: String,
    /// Sorted, as in the key.
    filters: Vec<String>,
    /// Only a `Dep` has a list file, which a second input's is made from.
    listed: bool,
}

impl InputTree {
    /// `None` for a content without a hash, which is equal to no other.
    pub fn of(input: &RunInput) -> Option<Self> {
        // One whose hashout cannot be read fails where its content is read.
        let hashout = input.artifact.content.hashout().ok()?;
        if hashout.is_empty() {
            return None;
        }
        let mut filters = input.filters.clone();
        filters.sort_unstable();
        Some(Self {
            producer: input.source_addr.clone(),
            hashout,
            filters,
            listed: matches!(input.artifact.r#type, inputartifact::Type::Dep),
        })
    }
}

/// Unpacks the inputs of one run, and each tree once per unpack root: a later
/// input with the same one only gets its own list file, with the lines that
/// the unpack wrote for the first.
#[derive(Debug, Default)]
pub struct Unpacker {
    done: HashMap<PathBuf, HashMap<InputTree, Option<ListedLines>>>,
}

/// The lines one unpack appended to a list file, which other inputs of the
/// same origin append to as well.
#[derive(Debug, Clone)]
struct ListedLines {
    list: PathBuf,
    from: u64,
    to: u64,
}

impl Unpacker {
    /// Writes `input`'s tree into `unpack_root`, unless an earlier input did,
    /// and appends the paths of its files to `list_path`.
    pub async fn unpack(
        &mut self,
        input: &RunInput,
        unpack_root: &Path,
        list_path: Option<PathBuf>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<()> {
        let Some(tree) = InputTree::of(input) else {
            return unpack_input(input, unpack_root, list_path, ctoken).await;
        };
        let done = self.done.entry(unpack_root.to_path_buf()).or_default();
        if let Some(lines) = done.get(&tree) {
            let (Some(lines), Some(list_path)) = (lines, list_path) else {
                return Ok(());
            };
            let lines = lines.clone();
            return crate::stop::run_blocking(ctoken, move |_| lines.append_to(&list_path))
                .await
                .with_context(|| {
                    format!("list the files of the input from {}", input.source_addr)
                });
        }
        let from = list_path.as_deref().map(list_len).transpose()?;
        unpack_input(input, unpack_root, list_path.clone(), ctoken).await?;
        let lines = match (list_path, from) {
            (Some(list), Some(from)) => {
                let to = list_len(&list)?;
                Some(ListedLines { list, from, to })
            }
            _ => None,
        };
        done.insert(tree, lines);
        Ok(())
    }
}

impl ListedLines {
    fn append_to(&self, list_path: &Path) -> anyhow::Result<()> {
        use std::io::{Read as _, Seek as _};
        let read = || -> io::Result<Vec<u8>> {
            let mut list = fs::File::open(&self.list)?;
            list.seek(io::SeekFrom::Start(self.from))?;
            let mut lines = Vec::new();
            list.take(self.to.saturating_sub(self.from))
                .read_to_end(&mut lines)?;
            Ok(lines)
        };
        let lines = read().with_context(|| format!("read list file {:?}", self.list))?;
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(list_path)
            .and_then(|mut list| list.write_all(&lines))
            .with_context(|| format!("append to list file {:?}", list_path))
    }
}

/// The length of the list file at `path`, 0 before an input wrote to it.
fn list_len(path: &Path) -> anyhow::Result<u64> {
    match fs::metadata(path) {
        Ok(meta) => Ok(meta.len()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(0),
        Err(err) => Err(err).with_context(|| format!("stat list file {:?}", path)),
    }
}

/// Reject two *different* producer targets writing the same file into one
/// sandbox. Keyed on producer identity (`source_addr`), per the sandbox
/// isolation model: a materialized path has exactly one owning target. A path
/// claimed by the *same* `source_addr` more than once — a diamond dependency, or
/// a target depended on twice — resolves to a single owner and is allowed, as
/// long as its outputs agree on what is there (see [`check_shared`]).
///
/// Only file and symlink paths are claimed — directory entries are excluded,
/// so shared parent directories never trip the check (two targets may populate
/// disjoint files under a common dir). A path below another input's file or
/// symlink is refused (see [`check_nested`]). `filters` are honored so a
/// partially-consumed input only claims the paths it exposes.
///
/// Path enumeration goes through [`Content::entry_paths`], which the tar-backed
/// cache artifact implements as a header-only scan (seeking past file data), so
/// the check stays cheap and does not read the input bytes the FUSE path is
/// designed never to touch — the format detail stays behind the trait. For a
/// zstd-compressed blob the scan decodes the frames that hold tar headers and
/// skips those holding only file data.
///
/// On a Mac two paths that differ and are one file there are rejected as well
/// ([`OutputClaims::refuse_case_clashes`]), directories included.
///
/// Runs on the execution (cache-miss) path before any input is materialized, so
/// a collision fails fast with both producers named rather than silently
/// last-write-wins in the sandbox (regular deps `File::create`-truncate; FUSE
/// layers shadow by registration order — neither surfaces the conflict).
///
/// Synchronous and I/O-bound: call it from
/// [`detect_output_collisions_blocking`] rather than directly from an `async fn`.
pub fn detect_output_collisions(groups: &BTreeMap<PathBuf, Vec<RunInput>>) -> anyhow::Result<()> {
    detect_output_collisions_with_stop(groups, &|| false).map(drop)
}

/// [`detect_output_collisions`], returning a cancellation error before the
/// next input's enumeration once `stop` reads true. What it returns is every
/// input's paths, for [`OutputClaims::check_outputs`].
pub fn detect_output_collisions_with_stop<'a>(
    groups: &'a BTreeMap<PathBuf, Vec<RunInput>>,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<OutputClaims<'a>> {
    let mut claims = OutputClaims::default();
    for (unpack_root, inputs) in groups {
        for input in inputs {
            if stop() {
                return Err(crate::stop::cancelled());
            }
            claims.claim_input(unpack_root, input)?;
        }
    }
    claims.refuse_case_clashes()?;
    Ok(claims)
}

/// The names that a target's declaration gives its outputs and support files,
/// for [`OutputClaims::check_outputs`] on a Mac.
#[derive(Debug)]
pub struct DeclaredOutputs {
    /// Where they are written, and the inputs without an `unpack_root` too.
    ws_dir: PathBuf,
    /// Each one's path, or for a glob the directory its matches are in, and
    /// what is declared.
    names: Vec<(String, String)>,
    /// Whether the run decides on some of the names.
    more: bool,
}

impl DeclaredOutputs {
    /// `None` on Linux, where an output may differ from an input only in case:
    /// they are two files.
    pub fn new(target: &hplugin::driver::targetdef::TargetDef, ws_dir: &Path) -> Option<Self> {
        hcore::case_clash::refused_here().then(|| Self::of(target, ws_dir))
    }

    fn of(target: &hplugin::driver::targetdef::TargetDef, ws_dir: &Path) -> Self {
        let mut more = false;
        let paths = target.outputs.iter().flat_map(|output| &output.paths);
        let names = paths.chain(&target.support_files).map(|path| {
            let (name, declared) = match &path.content {
                Content::FilePath(file) => return (file.clone(), file.clone()),
                Content::DirPath(dir) => (dir.trim_end_matches('/'), dir),
                Content::Glob(glob) => (literal_dir(glob), glob),
                #[cfg(not(feature = "in-tree"))]
                _ => return Default::default(),
            };
            more = true;
            (name.to_owned(), declared.clone())
        });
        Self {
            names: names.collect(),
            ws_dir: ws_dir.to_path_buf(),
            more,
        }
    }
}

/// The directory that all matches of `glob` are in, as far as `glob` spells it
/// out.
fn literal_dir(glob: &str) -> &str {
    let literal = glob.split(['*', '?', '[']).next().unwrap_or_default();
    if literal.len() == glob.len() {
        return glob;
    }
    literal.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// Whose each path is that a run's inputs have in its workspace directory, on a
/// Mac. No two of them clash ([`OutputClaims::refuse_case_clashes`]).
#[derive(Debug)]
pub struct StagedNames {
    ws_dir: PathBuf,
    /// Absolute, as they were claimed.
    paths: Vec<(PathBuf, Addr)>,
}

impl StagedNames {
    fn names(&self) -> impl Iterator<Item = (&[u8], &Addr)> + Clone {
        self.paths
            .iter()
            .filter_map(|(path, addr)| Some((name_below(&self.ws_dir, path)?, addr)))
    }

    /// Refuse one of `outputs` that is one file on a Mac with an input, or
    /// whose directory is, unless it is spelled the same: there the run writes
    /// over the input, on Linux beside it. Each has its path and what it is
    /// declared as.
    fn refuse_outputs<'p>(
        &self,
        outputs: impl Iterator<Item = (&'p str, &'p str)> + Clone,
    ) -> anyhow::Result<()> {
        let staged = self.names().map(|(name, _)| name);
        let names = outputs.clone().map(|(name, _)| name.as_bytes());
        let Some(clash) = hcore::case_clash::find_against(staged, names) else {
            return Ok(());
        };
        let input = owner_of(self.names(), &clash.first).context("the first path has no owner")?;
        let declared = outputs.clone().find_map(|(name, declared)| {
            let below = name.strip_prefix(&*clash.second)?;
            (below.is_empty() || below.starts_with('/')).then_some(declared)
        });
        let output = match declared.context("the second path is no output's")? {
            same if same.trim_end_matches('/') == clash.second => " of its outputs".to_owned(),
            below => format!(" (in {} of its outputs)", below.escape_default()),
        };
        anyhow::bail!(
            "the target {}",
            clash.held_in(
                [&format!("{input}, an input,"), &output],
                "do not take that input"
            )
        )
    }
}

/// `path`, which `root` was joined with, without it.
fn name_below<'p>(root: &Path, path: &'p Path) -> Option<&'p [u8]> {
    let path = path.as_os_str().as_encoded_bytes();
    let below = path.strip_prefix(root.as_os_str().as_encoded_bytes())?;
    Some(below.strip_prefix(b"/").unwrap_or(below))
}

/// Whose `name` is, with the file below it when it is a directory.
fn owner_of<'p>(owners: impl Iterator<Item = (&'p [u8], &'p Addr)>, name: &str) -> Option<String> {
    let claimed = owners.filter_map(|(path, addr)| {
        let path = String::from_utf8_lossy(path);
        let below = path.strip_prefix(name)?;
        if below.is_empty() {
            return Some((String::new(), addr));
        }
        let file = below.starts_with('/').then(|| path.escape_default());
        file.map(|file| (file.to_string(), addr))
    });
    let (file, addr) = claimed.min_by(|(a, _), (b, _)| a.cmp(b))?;
    Some(match &*file {
        "" => format!(" of {addr}"),
        file => format!(" (in {file} of {addr})"),
    })
}

/// The core of [`detect_output_collisions`]: every absolute sandbox path
/// claimed so far, and the input that brought it first. A runner that already
/// holds an input's index (the FUSE runner's layers) claims it with
/// [`OutputClaims::claim_indexed`] rather than enumerating the content again.
/// Once all are claimed, [`OutputClaims::refuse_case_clashes`] has the last word.
#[derive(Debug, Default)]
pub struct OutputClaims<'a> {
    owners: HashMap<PathBuf, Rc<Claimant<'a>>>,
    /// The trees that [`claim_input`](Self::claim_input) enumerated, by unpack
    /// root: a second input with the same one claims nothing new.
    claimed: HashMap<&'a Path, HashSet<InputTree>>,
    /// Every directory above a claimed path. Unless `nested`, no input brings a
    /// file or a link at any of them, so nothing above one needs a look again.
    dirs: HashSet<PathBuf>,
    /// One artifact holds both a file or a link and a path below it, which only
    /// a tar a plugin made can. It is not in its own way, but another input may
    /// be, so every directory above a path is looked at from then on.
    nested: bool,
}

/// An input that claims paths. What it takes a read to know is read once, and
/// only when one of its paths meets another input's.
#[derive(Debug)]
struct Claimant<'a> {
    unpack_root: &'a Path,
    input: &'a RunInput,
    index: Option<&'a TarIndex>,
    hashout: OnceCell<String>,
    entries: OnceCell<HashMap<PathBuf, ClaimedEntry>>,
}

/// What an input brings at a path, its bytes aside.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClaimedEntry {
    File { x: bool },
    Link(PathBuf),
}

impl std::fmt::Display for ClaimedEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File { x: true } => f.write_str("an executable file"),
            Self::File { x: false } => f.write_str("a file that is not executable"),
            Self::Link(target) => write!(f, "a symlink to '{}'", target.display()),
        }
    }
}

impl ClaimedEntry {
    /// `None` for a directory.
    fn from_index(entry: &IndexEntry) -> Option<Self> {
        match &entry.kind {
            IndexEntryKind::File => Some(Self::File {
                x: entry.mode & 0o111 != 0,
            }),
            IndexEntryKind::Symlink(target) => Some(Self::Link(target.clone())),
            IndexEntryKind::Dir => None,
        }
    }
}

impl<'a> Claimant<'a> {
    fn new(unpack_root: &'a Path, input: &'a RunInput, index: Option<&'a TarIndex>) -> Rc<Self> {
        Rc::new(Self {
            unpack_root,
            input,
            index,
            hashout: OnceCell::new(),
            entries: OnceCell::new(),
        })
    }

    fn addr(&self) -> &'a Addr {
        &self.input.source_addr
    }

    fn hashout(&self) -> anyhow::Result<&str> {
        if let Some(hashout) = self.hashout.get() {
            return Ok(hashout);
        }
        let hashout = self.input.artifact.content.hashout().with_context(|| {
            format!(
                "hash the input from {} for output-collision check",
                self.addr().format()
            )
        })?;
        Ok(self.hashout.get_or_init(|| hashout))
    }

    /// `abs` as a message names it: without the sandbox directory, which
    /// changes from run to run and under FUSE holds a process id.
    fn shown<'p>(&self, abs: &'p Path) -> std::path::Display<'p> {
        abs.strip_prefix(self.unpack_root).unwrap_or(abs).display()
    }

    /// Whether both hold one artifact of one target: a diamond, or a target
    /// depended on twice. It cannot be in its own way. Two contents without a
    /// hash are not known to be one, unless they are one object.
    fn same_artifact(&self, other: &Self) -> anyhow::Result<bool> {
        let (a, b) = (&self.input.artifact.content, &other.input.artifact.content);
        Ok(self.addr() == other.addr()
            && (Arc::ptr_eq(a, b)
                || (!self.hashout()?.is_empty() && self.hashout()? == other.hashout()?)))
    }

    /// What this input brings at the sandbox path `abs`, one of its own.
    fn entry(&self, abs: &Path) -> anyhow::Result<ClaimedEntry> {
        let rel = abs
            .strip_prefix(self.unpack_root)
            .with_context(|| format!("place {abs:?} under {:?}", self.unpack_root))?;
        let entry = match self.index {
            Some(index) => (index.entries.get(rel))
                .or_else(|| index.entries.get(&Path::new(".").join(rel)))
                .and_then(ClaimedEntry::from_index),
            None => self.entries()?.get(rel).cloned(),
        };
        entry.with_context(|| format!("find {rel:?} in the input from {}", self.addr().format()))
    }

    fn entries(&self) -> anyhow::Result<&HashMap<PathBuf, ClaimedEntry>> {
        if let Some(entries) = self.entries.get() {
            return Ok(entries);
        }
        let entries = self.read_entries().with_context(|| {
            format!(
                "read the modes of the input from {} for output-collision check",
                self.addr().format()
            )
        })?;
        Ok(self.entries.get_or_init(|| entries))
    }

    fn read_entries(&self) -> anyhow::Result<HashMap<PathBuf, ClaimedEntry>> {
        let content = &self.input.artifact.content;
        if let Some(reader) = content.seekable_reader()? {
            return Ok(TarIndex::build(reader)?
                .entries
                .into_iter()
                .filter_map(|(path, e)| {
                    Some((undotted(&path).to_owned(), ClaimedEntry::from_index(&e)?))
                })
                .collect());
        }
        content
            .walk()?
            .map(|entry| {
                let entry = entry?;
                let kind = match entry.kind {
                    WalkEntryKind::File { x, .. } => ClaimedEntry::File { x },
                    WalkEntryKind::Symlink { target } => ClaimedEntry::Link(target),
                };
                Ok((undotted(&entry.path).to_owned(), kind))
            })
            .collect()
    }

    /// Both inputs as a message names them.
    fn names(&self, other: &Self) -> [String; 2] {
        let (a, b) = (self.addr().format(), other.addr().format());
        if a == b {
            [
                format!("one output of {a}"),
                format!("another output of {b}"),
            ]
        } else {
            [a, b]
        }
    }
}

/// `./x` is `x`; inside a path `Path` itself sees to it.
fn undotted(rel: &Path) -> &Path {
    rel.strip_prefix(".").unwrap_or(rel)
}

impl<'a> OutputClaims<'a> {
    /// Claim the paths `input` exposes under `unpack_root`, enumerated through
    /// [`Content::entry_paths`](hartifactcontent::Content::entry_paths) and
    /// narrowed by its `filters`.
    pub fn claim_input(
        &mut self,
        unpack_root: &'a Path,
        input: &'a RunInput,
    ) -> anyhow::Result<()> {
        if let Some(tree) = InputTree::of(input)
            && !self.claimed.entry(unpack_root).or_default().insert(tree)
        {
            return Ok(());
        }
        let paths = input.artifact.content.entry_paths().with_context(|| {
            format!(
                "enumerate paths of the input from {} for output-collision check",
                input.source_addr.format(),
            )
        })?;
        let filters = hartifactcontent::PathFilter::new(&input.filters);
        self.claim(
            &Claimant::new(unpack_root, input, None),
            paths
                .iter()
                .map(PathBuf::as_path)
                .filter(|rel| filters.matches(rel)),
        )
    }

    /// [`Self::claim_input`] for an input whose `index`, already narrowed by
    /// its filters, the caller holds.
    pub fn claim_indexed(
        &mut self,
        unpack_root: &'a Path,
        input: &'a RunInput,
        index: &'a TarIndex,
    ) -> anyhow::Result<()> {
        self.claim(
            &Claimant::new(unpack_root, input, Some(index)),
            index
                .entries
                .iter()
                .filter(|(_, e)| !matches!(e.kind, IndexEntryKind::Dir))
                .map(|(p, _)| p.as_path()),
        )
    }

    /// Claim `rel_paths`, the file and symlink paths `claimant` exposes. Errors
    /// on the first that is in the way of another input's.
    fn claim<'p>(
        &mut self,
        claimant: &Rc<Claimant<'a>>,
        rel_paths: impl IntoIterator<Item = &'p Path>,
    ) -> anyhow::Result<()> {
        for rel in rel_paths {
            let abs = claimant.unpack_root.join(undotted(rel));
            if let Some(owner) = self.owners.get(&abs) {
                check_shared(&abs, owner, claimant)?;
                continue;
            }
            for dir in abs.ancestors().skip(1) {
                if !self.nested && self.dirs.contains(dir) {
                    break;
                }
                if let Some(owner) = self.owners.get(dir) {
                    check_nested((dir, owner), (&abs, claimant))?;
                    self.nested = true;
                }
                self.dirs.insert(dir.to_path_buf());
            }
            if self.dirs.contains(&abs) {
                // Someone brings a path below this one: name the first.
                let mut below: Vec<_> = self
                    .owners
                    .iter()
                    .filter(|(path, _)| path.starts_with(&abs))
                    .collect();
                below.sort_unstable_by_key(|(path, _)| *path);
                for (path, owner) in below {
                    check_nested((&abs, claimant), (path, owner))?;
                }
                self.nested = true;
            }
            self.owners.insert(abs, Rc::clone(claimant));
        }
        Ok(())
    }

    /// On a Mac, refuse two claimed paths under one unpack root that are one
    /// file there ([`hcore::case_clash`]), or whose directories are: the second
    /// input would replace, or join, what the first brought. Two artifacts of
    /// one target too, which a remote cache can have from Linux. Asked once,
    /// after the last claim. On Linux they are two files, and nothing is looked
    /// at.
    pub fn refuse_case_clashes(&self) -> anyhow::Result<()> {
        if !hcore::case_clash::refused_here() {
            return Ok(());
        }
        self.refuse_case_clashes_on_a_mac()
    }

    /// [`refuse_case_clashes`](Self::refuse_case_clashes) where it applies.
    /// Which pair is named does not depend on the order of the inputs.
    fn refuse_case_clashes_on_a_mac(&self) -> anyhow::Result<()> {
        let mut roots: BTreeMap<&OsStr, Vec<(&[u8], &Addr)>> = BTreeMap::new();
        for (path, claimant) in &self.owners {
            if let Some(name) = name_below(claimant.unpack_root, path) {
                let names = roots.entry(claimant.unpack_root.as_os_str()).or_default();
                names.push((name, claimant.addr()));
            }
        }
        for mut names in roots.into_values() {
            // Sorted, one directory's paths are next to each other, which is
            // what makes `find` cheap.
            names.sort_unstable_by_key(|(name, _)| *name);
            let Some(clash) = hcore::case_clash::find(names.iter().map(|(name, _)| *name)) else {
                continue;
            };
            let owner = |name| owner_of(names.iter().copied(), name);
            let first = owner(&clash.first).context("the first path has no owner")?;
            let second = owner(&clash.second).context("the second path has no owner")?;
            anyhow::bail!(
                "the sandbox {}",
                clash.held_in(
                    [&first, &second],
                    "do not take both as inputs of one target"
                )
            );
        }
        Ok(())
    }

    /// Refuse a declared output that is one file on a Mac with a claimed path,
    /// but is spelled differently, before the target runs. The names that only
    /// the run makes are for [`collect_outputs`] to check, against what this
    /// returns. Called after [`refuse_case_clashes`](Self::refuse_case_clashes).
    /// Without `outputs`, as on Linux, there is nothing to check.
    pub fn check_outputs(
        self,
        outputs: Option<&DeclaredOutputs>,
    ) -> anyhow::Result<Option<StagedNames>> {
        let Some(outputs) = outputs else {
            return Ok(None);
        };
        let ws_dir = outputs.ws_dir.as_path();
        let paths = self
            .owners
            .into_iter()
            .filter(|(_, claimant)| claimant.unpack_root.as_os_str() == ws_dir.as_os_str())
            .map(|(path, claimant)| (path, claimant.addr().clone()))
            .collect();
        let staged = StagedNames {
            ws_dir: ws_dir.to_path_buf(),
            paths,
        };
        let names = outputs.names.iter();
        staged.refuse_outputs(names.map(|(name, declared)| (&**name, &**declared)))?;
        Ok(outputs.more.then_some(staged))
    }
}

/// Whether two inputs may both bring `abs`.
fn check_shared(abs: &Path, first: &Claimant, second: &Claimant) -> anyhow::Result<()> {
    // Two fs-provider inputs (e.g. a `glob` and a specific `file`) expose the
    // *same* workspace source — the fs provider only surfaces existing files,
    // it never materializes — so their overlap is benign. Mirrors the
    // `validate` codegen-overlap exemption. Any other two targets collide,
    // whatever they bring.
    if first.addr() != second.addr() && !(is_fs_source(first.addr()) && is_fs_source(second.addr()))
    {
        anyhow::bail!(
            "output collision: {} is produced by two different targets \
             ({} and {}); a sandbox file may be provided by only one target",
            first.shown(abs),
            first.addr().format(),
            second.addr().format(),
        )
    }
    if first.same_artifact(second)? {
        return Ok(());
    }
    let (a, b) = (first.entry(abs)?, second.entry(abs)?);
    if a == b {
        return Ok(());
    }
    let [first_name, second_name] = first.names(second);
    anyhow::bail!(
        "output collision: {} is {a} in {first_name} and {b} in {second_name}; which one the \
         sandbox gets would depend on the order of the inputs. Make the two the same, or depend \
         on only one",
        first.shown(abs),
    )
}

/// Refuse `below`, a path under `above`, where another input brings a file or a
/// link: no directory can be there for it. Through a link to a directory it
/// would land in the link's target or replace the link, depending on the order
/// of the inputs and on how the sandbox places them.
fn check_nested(
    (above, above_claimant): (&Path, &Claimant),
    (below, below_claimant): (&Path, &Claimant),
) -> anyhow::Result<()> {
    if above_claimant.same_artifact(below_claimant)? {
        return Ok(());
    }
    let entry = above_claimant.entry(above)?;
    let [above_name, below_name] = above_claimant.names(below_claimant);
    anyhow::bail!(
        "output collision: {} is {entry} in {above_name}, and {below_name} brings {}, which is \
         below it; the sandbox cannot hold both. Write one of them to another path, or depend on \
         only one",
        above_claimant.shown(above),
        above_claimant.shown(below),
    )
}

/// [`hartifactcontent::unpack::unpack`] through `hcore::blocking::run`.
///
/// Unpacking reads every byte of the artifact out of the cache and writes the
/// whole tree to disk. Inline in an `async fn` it holds a runtime worker for the
/// entire materialization — and the cache read underneath it additionally parks
/// that thread on any queued sqlite write to the same key
/// (`LocalCacheSQLite::reader`). With `2 * ncpu` execute permits against `ncpu`
/// workers, enough targets in this window park every one of them and the
/// reactor, the timer wheel and the TUI stop with them.
///
/// The captures are an `Arc` bump, two paths and the (usually empty) filter
/// list. Shared by both sandbox runners and by [`crate::stage`] so the discipline
/// has one definition — and one test — rather than three copies, only some of
/// which run on a host with a FUSE mount.
///
/// Stops with a cancellation error, between entries or mid-copy within one
/// chunk, once `ctoken` is cancelled or this future is dropped (see
/// [`crate::stop`]). Without that, a dropped run's unpack kept writing its
/// inputs into the per-addr sandbox the next run of the target reuses.
pub async fn unpack_blocking(
    content: Arc<dyn hartifactcontent::Content>,
    dst: PathBuf,
    list_path: Option<PathBuf>,
    filters: Vec<String>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<()> {
    crate::stop::run_blocking(ctoken, move |stop| {
        let compiled = hartifactcontent::PathFilter::new(&filters);
        let pred = |rel: &Path| compiled.matches(rel);
        let predicate: Option<&dyn Fn(&Path) -> bool> = if compiled.is_empty() {
            None
        } else {
            Some(&pred)
        };
        hartifactcontent::unpack::unpack_with_stop(
            content.as_ref(),
            &dst,
            list_path.as_deref(),
            predicate,
            stop,
        )
    })
    .await
}

/// [`detect_output_collisions`] through `hcore::blocking::run`, taking and returning the
/// groups so the job can own them. The declared outputs are checked against the
/// inputs in the same job ([`OutputClaims::check_outputs`]).
///
/// The check is not the cheap map walk it looks like: `entry_paths()` on a
/// cache-backed input is a header scan over a sqlite blob (decoding the frames
/// that hold headers, when the blob is compressed), and it goes through
/// `LocalCacheSQLite::seekable_reader`, which parks the calling thread until any
/// queued write to that key has been committed by the single writer thread.
/// Inline in an `async fn` that is exactly the runtime-worker stall
/// `hcore::blocking` exists to remove; inside a blocking job the park is the
/// backend's documented contract.
///
/// Stops between inputs once `ctoken` is cancelled or this future is dropped.
pub async fn detect_output_collisions_blocking(
    groups: BTreeMap<PathBuf, Vec<RunInput>>,
    outputs: Option<DeclaredOutputs>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(BTreeMap<PathBuf, Vec<RunInput>>, Option<StagedNames>)> {
    crate::stop::run_blocking(ctoken, move |stop| {
        let claims = detect_output_collisions_with_stop(&groups, stop)?;
        let staged = claims.check_outputs(outputs.as_ref())?;
        anyhow::Ok((groups, staged))
    })
    .await
}

/// The fs provider's package. Its `file`/`glob` targets only expose existing
/// workspace source (never materialize), so two of them claiming the same
/// sandbox path provide identical bytes — a benign overlap. Kept as a literal to
/// avoid a `driver-support` → `builtins` dependency (would cycle); mirrors
/// `hbuiltins::pluginfs::is_fs_addr`.
const FS_PROVIDER_PKG: &str = "@heph/fs";

fn is_fs_source(addr: &Addr) -> bool {
    addr.package.as_str() == FS_PROVIDER_PKG
}

// ---------------------------------------------------------------------
// Output collection helpers
// ---------------------------------------------------------------------

struct HashingWriter<W: Write> {
    inner: W,
    hasher: Xxh3,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        #[expect(
            clippy::indexing_slicing,
            reason = "n is guaranteed <= buf.len() by the Write::write contract"
        )]
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// What [`add_content`] collects for, and so how it reads the tree it walks.
#[derive(Clone, Copy)]
pub(crate) enum Reading<'a> {
    /// What a build consumes (outputs, the `in_place` write-back): a declared
    /// path must have its declared kind, a symlink is packed as the link, and
    /// anything that cannot be read fails the collection.
    Build {
        /// A declared file or directory that does not exist adds nothing,
        /// rather than failing the collection: a failed run may never have
        /// written it. A path that exists with the wrong kind is still an
        /// error.
        missing_ok: bool,
        /// Leave out every file whose workspace-relative path this reads
        /// true for.
        skip: &'a dyn Fn(&Path) -> bool,
        /// Heph's shared stage when the sandbox links read-only inputs into
        /// it (the OS sandbox, see [`crate::stage`]): globs and declared
        /// paths follow those links, and no other directory link (see
        /// [`crate::output_glob`]). `None` where inputs are real directories.
        stage_dir: Option<&'a Path>,
    },
    /// What a human reads after a failure (`failure_out`): it never packs
    /// anything from outside `roots` (canonical: the sandbox's workspace and
    /// the shared stage), and a declared path that does not exist adds
    /// nothing.
    ///
    /// - A declared path, or a glob match, is taken as whatever it is: a
    ///   file, or a directory packed whole.
    /// - A symlink is packed as its *content* when it resolves inside `roots`:
    ///   a file always, a directory only when it is the declared path or a
    ///   glob match. A dangling one, a loop, or one leaving `roots` is
    ///   dropped. A walk never descends a linked directory, so none can loop.
    /// - A glob walks from its literal prefix, never through a linked
    ///   directory, and only as deep as its pattern can match.
    /// - A file that cannot be opened is skipped with a `warn!`, an entry the
    ///   walk cannot read with a `debug!`, and so is a name that is not UTF-8,
    ///   which a tar member cannot carry.
    /// - An lstat that fails other than with `NotFound` (on a declared path,
    ///   a glob match or an entry under one) still fails the collection, and
    ///   so does a stat of what a link inside `roots` resolves to.
    Diagnostics { roots: &'a [PathBuf] },
}

fn nothing_skipped(_: &Path) -> bool {
    false
}

impl<'a> Reading<'a> {
    /// A passing run's outputs: strict, and every link kept as a link.
    pub(crate) const fn output(stage_dir: Option<&'a Path>) -> Self {
        Reading::Build {
            missing_ok: false,
            skip: &nothing_skipped,
            stage_dir,
        }
    }
}

fn check_stop(stop: &dyn Fn() -> bool) -> anyhow::Result<()> {
    if stop() {
        return Err(crate::stop::cancelled());
    }
    Ok(())
}

/// The files of one collected artifact: each one's name in it, and its source.
///
/// They are packed by name and each once, however the paths that name them
/// were declared: the archive's bytes are the artifact's hashout, which every
/// consumer's key holds, and a target's own key sorts its paths. In the order
/// of the declaration, one key would have two hashouts.
#[derive(Default)]
struct Members(Vec<(String, String)>);

impl Members {
    fn into_tar(mut self) -> hartifactcontent::tar::TarPacker {
        // Component by component, as `sorted_walk` goes: `a/b` before `a-b`.
        // `a//b` is the same path: of such spellings the shortest is first.
        self.0.sort_unstable_by(|(a, _), (b, _)| {
            let by_path = Path::new(a).cmp(Path::new(b));
            by_path.then_with(|| (a.len(), a).cmp(&(b.len(), b)))
        });
        // Two paths that name one file read it at the same place.
        self.0
            .dedup_by(|(a, _), (b, _)| Path::new(a) == Path::new(b));
        let mut tar = hartifactcontent::tar::TarPacker::new();
        for (member, source) in self.0 {
            tar.create_file(source, member);
        }
        tar
    }
}

fn add_path(
    members: &mut Members,
    ws_dir: &Path,
    stage_dir: Option<&Path>,
    path: &path::Path,
    group_for_err: &str,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    add_content(
        &mut |source, member| members.0.push((member, source)),
        ws_dir,
        &path.content,
        group_for_err,
        stop,
        Reading::output(stage_dir),
    )
}

/// Hand `add` every file `content` names under `ws_dir`, read as `reading`
/// says: its source path, and its member name (workspace-relative).
///
/// The one walker behind every collected group — outputs, the write-back on
/// failure, `failure_out`. `stop` is polled before each file; once it reads
/// true the walk returns [`crate::stop::cancelled`].
pub(crate) fn add_content(
    add: &mut dyn FnMut(String, String),
    ws_dir: &Path,
    content: &Content,
    group_for_err: &str,
    stop: &dyn Fn() -> bool,
    reading: Reading<'_>,
) -> anyhow::Result<()> {
    check_stop(stop)?;
    match (content, reading) {
        (Content::FilePath(p) | Content::DirPath(p), Reading::Diagnostics { roots }) => {
            let rel = Path::new(p.trim_end_matches('/'));
            if rel.as_os_str().is_empty() {
                return Ok(());
            }
            let src = ws_dir.join(rel);
            // A link in a parent would carry the lstat below out of the sandbox.
            if !src.parent().is_some_and(|p| inside(p, roots)) {
                tracing::debug!(path = %rel.display(), "failure_out path is not under the sandbox; skipped");
                return Ok(());
            }
            add_diagnostic(add, &src, rel, true, stop, roots)
        }
        (
            Content::FilePath(fp),
            Reading::Build {
                missing_ok,
                skip,
                stage_dir,
            },
        ) => {
            if skip(Path::new(fp)) {
                return Ok(());
            }
            // Not read through a linked ancestor (hephbuild/heph#563), as a
            // glob would not be; see `output_glob`.
            crate::output_glob::check_declared_path(ws_dir, fp, stage_dir)
                .with_context(|| format!("group={group_for_err}"))?;
            let source = ws_dir.join(fp);
            // A single-file output must resolve to a file/symlink. Without this
            // check a path that materialized as a directory is registered blindly
            // and only fails deep in `tar.pack` with a cryptic `Is a directory`
            // (EISDIR). lstat here so the consumer gets a path-and-group message.
            let Some(md) = lstat_declared(&source, missing_ok).with_context(|| {
                format!("lstat declared file output {fp:?} (group={group_for_err})")
            })?
            else {
                tracing::debug!(path = %fp, group = %group_for_err, "declared output missing after a failed run; skipped");
                return Ok(());
            };
            let ft = md.file_type();
            anyhow::ensure!(
                ft.is_file() || ft.is_symlink(),
                "declared file output {fp:?} (group={group_for_err}) is a directory, \
                 not a file; declare it as a directory or glob output instead"
            );
            add(source.to_string_lossy().into_owned(), fp.clone());
            Ok(())
        }
        (
            Content::DirPath(dir),
            Reading::Build {
                missing_ok,
                skip,
                stage_dir,
            },
        ) => {
            crate::output_glob::check_declared_path(ws_dir, dir, stage_dir)
                .with_context(|| format!("group={group_for_err}"))?;
            let dir_full = ws_dir.join(dir);
            // Symmetric to the FilePath guard: a directory output declared on a
            // path that materialized as a file would otherwise be single-walked
            // and packed silently. lstat so the consumer gets a clear message.
            let Some(md) = lstat_declared(&dir_full, missing_ok).with_context(|| {
                format!("lstat declared directory output {dir:?} (group={group_for_err})")
            })?
            else {
                tracing::debug!(path = %dir, group = %group_for_err, "declared output missing after a failed run; skipped");
                return Ok(());
            };
            anyhow::ensure!(
                md.file_type().is_dir(),
                "declared directory output {dir:?} (group={group_for_err}) is a file, \
                 not a directory; declare it as a file or glob output instead"
            );
            add_build_dir(add, ws_dir, &dir_full, group_for_err, stop, skip)
        }
        (
            Content::Glob(pattern),
            Reading::Build {
                skip, stage_dir, ..
            },
        ) => {
            // Not `glob::glob`: it follows directory symlinks (hephbuild/heph#563).
            // `OutputGlob` is the same walk, refusing a link it would descend.
            for matched in crate::output_glob::OutputGlob::new(ws_dir, pattern, stage_dir)
                .with_context(|| {
                    format!("compile output glob {pattern:?} (group={group_for_err})")
                })?
            {
                check_stop(stop)?;
                let matched = matched
                    .with_context(|| format!("output glob {pattern:?} (group={group_for_err})"))?;
                let md = fs::symlink_metadata(&matched).with_context(|| {
                    format!("lstat glob match {:?} (group={})", matched, group_for_err)
                })?;
                let ft = md.file_type();
                if ft.is_file() || ft.is_symlink() {
                    let rel = matched.strip_prefix(ws_dir).with_context(|| {
                        format!(
                            "strip ws prefix from glob match {:?} (ws={:?})",
                            matched, ws_dir
                        )
                    })?;
                    if skip(rel) {
                        continue;
                    }
                    let rel = rel.to_string_lossy().into_owned();
                    let source = matched.to_string_lossy().into_owned();
                    add(source, rel);
                }
            }
            Ok(())
        }
        (Content::Glob(pattern), Reading::Diagnostics { roots }) => {
            glob_walk(ws_dir, pattern, stop, roots, |entry, rel| {
                add_diagnostic(add, entry.path(), rel, true, stop, roots)?;
                // A matched directory was packed whole.
                Ok(if entry.file_type().is_dir() {
                    GlobStep::SkipDir
                } else {
                    GlobStep::Next
                })
            })
            .with_context(|| format!("matching failure_out glob {pattern:?}"))
        }
        #[cfg(not(feature = "in-tree"))]
        _ => anyhow::bail!("an output of a kind that is not known here"),
    }
}

/// `path`'s lstat; `None` when it does not exist and `missing_ok`.
fn lstat_declared(path: &Path, missing_ok: bool) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(md) => Ok(Some(md)),
        Err(e) if missing_ok && e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Every entry under `dir`, `dir` itself first, never following a link but
/// `dir`'s own, each directory's entries in name order.
fn sorted_walk(dir: &Path) -> walkdir::IntoIter {
    // `sort_by_file_name`, not the bare walk: `read_dir` returns entries
    // in whatever order the filesystem keeps them (hash order on ext4,
    // insertion order on APFS, something else again on tmpfs), and that
    // order is the tar member order, which is the artifact's hashout.
    // Unsorted, the *same* directory tree packs to two different hashouts
    // on two machines — so every downstream target folding it computes a
    // different hashin and the remote cache misses for identical content.
    // It shows up as "heph is slow", never as an error.
    //
    // Sorted per directory rather than by full path: walkdir already
    // buffers each directory's entries, so this reuses that buffer
    // instead of collecting the whole tree to sort it.
    //
    // Never following a link (walkdir's default) but the root's.
    walkdir::WalkDir::new(dir).sort_by_file_name().into_iter()
}

/// [`Reading::Build`]: hand `add` every file and link under the declared
/// directory `dir_full`, as its workspace-relative path, but those `skip`
/// reads true for. An entry the walk cannot read fails the collection.
fn add_build_dir(
    add: &mut dyn FnMut(String, String),
    ws_dir: &Path,
    dir_full: &Path,
    group_for_err: &str,
    stop: &dyn Fn() -> bool,
    skip: &dyn Fn(&Path) -> bool,
) -> anyhow::Result<()> {
    for entry in sorted_walk(dir_full) {
        check_stop(stop)?;
        let entry = entry
            .with_context(|| format!("walk output dir {:?} (group={})", dir_full, group_for_err))?;
        let ft = entry.file_type();
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        let member = entry.path().strip_prefix(ws_dir).with_context(|| {
            format!("strip ws prefix from {:?} (ws={:?})", entry.path(), ws_dir)
        })?;
        if skip(member) {
            continue;
        }
        let member = member.to_string_lossy().into_owned();
        add(entry.path().to_string_lossy().into_owned(), member);
    }
    Ok(())
}

/// [`Reading::Diagnostics`]: hand `add` every file under the directory
/// `dir_full`, as `rel` joined with its path below `dir_full` — under the
/// declared path, never under where a linked directory resolves to. An entry
/// the walk cannot read is skipped.
fn add_diagnostic_dir(
    add: &mut dyn FnMut(String, String),
    dir_full: &Path,
    rel: &Path,
    stop: &dyn Fn() -> bool,
    roots: &[PathBuf],
) -> anyhow::Result<()> {
    for entry in sorted_walk(dir_full) {
        check_stop(stop)?;
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(error = %e, "walking a failure_out directory; entry skipped");
                continue;
            }
        };
        let ft = entry.file_type();
        if !(ft.is_file() || ft.is_symlink()) {
            continue;
        }
        let Ok(sub) = entry.path().strip_prefix(dir_full) else {
            continue;
        };
        add_diagnostic(add, entry.path(), &rel.join(sub), false, stop, roots)?;
    }
    Ok(())
}

/// [`Reading::Diagnostics`]: hand `add` `src` as the member `rel` — a file, a
/// directory whole when `top` (the declared path or a glob match itself), or
/// a symlink as what it resolves to inside `roots`. Anything else — a socket,
/// a fifo, a dangling link, a loop, a link leaving `roots`, a missing path —
/// adds nothing.
fn add_diagnostic(
    add: &mut dyn FnMut(String, String),
    src: &Path,
    rel: &Path,
    top: bool,
    stop: &dyn Fn() -> bool,
    roots: &[PathBuf],
) -> anyhow::Result<()> {
    let md = match fs::symlink_metadata(src) {
        Ok(md) => md,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("lstat {}", src.display())),
    };
    let ft = md.file_type();
    if ft.is_symlink() {
        let real = match fs::canonicalize(src) {
            Ok(real) if roots.iter().any(|r| real.starts_with(r)) => real,
            Ok(real) => {
                tracing::debug!(path = %src.display(), real = %real.display(), "failure_out link leaves the sandbox; not followed");
                return Ok(());
            }
            Err(e) => {
                tracing::debug!(path = %src.display(), error = %e, "failure_out link does not resolve; skipped");
                return Ok(());
            }
        };
        let md = fs::metadata(&real).with_context(|| format!("stat {}", real.display()))?;
        return if md.is_file() {
            add_readable(add, &real, rel)
        } else if md.is_dir() && top {
            add_diagnostic_dir(add, &real, rel, stop, roots)
        } else {
            Ok(())
        };
    }
    if ft.is_file() {
        add_readable(add, src, rel)
    } else if ft.is_dir() && top {
        add_diagnostic_dir(add, src, rel, stop, roots)
    } else {
        Ok(())
    }
}

/// Hand `add` the file `src` as `rel`, when it can be opened and both names
/// are UTF-8; otherwise skip it, so one file never costs the rest.
fn add_readable(add: &mut dyn FnMut(String, String), src: &Path, rel: &Path) -> anyhow::Result<()> {
    if let Err(e) = fs::File::open(src) {
        tracing::warn!(path = %rel.display(), error = %e, "failure_out file cannot be read; skipped");
        return Ok(());
    }
    let (Some(source), Some(member)) = (src.to_str(), rel.to_str()) else {
        tracing::debug!(path = %rel.display(), "failure_out name is not UTF-8; skipped");
        return Ok(());
    };
    add(source.to_owned(), member.to_owned());
    Ok(())
}

/// Whether `path`, every link resolved, is inside one of `roots` (already
/// canonical). A path that does not resolve is not.
fn inside(path: &Path, roots: &[PathBuf]) -> bool {
    fs::canonicalize(path).is_ok_and(|real| roots.iter().any(|r| real.starts_with(r)))
}

/// How the walked globs match: `*` stays within one component, and a leading
/// dot is matched like any other character.
pub(crate) const GLOB_OPTS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// What [`glob_walk`] does after a match.
enum GlobStep {
    Next,
    /// Do not descend the matched directory.
    SkipDir,
}

/// Visit every path under `ws_dir` that `pattern` matches, with its
/// workspace-relative path, in walk order (each directory sorted by name).
///
/// Walks from the pattern's literal prefix without following a link, rather
/// than through `glob::glob`, which follows a linked directory on `**`: a link
/// to `/` would walk the host, and a link to an ancestor would recurse until
/// the path is too long. A name that is not UTF-8 never matches.
///
/// The walk reads only the depth the pattern names: with no `**` after the
/// prefix it stops at as many levels as the pattern has components, and it
/// never descends a directory no match can be under (see [`may_hold_match`]).
/// `*.txt` reads the top directory, not every staged input below it.
fn glob_walk(
    ws_dir: &Path,
    pattern: &str,
    stop: &dyn Fn() -> bool,
    roots: &[PathBuf],
    mut visit: impl FnMut(&walkdir::DirEntry, &Path) -> anyhow::Result<GlobStep>,
) -> anyhow::Result<()> {
    let compiled = glob::Pattern::new(pattern).context("compiling the pattern")?;
    let mut components = pattern.split('/').peekable();
    let mut prefix = PathBuf::new();
    while let Some(c) = components.next_if(|c| !c.contains(['*', '?', '['])) {
        prefix.push(c);
    }
    // One single-component pattern per component after the prefix; `None`
    // for `**`, which the glob crate only accepts as a whole component.
    let rest: Vec<Option<glob::Pattern>> = components
        .map(|c| (c != "**").then(|| glob::Pattern::new(c)).transpose())
        .collect::<Result<_, _>>()
        .context("compiling the pattern's components")?;
    let base = ws_dir.join(&prefix);
    if !inside(&base, roots) {
        return Ok(());
    }
    let mut walker = walkdir::WalkDir::new(&base)
        .min_depth(1)
        .sort_by_file_name();
    if rest.iter().all(Option::is_some) {
        walker = walker.max_depth(rest.len());
    }
    let mut entries = walker.into_iter();
    while let Some(entry) = entries.next() {
        check_stop(stop)?;
        let entry = match entry {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(error = %e, "walking for a failure_out glob; entry skipped");
                continue;
            }
        };
        let Ok(rel) = entry.path().strip_prefix(ws_dir) else {
            continue;
        };
        if !rel
            .to_str()
            .is_some_and(|r| compiled.matches_with(r, GLOB_OPTS))
        {
            // `skip_current_dir` after a file would skip its siblings.
            if entry.file_type().is_dir()
                && !entry
                    .path()
                    .strip_prefix(&base)
                    .is_ok_and(|below| may_hold_match(&rest, below))
            {
                entries.skip_current_dir();
            }
            continue;
        }
        if let GlobStep::SkipDir = visit(&entry, rel)? {
            entries.skip_current_dir();
        }
    }
    Ok(())
}

/// Whether a directory at `below` (relative to the pattern's literal prefix)
/// can hold a match of `rest`, the pattern's components after that prefix:
/// each of its components matches its own component of the pattern up to a
/// `**`, which matches whatever follows, and the pattern goes deeper than it.
fn may_hold_match(rest: &[Option<glob::Pattern>], below: &Path) -> bool {
    let mut rest = rest.iter();
    for component in below.components() {
        match rest.next() {
            None => return false,
            Some(None) => return true,
            Some(Some(p)) => {
                if !component
                    .as_os_str()
                    .to_str()
                    .is_some_and(|c| p.matches_with(c, GLOB_OPTS))
                {
                    return false;
                }
            }
        }
    }
    rest.next().is_some()
}

/// Pack `tar` into a new file under `<sandbox>/heph-collect-artifacts/` and
/// return its path and hashout.
///
/// The file is **created fresh, under a name no other run can hold**
/// (`<hashin>-<group>-<random>.tar`, `O_EXCL`), and kept only once the pack
/// completes; a failed or stopped pack deletes it. The sandbox path is per
/// addr, so with a fixed name (it used to be `<hashin>-<group>.tar`, opened
/// with a truncating create) a dropped run's straggling pack could truncate
/// and rewrite the very file a later run of the same target had just packed
/// and hashed — and that later run would cache bytes that are not its
/// recorded hashout. A unique name makes that impossible whatever the
/// straggler does, rather than only unlikely once it observes its stop.
///
/// `sandbox_dir` must exist: the artifacts directory is created under it with
/// `create_dir`, never `create_dir_all`, so a job left running after its run
/// was dropped and its sandbox removed fails instead of creating it again.
pub(crate) fn pack_to_artifact_tar(
    sandbox_dir: &Path,
    hashin: &str,
    name_suffix: &str,
    tar: hartifactcontent::tar::TarPacker,
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<(String, String)> {
    let artifacts_dir = sandbox_dir.join(COLLECT_ARTIFACTS_DIR);
    match fs::create_dir(&artifacts_dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create artifacts dir {:?}", artifacts_dir));
        }
        _ => {}
    }
    let prefix = format!("{hashin}-{name_suffix}-");
    let mut builder = tempfile::Builder::new();
    builder.prefix(&prefix).suffix(".tar");
    // The mode `File::create` used (0o666 less the umask), not tempfile's
    // owner-only default: the engine adopts this file as the cache blob by
    // rename, mode and all.
    #[cfg(unix)]
    builder.permissions(<fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o666));
    let tmp = builder
        .tempfile_in(&artifacts_dir)
        .with_context(|| format!("create output tar in {artifacts_dir:?}"))?;

    let mut hw = HashingWriter {
        inner: tmp.as_file(),
        hasher: Xxh3::new(),
    };

    tar.pack_with_stop(&mut hw, stop)
        .with_context(|| format!("pack output tar {:?}", tmp.path()))?;
    let hashout = format!("{:x}", hw.hasher.digest());

    let (_file, tarpath) = tmp
        .keep()
        .with_context(|| format!("keep output tar in {artifacts_dir:?}"))?;
    Ok((tarpath.to_string_lossy().into_owned(), hashout))
}

/// The hashout of an artifact whose driver computed none: that of the archive
/// heph keeps for it, as [`pack_to_artifact_tar`] hashes the archives it
/// makes. It covers the path, the executable bit and the bytes.
///
/// An empty hashout is stored as it is, and is then all that a dependent's key
/// holds of the artifact, whatever its content. So whoever takes an artifact
/// from a driver that may leave it out has to fill it in with this first.
pub fn content_hashout(content: &outputartifact::Content) -> anyhow::Result<String> {
    use outputartifact::Content;
    let mut hw = HashingWriter {
        inner: io::sink(),
        hasher: Xxh3::new(),
    };
    let mut tar = hartifactcontent::tar::TarPacker::new();
    match content {
        Content::Raw(raw) => {
            tar.create_raw(raw.data.clone(), raw.path.clone(), raw.x);
            tar.pack(&mut hw).context("hash an inline artifact")?;
        }
        Content::File(file) => {
            tar.create_file(file.source_path.clone(), file.out_path.clone());
            tar.pack(&mut hw)
                .with_context(|| format!("hash the artifact {}", file.source_path))?;
        }
        Content::TarPath(archive) | Content::CpioPath(archive) => {
            return checked_archive_hashout(&archive.path, |_| Ok(()));
        }
        Content::View(_) | Content::InProcess(_) => {
            anyhow::bail!("this artifact names its own hashout: it is part of another one")
        }
        #[cfg(not(feature = "in-tree"))]
        _ => anyhow::bail!("an artifact of a kind that is not known here"),
    }
    Ok(format!("{:x}", hw.hasher.digest()))
}

/// [`content_hashout`] of the archive at `path`, which `check` reads as far as
/// it wants to: the file is read once for both.
pub fn checked_archive_hashout(
    path: &str,
    check: impl FnOnce(&mut dyn io::Read) -> anyhow::Result<()>,
) -> anyhow::Result<String> {
    let file = fs::File::open(path).with_context(|| format!("open the archive {path}"))?;
    let mut read = io::BufReader::with_capacity(
        64 * 1024,
        HashingReader {
            inner: file,
            hasher: Xxh3::new(),
        },
    );
    check(&mut read)?;
    io::copy(&mut read, &mut io::sink()).with_context(|| format!("hash the archive {path}"))?;
    Ok(format!("{:x}", read.into_inner().hasher.digest()))
}

struct HashingReader<R> {
    inner: R,
    hasher: Xxh3,
}

impl<R: io::Read> io::Read for HashingReader<R> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(to)?;
        self.hasher.update(to.get(..read).unwrap_or_default());
        Ok(read)
    }
}

#[cfg(test)]
mod content_hashout_tests {
    use super::*;
    use outputartifact::{Content, ContentFile, ContentPath, ContentRaw};

    fn raw(data: &str, path: &str, x: bool) -> String {
        content_hashout(&Content::Raw(ContentRaw {
            data: data.into(),
            path: path.to_owned(),
            x,
        }))
        .expect("hashes")
    }

    #[test]
    fn it_covers_the_path_the_executable_bit_and_the_bytes() {
        let base = raw("a", "p/f", false);
        assert_eq!(base, raw("a", "p/f", false));
        assert_ne!(base, raw("b", "p/f", false));
        assert_ne!(base, raw("a", "p/g", false));
        assert_ne!(base, raw("a", "p/f", true));
    }

    /// The archive counts, however the driver handed over what is in it: a
    /// file on disk (by its own mode, not by the driver's `x`), its bytes, or
    /// the archive.
    #[test]
    fn one_content_has_one_hashout_in_every_form() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("tempdir");
        let file = dir.path().join("f");
        fs::write(&file, "a").expect("write");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755)).expect("chmod");
        let on_disk = content_hashout(&Content::File(ContentFile {
            source_path: file.to_str().expect("utf-8").to_owned(),
            out_path: "p/f".to_owned(),
            x: false,
            passthrough: false,
        }));
        assert_eq!(on_disk.expect("hashes"), raw("a", "p/f", true));

        let archive = dir.path().join("a.tar");
        let mut tar = hartifactcontent::tar::TarPacker::new();
        tar.create_raw("a".into(), "p/f", true);
        tar.pack(fs::File::create(&archive).expect("create"))
            .expect("pack");
        let archived = ContentPath::borrowed(archive.to_str().expect("utf-8"));
        assert_eq!(
            content_hashout(&Content::TarPath(archived)).expect("hashes"),
            raw("a", "p/f", true)
        );
    }
}

#[cfg(test)]
mod echo_failure_log_tests {
    use super::*;

    fn failed(log_path: &Path) -> anyhow::Error {
        let output = std::process::Command::new("sh")
            .args(["-c", "echo 'x.go:3:1: expected declaration' >&2; exit 2"])
            .output()
            .expect("run sh");
        hplugin::error::ProcessFailed::from_output(log_path, &output)
            .context("heph-govet -format failed")
    }

    /// An interactive run (live sinks set) gets the captured tool's output on
    /// its stderr, since the engine leaves the tail out of the box there.
    #[tokio::test]
    async fn echoes_the_log_to_an_interactive_runs_stderr() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let e = failed(&tmp.path().join("log.txt"));
        let target = hplugin::driver::targetdef::TargetDef::default();
        let id = "t".to_string();
        let mut sink: Vec<u8> = Vec::new();
        let mut req = RunRequest::new(&id, &target, tmp.path());
        req.stderr = Some(&mut sink);
        echo_failure_log(&mut req, &e).await;
        drop(req);
        assert_eq!(
            String::from_utf8_lossy(&sink),
            "x.go:3:1: expected declaration\n"
        );
    }

    /// Outside an interactive run there is nowhere to echo to: nothing is
    /// written, not even to a stdout sink a non-interactive run may have.
    #[tokio::test]
    async fn no_echo_when_not_interactive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let e = failed(&tmp.path().join("log.txt"));
        let target = hplugin::driver::targetdef::TargetDef::default();
        let id = "t".to_string();
        let mut out: Vec<u8> = Vec::new();
        let mut req = RunRequest::new(&id, &target, tmp.path());
        req.stdout = Some(&mut out);
        echo_failure_log(&mut req, &e).await;
        assert!(req.stderr.is_none());
        drop(req);
        assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        // And a failure with no log echoes nothing, even with a sink.
        let mut sink: Vec<u8> = Vec::new();
        let mut req = RunRequest::new(&id, &target, tmp.path());
        req.stderr = Some(&mut sink);
        echo_failure_log(&mut req, &anyhow::anyhow!("no log")).await;
        drop(req);
        assert!(sink.is_empty());
    }
}

#[cfg(test)]
mod source_map_tests {
    use super::*;
    use hcore::hartifactcontent::tar::{TarPacker, TarWalker};
    use hcore::hartifactcontent::{Content, WalkEntry};
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::inputartifact::{InputArtifact, Type};
    use hplugin::driver::targetdef::{Output, SOURCE_MAP_ANNOTATION, TargetDef};
    use std::io::{Cursor, Read};

    struct TarBytes(Vec<u8>);

    impl Content for TarBytes {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            Ok(Box::new(Cursor::new(self.0.clone())))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(TarWalker::new(Cursor::new(self.0.clone()))?))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn pack_files(files: &[(&str, &str)]) -> Vec<u8> {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut packer = TarPacker::new();
        for (rel, body) in files {
            let abs = dir.path().join(rel);
            if let Some(p) = abs.parent() {
                fs::create_dir_all(p).expect("mkdir");
            }
            fs::write(&abs, body).expect("write");
            packer.create_file(abs.to_str().unwrap().to_string(), rel.to_string());
        }
        let mut buf = Vec::new();
        packer.pack(&mut buf).expect("pack tar");
        buf
    }

    fn make_input(origin_id: &str, source_addr: &str, files: &[(&str, &str)]) -> ManagedRunInput {
        let tar = pack_files(files);
        ManagedRunInput {
            input: RunInput {
                artifact: InputArtifact {
                    r#type: Type::Dep,
                    origin_id: origin_id.to_string(),
                    content: Arc::new(TarBytes(tar)),
                },
                hash: Default::default(),
                origin_id: origin_id.to_string(),
                source_addr: parse_addr(source_addr).expect("parse addr"),
                filters: vec![],
                annotations: BTreeMap::from([(
                    SOURCE_MAP_ANNOTATION.to_string(),
                    "true".to_string(),
                )]),
            },
            list_path: Some(PathBuf::from("/dev/null").into()),
            unpack_root: PathBuf::from("/ws"),
            stage: None,
        }
    }

    /// One list file per origin, numbered in the order of the ids; the inputs
    /// of an origin share theirs, and a support input neither has one nor takes
    /// a number.
    #[test]
    fn list_files_are_numbered_by_sorted_origin() {
        let of = |origin: &str, r#type: Type| {
            let mut input = make_input(origin, "//pkg:t", &[]).input;
            input.artifact.r#type = r#type;
            input
        };
        let inputs = [
            of("tool|z", Type::Support),
            of("dep|z|0", Type::Dep),
            of("dep|a|0", Type::Dep),
            of("dep|z|0", Type::Dep),
            of("dep|a|0", Type::Support),
            of("dep|m|0", Type::Dep),
        ];
        let lists = ListPaths::new(PathBuf::from("/list"), &inputs);
        let got: Vec<Option<PathBuf>> = inputs
            .iter()
            .map(|i| lists.path_for(i).expect("laid out"))
            .collect();
        let n = |n: usize| Some(PathBuf::from(format!("/list/input_{n}.list")));
        assert_eq!(got, [None, n(2), n(0), n(2), None, n(1)]);

        // An input that was not laid out is an error naming its producer, not
        // its origin id.
        let err = lists
            .path_for(&of("dep|other|0", Type::Dep))
            .expect_err("no list file for this origin");
        assert!(err.to_string().contains("//pkg:t"), "{err}");
        assert!(!err.to_string().contains("dep|other|0"), "{err}");
    }

    // Regression: when group expansion (engine/expand.rs) inlines multiple
    // child inputs under one parent origin_id, `ListPaths` assigns them all
    // the same list file (opened with append=true at unpack). The old
    // build_source_map read that shared file per-input and let the
    // last-iterated input's source_addr overwrite the correct mapping for
    // paths only the earlier input actually produced. Now we walk each
    // artifact directly, so each file is mapped to the input that really
    // contributed it.
    #[test]
    fn build_source_map_distinguishes_inputs_sharing_origin_id() {
        let ws_dir = PathBuf::from("/ws");
        let inputs = vec![
            make_input(
                "dep|srcfiles|0",
                "//pkg:_wasm",
                &[("pkg/resources/ajv.wasm.br", "wasm")],
            ),
            make_input(
                "dep|srcfiles|0",
                "//pkg:_schemas",
                &[("pkg/resources/mock-data/x.json", "{}")],
            ),
        ];
        let m = build_source_map(&inputs, &ws_dir).expect("build_source_map");
        assert_eq!(
            m.get("pkg/resources/ajv.wasm.br").map(String::as_str),
            Some("//pkg:_wasm"),
            "ajv.wasm.br must map to _wasm, not _schemas (last-write-wins bug): {:?}",
            m
        );
        assert_eq!(
            m.get("pkg/resources/mock-data/x.json").map(String::as_str),
            Some("//pkg:_schemas"),
        );
    }

    /// Two sources of the fs provider may expose one file. The key holds both
    /// addresses and not their order, so the order must not choose the one the
    /// map names.
    #[test]
    fn build_source_map_does_not_depend_on_the_order_of_the_inputs() {
        let input = |addr: &str| make_input("dep|f", addr, &[("pkg/a.txt", "a")]);
        let map = |addrs: [&str; 2]| {
            build_source_map(&addrs.map(input), Path::new("/ws")).expect("build_source_map")
        };
        let (file, glob) = ("//@heph/fs:file@p=a.txt", "//@heph/fs:glob@p=x");
        assert_eq!(map([file, glob]), map([glob, file]));
    }

    #[test]
    fn build_source_map_respects_filters() {
        let ws_dir = PathBuf::from("/ws");
        let mut input = make_input(
            "dep|f|0",
            "//pkg:_t",
            &[("pkg/a.txt", "a"), ("pkg/b.txt", "b")],
        );
        input.input.filters = vec!["pkg/a.txt".to_string()];
        let m = build_source_map(&[input], &ws_dir).expect("build_source_map");
        assert!(m.contains_key("pkg/a.txt"));
        assert!(
            !m.contains_key("pkg/b.txt"),
            "filtered paths must not appear in source_map: {:?}",
            m
        );
    }

    #[test]
    fn build_source_map_skips_inputs_without_opt_in() {
        let ws_dir = PathBuf::from("/ws");
        let mut input = make_input("dep|t|0", "//pkg:_t", &[("pkg/a.txt", "a")]);
        // Default: no opt-in annotation → excluded entirely.
        input.input.annotations.remove(SOURCE_MAP_ANNOTATION);
        let m = build_source_map(&[input], &ws_dir).expect("build_source_map");
        assert!(
            m.is_empty(),
            "inputs without the source_map opt-in must not contribute: {:?}",
            m
        );
    }

    #[test]
    fn build_source_map_skips_non_ws_unpack_root() {
        let ws_dir = PathBuf::from("/ws");
        let mut input = make_input("dep|t|0", "//pkg:_t", &[("pkg/a.txt", "a")]);
        input.unpack_root = PathBuf::from("/sandbox/exec_tools");
        let m = build_source_map(&[input], &ws_dir).expect("build_source_map");
        assert!(
            m.is_empty(),
            "inputs unpacked outside ws_dir must not contribute: {:?}",
            m
        );
    }

    fn out_path(content: path::Content) -> path::Path {
        path::Path {
            content,
            codegen_tree: path::CodegenMode::None,
            collect: false,
        }
    }

    // A single-file output declared on a path that materialized as a directory
    // must fail with a legible message naming the path and group — not the raw
    // `Is a directory` (EISDIR) buried in `tar.pack`.
    #[test]
    fn file_output_pointing_at_dir_errors_clearly() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir_all(dir.path().join("out")).expect("mkdir");
        let p = out_path(path::Content::FilePath("out".to_string()));
        let mut members = Members::default();
        let err = add_path(&mut members, dir.path(), None, &p, "bin", &|| false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("is a directory"), "got: {msg}");
        assert!(
            msg.contains("out") && msg.contains("bin"),
            "must name path+group: {msg}"
        );
    }

    // Symmetric: a directory output declared on a file must fail clearly rather
    // than silently single-walking the file.
    #[test]
    fn dir_output_pointing_at_file_errors_clearly() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::write(dir.path().join("out"), b"x").expect("write");
        let p = out_path(path::Content::DirPath("out".to_string()));
        let mut members = Members::default();
        let err = add_path(&mut members, dir.path(), None, &p, "data", &|| false).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("is a file"), "got: {msg}");
        assert!(
            msg.contains("out") && msg.contains("data"),
            "must name path+group: {msg}"
        );
    }

    // A directory output's tar member order is its hashout, so it must not
    // depend on `read_dir` order — that differs between ext4, APFS and tmpfs,
    // and an unsorted walk makes the *same* tree hash differently on two
    // machines. Every downstream target folding it then computes a different
    // hashin and the remote cache misses for identical content, silently.
    //
    // The files are created in reverse order on purpose: on a filesystem that
    // returns entries in insertion order (APFS), an unsorted walk reproduces
    // exactly that, so this fails without the sort rather than passing by luck.
    //
    // It reads what the walk alone gives, which `failure_out` packs unsorted.
    #[test]
    fn dir_output_packs_in_a_stable_order() {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("out");
        fs::create_dir_all(out.join("sub")).expect("mkdir");
        for rel in ["z.txt", "sub/b.txt", "sub/a.txt", "a.txt"] {
            fs::write(out.join(rel), b"x").expect("write");
        }

        let p = out_path(path::Content::DirPath("out".to_string()));
        let mut members = Members::default();
        add_path(&mut members, dir.path(), None, &p, "data", &|| false).expect("add dir output");

        let packed: Vec<String> = members.0.into_iter().map(|(member, _)| member).collect();
        assert_eq!(
            packed,
            vec![
                "out/a.txt".to_string(),
                "out/sub/a.txt".to_string(),
                "out/sub/b.txt".to_string(),
                "out/z.txt".to_string(),
            ],
            "directory outputs must pack in a filesystem-independent order"
        );
    }

    /// One file under two spellings of its path is packed once, under the
    /// same one whichever was declared first.
    #[test]
    fn a_file_named_twice_is_packed_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        fs::create_dir(dir.path().join("a")).expect("mkdir");
        fs::write(dir.path().join("a/b"), b"x").expect("write");
        fs::write(dir.path().join("a-b"), b"y").expect("write");

        let mut spellings = ["a-b", "a//b", "a/./b", "a/b", "a/b"];
        for _ in 0..2 {
            let mut members = Members::default();
            for spelling in spellings {
                let p = out_path(path::Content::FilePath(spelling.to_owned()));
                add_path(&mut members, dir.path(), None, &p, "", &|| false).expect(spelling);
            }
            let mut tar = Vec::new();
            members.into_tar().pack(&mut tar).expect("pack");
            let packed: Vec<_> = TarWalker::new(io::Cursor::new(tar))
                .expect("walk")
                .map(|e| e.expect("entry").path.into_os_string())
                .collect();
            assert_eq!(packed, ["a/b", "a-b"]);
            spellings.reverse();
        }
    }

    fn group(inputs: Vec<ManagedRunInput>) -> BTreeMap<PathBuf, Vec<RunInput>> {
        let mut m: BTreeMap<PathBuf, Vec<RunInput>> = BTreeMap::new();
        for mi in inputs {
            m.entry(mi.unpack_root.clone()).or_default().push(mi.input);
        }
        m
    }

    // Two *different* targets writing the same sandbox path must fail, naming
    // both producers — not silently last-write-wins.
    #[test]
    fn collision_between_two_targets_errors() {
        let groups = group(vec![
            make_input("dep|a|0", "//pkg:_a", &[("pkg/x.txt", "1")]),
            make_input("dep|b|0", "//pkg:_b", &[("pkg/x.txt", "2")]),
        ]);
        let err = detect_output_collisions(&groups).expect_err("expected collision");
        let msg = format!("{err:#}");
        assert!(msg.contains("two different targets"), "got: {msg}");
        assert!(
            msg.contains("//pkg:_a") && msg.contains("//pkg:_b"),
            "must name both producers: {msg}"
        );
        assert!(msg.contains("pkg/x.txt"), "must name the path: {msg}");
    }

    // Two fs-provider inputs (a glob and a specific file) claiming the same path
    // expose the same workspace source, so the overlap is allowed.
    #[test]
    fn two_fs_provider_inputs_same_path_allowed() {
        let groups = group(vec![
            make_input(
                "dep|glob|0",
                "//@heph/fs:glob@p=mgmt/tsconfig*.json",
                &[("mgmt/tsconfig.lib.json", "{}")],
            ),
            make_input(
                "dep|file|0",
                "//@heph/fs:file@f=mgmt/tsconfig.lib.json",
                &[("mgmt/tsconfig.lib.json", "{}")],
            ),
        ]);
        detect_output_collisions(&groups).expect("two fs deps overlapping must be allowed");
    }

    // The exemption is fs-only: an fs input colliding with a real (non-fs)
    // producer is still a hard error.
    #[test]
    fn fs_vs_non_fs_collision_still_errors() {
        let groups = group(vec![
            make_input(
                "dep|glob|0",
                "//@heph/fs:glob@p=mgmt/*.json",
                &[("mgmt/x.json", "1")],
            ),
            make_input("dep|gen|0", "//mgmt:gen", &[("mgmt/x.json", "2")]),
        ]);
        let err = detect_output_collisions(&groups).expect_err("fs vs non-fs must collide");
        assert!(
            format!("{err:#}").contains("two different targets"),
            "{err:#}"
        );
    }

    // The same target contributing a path twice (diamond dep / depended twice)
    // is one owner — allowed.
    #[test]
    fn same_target_twice_is_allowed() {
        let groups = group(vec![
            make_input("dep|a|0", "//pkg:_a", &[("pkg/x.txt", "1")]),
            make_input("dep|a|1", "//pkg:_a", &[("pkg/x.txt", "1")]),
        ]);
        detect_output_collisions(&groups).expect("same producer must not collide");
    }

    // Different targets under a shared directory but at disjoint files: no
    // collision (only file paths are compared, not the parent dir).
    #[test]
    fn disjoint_files_under_shared_dir_ok() {
        let groups = group(vec![
            make_input("dep|a|0", "//pkg:_a", &[("pkg/a.txt", "1")]),
            make_input("dep|b|0", "//pkg:_b", &[("pkg/b.txt", "2")]),
        ]);
        detect_output_collisions(&groups).expect("disjoint files must not collide");
    }

    /// Two deps, `//one:h` and `//two:h`, with a file each at these paths.
    fn case_check(one: &str, two: &str) -> anyhow::Result<()> {
        case_check_of(vec![
            make_input("dep|a|0", "//one:h", &[(one, "1")]),
            make_input("dep|b|0", "//two:h", &[(two, "2")]),
        ])
    }

    /// A Mac's answer, on either system. What this system stages is checked too:
    /// a Mac says the same, and Linux takes all.
    fn case_check_of(inputs: Vec<ManagedRunInput>) -> anyhow::Result<()> {
        let groups = group(inputs);
        let mut claims = OutputClaims::default();
        for (unpack_root, inputs) in &groups {
            for input in inputs {
                claims.claim_input(unpack_root, input)?;
            }
        }
        let on_a_mac = claims.refuse_case_clashes_on_a_mac();
        assert_this_system(&detect_output_collisions(&groups), &on_a_mac);
        on_a_mac
    }

    fn assert_this_system(here: &anyhow::Result<()>, on_a_mac: &anyhow::Result<()>) {
        let says = |r: &anyhow::Result<()>| r.as_ref().err().map(|e| format!("{e:#}"));
        let refused = hcore::case_clash::refused_here();
        assert_eq!(says(here), says(on_a_mac).filter(|_| refused));
    }

    /// Linux may write an output beside an input that differs only in case, so
    /// no name is collected for that check there.
    #[test]
    fn declared_outputs_are_for_a_mac() {
        let collected = DeclaredOutputs::new(&TargetDef::default(), Path::new("/ws"));
        assert_eq!(collected.is_some(), cfg!(target_os = "macos"));
    }

    /// Linux makes such a target, and a Mac gets it from a remote cache, where
    /// each of its artifacts passes by itself.
    #[test]
    fn two_artifacts_of_one_target_with_one_name_are_refused_on_a_mac() {
        let err = case_check_of(vec![
            make_input("dep|a|0", "//one:h", &[("t/2621A", "1")]),
            make_input("support|a|0", "//one:h", &[("t/2621a", "2")]),
        ])
        .expect_err("a clash");
        let want = "the sandbox holds t/2621A of //one:h and t/2621a of //one:h, which are";
        assert!(format!("{err:#}").contains(want), "{err:#}");
    }

    #[test]
    fn two_deps_with_one_name_on_a_mac_are_refused() {
        for (one, two, want) in [
            (
                "include/A.h",
                "include/a.h",
                "the sandbox holds include/A.h of //one:h and include/a.h of //two:h, which are \
                 one name after Unicode normalization and case folding: on a Mac they are one \
                 file, so heph refuses them there. On Linux they are two files, and this works. To \
                 build it on a Mac too, rename one, or, if they are not yours to rename, do not \
                 take both as inputs of one target",
            ),
            // One folder on a Mac, two on Linux.
            (
                "Include/x.h",
                "include/y.h",
                "holds Include (in Include/x.h of //one:h) and include (in include/y.h of //two:h)",
            ),
            // A file where the other has a directory.
            (
                "Lib",
                "lib/y.h",
                "holds Lib of //one:h and lib (in lib/y.h of //two:h)",
            ),
            // One name in two Unicode forms, which look the same.
            (
                "\u{e9}",
                "e\u{301}",
                "holds e\\u{301} of //two:h and \\u{e9} of //one:h",
            ),
        ] {
            let err = format!("{:#}", case_check(one, two).expect_err("a clash"));
            assert!(err.contains(want), "{one:?} {two:?}: {err}");
            // Whichever comes first, it says the same.
            let back = case_check(two, one).expect_err("a clash");
            let swapped = format!("{back:#}")
                .replace("//one:h", "//1")
                .replace("//two:h", "//one:h")
                .replace("//1", "//two:h");
            assert_eq!(swapped, err);
        }
    }

    #[test]
    fn deps_with_nearly_one_name_are_taken() {
        for (one, two) in [
            ("include/A.h", "include/a.hpp"),
            // The same directory, spelled the same.
            ("Include/x.h", "Include/y.h"),
            ("A/x", "B/x"),
            ("A", "ab"),
            // A Mac's disk keeps these two apart.
            ("\u{131}", "i"),
        ] {
            case_check(one, two).unwrap_or_else(|err| panic!("{one:?} {two:?}: {err:#}"));
        }
        // One dep taken twice, whatever its names are.
        let twice = |origin| make_input(origin, "//one:h", &[("A.h", "1"), ("b.h", "2")]);
        detect_output_collisions(&group(vec![twice("dep|a|0"), twice("dep|a|1")]))
            .expect("one dep has one set of files");
        // Files that are not staged together.
        let mut tool = make_input("tool|a|0", "//one:h", &[("A.h", "1")]);
        tool.unpack_root = PathBuf::from("/sandbox/exec_tools");
        let dep = make_input("dep|b|0", "//two:h", &[("a.h", "2")]);
        detect_output_collisions(&group(vec![tool, dep])).expect("two folders");
        // What a filter leaves out is not there.
        let mut some = make_input("dep|a|0", "//one:h", &[("A.h", "1"), ("b.h", "1")]);
        some.input.filters = vec!["b.h".to_string()];
        let dep = make_input("dep|b|0", "//two:h", &[("a.h", "2")]);
        detect_output_collisions(&group(vec![some, dep])).expect("A.h is left out");
    }

    /// The inputs `Docs/README.md` of `//one:h` and `lib/x` of `//two:h`, and
    /// what a target with these outputs is told on a Mac before it runs.
    fn against_inputs(outputs: &[path::Content]) -> anyhow::Result<Option<StagedNames>> {
        let ws = Path::new("/sandbox/ws");
        let inputs = group(vec![
            make_input("dep|a|0", "//one:h", &[("Docs/README.md", "1")]),
            make_input("dep|b|0", "//two:h", &[("lib/x", "2")]),
        ]);
        let inputs = inputs.into_values().flatten().collect();
        let paths = outputs.iter().cloned().map(out_path).collect();
        let target = TargetDef {
            outputs: vec![Output {
                group: String::new(),
                paths,
            }],
            ..TargetDef::default()
        };
        detect_output_collisions_with_stop(&BTreeMap::from([(ws.into(), inputs)]), &|| false)?
            .check_outputs(Some(&DeclaredOutputs::of(&target, ws)))
    }

    #[test]
    fn an_output_that_is_an_input_on_a_mac_is_refused() {
        let file = |path: &str| path::Content::FilePath(path.to_owned());
        let dir = |path: &str| path::Content::DirPath(path.to_owned());
        let glob = |path: &str| path::Content::Glob(path.to_owned());
        for (output, want) in [
            (
                file("Docs/readme.md"),
                "the target holds Docs/README.md of //one:h, an input, and Docs/readme.md of its \
                 outputs, which are one name after Unicode normalization and case folding: on a \
                 Mac they are one file, so heph refuses them there. On Linux they are two files, \
                 and this works. To build it on a Mac too, rename one, or, if they are not yours \
                 to rename, do not take that input",
            ),
            (
                file("docs/b.md"),
                "holds Docs (in Docs/README.md of //one:h), an input, and docs (in docs/b.md of \
                 its outputs)",
            ),
            (dir("docs/"), "an input, and docs of its outputs"),
            (
                dir("LIB/gen/"),
                "lib (in lib/x of //two:h), an input, and LIB (in LIB/gen/ of",
            ),
            (
                glob("docs/**/*.md"),
                "and docs (in docs/**/*.md of its outputs)",
            ),
            // An input's file is an output's directory.
            (
                file("Lib/X/y"),
                "lib/x of //two:h, an input, and Lib/X (in Lib/X/y of its outputs)",
            ),
        ] {
            let err = against_inputs(&[file("a"), output]).expect_err("a clash");
            assert!(format!("{err:#}").contains(want), "{want}: {err:#}");
        }
        for output in [
            // Written over an input, as `in_place` does.
            file("Docs/README.md"),
            file("Docs/readme.txt"),
            dir("Docs/"),
            glob("Docs/*.md"),
            glob("d*/*.md"),
            glob("Docs/r*"),
        ] {
            against_inputs(&[output]).expect("no clash that shows before the run");
        }
    }

    /// The names that only the run makes are checked when they are collected,
    /// and spelled as an input they pass.
    #[tokio::test]
    async fn a_collected_file_that_is_an_input_on_a_mac_is_refused() {
        for (made, clash) in [("new.md", false), ("README.md", false), ("readme.md", true)] {
            for content in [
                path::Content::Glob("Docs/*.md".to_owned()),
                path::Content::DirPath("Docs/".to_owned()),
            ] {
                let staged = against_inputs(std::slice::from_ref(&content)).expect("no clash");
                assert!(staged.is_some(), "it is asked again after the run");
                let dir = tempfile::tempdir().expect("tempdir");
                let ws = dir.path().join("ws");
                fs::create_dir_all(ws.join("Docs")).expect("mkdir");
                fs::write(ws.join("Docs").join(made), "x").expect("write");
                let mut path = out_path(content);
                path.collect = true;
                let target = TargetDef {
                    outputs: vec![Output {
                        group: String::new(),
                        paths: vec![path],
                    }],
                    ..TargetDef::default()
                };
                let ct = StdCancellationToken::new();
                let got = collect_outputs(&target, None, &ws, dir.path(), None, staged, &ct).await;
                let says = got.err().map(|err| format!("{err:#}"));
                let want = "holds Docs/README.md of //one:h, an input, and Docs/readme.md of its";
                assert_eq!(says.is_some(), clash, "{made}: {says:?}");
                assert!(says.is_none_or(|says| says.contains(want)), "{made}");
            }
        }
        let files = path::Content::FilePath("a".to_owned());
        let files = against_inputs(&[files]).expect("no clash");
        assert!(files.is_none(), "every name was checked before the run");
    }

    /// What the case check costs over the check that was there before it: run
    /// by hand, with `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn case_check_cost() {
        let input = make_input("dep|h|0", "//one:h", &[]).input;
        for (what, dir) in [("small letters", "lib"), ("a capital in each", "Lib")] {
            let paths: Vec<PathBuf> = (0..10_000)
                .map(|n| PathBuf::from(format!("third_party/{dir}{}/src/file_{n}.h", n % 100)))
                .collect();
            let (mut claim, mut check) = (Vec::new(), Vec::new());
            for _ in 0..200 {
                let started = std::time::Instant::now();
                let mut claims = OutputClaims::default();
                let claimant = Claimant::new(Path::new("/sandbox/ws"), &input, None);
                let paths = paths.iter().map(PathBuf::as_path);
                claims.claim(&claimant, paths).expect("claimed");
                claim.push(started.elapsed());
                let started = std::time::Instant::now();
                claims.refuse_case_clashes_on_a_mac().expect("no clash");
                check.push(started.elapsed());
            }
            claim.sort_unstable();
            check.sort_unstable();
            println!(
                "{what}: claims {:?}, case check {:?}",
                claim[100], check[100]
            );
        }
    }

    // The same relative path in two *different* unpack roots is two distinct
    // sandbox paths — not a collision.
    #[test]
    fn same_rel_path_different_unpack_root_ok() {
        let mut a = make_input("dep|a|0", "//pkg:_a", &[("pkg/x.txt", "1")]);
        let mut b = make_input("dep|b|0", "//pkg:_b", &[("pkg/x.txt", "2")]);
        a.unpack_root = PathBuf::from("/sandbox/exec_toolsA");
        b.unpack_root = PathBuf::from("/sandbox/exec_toolsB");
        let groups = group(vec![a, b]);
        detect_output_collisions(&groups).expect("distinct roots must not collide");
    }

    // A filtered input only claims the paths it actually exposes: a path it
    // filters out cannot collide with another target's file at that path.
    #[test]
    fn filtered_out_path_does_not_collide() {
        let mut a = make_input(
            "dep|a|0",
            "//pkg:_a",
            &[("pkg/x.txt", "1"), ("pkg/y.txt", "1")],
        );
        a.input.filters = vec!["pkg/y.txt".to_string()];
        let groups = group(vec![
            a,
            make_input("dep|b|0", "//pkg:_b", &[("pkg/x.txt", "2")]),
        ]);
        detect_output_collisions(&groups).expect("filtered-out path must not collide");
    }

    /// Records whether its bytes were read inside a `blocking::run` job, then
    /// behaves like `TarBytes`.
    ///
    /// The witness for every "runs off the runtime workers" test in this module:
    /// `entry_paths` (the default) and `unpack` both go through `walk`, so one
    /// recorder covers path enumeration and full materialization alike.
    struct ThreadRecordingTar {
        inner: TarBytes,
        in_job: Arc<std::sync::Mutex<Option<bool>>>,
    }

    impl Content for ThreadRecordingTar {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            self.inner.reader()
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            record_in_blocking_job(&self.in_job);
            self.inner.walk()
        }
        fn hashout(&self) -> anyhow::Result<String> {
            self.inner.hashout()
        }
    }

    /// Record whether this runs inside a `blocking::run` job into `slot`.
    ///
    /// A free function returning `()` rather than a lock inside `walk`: `walk`
    /// returns a `Result`, and `clippy::unwrap_in_result` (denied in this crate)
    /// rejects an `expect` there. Poisoning is ignored — the `Option` is still
    /// consistent, and a poisoned slot would only hide the assertion.
    fn record_in_blocking_job(slot: &std::sync::Mutex<Option<bool>>) {
        let mut g = slot.lock().unwrap_or_else(|e| e.into_inner());
        *g = Some(hcore::blocking::in_blocking_job());
    }

    /// A `ThreadRecordingTar` over `files`, plus the slot it reports into.
    fn recording_content(
        files: &[(&str, &str)],
    ) -> (Arc<dyn Content>, Arc<std::sync::Mutex<Option<bool>>>) {
        let in_job = Arc::new(std::sync::Mutex::new(None));
        let content = Arc::new(ThreadRecordingTar {
            inner: TarBytes(pack_files(files)),
            in_job: Arc::clone(&in_job),
        });
        (content, in_job)
    }

    /// The witness itself: `hcore::blocking::in_blocking_job` is true only
    /// while a `blocking::run` job runs on the calling thread — a runtime
    /// worker, the test thread, and even a bare `spawn_blocking` all read
    /// false. (The old pool's `heph-blocking-*` thread names used to be the
    /// witness; tokio's blocking threads carry no distinguishing name.)
    ///
    /// Positive rather than negative on purpose — asserting "not on a worker"
    /// passes vacuously under `#[tokio::test]`, whose current-thread flavor
    /// runs the body on the test thread.
    fn assert_ran_on_blocking_pool(in_job: &Arc<std::sync::Mutex<Option<bool>>>, what: &str) {
        let recorded = *in_job.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            recorded,
            Some(true),
            "{what} must run inside a blocking::run job (None = never walked)"
        );
    }

    /// Sandbox materialization must not run on a tokio worker.
    ///
    /// `build_source_map` calls `entry_paths()` per opted-in input, which for
    /// tar-backed cache content is a header scan over a sqlite blob. Inline in an
    /// `async fn` that holds a worker; with `2 * ncpu` execute permits against
    /// `ncpu` workers, enough targets in this window park the whole runtime.
    ///
    /// Asserted where the work is actually observable: the content itself
    /// records whether it was enumerated inside a `blocking::run` job
    /// (`hcore::blocking::in_blocking_job` is the witness).
    #[tokio::test]
    async fn source_map_generation_runs_off_the_runtime_workers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws_dir = dir.path().join("ws");
        let pkg_dir = dir.path().join("ws/pkg");
        fs::create_dir_all(&pkg_dir).expect("mkdir");

        let (content, thread) = recording_content(&[("pkg/x.txt", "1")]);
        let mut input = make_input("dep|a|0", "//pkg:_a", &[("pkg/x.txt", "1")]);
        input.input.artifact.content = content;
        input.unpack_root = ws_dir.clone();

        let ct = StdCancellationToken::new();
        let inputs = write_source_map_blocking(vec![input], &ws_dir, &pkg_dir, &ct)
            .await
            .expect("write source map");

        assert_eq!(inputs.len(), 1, "the inputs must come back to the caller");
        assert!(
            pkg_dir.join("source_map.json").exists(),
            "the map itself must still be written"
        );
        assert_ran_on_blocking_pool(&thread, "source map generation");
    }

    /// The output-collision check must not run on a tokio worker either.
    ///
    /// It looks like a map walk, but `entry_paths()` per input is a header scan
    /// over the artifact's bytes — for a cache-backed input, over a sqlite blob,
    /// through `seekable_reader`, which additionally parks the calling thread
    /// until any queued write to that key has been committed. Both sandbox
    /// runners call it before materializing anything, on every cache miss.
    #[tokio::test]
    async fn output_collision_check_runs_off_the_runtime_workers() {
        let (content, thread) = recording_content(&[("pkg/x.txt", "1")]);
        let mut input = make_input("dep|a|0", "//pkg:_a", &[("pkg/x.txt", "1")]);
        input.input.artifact.content = content;

        let ct = StdCancellationToken::new();
        let (groups, _) = detect_output_collisions_blocking(group(vec![input]), None, &ct)
            .await
            .expect("no collision");

        assert_eq!(groups.len(), 1, "the groups must come back to the caller");
        assert_ran_on_blocking_pool(&thread, "the output-collision check");
    }

    /// Unpacking an input must not run on a tokio worker.
    ///
    /// This is the heaviest of the three: every byte of the artifact is read out
    /// of the cache and written to disk. Both sandbox runners and
    /// [`crate::stage`] route through this one helper so the discipline has a
    /// single definition — and this single test.
    #[tokio::test]
    async fn unpacking_an_input_runs_off_the_runtime_workers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let dst = dir.path().join("ws");
        fs::create_dir_all(&dst).expect("mkdir");
        let (content, thread) = recording_content(&[("pkg/x.txt", "hello")]);

        unpack_blocking(
            content,
            dst.clone(),
            None,
            Vec::new(),
            &StdCancellationToken::new(),
        )
        .await
        .expect("unpack");

        assert_eq!(
            fs::read_to_string(dst.join("pkg/x.txt")).expect("unpacked file"),
            "hello",
            "the tree must still be materialized"
        );
        assert_ran_on_blocking_pool(&thread, "unpacking an input");
    }

    /// `input` with its list file at `dir/<name>` naming `listed`.
    fn listed_input(
        dir: &Path,
        origin_id: &str,
        source_addr: &str,
        listed: &str,
    ) -> ManagedRunInput {
        let list = dir.join(format!("{origin_id}.list"));
        fs::write(&list, listed).expect("write list");
        let mut input = make_input(origin_id, source_addr, &[]);
        input.list_path = Some(list.into());
        input
    }

    /// The list is read one path per line, blank lines skipped; a Support
    /// input has none to read.
    #[test]
    fn listed_paths_reads_the_list_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let input = listed_input(dir.path(), "src", "//p:a", "/ws/p/a\n\n/ws/p/b\n");
        assert_eq!(
            input.listed_paths().expect("listed"),
            [PathBuf::from("/ws/p/a"), PathBuf::from("/ws/p/b")]
        );
        let mut support = make_input("tool", "//p:t", &[]);
        support.list_path = None;
        let err = format!("{:#}", support.listed_paths().unwrap_err());
        assert!(err.contains("support inputs have no list file"), "{err}");
    }

    /// A list made of contents says what a file would: every member's paths,
    /// each below where that member was unpacked. A path that a line of text
    /// cannot hold is refused, and not changed on the way.
    #[test]
    fn a_list_of_contents_has_every_members_paths() {
        use std::os::unix::ffi::OsStrExt as _;
        let has = |root: &str, paths: &[&[u8]]| -> (PathBuf, Arc<dyn hartifactcontent::Content>) {
            let paths = paths
                .iter()
                .map(|p| std::ffi::OsStr::from_bytes(p).into())
                .collect();
            (root.into(), Arc::new(Paths(paths)))
        };
        let list = InputList::Contents(
            vec![has("/ws", &[b"p/a", b"p/b"]), has("/exec_x", &[b"p/a"])].into(),
        );
        assert_eq!(
            list.texts().expect("texts"),
            ["/ws/p/a", "/ws/p/b", "/exec_x/p/a"]
        );
        assert!(list.file().is_none());
        assert!(list.same(&list.clone()));

        let odd = InputList::Contents(vec![has("/ws", &[b"p/\xff"])].into());
        assert!(!list.same(&odd));
        let err = format!("{:#}", odd.paths().unwrap_err());
        assert!(err.contains("is not UTF-8"), "{err}");
    }

    /// D10, the completing pass: a field the host handed on because it names a
    /// `${src:}` is finished in one pass over the author's text — the staged
    /// path, the `read` and `runtime_read` values the host resolved, and the
    /// allotment — with nothing left as literal text.
    #[test]
    fn one_field_mixing_runtime_read_with_read_src_resource() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = listed_input(dir.path(), "option|src|run", "//t:tool", "/ws/t/tool\n");
        let target = hplugin::driver::targetdef::TargetDef::default();
        let id = "t".to_string();
        let mut req = RunRequest::new(&id, &target, dir.path());
        req.allotment = Some(hplugin::driver::Allotment::new([(
            "cpu".to_string(),
            "4".to_string(),
        )]));
        // `//t:tool` is there by its path and by its contents.
        let raw = "${src://t:tool} ${read://t:tool} ${runtime_read://v:ver} ${read://c:cfg} \
                   -j${resource:cpu}";
        req.deferred.insert(
            raw.to_string(),
            DeferredValue::NeedsSandbox {
                reads: BTreeMap::from([
                    ("//c:cfg".to_string(), "on".to_string()),
                    ("//t:tool".to_string(), "contents".to_string()),
                    // A producer's bytes that look like a reference stay text.
                    ("//v:ver".to_string(), "${read://c:cfg}".to_string()),
                ]),
                srcs: BTreeMap::from([("//t:tool".to_string(), "option|src|run".to_string())]),
            },
        );
        complete_deferred(&mut req, &[tool]).expect("complete");
        match req.deferred.get(raw) {
            Some(DeferredValue::Ready(v)) => {
                assert_eq!(v, "/ws/t/tool contents ${read://c:cfg} on -j4");
            }
            other => panic!("{other:?}"),
        }
    }

    /// ED15, the driver side of `endpoint_mixed_with_src_completes`: a field
    /// naming both a `${src:}` and a `${endpoint:}` is finished here, from the
    /// binding on the run's own request; with no port bound, it fails naming
    /// the endpoint rather than leaving the reference as text.
    #[test]
    fn endpoint_mixed_with_src_completes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tool = listed_input(dir.path(), "option|src|run", "//t:tool", "/ws/t/tool\n");
        let target = hplugin::driver::targetdef::TargetDef::default();
        let id = "t".to_string();
        let raw = "${src://t:tool} --listen=${endpoint:debug} ${endpoint:debug:-x}";
        let pending = || DeferredValue::NeedsSandbox {
            reads: BTreeMap::new(),
            srcs: BTreeMap::from([("//t:tool".to_string(), "option|src|run".to_string())]),
        };
        let name = hmodel::endpoint::EndpointName::new("debug").expect("name");
        let port = std::num::NonZeroU16::new(41234).expect("port");

        let mut req = RunRequest::new(&id, &target, dir.path());
        req.allotment = Some(hplugin::driver::Allotment::default());
        req.endpoints = hplugin::driver::EndpointBinding::new([(name, port)]);
        req.deferred.insert(raw.to_string(), pending());
        complete_deferred(&mut req, std::slice::from_ref(&tool)).expect("complete");
        match req.deferred.get(raw) {
            Some(DeferredValue::Ready(v)) => {
                assert_eq!(
                    v,
                    "/ws/t/tool --listen=127.0.0.1:41234 ${endpoint:debug:-x}"
                );
            }
            other => panic!("{other:?}"),
        }

        let mut unbound = RunRequest::new(&id, &target, dir.path());
        unbound.allotment = Some(hplugin::driver::Allotment::default());
        unbound.deferred.insert(raw.to_string(), pending());
        let err = format!(
            "{:#}",
            complete_deferred(&mut unbound, &[tool]).expect_err("no binding")
        );
        assert!(
            err.contains("${endpoint:debug}") && err.contains("bound no port"),
            "{err}"
        );
    }

    /// `single_dep_file` finds the Dep input of its origin only, and the one
    /// file is all it accepts: none or several are refused naming the
    /// producer and the count.
    #[test]
    fn single_dep_file_accepts_exactly_one_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut support = listed_input(dir.path(), "src", "//p:support", "/ws/p/s\n");
        support.input.artifact.r#type = inputartifact::Type::Support;
        let one = listed_input(dir.path(), "one", "//p:one", "/ws/p/one\n");
        let none = listed_input(dir.path(), "none", "//p:none", "\n");
        let many = listed_input(
            dir.path(),
            "many",
            "//p:many",
            "/ws/p/x\n/ws/p/y\n/ws/p/z\n",
        );
        let inputs = [support, one, none, many];

        let file = single_dep_file(&inputs, "one").expect("one").single_file();
        assert_eq!(file.expect("single"), PathBuf::from("/ws/p/one"));

        let err = format!("{:#}", single_dep_file(&inputs, "src").unwrap_err());
        assert_eq!(err, "no dep input was staged in the sandbox");

        let err = format!(
            "{:#}",
            single_dep_file(&inputs, "none")
                .unwrap()
                .single_file()
                .unwrap_err()
        );
        assert!(
            err.starts_with("//p:none must produce exactly one file, but it produced none"),
            "{err}"
        );

        let err = format!(
            "{:#}",
            single_dep_file(&inputs, "many")
                .unwrap()
                .single_file()
                .unwrap_err()
        );
        assert!(
            err.starts_with(
                "//p:many must produce exactly one file, but it produced 3 (\"/ws/p/x\" and 2 more)"
            ),
            "{err}"
        );
    }

    /// `${src:}` keeps its own words over the shared list reading: none or
    /// several files say how to name one, the several sorted.
    #[test]
    fn staged_path_needs_exactly_one_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let inputs = [
            listed_input(dir.path(), "one", "//p:one", "/ws/p/one\n"),
            listed_input(dir.path(), "none", "//p:none", ""),
            listed_input(dir.path(), "many", "//p:many", "/ws/p/b\n/ws/p/a\n"),
        ];
        assert_eq!(staged_path(&inputs, "one", ":one").unwrap(), "/ws/p/one");
        let err = format!("{:#}", staged_path(&inputs, "none", ":none").unwrap_err());
        assert!(err.starts_with("`${src::none}` staged no files"), "{err}");
        let err = format!("{:#}", staged_path(&inputs, "many", ":many").unwrap_err());
        assert!(
            err.starts_with("`${src::many}` staged 2 files (/ws/p/a, /ws/p/b)"),
            "{err}"
        );
        let err = format!("{:#}", staged_path(&inputs, "gone", ":gone").unwrap_err());
        assert!(err.contains("was not staged"), "{err}");
    }

    /// Content whose every read fails, for the error paths that wrap one.
    struct Unreadable;

    impl Content for Unreadable {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            anyhow::bail!("unreadable")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            anyhow::bail!("unreadable")
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    /// O1: an input's origin id is internal correlation, never said by an
    /// error a user reads. The ones that name an input name its producer.
    #[tokio::test]
    async fn no_input_error_says_an_origin_id() {
        const PLANTED: &str = "planted|o1-origin|0";
        let dir = tempfile::tempdir().expect("tempdir");
        let mut support = make_input(PLANTED, "//p:sup", &[]);
        support.list_path = None;
        let mut broken = make_input(PLANTED, "//p:broken", &[]);
        broken.input.artifact.content = Arc::new(Unreadable);
        let unpacked = unpack_input(
            &broken.input,
            dir.path(),
            None,
            &StdCancellationToken::new(),
        )
        .await;
        let errs = [
            (support.listed_paths().unwrap_err(), Some("//p:sup")),
            (single_dep_file(&[], PLANTED).unwrap_err(), None),
            (staged_path(&[], PLANTED, ":gone").unwrap_err(), None),
            (unpacked.unwrap_err(), Some("//p:broken")),
            (
                OutputClaims::default()
                    .claim_input(dir.path(), &broken.input)
                    .unwrap_err(),
                Some("//p:broken"),
            ),
        ];
        for (err, names) in errs {
            let err = format!("{err:#}");
            assert!(!err.contains("o1-origin"), "{err}");
            if let Some(addr) = names {
                assert!(err.contains(addr), "{err}");
            }
        }
    }
}

/// A managed run's staging and collection stop when the run is cancelled or
/// dropped (see [`crate::stop`]): a job that ran on would keep writing into the
/// per-addr sandbox the next run of the target reuses.
/// Inputs of the kinds [`check_shared`] and [`check_nested`] tell apart.
#[cfg(test)]
mod input_clash_tests {
    use super::*;
    use hcore::hartifactcontent::{Content, WalkEntry};
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::inputartifact::{InputArtifact, Type};

    const FILE: ClaimedEntry = ClaimedEntry::File { x: false };
    const EXE: ClaimedEntry = ClaimedEntry::File { x: true };

    fn link(target: &str) -> ClaimedEntry {
        ClaimedEntry::Link(target.into())
    }

    /// An artifact of these entries, its hashout a function of them.
    struct Listed(Vec<(&'static str, ClaimedEntry)>);

    impl Content for Listed {
        fn reader(&self) -> anyhow::Result<Box<dyn io::Read>> {
            anyhow::bail!("the check reads no bytes")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(self.0.iter().map(|(path, entry)| {
                Ok(WalkEntry {
                    path: path.into(),
                    kind: match entry {
                        ClaimedEntry::File { x } => WalkEntryKind::File {
                            data: Box::new(io::empty()),
                            x: *x,
                            size: 0,
                        },
                        ClaimedEntry::Link(target) => WalkEntryKind::Symlink {
                            target: target.clone(),
                        },
                    },
                })
            })))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            if self.0.iter().any(|(p, _)| p.starts_with("unhashed/")) {
                return Ok(String::new());
            }
            Ok(format!("{:?}", self.0))
        }
    }

    fn input(addr: &str, entries: &[(&'static str, ClaimedEntry)]) -> RunInput {
        RunInput {
            artifact: InputArtifact {
                r#type: Type::Dep,
                origin_id: "dep||0".to_string(),
                content: Arc::new(Listed(entries.to_vec())),
            },
            origin_id: "dep||0".to_string(),
            source_addr: parse_addr(addr).expect("addr"),
            filters: vec![],
            annotations: BTreeMap::new(),
            hash: Default::default(),
        }
    }

    fn check(inputs: &[&RunInput]) -> Result<(), String> {
        let inputs = inputs.iter().map(|i| (*i).clone()).collect();
        detect_output_collisions(&BTreeMap::from([(PathBuf::from("/ws"), inputs)]))
            .map_err(|e| format!("{e:#}"))
    }

    /// `./x` is `x`, and two contents without a hash are not one artifact.
    #[test]
    fn neither_a_dot_nor_a_missing_hash_hides_a_clash() {
        for (one, other) in [("p/x", "./p/x"), ("unhashed/x", "unhashed/x")] {
            let (plain, exe) = (
                input("//p:a", &[(one, FILE)]),
                input("//p:a", &[(other, EXE)]),
            );
            for inputs in [[&plain, &exe], [&exe, &plain]] {
                let err = check(&inputs).expect_err("the modes differ");
                assert!(err.contains(&format!("{one} is a")), "{err}");
            }
        }
    }

    #[test]
    fn a_path_two_outputs_of_one_target_disagree_on_is_refused() {
        let plain = input("//p:a", &[("p/run.sh", FILE)]);
        let exe = input("//p:a", &[("p/other", FILE), ("p/run.sh", EXE)]);
        assert_eq!(
            check(&[&plain, &exe]).expect_err("the modes differ"),
            "output collision: p/run.sh is a file that is not executable in one output of \
             //p:a and an executable file in another output of //p:a; which one the sandbox gets \
             would depend on the order of the inputs. Make the two the same, or depend on only one"
        );
        check(&[&exe, &plain]).expect_err("in either order");

        let to_a = input("//p:a", &[("p/to", link("a"))]);
        let to_b = input("//p:a", &[("p/to", link("b"))]);
        let msg = check(&[&to_a, &to_b]).expect_err("the links differ");
        assert!(
            msg.contains("a symlink to 'a'") && msg.contains("a symlink to 'b'"),
            "{msg}"
        );
    }

    #[test]
    fn a_workspace_file_two_fs_targets_disagree_on_is_refused() {
        let glob = input("//@heph/fs:glob@p=p/*", &[("p/run.sh", FILE)]);
        let file = input("//@heph/fs:file@f=p/run.sh", &[("p/run.sh", EXE)]);
        let msg = check(&[&glob, &file]).expect_err("the modes differ");
        assert!(
            msg.contains(&glob.source_addr.format()) && msg.contains(&file.source_addr.format()),
            "must name both: {msg}"
        );
    }

    /// Whatever brings the two, and in either order, the message is one.
    #[test]
    fn a_path_below_what_another_input_brings_is_refused() {
        for (entry, is) in [
            (link("real"), "a symlink to 'real'"),
            (FILE, "a file that is not executable"),
        ] {
            for (below, names) in [
                ("//p:b", ["//p:a", "//p:b"]),
                ("//p:a", ["one output of //p:a", "another output of //p:a"]),
                ("//@heph/fs:file@f=p", ["//p:a", "//@heph/fs:file@f=p"]),
            ] {
                let above = input("//p:a", &[("p/real/y", FILE), ("p/to", entry.clone())]);
                let below = input(below, &[("p/to/z", FILE), ("p/to/d/x", FILE)]);
                let want = |path: &str| {
                    let [above, below] = names;
                    Err(format!(
                        "output collision: p/to is {is} in {above}, and {below} brings \
                         p/to/{path}, which is below it; the sandbox cannot hold both. Write \
                         one of them to another path, or depend on only one"
                    ))
                };
                assert_eq!(check(&[&above, &below]), want("z"));
                assert_eq!(check(&[&below, &above]), want("d/x"));
            }
        }
    }

    #[test]
    fn inputs_that_agree_are_no_clash() {
        // The same link in two outputs of one target.
        let a = input("//p:a", &[("p/real/x", FILE), ("p/to", link("real"))]);
        let b = input(
            "//p:a",
            &[("p/real/x", FILE), ("p/to", link("real")), ("p/z", FILE)],
        );
        assert_eq!(check(&[&a, &b]), Ok(()));

        // Files into one directory, beside a name that only starts the same.
        let x = input("//p:x", &[("p/to/x", FILE), ("p/to.d", FILE)]);
        let y = input("//p:y", &[("p/to/y", FILE), ("p/to2", FILE), ("p/t", FILE)]);
        assert_eq!(check(&[&x, &y]), Ok(()));

        // One artifact taken twice, each time for a part of it, is in nobody's
        // way, itself included.
        let whole = input("//p:a", &[("p/to", link("real")), ("p/to/x", FILE)]);
        let part = |filter: &str| {
            let mut part = whole.clone();
            part.filters = vec![filter.to_string()];
            part
        };
        assert_eq!(check(&[&part("p/to"), &part("p/to/x"), &whole]), Ok(()));
        assert_eq!(check(&[&part("p/to/x"), &part("p/to"), &whole]), Ok(()));
    }

    /// One artifact may hold a link and a path below it (a tar a plugin made),
    /// and is not in its own way. Another input below that link still is.
    #[test]
    fn an_artifact_in_its_own_way_hides_no_other_clash() {
        let link = ("p/to", link("real"));
        for own in [
            [link.clone(), ("p/to/d/x", FILE)],
            [("p/to/d/x", FILE), link],
        ] {
            for path in ["p/to/y", "p/to/d/y"] {
                let own = input("//p:a", &own);
                let other = input("//p:b", &[(path, FILE)]);
                let want = Err(format!(
                    "output collision: p/to is a symlink to 'real' in //p:a, and //p:b brings \
                     {path}, which is below it; the sandbox cannot hold both. Write one of them to \
                     another path, or depend on only one"
                ));
                assert_eq!(check(&[&own, &other]), want);
                assert_eq!(check(&[&other, &own]), want);
            }
        }
    }

    /// A path its filter leaves out is not brought.
    #[test]
    fn a_link_a_filter_leaves_out_is_in_nobodys_way() {
        let mut above = input("//p:a", &[("p/real/y", FILE), ("p/to", link("real"))]);
        above.filters = vec!["p/real/y".to_string()];
        let below = input("//p:b", &[("p/to/x", FILE)]);
        assert_eq!(check(&[&above, &below]), Ok(()));
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;
    use hcore::hartifactcontent::{Content as HContent, WalkEntry, WalkEntryKind};
    use hcore::hasync::StdCancellationToken;
    use hplugin::driver::targetdef::{Output, TargetDef};
    use std::io::{Cursor, Read};

    /// `n` one-byte files `f0..`, calling `on_entry(i)` as entry `i` is walked.
    struct Entries {
        n: usize,
        on_entry: Box<dyn Fn(usize) + Send + Sync>,
    }

    impl HContent for Entries {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            anyhow::bail!("walk only")
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new((0..self.n).map(move |i| {
                (self.on_entry)(i);
                Ok(WalkEntry {
                    path: PathBuf::from(format!("f{i}")),
                    kind: WalkEntryKind::File {
                        data: Box::new(Cursor::new(b"x".to_vec())),
                        x: false,
                        size: 1,
                    },
                })
            })))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(String::new())
        }
    }

    fn files_in(dir: &Path) -> usize {
        fs::read_dir(dir).map_or(0, Iterator::count)
    }

    /// The run's token cancelled mid-unpack: the unpack returns a
    /// cancellation, and writes nothing past the entry it was cancelled at.
    #[tokio::test]
    async fn a_cancelled_unpack_stops_with_a_cancellation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let ct = StdCancellationToken::new();
        let at = ct.clone();
        let content: Arc<dyn HContent> = Arc::new(Entries {
            n: 200,
            on_entry: Box::new(move |i| {
                if i == 10 {
                    at.cancel();
                }
            }),
        });

        let err = unpack_blocking(content, dir.path().to_path_buf(), None, Vec::new(), &ct)
            .await
            .expect_err("a cancelled unpack fails");

        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(files_in(dir.path()), 10, "nothing from the cancel on");
    }

    /// The same unpack, uncancelled, writes every entry.
    #[tokio::test]
    async fn an_uncancelled_unpack_writes_everything() {
        let dir = tempfile::tempdir().expect("tempdir");
        let content: Arc<dyn HContent> = Arc::new(Entries {
            n: 200,
            on_entry: Box::new(|_| {}),
        });
        let ct = StdCancellationToken::new();
        unpack_blocking(content, dir.path().to_path_buf(), None, Vec::new(), &ct)
            .await
            .expect("unpack");
        assert_eq!(files_in(dir.path()), 200);
    }

    /// Sends once when dropped.
    struct Done(std::sync::mpsc::Sender<()>);

    impl Drop for Done {
        fn drop(&mut self) {
            // The receiver may be gone if the test already failed; nothing
            // is left to tell then.
            if self.0.send(()).is_err() {}
        }
    }

    /// `inner`, plus a [`Done`] that fires when the job drops the content.
    struct Witness {
        inner: Entries,
        _done: Done,
    }

    impl HContent for Witness {
        fn reader(&self) -> anyhow::Result<Box<dyn Read>> {
            self.inner.reader()
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            self.inner.walk()
        }
        fn hashout(&self) -> anyhow::Result<String> {
            self.inner.hashout()
        }
    }

    /// The caller's future dropped mid-unpack — the engine abandoning a run
    /// that outlived its grace, `--fail-fast`, Ctrl-C — with the token never
    /// cancelled: the detached job stops at its next entry instead of writing
    /// on into a sandbox the next run may own.
    ///
    /// Deterministic: the walk parks at entry 10 until the test has dropped
    /// the future, and the content reports when the job has let go of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_abandoned_unpack_stops_writing() {
        use std::sync::Barrier;
        let dir = tempfile::tempdir().expect("tempdir");
        let reached = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let (r, l) = (Arc::clone(&reached), Arc::clone(&release));
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        let content: Arc<dyn HContent> = Arc::new(Witness {
            inner: Entries {
                n: 200,
                on_entry: Box::new(move |i| {
                    if i == 10 {
                        r.wait();
                        l.wait();
                    }
                }),
            },
            _done: Done(done_tx),
        });

        let dst = dir.path().to_path_buf();
        let task = tokio::spawn(async move {
            let ct = StdCancellationToken::new();
            unpack_blocking(content, dst, None, Vec::new(), &ct).await
        });
        tokio::task::spawn_blocking(move || reached.wait())
            .await
            .expect("the walk reaches entry 10");
        task.abort();
        let join = task.await;
        assert!(
            join.as_ref()
                .is_err_and(tokio::task::JoinError::is_cancelled),
            "the caller's future is dropped"
        );
        tokio::task::spawn_blocking(move || {
            release.wait();
            done_rx
                .recv_timeout(std::time::Duration::from_secs(60))
                .expect("the detached job finishes");
        })
        .await
        .expect("join");

        assert_eq!(files_in(dir.path()), 10, "the abandoned job wrote no more");
    }

    /// A sandbox with `ws/out/<name>` files, and a target collecting `out`.
    fn sandbox_with_outputs(files: &[(&str, &[u8])]) -> (tempfile::TempDir, TargetDef) {
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("ws/out");
        fs::create_dir_all(&out).expect("mkdir");
        for (name, body) in files {
            fs::write(out.join(name), body).expect("write");
        }
        let target = TargetDef {
            outputs: vec![Output {
                group: "bin".to_string(),
                paths: vec![path::Path {
                    content: Content::DirPath("out".to_string()),
                    codegen_tree: path::CodegenMode::None,
                    collect: true,
                }],
            }],
            ..TargetDef::default()
        };
        (dir, target)
    }

    fn artifacts_dir(sandbox: &Path) -> PathBuf {
        sandbox.join("heph-collect-artifacts")
    }

    /// A target's key sorts its paths, so the order they are declared in may not
    /// reach what a consumer's key holds of it: the hashout of each artifact.
    /// Nor may a second path that names the same file.
    #[tokio::test]
    async fn the_order_of_the_declared_paths_gives_one_hashout() {
        let files: &[(&str, &[u8])] = &[
            ("a-b", b"1"),
            ("a/x", b"2"),
            ("d/2", b"3"),
            ("d/1", b"4"),
            ("g2", b"5"),
            ("g1", b"6"),
        ];
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = dir.path().join("ws");
        for (name, body) in files {
            let path = ws.join(name);
            fs::create_dir_all(path.parent().expect("a parent")).expect("mkdir");
            fs::write(path, body).expect("write");
        }
        let paths = [
            Content::Glob("g*".to_string()),
            Content::FilePath("a/x".to_string()),
            Content::DirPath("d".to_string()),
            Content::FilePath("a-b".to_string()),
        ];
        let again = [Content::FilePath("g1".to_string())];
        let collected = async |contents: Vec<&Content>| {
            let paths: Vec<path::Path> = contents
                .into_iter()
                .map(|content| path::Path {
                    content: content.clone(),
                    codegen_tree: path::CodegenMode::None,
                    collect: true,
                })
                .collect();
            let target = TargetDef {
                outputs: vec![Output {
                    group: "bin".to_string(),
                    paths: paths.clone(),
                }],
                support_files: paths,
                ..TargetDef::default()
            };
            let ct = StdCancellationToken::new();
            let made = collect_outputs(&target, Some("h"), &ws, dir.path(), None, None, &ct).await;
            let made = made.expect("collect");
            let hashouts: Vec<String> = made.iter().map(|a| a.hashout.clone()).collect();
            assert_eq!(hashouts.len(), 2, "the group's and the support files'");
            let names: Vec<Vec<String>> = made
                .iter()
                .map(|a| {
                    let TarPath(tar) = &a.content else {
                        panic!("{} is not a tar", a.name);
                    };
                    let tar = fs::File::open(&tar.path).expect("open");
                    hcore::hartifactcontent::tar::TarWalker::new(tar)
                        .expect("walk")
                        .map(|e| e.expect("entry").path.to_string_lossy().into_owned())
                        .collect()
                })
                .collect();
            (hashouts, names)
        };
        let first = collected(paths.iter().collect()).await;
        let sorted = ["a/x", "a-b", "d/1", "d/2", "g1", "g2"];
        assert_eq!(first.1, [sorted, sorted]);
        assert_eq!(first, collected(paths.iter().rev().collect()).await);
        let twice = paths.iter().chain(&again).collect();
        assert_eq!(first, collected(twice).await);
    }

    /// Collection for a run already cancelled packs nothing.
    #[tokio::test]
    async fn a_cancelled_collect_packs_nothing() {
        let (dir, target) = sandbox_with_outputs(&[("a", b"a")]);
        let ct = StdCancellationToken::new();
        ct.cancel();
        let ws = dir.path().join("ws");
        let err = collect_outputs(&target, Some("h"), &ws, dir.path(), None, None, &ct)
            .await
            .err()
            .expect("cancelled");
        assert!(hplugin::error::is_cancelled(&err), "{err:#}");
        assert_eq!(files_in(&artifacts_dir(dir.path())), 0, "no tar");
    }

    /// Stopped part-way through packing a large output, collection fails and
    /// leaves no tar behind: a partial tar is never kept, so it can never be
    /// mistaken for an output.
    #[test]
    fn a_collect_stopped_mid_pack_leaves_no_tar() {
        const SIZE: u64 = 32 << 20;
        let (dir, target) = sandbox_with_outputs(&[]);
        fs::File::create(dir.path().join("ws/out/big"))
            .and_then(|f| f.set_len(SIZE))
            .expect("sparse output");
        let arts = artifacts_dir(dir.path());
        // Stops once the tar being written passes 1 MiB: the observable,
        // deterministic middle of the pack.
        let stop = || {
            fs::read_dir(&arts).is_ok_and(|rd| {
                rd.flatten()
                    .any(|e| e.metadata().is_ok_and(|m| m.len() >= 1 << 20))
            })
        };

        let stopped = collect_outputs_inner(
            &target.outputs,
            &[],
            "h",
            &dir.path().join("ws"),
            dir.path(),
            None,
            None,
            &stop,
        );
        assert!(stopped.is_err(), "a stopped collect fails");
        assert_eq!(files_in(&arts), 0, "the partial tar is removed");
    }

    /// A run without a key is collected as any other: each tar has a name of its
    /// own, which says that there is no key, and is in neither the namespace of
    /// the write-backs nor the one of the `failure_out` tars, whatever the group.
    #[tokio::test]
    async fn a_run_without_a_key_has_its_outputs_collected() {
        let (dir, mut target) = sandbox_with_outputs(&[("a", b"a")]);
        let group = format!("{WRITE_BACK_TAR_PREFIX}x");
        for output in &mut target.outputs {
            output.group.clone_from(&group);
        }
        let ws = dir.path().join("ws");
        let ct = StdCancellationToken::new();
        let mut paths = BTreeSet::new();
        for _ in 0..2 {
            let collected = collect_outputs(&target, None, &ws, dir.path(), None, None, &ct)
                .await
                .expect("collect");
            assert_eq!(collected.len(), 1);
            let TarPath(p) = &collected[0].content else {
                panic!("collected outputs are tar paths")
            };
            let p = PathBuf::from(&p.path);
            let name = p.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(
                name.starts_with("unkeyed-writeback-x-") && name.ends_with(".tar"),
                "{name}"
            );
            paths.insert(p);
        }
        assert_eq!(paths.len(), 2, "one tar took the place of the other");
    }

    /// Each collection packs into a file of its own. The sandbox path is per
    /// addr, so with one fixed name per hashin a dropped run's straggling pack
    /// could truncate the tar a later run of the same target recorded.
    #[tokio::test]
    async fn collected_tars_never_share_a_path() {
        let (dir, target) = sandbox_with_outputs(&[("a", b"first")]);
        let ws = dir.path().join("ws");
        let ct = StdCancellationToken::new();

        let first = collect_outputs(&target, Some("h"), &ws, dir.path(), None, None, &ct)
            .await
            .expect("collect");
        fs::write(ws.join("out/a"), b"second, longer").expect("rewrite");
        let second = collect_outputs(&target, Some("h"), &ws, dir.path(), None, None, &ct)
            .await
            .expect("collect");

        let mut paths = Vec::new();
        for a in first.iter().chain(&second) {
            let TarPath(p) = &a.content else {
                panic!("collected outputs are tar paths")
            };
            let p = PathBuf::from(&p.path);
            let name = p.file_name().and_then(|n| n.to_str()).expect("name");
            assert!(
                name.starts_with("h-bin-") && name.ends_with(".tar"),
                "{name}"
            );
            let bytes = fs::read(&p).expect("the tar is kept");
            assert_eq!(
                format!("{:x}", xxhash_rust::xxh3::xxh3_64(&bytes)),
                a.hashout,
                "each tar holds exactly the bytes its hashout names"
            );
            paths.push(p);
        }
        assert_eq!(paths.len(), 2, "one tar per collection");
        assert_ne!(paths[0], paths[1], "two runs never pack into the same file");
    }
}
