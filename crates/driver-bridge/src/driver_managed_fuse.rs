use anyhow::Context;
use hcore::hartifactcontent::tar_index::TarIndex;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{
    DeclaredOutputs, GroupedInputs, InputTree, ListPaths, ManagedDriver, ManagedRunInput,
    ManagedRunResponse, OutputClaims, ShellFallback, StagedNames, Unpacker, collect_outputs,
    group_inputs, invoke_inner, write_source_map_blocking,
};
use hdriver_support::stop;
use hplugin::driver::{RunInput, RunRequest, RunResponse, SandboxGuard};
use hsandboxfuse as sandboxfuse;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// FUSE-backed managed driver. Holds a shared `LayeredFs` (one process-wide
/// mount) injected at construction; per-target inputs register/unregister
/// slots in that filesystem instead of being copied to disk.
pub struct ManagedDriverFuse {
    pub(crate) driver: Arc<Box<dyn ManagedDriver>>,
    pub(crate) shell_fallback: Arc<ShellFallback>,
    pub(crate) home: PathBuf,
    pub(crate) fs: Arc<sandboxfuse::LayeredFs>,
    pub(crate) fuse_lower: PathBuf,
    pub(crate) fuse_upper: PathBuf,
}

impl ManagedDriverFuse {
    pub(crate) async fn run_inner<'a, 'io>(
        &self,
        mut req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
        shell: bool,
    ) -> anyhow::Result<RunResponse> {
        // Redirect sandbox_dir from `<home>/sandbox/...` to
        // `<fuse_lower>/...` so all writes go through the FUSE mount.
        let plain_root = self.home.join("sandbox");
        let crate::sandbox_paths::SandboxPaths {
            plain: plain_sandbox_dir,
            lower: sandbox_dir,
            upper,
        } = crate::sandbox_paths::sandbox_paths(
            &req.sandbox_dir,
            Some(crate::sandbox_paths::FuseDirs {
                plain_root: &plain_root,
                lower: &self.fuse_lower,
                upper: &self.fuse_upper,
            }),
        );

        // Cleanup targets the upper-side path directly, bypassing the
        // live FUSE mount. The FUSE handlers' `unlink` swallows
        // `IsADirectory` errors and marks the entry deleted without
        // removing the upper-side dir, so a recursive walk through the
        // mount leaves orphans that fail the outer `rmdir` with
        // ENOTEMPTY. Direct rm on upper avoids that path entirely. A
        // sandbox outside the plain root is not redirected, and is its own.
        let upper_cleanup_dir = upper.unwrap_or_else(|| plain_sandbox_dir.clone());
        let mut sandbox_cleanup: Option<hplugin::driver::SandboxCleanupJob> =
            Some(Box::new(move || {
                hcore::fsutil::remove_dir_all(&upper_cleanup_dir)
            }));

        let GroupedInputs {
            ws_dir,
            lists,
            groups,
        } = group_inputs(std::mem::take(&mut req.inputs), &sandbox_dir)?;

        // Build every group's layers, then reject two distinct targets
        // producing the same sandbox file, before we register any slot —
        // overlapping layer paths would otherwise silently shadow by
        // registration order. See `prepare_groups_blocking`.
        let target = req.target.whole()?;
        let outputs = DeclaredOutputs::new(target, &ws_dir);
        let (groups, staged) =
            prepare_groups_blocking(groups, outputs, lists.clone(), req.target.addr, ctoken)
                .await?;

        let mut slot_guards: Vec<sandboxfuse::SlotGuard> = Vec::new();
        let mut inputs: Vec<ManagedRunInput> = Vec::new();
        let mut unpacker = Unpacker::default();

        for PreparedGroup {
            unpack_root,
            inputs: group,
            layers,
        } in groups
        {
            fs::create_dir_all(&unpack_root)
                .with_context(|| format!("create unpack root {:?}", unpack_root))?;
            match layers {
                Some(layers) => {
                    slot_guards.push(register_slot(
                        &self.fs,
                        &self.fuse_lower,
                        &unpack_root,
                        layers,
                    )?);
                    // Slot registered; inputs served via layers — no per-input unpack.
                    for input in group {
                        let list_path = lists.path_for(&input)?;
                        inputs.push(ManagedRunInput {
                            input,
                            list_path: list_path.map(Into::into),
                            unpack_root: unpack_root.clone(),
                            stage: None,
                        });
                    }
                }
                None => {
                    // Fallback (e.g. input lacks seekable reader): unpack
                    // into the FUSE upper layer just like OS mode.
                    for input in group {
                        let list_path = lists.path_for(&input)?;
                        // The same shared helper the OS runner uses.
                        unpacker
                            .unpack(&input, &unpack_root, list_path.clone(), ctoken)
                            .await?;
                        inputs.push(ManagedRunInput {
                            input,
                            list_path: list_path.map(Into::into),
                            unpack_root: unpack_root.clone(),
                            stage: None,
                        });
                    }
                }
            }
        }

        let sandbox_pkg_dir = ws_dir.join(req.target.addr.package.as_str());
        fs::create_dir_all(&sandbox_pkg_dir)
            .with_context(|| format!("create pkg dir: {:?}", sandbox_pkg_dir))?;

        // Off the worker, as the OS runner already does it: an input that opts in
        // costs an `entry_paths()` per artifact, a header scan over a sqlite blob
        // that can park on that key's queued write.
        let inputs = write_source_map_blocking(inputs, &ws_dir, &sandbox_pkg_dir, ctoken).await?;

        let hashin = req.hashin;

        let invoked = invoke_inner(
            &**self.driver,
            req,
            ctoken,
            shell,
            sandbox_dir.clone(),
            ws_dir.clone(),
            sandbox_pkg_dir.clone(),
            inputs,
            &self.shell_fallback,
        )
        .await;
        let res = match invoked {
            Ok(res) => res,
            // Read through the mount while the slot guards still hold the
            // inputs; packed under the *plain* sandbox dir, a real directory
            // that outlives the slot, for the engine to unpack into the
            // failure slot.
            Err(err) => {
                // A FUSE run writes nothing under the plain dir, so it may not
                // exist yet; the packs create only their own directory under
                // it (never a removed sandbox), so it is made here, by the run
                // itself, never by a job that could outlive it. A failure here
                // surfaces as the pack's own error, with its path.
                drop(fs::create_dir_all(&plain_sandbox_dir));
                let err = hdriver_support::failure_out::keep_failure_write_back(
                    err,
                    target,
                    hashin,
                    shell,
                    ctoken,
                    &ws_dir,
                    &plain_sandbox_dir,
                    // FUSE shows inputs as real directories: no stage links.
                    None,
                )
                .await;
                return Err(hdriver_support::failure_out::keep_failure_outputs(
                    err,
                    &target.failure_outputs,
                    hashin,
                    shell,
                    ctoken,
                    &ws_dir,
                    &plain_sandbox_dir,
                    &[],
                )
                .await);
            }
        };

        // Type-erase the slot guards into the contract's opaque `SandboxGuard`
        // so `hplugin` need not depend on `sandboxfuse`; the engine only holds
        // and drops them (drop deregisters the slot).
        let erase = |guards: Vec<sandboxfuse::SlotGuard>| -> Vec<SandboxGuard> {
            guards
                .into_iter()
                .map(|g| Box::new(g) as SandboxGuard)
                .collect()
        };

        // Exhaustive, so a field added to the managed response cannot be
        // dropped here without the compiler saying so.
        let ManagedRunResponse {
            mut artifacts,
            host_paths,
        } = res;

        if shell {
            return Ok(RunResponse {
                artifacts: vec![],
                host_paths,
                sandbox_cleanup: sandbox_cleanup.take(),
                sandbox_guards: erase(std::mem::take(&mut slot_guards)),
            });
        }

        artifacts
            // FUSE shows inputs as real directories: no stage links to follow.
            .extend(
                collect_outputs(target, hashin, &ws_dir, &sandbox_dir, None, staged, ctoken)
                    .await?,
            );

        Ok(RunResponse {
            artifacts,
            host_paths,
            sandbox_cleanup: sandbox_cleanup.take(),
            sandbox_guards: erase(slot_guards),
        })
    }
}

/// One layer per distinct [`InputTree`], with the input it was built for (its
/// place in the group), plus the list files the group's inputs want written.
type SlotLayers = (
    Vec<(usize, Arc<sandboxfuse::Layer>)>,
    Vec<(PathBuf, Vec<PathBuf>)>,
);

/// One unpack root's inputs, with the FUSE layers that serve them: `None` when
/// an input has no seekable reader, and the group is unpacked instead.
struct PreparedGroup {
    unpack_root: PathBuf,
    inputs: Vec<RunInput>,
    layers: Option<SlotLayers>,
}

/// Build every group's FUSE layers, then run the output-collision check, off
/// the runtime workers. Registers nothing: see [`register_slot`].
///
/// [`build_slot_layers`] is the expensive half — a `par_iter` that opens a
/// seekable reader and builds a `TarIndex` per input, i.e. cache reads that park
/// on any queued sqlite write to those keys. The rayon workers parking is their
/// contract; the tokio worker pinned on the join for the whole group is the
/// runtime stall `hcore::blocking` exists to remove.
///
/// The collision check reads a layered group's paths from its layers'
/// indexes, so each input's index is built once; enumerating them through
/// `entry_paths` would build it again. A group that falls back to unpacking
/// enumerates its inputs as the OS runner does. Groups are claimed in order,
/// and inputs in group order, as [`detect_output_collisions`] claims them.
///
/// [`detect_output_collisions`]: hdriver_support::driver_managed::detect_output_collisions
async fn prepare_groups_blocking(
    groups: BTreeMap<PathBuf, Vec<RunInput>>,
    outputs: Option<DeclaredOutputs>,
    lists: ListPaths,
    addr: &hmodel::htaddr::Addr,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<(Vec<PreparedGroup>, Option<StagedNames>)> {
    let addr = addr.clone();
    stop::run_blocking(ctoken, move |stop| {
        let mut prepared = Vec::with_capacity(groups.len());
        for (unpack_root, inputs) in groups {
            let layers = build_slot_layers(&unpack_root, &lists, &inputs, stop)?;
            prepared.push(PreparedGroup {
                unpack_root,
                inputs,
                layers,
            });
        }
        let staged = claim_outputs(&prepared, stop)
            .and_then(|claims| claims.check_outputs(outputs.as_ref()))
            .with_context(|| format!("output-collision check for {}", addr.format()))?;
        Ok((prepared, staged))
    })
    .await
}

/// The output-collision check over prepared groups: a layered input's paths
/// come from its layer's index (filters already applied, directories left
/// out, as `entry_paths` leaves them out).
fn claim_outputs<'a>(
    prepared: &'a [PreparedGroup],
    stop: &dyn Fn() -> bool,
) -> anyhow::Result<OutputClaims<'a>> {
    let mut claims = OutputClaims::default();
    for group in prepared {
        match &group.layers {
            Some((layers, _)) => {
                for (at, layer) in layers {
                    let input = group.inputs.get(*at).context("a layer of no input")?;
                    claims.claim_indexed(&group.unpack_root, input, &layer.index)?;
                }
            }
            None => {
                for input in &group.inputs {
                    if stop() {
                        return Err(stop::cancelled());
                    }
                    claims.claim_input(&group.unpack_root, input)?;
                }
            }
        }
    }
    claims.refuse_case_clashes()?;
    Ok(claims)
}

/// Register a group's slot and write its list files, here on the caller's
/// frame.
///
/// **The registration deliberately stays out of the blocking job.**
/// `register_slot` is a map insert keyed by the sandbox prefix, and that prefix
/// is stable per addr rather than per attempt — while an `hcore::blocking` job
/// runs to completion even when its caller's future is dropped. Registering
/// inside the job would let an abandoned attempt insert its layers over a
/// *successor's* live slot, and then, when its unwanted `SlotGuard` was dropped
/// on the pool thread, remove the prefix outright — the successor's sandbox
/// would lose its inputs mid-run. Done here, a slot is only ever registered by
/// a frame that is alive to own its guard. The insert itself is one `RwLock`
/// write; there is nothing to offload.
fn register_slot(
    fs: &Arc<sandboxfuse::LayeredFs>,
    fuse_lower: &Path,
    unpack_root: &Path,
    (layers, list_writes): SlotLayers,
) -> anyhow::Result<sandboxfuse::SlotGuard> {
    let prefix = unpack_root
        .strip_prefix(fuse_lower)
        .map_err(|_e| {
            anyhow::anyhow!(
                "unpack_root {:?} not under FUSE mount {:?}",
                unpack_root,
                fuse_lower
            )
        })?
        .to_path_buf();
    let layers = layers.into_iter().map(|(_, layer)| layer).collect();
    let guard = fs.register_slot(prefix, layers);
    for (list_path, abs_paths) in list_writes {
        write_list_file(&list_path, &abs_paths)
            .with_context(|| format!("write list file {:?} for fuse-slot group", list_path))?;
    }
    Ok(guard)
}

/// Build one `TarIndex`-backed [`sandboxfuse::Layer`] per input, plus the list
/// files the group's inputs want written. An input with the tree of an earlier
/// one shares its layer and only gets its own list file. `None` if any input
/// lacks a seekable reader (the FUSE path requires random-access bytes) — the
/// caller falls back to unpack-into-upper for that group.
///
/// Synchronous and I/O-bound: reached from `run_inner` only through
/// [`prepare_groups_blocking`]. Writes nothing; `stop` is polled before
/// each input's index build so a cancelled run is not held up by the rest.
fn build_slot_layers(
    unpack_root: &Path,
    lists: &ListPaths,
    group: &[RunInput],
    stop: &(dyn Fn() -> bool + Sync),
) -> anyhow::Result<Option<SlotLayers>> {
    use rayon::prelude::*;
    // Each input's first with the same tree: itself, or an earlier one.
    let mut trees: HashMap<InputTree, usize> = HashMap::new();
    let firsts: Vec<usize> = group
        .iter()
        .enumerate()
        .map(|(at, input)| InputTree::of(input).map_or(at, |tree| *trees.entry(tree).or_insert(at)))
        .collect();
    let results: Vec<anyhow::Result<Option<Arc<sandboxfuse::Layer>>>> = group
        .par_iter()
        .enumerate()
        .filter(|(at, _)| firsts.get(*at) == Some(at))
        .map(|(_, input)| -> anyhow::Result<Option<Arc<_>>> {
            if stop() {
                return Err(stop::cancelled());
            }
            let Some(seekable) = input.artifact.content.seekable_reader().with_context(|| {
                format!(
                    "open seekable reader for the input from {}",
                    input.source_addr.format()
                )
            })?
            else {
                return Ok(None);
            };
            let mut index = TarIndex::build(seekable).with_context(|| {
                format!(
                    "build tar index for the input from {}",
                    input.source_addr.format()
                )
            })?;
            if !input.filters.is_empty() {
                let filters = hcore::hartifactcontent::PathFilter::new(&input.filters);
                index.entries.retain(|p, _| filters.matches(p));
            }
            let content = input.artifact.content.clone();
            // No plain file behind the blob (compressed, or inline in
            // sqlite): every open re-reads the seek table and a read decodes
            // a whole frame, so read whole frames and keep them.
            let chunked = content.file_path().is_none();
            let source_addr = input.source_addr.clone();
            let opener: sandboxfuse::LayerOpener = Box::new(move || {
                content.seekable_reader()?.ok_or_else(|| {
                    anyhow::anyhow!(
                        "seekable_reader returned None for the input from {}",
                        source_addr.format()
                    )
                })
            });
            let mut layer = sandboxfuse::Layer::new(index, opener);
            if chunked {
                layer = layer.with_read_chunk(sandboxfuse::COMPRESSED_READ_CHUNK);
            }
            Ok(Some(Arc::new(layer)))
        })
        .collect();

    let mut built: BTreeMap<usize, Arc<sandboxfuse::Layer>> = BTreeMap::new();
    let built_for = firsts.iter().enumerate().filter(|(at, first)| at == *first);
    for ((at, _), result) in built_for.zip(results) {
        let Some(layer) = result? else {
            return Ok(None);
        };
        built.insert(at, layer);
    }
    let mut list_writes: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for (input, first) in group.iter().zip(&firsts) {
        let Some(list_path) = lists.path_for(input)? else {
            continue;
        };
        let layer = built.get(first).context("an input without its layer")?;
        let paths = layer.index.entries.keys().map(|p| unpack_root.join(p));
        list_writes.push((list_path, paths.collect()));
    }
    let layers = built.into_iter().collect();

    Ok(Some((layers, list_writes)))
}

fn write_list_file(list_path: &Path, paths: &[PathBuf]) -> std::io::Result<()> {
    use std::io::Write as _;
    let mut f = std::io::BufWriter::new(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(list_path)?,
    );
    for p in paths {
        writeln!(f, "{}", p.display())?;
    }
    f.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hartifactcontent::tar::TarPacker;
    use hcore::hartifactcontent::{Content, ReadSeek, WalkEntry};
    use hplugin::driver::inputartifact::{InputArtifact, Type};
    use hplugin::driver::targetdef::{Output, TargetDef, path};
    use std::collections::BTreeMap;

    /// The groups alone, for a target without outputs.
    async fn prepare_groups_blocking(
        groups: BTreeMap<PathBuf, Vec<RunInput>>,
        lists: ListPaths,
        addr: &hmodel::htaddr::Addr,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<Vec<PreparedGroup>> {
        let prepared = super::prepare_groups_blocking(groups, None, lists, addr, ctoken);
        prepared.await.map(|(groups, _)| groups)
    }

    /// A tar-backed input whose `seekable_reader` records whether it was
    /// opened inside a `blocking::run` job. Both the reader open and the
    /// `TarIndex` build happen inside `try_register_slot`'s `par_iter`, so
    /// this witnesses the whole fan-out. (A single-input `par_iter` runs on
    /// the calling thread — the job's — which is also what kept the old
    /// thread-name witness deterministic here.)
    ///
    /// It also counts its `seekable_reader` opens, and enumerates its paths as
    /// the cache artifact does — an index built over a seekable reader — so a
    /// second index build shows up as a second open.
    struct ThreadRecordingTar {
        bytes: Vec<u8>,
        in_job: Arc<std::sync::Mutex<Option<bool>>>,
        opens: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl ThreadRecordingTar {
        fn new(files: &[&str]) -> Self {
            Self::with_modes(&files.iter().map(|path| (*path, false)).collect::<Vec<_>>())
        }

        /// Files, each executable or not.
        fn with_modes(files: &[(&str, bool)]) -> Self {
            let mut packer = TarPacker::new();
            for (path, x) in files {
                packer.create_raw(b"payload".to_vec(), (*path).to_string(), *x);
            }
            let mut bytes = Vec::new();
            packer.pack(&mut bytes).expect("pack");
            Self {
                bytes,
                in_job: Arc::default(),
                opens: Arc::default(),
            }
        }
    }

    impl Content for ThreadRecordingTar {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            Ok(Box::new(std::io::Cursor::new(self.bytes.clone())))
        }
        fn walk(&self) -> anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<WalkEntry>> + '_>> {
            Ok(Box::new(hcore::hartifactcontent::tar::TarWalker::new(
                std::io::Cursor::new(self.bytes.clone()),
            )?))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(format!("{:?}", self.bytes))
        }
        fn seekable_reader(&self) -> anyhow::Result<Option<Box<dyn ReadSeek + Send>>> {
            // Not an `expect`: this returns a `Result`, and a poisoned slot would
            // only hide the assertion rather than signal anything.
            let mut slot = self.in_job.lock().unwrap_or_else(|e| e.into_inner());
            *slot = Some(hcore::blocking::in_blocking_job());
            drop(slot);
            self.opens
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(Some(Box::new(std::io::Cursor::new(self.bytes.clone()))))
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
            let reader = self.seekable_reader()?.expect("seekable");
            Ok(TarIndex::build(reader)?.entry_paths())
        }
    }

    /// An input produced by `//pkg:_<name>`.
    fn tar_input(name: &str, content: impl Content + 'static) -> RunInput {
        RunInput {
            artifact: InputArtifact {
                r#type: Type::Dep,
                origin_id: format!("dep|{name}|0"),
                content: Arc::new(content),
            },
            hash: Default::default(),
            origin_id: format!("dep|{name}|0"),
            source_addr: hmodel::htaddr::parse_addr(&format!("//pkg:_{name}")).expect("addr"),
            filters: vec![],
            annotations: BTreeMap::new(),
        }
    }

    /// Lower and list dirs for a test that prepares groups without a mount.
    fn fuse_dirs(dir: &Path) -> (PathBuf, PathBuf) {
        let unpack_root = dir.join("lower/sandbox/ws");
        let list_dir = dir.join("list");
        fs::create_dir_all(&unpack_root).expect("mkdir unpack root");
        fs::create_dir_all(&list_dir).expect("mkdir list dir");
        (unpack_root, list_dir)
    }

    /// Preparing a layered group builds each input's index once: the
    /// collision check reads the layers' indexes rather than enumerating the
    /// content again.
    #[tokio::test]
    async fn prepare_opens_each_layered_input_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let a = ThreadRecordingTar::new(&["pkg/a.txt"]);
        let b = ThreadRecordingTar::new(&["pkg/b.txt", "pkg/sub/c.txt"]);
        let opens = [Arc::clone(&a.opens), Arc::clone(&b.opens)];
        let groups = BTreeMap::from([(unpack_root, vec![tar_input("a", a), tar_input("b", b)])]);
        let lists = ListPaths::new(list_dir, groups.values().flatten());
        let ct = hcore::hasync::StdCancellationToken::new();
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let prepared = prepare_groups_blocking(groups, lists, &addr, &ct)
            .await
            .expect("prepare");

        assert!(prepared[0].layers.is_some(), "every input is seekable");
        for opened in opens {
            assert_eq!(opened.load(std::sync::atomic::Ordering::Relaxed), 1);
        }
    }

    /// A target that two places of a declaration name is one layer, and a list
    /// file for each of them.
    #[tokio::test]
    async fn an_input_of_two_places_is_one_layer_with_two_lists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let tar = ThreadRecordingTar::new(&["pkg/a.txt"]);
        let opens = Arc::clone(&tar.opens);
        let first = tar_input("a", tar);
        let mut second = first.clone();
        second.origin_id = "dep|a|1".to_owned();
        let inputs = vec![first, second];
        let lists = ListPaths::new(list_dir, &inputs);
        let wanted: Vec<_> = inputs
            .iter()
            .map(|input| {
                let list = lists.path_for(input).expect("listed").expect("a list");
                (list, vec![unpack_root.join("pkg/a.txt")])
            })
            .collect();
        assert_ne!(wanted[0].0, wanted[1].0);
        let (layers, lists) = build_slot_layers(&unpack_root, &lists, &inputs, &|| false)
            .expect("built")
            .expect("every input is seekable");
        assert_eq!(layers.len(), 1);
        assert_eq!(opens.load(std::sync::atomic::Ordering::Relaxed), 1);
        assert_eq!(lists, wanted);
    }

    /// Two targets producing the same file in a layered group fail the
    /// collision check with both named, and nothing comes back to register.
    #[tokio::test]
    async fn prepare_rejects_a_collision_between_layered_inputs() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let groups = BTreeMap::from([(
            unpack_root,
            vec![
                tar_input("a", ThreadRecordingTar::new(&["pkg/x.txt"])),
                tar_input("b", ThreadRecordingTar::new(&["pkg/x.txt"])),
            ],
        )]);
        let lists = ListPaths::new(list_dir, groups.values().flatten());
        let ct = hcore::hasync::StdCancellationToken::new();
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let Err(err) = prepare_groups_blocking(groups, lists, &addr, &ct).await else {
            panic!("a collision must fail the preparation");
        };
        assert_eq!(
            format!("{err:#}"),
            "output-collision check for //app:t: output collision: pkg/x.txt is produced by two \
             different targets (//pkg:_a and //pkg:_b); a sandbox file may be provided by only \
             one target",
            "the mount path differs from run to run, so it must not be named"
        );
    }

    /// A layer's file and an output that are one file on a Mac are refused
    /// there, too. Linux has two files.
    #[tokio::test]
    async fn an_output_that_is_an_input_on_a_mac_is_rejected_there() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let input = tar_input("a", ThreadRecordingTar::new(&["pkg/README.md"]));
        let groups = BTreeMap::from([(unpack_root.clone(), vec![input])]);
        let target = TargetDef {
            outputs: vec![Output {
                group: String::new(),
                paths: vec![path::Path {
                    content: path::Content::FilePath("pkg/readme.md".to_owned()),
                    codegen_tree: path::CodegenMode::None,
                    collect: true,
                }],
            }],
            ..TargetDef::default()
        };
        let outputs = DeclaredOutputs::new(&target, &unpack_root);
        let lists = ListPaths::new(list_dir, groups.values().flatten());
        let ct = hcore::hasync::StdCancellationToken::new();
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let prepared = super::prepare_groups_blocking(groups, outputs, lists, &addr, &ct).await;
        if !hcore::case_clash::refused_here() {
            let (_, staged) = prepared.expect("two files on Linux");
            assert!(staged.is_none(), "nothing is checked after the run");
            return;
        }
        let err = format!("{:#}", prepared.err().expect("a clash"));
        let want = "output-collision check for //app:t: the target holds pkg/README.md of \
                    //pkg:_a, an input, and pkg/readme.md of its outputs";
        assert!(err.contains(want), "{err}");
    }

    /// Two layers whose files are one on a Mac, or whose directories are, are
    /// refused there as the copied and linked sandboxes refuse them. Linux has
    /// both.
    #[tokio::test]
    async fn a_case_clash_between_layered_inputs_is_rejected_on_a_mac() {
        let dir = tempfile::tempdir().expect("tempdir");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let ct = hcore::hasync::StdCancellationToken::new();
        for (one, two, want) in [
            (
                "pkg/A.h",
                "pkg/a.h",
                "the sandbox holds pkg/A.h of //pkg:_a and pkg/a.h of //pkg:_b, which are one name",
            ),
            (
                "Pkg/x.h",
                "pkg/y.h",
                "the sandbox holds Pkg (in Pkg/x.h of //pkg:_a) and pkg (in pkg/y.h of //pkg:_b)",
            ),
        ] {
            let groups = BTreeMap::from([(
                unpack_root.clone(),
                vec![
                    tar_input("a", ThreadRecordingTar::new(&[one])),
                    tar_input("b", ThreadRecordingTar::new(&[two])),
                ],
            )]);
            let lists = ListPaths::new(list_dir.clone(), groups.values().flatten());
            let prepared = prepare_groups_blocking(groups, lists, &addr, &ct).await;
            if !hcore::case_clash::refused_here() {
                assert_eq!(prepared.expect("two files on Linux").len(), 1);
                continue;
            }
            let err = format!("{:#}", prepared.err().expect("a case clash"));
            assert!(err.contains(want), "{err}");
        }
    }

    /// A layered group is refused for what a copied one is refused for, in the
    /// same words: a mode two outputs disagree on, and a path below a file.
    #[tokio::test]
    async fn a_layered_clash_reads_as_the_copied_one() {
        let one_target =
            |files: &[(&str, bool)]| tar_input("a", ThreadRecordingTar::with_modes(files));
        for (inputs, says) in [
            (
                vec![
                    one_target(&[("pkg/run", false)]),
                    one_target(&[("pkg/run", true), ("pkg/z", false)]),
                ],
                "pkg/run is a file that is not executable in one output of //pkg:_a and an \
                 executable file in another",
            ),
            (
                vec![
                    tar_input("a", ThreadRecordingTar::new(&["pkg/to/x"])),
                    tar_input("b", ThreadRecordingTar::new(&["pkg/to"])),
                ],
                "pkg/to is a file that is not executable in //pkg:_b, and //pkg:_a brings",
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let (unpack_root, list_dir) = fuse_dirs(dir.path());
            let groups = BTreeMap::from([(unpack_root, inputs)]);
            let copied = hdriver_support::driver_managed::detect_output_collisions(&groups)
                .expect_err("a clash must fail the copied group");
            let lists = ListPaths::new(list_dir, groups.values().flatten());
            let ct = hcore::hasync::StdCancellationToken::new();
            let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
            let Err(layered) = prepare_groups_blocking(groups, lists, &addr, &ct).await else {
                panic!("a clash must fail the preparation");
            };
            assert_eq!(
                format!("{layered:#}"),
                format!("output-collision check for //app:t: {copied:#}")
            );
            assert!(format!("{copied:#}").contains(says), "{copied:#}");
        }
    }

    /// A view has no seekable tar, so its group is unpacked rather than
    /// layered, and it collides where it puts a file, not where its source has
    /// it.
    #[tokio::test]
    async fn a_view_is_unpacked_and_collides_at_its_new_path() {
        let view = || {
            hcore::hartifactcontent::ViewContent::new(
                Arc::new(ThreadRecordingTar::new(&["pkg/old.txt"])),
                [(PathBuf::from("pkg/old.txt"), PathBuf::from("lib/new.txt"))]
                    .into_iter()
                    .collect(),
            )
        };
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let ct = hcore::hasync::StdCancellationToken::new();
        let prepare = async |plain: &str| {
            let dir = tempfile::tempdir().expect("tempdir");
            let (unpack_root, list_dir) = fuse_dirs(dir.path());
            let groups = BTreeMap::from([(
                unpack_root,
                vec![
                    tar_input("view", view()),
                    tar_input("plain", ThreadRecordingTar::new(&[plain])),
                ],
            )]);
            let lists = ListPaths::new(list_dir, groups.values().flatten());
            prepare_groups_blocking(groups, lists, &addr, &ct).await
        };

        let prepared = prepare("pkg/old.txt").await;
        let prepared = prepared.expect("nothing else is at the new path");
        assert!(prepared[0].layers.is_none(), "a view is not seekable");

        let Err(err) = prepare("lib/new.txt").await else {
            panic!("a collision must fail the preparation");
        };
        let at = "output collision: lib/new.txt is produced by two different targets \
                  (//pkg:_view and //pkg:_plain)";
        assert!(format!("{err:#}").contains(at), "{err:#}");
    }

    /// Writes `report.txt` into its package dir and exits 1.
    struct FailsWithReport;

    #[async_trait::async_trait]
    impl hdriver_support::driver_managed::ManagedDriver for FailsWithReport {
        fn config(
            &self,
            _: hplugin::driver::ConfigRequest,
        ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
            Ok(hplugin::driver::ConfigResponse {
                name: "fails".to_string(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _: hplugin::driver::ParseRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hplugin::driver::ParseResponse> {
            anyhow::bail!("not parsed in this test")
        }
        async fn apply_transitive(
            &self,
            req: hplugin::driver::ApplyTransitiveRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
            Ok(hplugin::driver::ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            req: hdriver_support::driver_managed::ManagedRunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<hdriver_support::driver_managed::ManagedRunResponse> {
            fs::write(req.sandbox_pkg_dir.join("report.txt"), "report")?;
            fs::write(req.sandbox_pkg_dir.join("fix.txt"), "fix")?;
            Err(anyhow::Error::new(hplugin::error::ProcessFailed::new(
                "exit status: 1",
                Some(hplugin::error::Exit::Code(1)),
            )))
        }
    }

    /// The FUSE runner keeps `failure_out` on a process exit exactly as the OS
    /// one does, read from the redirected workspace while the run's slot is
    /// live, and staged under the **plain** sandbox dir — a real directory the
    /// engine's sandbox roots name, which outlives the slot.
    ///
    /// Needs no FUSE mount: without one the redirected `lower` is a plain
    /// directory, and this is the runner's own code path either way. No
    /// `crates/e2e` test mounts FUSE, so this is that runner's coverage.
    #[tokio::test]
    async fn failure_out_is_staged_under_the_plain_sandbox() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let plain = home.join("sandbox/app/__target_t");
        let driver: Box<dyn hdriver_support::driver_managed::ManagedDriver> =
            Box::new(FailsWithReport);
        let fuse = ManagedDriverFuse {
            driver: Arc::new(driver),
            shell_fallback: Arc::new(ShellFallback {
                driver: Arc::new(FailsWithReport),
                spec_template: Arc::new(hplugin::provider::TargetSpec::default()),
            }),
            home: home.clone(),
            fs: Arc::new(sandboxfuse::LayeredFs::new_empty(dir.path().join("upper"))),
            fuse_lower: dir.path().join("lower"),
            fuse_upper: dir.path().join("upper"),
        };
        let target = hplugin::driver::targetdef::TargetDef {
            addr: hmodel::htaddr::parse_addr("//app:t")?,
            failure_outputs: vec![hplugin::driver::targetdef::FailureOutput {
                group: String::new(),
                paths: vec![hplugin::driver::targetdef::path::Content::FilePath(
                    "app/report.txt".to_string(),
                )],
            }],
            outputs: vec![hplugin::driver::targetdef::Output {
                group: String::new(),
                paths: vec![hplugin::driver::targetdef::path::Path {
                    content: hplugin::driver::targetdef::path::Content::FilePath(
                        "app/fix.txt".to_string(),
                    ),
                    codegen_tree: hplugin::driver::targetdef::path::CodegenMode::InPlace {
                        write_on_failure: true,
                    },
                    collect: true,
                }],
            }],
            ..Default::default()
        };
        let id = "t".to_string();
        let ct = hcore::hasync::StdCancellationToken::new();
        let req = RunRequest::new(&id, &target, plain.clone());
        let Err(err) = fuse.run_inner(req, &ct, false).await else {
            anyhow::bail!("the run must fail");
        };
        let kept = hplugin::error::failure_out_tar(&err)
            .ok_or_else(|| anyhow::anyhow!("failure_out not kept: {err:#}"))?;
        let hplugin::driver::outputartifact::Content::TarPath(kept_tar) = &kept.content else {
            anyhow::bail!("failure_out is a tar");
        };
        assert!(
            PathBuf::from(&kept_tar.path).starts_with(&plain),
            "packed under the plain sandbox dir: {}",
            kept_tar.path
        );
        let mut report = String::new();
        for entry in hcore::hartifactcontent::Content::walk(kept)? {
            let entry = entry?;
            if entry.path == std::path::Path::new("app/report.txt")
                && let hcore::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry.kind
            {
                std::io::Read::read_to_string(&mut data, &mut report)?;
            }
        }
        assert_eq!(report, "report");
        // The `in_place` fixes are packed under the plain sandbox dir too, as
        // a `writeback-` tar that outlives the slot.
        let write_back = hplugin::error::failure_write_back(&err).expect("fixes collected");
        let [art] = write_back.0.as_slice() else {
            anyhow::bail!("one write-back tar: {:?}", write_back);
        };
        let hplugin::driver::outputartifact::Content::TarPath(tar) = &art.content else {
            anyhow::bail!("a tar: {:?}", write_back);
        };
        let tar = PathBuf::from(&tar.path);
        assert!(tar.starts_with(&plain), "{}", tar.display());
        assert!(
            tar.file_name().and_then(|n| n.to_str()).is_some_and(
                |n| n.starts_with(hdriver_support::driver_managed::WRITE_BACK_TAR_PREFIX)
            ),
            "{}",
            tar.display()
        );
        assert!(tar.is_file(), "{}", tar.display());
        assert!(
            dir.path()
                .join("lower/app/__target_t/ws/app/report.txt")
                .exists(),
            "the run wrote through the redirected sandbox"
        );
        Ok(())
    }

    /// Building a FUSE slot's layers must not run on a tokio worker.
    ///
    /// It is the heaviest of the moved sites: a `par_iter` that opens a seekable
    /// reader and builds a `TarIndex` per input. The rayon workers parking on
    /// those cache reads is their contract — the tokio worker pinned on the join
    /// for the whole group is not.
    ///
    /// Needs no FUSE mount: `LayeredFs::new_empty` + `register_slot` are a map
    /// insert in both the real backend and the stub, so this runs on every
    /// supported target and under either `fuse-sandbox` setting.
    #[tokio::test]
    async fn slot_layers_build_off_the_runtime_workers() {
        let dir = tempfile::tempdir().expect("tempdir");
        let fuse_lower = dir.path().join("lower");
        let (unpack_root, list_dir) = fuse_dirs(dir.path());
        let content = ThreadRecordingTar::new(&["pkg/x.txt"]);
        let in_job = Arc::clone(&content.in_job);
        let groups = BTreeMap::from([(unpack_root, vec![tar_input("a", content)])]);
        let lists = ListPaths::new(list_dir, groups.values().flatten());

        let fs_handle = Arc::new(sandboxfuse::LayeredFs::new_empty(dir.path().join("upper")));
        let ct = hcore::hasync::StdCancellationToken::new();
        let addr = hmodel::htaddr::parse_addr("//app:t").expect("addr");
        let mut prepared = prepare_groups_blocking(groups, lists, &addr, &ct)
            .await
            .expect("prepare groups");
        let PreparedGroup {
            unpack_root,
            inputs,
            layers,
        } = prepared.remove(0);
        let layers = layers.expect("a seekable input must get layers");
        assert_eq!(inputs.len(), 1, "the group must come back to the caller");
        register_slot(&fs_handle, &fuse_lower, &unpack_root, layers).expect("register slot");
        let recorded = *in_job.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            recorded,
            Some(true),
            "slot registration must run inside a blocking::run job (None = never opened)"
        );
    }
}
