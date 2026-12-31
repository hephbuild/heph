use crate::driver_managed::{
    DeclaredOutputs, GroupedInputs, ManagedDriver, ManagedRunInput, ManagedRunResponse,
    ShellFallback, Unpacker, collect_outputs, detect_output_collisions_blocking, group_inputs,
    invoke_inner, write_source_map_blocking,
};
use anyhow::Context;
use hcore::hasync::Cancellable;
use hplugin::driver::targetdef::Input;
use hplugin::driver::{InputHash, RunInput, RunRequest, RunResponse, inputartifact};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

/// Puts each run of adjacent inputs linked as subtrees in an order that is a
/// function of the target's cache key. `declared` are the target's inputs.
///
/// The list of such an input names the directories it could link whole. That
/// depends on what was linked before it: of two inputs that share a directory,
/// the first lists the directory and the second its own files. So the order is:
///
/// - First the hashed inputs, by content. Their declared order is in no key, so
///   it must not reach `$SRC`. Their hashouts and filters are in the key.
/// - Then the unhashed inputs, also by content. What they link must not change
///   what a hashed input lists.
///
/// "By content" means by the hash of the content. The exception is a hashed
/// input whose target has `cache.key_on = "inputs"`: it is ordered by what the
/// key holds in its place ([`InputHash::KeyedOnInputs`]).
///
/// An input counts as unhashed when an unhashed one is declared under its id.
/// An introspect dep under `runtime_deps` expands to hashed inputs that share
/// an id with unhashed ones, so they are linked among the unhashed ones. This
/// affects only the order of the links, never what is keyed or staged.
fn order_subtree_links(inputs: &mut [RunInput], declared: &[Input]) {
    let subtree = |i: &RunInput| {
        crate::stage::is_read_only(&i.annotations)
            && (matches!(i.artifact.r#type, inputartifact::Type::Support)
                || !crate::stage::is_per_file(&i.annotations))
    };
    // The ids of the unhashed inputs, built for the first run that needs them.
    let mut unhashed: Option<HashSet<&str>> = None;
    for run in inputs.chunk_by_mut(|a, b| subtree(a) == subtree(b)) {
        if run.len() > 1 && run.first().is_some_and(subtree) {
            let unhashed = unhashed.get_or_insert_with(|| {
                declared
                    .iter()
                    .filter(|i| !i.hashed)
                    .map(|i| i.origin_id.as_str())
                    .collect()
            });
            // Stable, so equal keys keep the declared order.
            run.sort_by_cached_key(|i| {
                let mut filters = i.filters.clone();
                // Sorted, as in the key.
                filters.sort_unstable();
                let in_key = match &i.hash {
                    InputHash::KeyedOnInputs(text) => text.to_string(),
                    // No key covers the content of an unhashed input, but the
                    // content still decides the order. Another order would
                    // change `$SRC`, and so what targets make, under the keys
                    // they already have.
                    // An input whose hashout cannot be read fails its own staging.
                    InputHash::OfContent | InputHash::Unhashed | InputHash::NotSent => {
                        i.artifact.content.hashout().unwrap_or_default()
                    }
                    #[cfg(not(feature = "in-tree"))]
                    _ => i.artifact.content.hashout().unwrap_or_default(),
                };
                (unhashed.contains(i.origin_id.as_str()), in_key, filters)
            });
        }
    }
}

/// OS-backed managed driver: writes every input artifact to disk with
/// `hartifactcontent::unpack`. It does not use FUSE.
///
/// Inputs flagged read-only (see [`crate::stage::READ_ONLY_ANNOTATION`]) are
/// staged once into the shared `stage_dir` and symlinked into each sandbox that
/// uses them, not copied into it.
pub struct ManagedDriverOs {
    pub driver: Arc<Box<dyn ManagedDriver>>,
    pub shell_fallback: Arc<ShellFallback>,
    /// Shared `<home>/stage` root for read-only input staging. `None` disables
    /// staging, so read-only inputs are copied like the others.
    /// [`ManagedDriverOs::new`] sets `None`.
    pub stage_dir: Option<PathBuf>,
}

impl ManagedDriverOs {
    /// Construct a standalone OS-copy runner. The `ManagedDriverBridge` (in
    /// `heph-driver-bridge`) builds its `os` field directly to share one
    /// `Arc<driver>` with the FUSE runner; this is for callers that only want
    /// the OS path (e.g. tests).
    pub fn new(driver: Box<dyn ManagedDriver>, shell_fallback: Arc<ShellFallback>) -> Self {
        Self {
            driver: Arc::new(driver),
            shell_fallback,
            stage_dir: None,
        }
    }

    pub async fn run_inner<'a, 'io>(
        &self,
        mut req: RunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
        shell: bool,
    ) -> anyhow::Result<RunResponse> {
        let sandbox_dir = req.sandbox_dir.clone();
        let cleanup_dir = sandbox_dir.clone();
        let mut sandbox_cleanup: Option<hplugin::driver::SandboxCleanupJob> =
            Some(Box::new(move || {
                hcore::fsutil::remove_dir_all(&cleanup_dir)
            }));
        let GroupedInputs {
            ws_dir,
            lists,
            groups,
        } = group_inputs(std::mem::take(&mut req.inputs), &sandbox_dir)?;

        // Reject two distinct targets that produce the same sandbox file before
        // anything is written. Otherwise the last copy silently replaces the
        // others. This runs off the worker because it lists the entry paths of
        // every input. For a cache-backed input that is a header scan over a
        // sqlite blob, which can wait for the queued write of that key.
        let target = req.target.whole()?;
        let outputs = DeclaredOutputs::new(target, &ws_dir);
        let (groups, staged) = detect_output_collisions_blocking(groups, outputs, ctoken)
            .await
            .with_context(|| format!("output-collision check for {}", req.target.addr.format()))?;

        let mut inputs: Vec<ManagedRunInput> = Vec::new();
        let mut holds: Vec<crate::stage::StageHold> = Vec::new();
        // The list the last staged input appended to, still open: a
        // multi-output tool's inputs are adjacent and share one.
        let mut open_list: Option<crate::stage::ListFile> = None;
        let mut unpacker = Unpacker::default();
        for (unpack_root, mut group) in groups {
            fs::create_dir_all(&unpack_root)
                .with_context(|| format!("create unpack root {:?}", unpack_root))?;
            if self.stage_dir.is_some() {
                order_subtree_links(&mut group, &target.inputs);
            }
            for input in group {
                let list_path = lists.path_for(&input)?;
                let mut stage = None;
                match self.stage_dir.as_deref() {
                    Some(stage_dir) if crate::stage::is_read_only(&input.annotations) => {
                        // Per-file linking serves a consumer that reads the
                        // input's list, so it applies only where there is
                        // one. A `Support` artifact has none: an exec tool's
                        // `support_files` tree (an SDK, tens of thousands of
                        // files) is linked as one subtree symlink, like any
                        // other read-only input, not file by file.
                        let per_file =
                            list_path.is_some() && crate::stage::is_per_file(&input.annotations);
                        let hold = crate::stage::stage_and_link(
                            &input.artifact.content,
                            stage_dir,
                            &input.source_addr.format(),
                            unpack_root.as_path(),
                            list_path
                                .as_deref()
                                .map(|p| crate::stage::ListFile::reuse(&mut open_list, p)),
                            &input.filters,
                            per_file,
                            ctoken,
                        )
                        .await
                        .with_context(|| {
                            format!(
                                "stage the read-only input from {} into {:?}",
                                input.source_addr.format(),
                                unpack_root,
                            )
                        })?;
                        // Held until the run's guards drop, so `gc` cannot
                        // clear the entry while links point to it. On an error
                        // anywhere below, `holds` drops with this frame.
                        stage = hold.as_ref().map(|hold| hold.path().to_path_buf());
                        holds.extend(hold);
                    }
                    _ => {
                        // Writes the input's entire tree to disk.
                        unpacker
                            .unpack(&input, &unpack_root, list_path.clone(), ctoken)
                            .await?;
                    }
                }
                inputs.push(ManagedRunInput {
                    input,
                    list_path: list_path.map(Into::into),
                    unpack_root: unpack_root.clone(),
                    stage,
                });
            }
        }

        let sandbox_pkg_dir = ws_dir.join(req.target.addr.package.as_str());
        fs::create_dir_all(&sandbox_pkg_dir)
            .with_context(|| format!("create pkg dir: {:?}", sandbox_pkg_dir))?;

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
            // This must run while the sandbox is live and before the stage
            // holds drop, so that a staged input the target listed is still
            // linked.
            Err(err) => {
                let err = crate::failure_out::keep_failure_write_back(
                    err,
                    target,
                    hashin,
                    shell,
                    ctoken,
                    &ws_dir,
                    &sandbox_dir,
                    self.stage_dir.as_deref(),
                )
                .await;
                return Err(crate::failure_out::keep_failure_outputs(
                    err,
                    &target.failure_outputs,
                    hashin,
                    shell,
                    ctoken,
                    &ws_dir,
                    &sandbox_dir,
                    self.stage_dir.as_slice(),
                )
                .await);
            }
        };

        // The response carries the stage holds. The engine drops them with the
        // rest of the run's guards, after it has read the sandbox.
        let sandbox_guards = holds
            .into_iter()
            .map(|h| Box::new(h) as hplugin::driver::SandboxGuard)
            .collect();

        // Exhaustive, so a field added to the managed response cannot be
        // dropped here without the compiler saying so.
        let ManagedRunResponse {
            mut artifacts,
            host_paths,
        } = res;

        if shell {
            return Ok(RunResponse::default()
                .with_host_paths(host_paths)
                .with_sandbox_cleanup(sandbox_cleanup.take())
                .with_sandbox_guards(sandbox_guards));
        }

        artifacts.extend(
            collect_outputs(
                target,
                hashin,
                &ws_dir,
                &sandbox_dir,
                self.stage_dir.as_deref(),
                staged,
                ctoken,
            )
            .await?,
        );

        Ok(RunResponse::default()
            .with_artifacts(artifacts)
            .with_host_paths(host_paths)
            .with_sandbox_cleanup(sandbox_cleanup.take())
            .with_sandbox_guards(sandbox_guards))
    }
}

#[cfg(all(test, unix))]
#[expect(
    clippy::panic_in_result_fn,
    reason = "tests assert inside `anyhow::Result` bodies so setup failures carry context"
)]
mod tests {
    use super::*;
    use crate::driver_managed::{ManagedRunRequest, ManagedRunResponse};
    use async_trait::async_trait;
    use hcore::hasync::StdCancellationToken;
    use hplugin::driver::inputartifact::{InputArtifact, Type};
    use hplugin::driver::targetdef::{InputMode, InputOrigin, TargetDef};
    use hplugin::driver::{
        ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse,
        ParseRequest, ParseResponse, RunInput,
    };
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A driver whose run writes `report.txt` into its package dir, then
    /// succeeds (`None`) or fails with the error the function makes.
    struct Outcome(Option<fn() -> anyhow::Error>);

    #[async_trait]
    impl ManagedDriver for Outcome {
        fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "outcome".to_string(),
            })
        }
        fn schema(&self) -> hplugin::driver::DriverSchema {
            hplugin::driver::DriverSchema::default()
        }
        async fn parse(
            &self,
            _: ParseRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            anyhow::bail!("not parsed in this test")
        }
        async fn apply_transitive(
            &self,
            req: ApplyTransitiveRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ApplyTransitiveResponse> {
            Ok(ApplyTransitiveResponse {
                target_def: req.target_def,
            })
        }
        async fn run<'a, 'io>(
            &self,
            req: ManagedRunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            fs::write(req.sandbox_pkg_dir.join("report.txt"), "report")?;
            match self.0 {
                Some(fail) => Err(fail()),
                None => Ok(ManagedRunResponse::default()),
            }
        }
        fn supports_shell(&self) -> bool {
            true
        }
        async fn run_shell<'a, 'io>(
            &self,
            req: ManagedRunRequest<'a, 'io>,
            ct: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ManagedRunResponse> {
            self.run(req, ct).await
        }
    }

    fn os(ok: bool, stage: &std::path::Path) -> ManagedDriverOs {
        os_failing(
            (!ok).then_some((|| anyhow::anyhow!("the run failed")) as fn() -> anyhow::Error),
            stage,
        )
    }

    fn os_failing(fail: Option<fn() -> anyhow::Error>, stage: &std::path::Path) -> ManagedDriverOs {
        let fallback = Arc::new(ShellFallback {
            driver: Arc::new(Outcome(None)),
            spec_template: Arc::new(hplugin::provider::TargetSpec::default()),
        });
        ManagedDriverOs {
            driver: Arc::new(Box::new(Outcome(fail))),
            shell_fallback: fallback,
            stage_dir: Some(stage.to_path_buf()),
        }
    }

    /// A token that reads cancelled once the file `.0` exists, so the
    /// cancellation arrives during the run, after it wrote that file. `.1` is
    /// the reason: true for the run's `timeout`, false for a cancelled request.
    struct CancelledOnceExists(std::path::PathBuf, bool);

    impl Cancellable for CancelledOnceExists {
        fn is_cancelled(&self) -> bool {
            self.0.exists()
        }
        fn timed_out(&self) -> bool {
            self.1 && self.is_cancelled()
        }
        fn cancelled(
            &self,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> {
            Box::pin(async move {
                while !self.0.exists() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
            })
        }
        fn clone_arc(&self) -> Arc<dyn Cancellable + Send + Sync> {
            Arc::new(Self(self.0.clone(), self.1))
        }
    }

    /// A run cancelled by its own `timeout` (its token says so) keeps its
    /// `failure_out` even without a process exit, and writes nothing back. A
    /// run cancelled by its request keeps nothing.
    #[tokio::test]
    async fn timeout_keeps_failure_out_and_writes_nothing_back() -> anyhow::Result<()> {
        use hplugin::driver::targetdef::path::{CodegenMode, Content, Path as DefPath};
        let tmp = hcore::fsutil::tempdir()?;
        let stage = tmp.path().join("stage");
        let id = "t".to_string();
        let cancelled: fn() -> anyhow::Error = || anyhow::anyhow!("cancelled");
        let run = |name: &'static str, timed_out: bool| {
            let sandbox = tmp.path().join(name);
            let os = os_failing(Some(cancelled), &stage);
            let id = &id;
            async move {
                let mut target = keeps_report();
                target.timeout = Some(hplugin::driver::Timeout::new(
                    std::time::Duration::from_secs(3600),
                )?);
                target.outputs = vec![hplugin::driver::targetdef::Output {
                    group: String::new(),
                    paths: vec![DefPath {
                        content: Content::FilePath("app/report.txt".to_string()),
                        codegen_tree: CodegenMode::InPlace {
                            write_on_failure: true,
                        },
                        collect: true,
                    }],
                }];
                let ct = CancelledOnceExists(sandbox.join("ws/app/report.txt"), timed_out);
                let req = RunRequest::new(id, &target, sandbox.clone());
                let Err(err) = os.run_inner(req, &ct, false).await else {
                    anyhow::bail!("{name}: the run must fail");
                };
                anyhow::Ok((err, sandbox))
            }
        };

        // Cancelled as timed out. Only the token's reason counts, not the clock.
        let (err, _sandbox) = run("timed-out", true).await?;
        let kept = hplugin::error::failure_out_tar(&err).expect("kept on a timeout");
        assert_eq!(
            crate::failure_out::tar_files(kept)
                .get("app/report.txt")
                .map(String::as_str),
            Some("report")
        );
        assert!(
            hplugin::error::failure_write_back(&err).is_none(),
            "a timeout writes nothing back"
        );

        // The same run cancelled by its request.
        let (err, sandbox) = run("cancelled", false).await?;
        assert!(hplugin::error::failure_out_tar(&err).is_none());
        assert!(crate::failure_out::packed(&sandbox).is_empty());
        assert!(hplugin::error::failure_write_back(&err).is_none());
        Ok(())
    }

    /// A def in `//app` that keeps `app/report.txt` on failure.
    fn keeps_report() -> TargetDef {
        TargetDef {
            addr: hmodel::htaddr::parse_addr("//app:t").expect("addr"),
            failure_outputs: vec![hplugin::driver::targetdef::FailureOutput {
                group: String::new(),
                paths: vec![hplugin::driver::targetdef::path::Content::FilePath(
                    "app/report.txt".to_string(),
                )],
            }],
            ..TargetDef::default()
        }
    }

    /// A failure without a process exit keeps nothing: it comes from the driver
    /// or from heph itself, before or around the run. A cancelled run and a
    /// `--shell` keep nothing either. A process exit keeps the report, packed
    /// into a tar under the sandbox.
    #[tokio::test]
    async fn failure_without_exit_collects_nothing() -> anyhow::Result<()> {
        use hplugin::error::{Exit, ProcessFailed};
        let tmp = hcore::fsutil::tempdir()?;
        let stage = tmp.path().join("stage");
        let target = keeps_report();
        let id = "t".to_string();
        let exit1: fn() -> anyhow::Error =
            || anyhow::Error::new(ProcessFailed::new("exit status: 1", Some(Exit::Code(1))));
        let no_exit: fn() -> anyhow::Error = || anyhow::anyhow!("credential source failed");
        let unknown_exit: fn() -> anyhow::Error =
            || anyhow::Error::new(ProcessFailed::new("exit status: ?", None));

        let run = |name: &'static str, fail: fn() -> anyhow::Error, cancel: bool, shell: bool| {
            let sandbox = tmp.path().join(name);
            let os = os_failing(Some(fail), &stage);
            let target = &target;
            let id = &id;
            async move {
                // Cancelled once the run has written its report: staging
                // stops on a token cancelled up front, before the run.
                let ct: Arc<dyn Cancellable + Send + Sync> = if cancel {
                    Arc::new(CancelledOnceExists(
                        sandbox.join("ws/app/report.txt"),
                        false,
                    ))
                } else {
                    Arc::new(StdCancellationToken::new())
                };
                let req = RunRequest::new(id, target, sandbox.clone());
                let err = match os.run_inner(req, &*ct, shell).await {
                    Ok(_) => anyhow::bail!("{name}: the run must fail"),
                    Err(e) => e,
                };
                anyhow::Ok((err, sandbox))
            }
        };

        for (name, fail, cancel, shell) in [
            ("no-exit", no_exit, false, false),
            ("unknown-exit", unknown_exit, false, false),
            ("cancelled", exit1, true, false),
            ("shell", exit1, false, true),
        ] {
            let (err, sandbox) = run(name, fail, cancel, shell).await?;
            assert!(hplugin::error::failure_out_tar(&err).is_none(), "{name}");
            assert!(
                crate::failure_out::packed(&sandbox).is_empty(),
                "{name}: nothing packed"
            );
            assert!(
                sandbox.join("ws/app/report.txt").exists(),
                "{name}: the run did write it"
            );
        }

        let (err, _sandbox) = run("exit-1", exit1, false, false).await?;
        let kept = hplugin::error::failure_out_tar(&err).expect("kept on an exit");
        assert_eq!(
            crate::failure_out::tar_files(kept)
                .get("app/report.txt")
                .map(String::as_str),
            Some("report")
        );
        assert_eq!(
            hplugin::error::process_exit(&err),
            Some(Exit::Code(1)),
            "the target's own error is still there"
        );
        Ok(())
    }

    fn read_only_input() -> RunInput {
        let content = crate::stage::tests::content("abc", &[("sdk/bin/go", "go", true)]);
        RunInput {
            artifact: InputArtifact {
                r#type: Type::Dep,
                origin_id: "sdk".to_string(),
                content,
            },
            hash: Default::default(),
            origin_id: "sdk".to_string(),
            source_addr: hmodel::htaddr::parse_addr("//sdk:go").expect("addr"),
            filters: vec![],
            annotations: BTreeMap::from([(
                crate::stage::READ_ONLY_ANNOTATION.to_string(),
                "true".to_string(),
            )]),
        }
    }

    /// A successful run returns its stage holds as `sandbox_guards`, and `gc`
    /// cannot clear the entry until they drop. A failing run drops them when it
    /// returns, so nothing stays held.
    #[tokio::test]
    async fn stage_holds_ride_the_guards_and_drop_on_failure() -> anyhow::Result<()> {
        let tmp = hcore::fsutil::tempdir()?;
        let stage = tmp.path().join("stage");
        let target = TargetDef::default();
        let id = "t".to_string();
        let ct = StdCancellationToken::new();

        let mut req = RunRequest::new(&id, &target, tmp.path().join("ok"));
        req.inputs = vec![read_only_input()];
        let res = os(true, &stage).run_inner(req, &ct, false).await?;
        assert_eq!(res.sandbox_guards.len(), 1, "one held entry");
        assert_eq!(crate::stage::clear_stage(&stage).0, 0, "held by the guard");
        drop(res);
        assert_eq!(crate::stage::clear_stage(&stage).0, 1, "released with it");

        let mut req = RunRequest::new(&id, &target, tmp.path().join("fail"));
        req.inputs = vec![read_only_input()];
        let failed = os(false, &stage).run_inner(req, &ct, false).await;
        assert!(failed.is_err(), "the run fails");
        assert_eq!(
            crate::stage::clear_stage(&stage).0,
            1,
            "a failed run holds nothing"
        );
        Ok(())
    }

    /// Runs with the read-only inputs `(id, file, hashed)` in that order, each
    /// one file of the shared directory `sdk`, and returns what the run's
    /// list files name, relative to the workspace, sorted.
    async fn listed(inputs: &[(&str, &str, bool)]) -> anyhow::Result<Vec<String>> {
        let tmp = hcore::fsutil::tempdir()?;
        let input = |id: &str, file: &str| {
            let mut input = read_only_input();
            // The id is the hashout too.
            input.artifact.content = crate::stage::tests::content(id, &[(file, id, false)]);
            input.artifact.origin_id = id.to_string();
            input.origin_id = id.to_string();
            input
        };
        let target = TargetDef {
            inputs: inputs
                .iter()
                .map(|(id, _, hashed)| Input {
                    r#ref: hplugin::driver::TargetAddr {
                        r#ref: hmodel::htaddr::parse_addr("//sdk:go").expect("addr"),
                        output: None,
                        filters: vec![],
                    },
                    mode: InputMode::Standard,
                    origin_id: (*id).to_string(),
                    annotations: BTreeMap::new(),
                    hashed: *hashed,
                    runtime: true,
                    origin: InputOrigin::Deps,
                    dep_name: String::new(),
                })
                .collect(),
            ..TargetDef::default()
        };
        let id = "t".to_string();
        let sandbox = tmp.path().join("sandbox");
        let mut req = RunRequest::new(&id, &target, sandbox.clone());
        req.inputs = inputs.iter().map(|(id, file, _)| input(id, file)).collect();
        os(true, &tmp.path().join("stage"))
            .run_inner(req, &StdCancellationToken::new(), false)
            .await?;

        let ws = sandbox.join("ws");
        let mut lines = Vec::new();
        for list in fs::read_dir(sandbox.join("list"))? {
            for line in fs::read_to_string(list?.path())?.lines() {
                lines.push(
                    std::path::Path::new(line)
                        .strip_prefix(&ws)?
                        .display()
                        .to_string(),
                );
            }
        }
        lines.sort_unstable();
        Ok(lines)
    }

    /// A content that counts how often it was walked and its paths enumerated.
    struct Counted {
        content: Arc<dyn hcore::hartifactcontent::Content>,
        hashout: &'static str,
        walks: Arc<AtomicUsize>,
        listings: Arc<AtomicUsize>,
    }

    impl hcore::hartifactcontent::Content for Counted {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            self.content.reader()
        }
        fn walk(
            &self,
        ) -> anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hcore::hartifactcontent::WalkEntry>> + '_>,
        > {
            self.walks.fetch_add(1, Ordering::Relaxed);
            self.content.walk()
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<PathBuf>> {
            self.listings.fetch_add(1, Ordering::Relaxed);
            self.content.entry_paths()
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok(self.hashout.to_owned())
        }
    }

    /// A target named in several places is an input for each. Its tree is
    /// unpacked once, and every place has its own list. Another selection of
    /// its files, and a content without a hash, are unpacked on their own.
    #[tokio::test]
    async fn an_input_of_two_places_is_unpacked_once() -> anyhow::Result<()> {
        // The hashout, the filters of each place, how often it is unpacked,
        // and what the lists name.
        type Case = (
            &'static str,
            &'static [&'static [&'static str]],
            usize,
            &'static [&'static [&'static str]],
        );
        const BOTH: &[&str] = &["p/a", "p/b"];
        let cases: [Case; 4] = [
            ("h", &[&[], &[]], 1, &[BOTH, BOTH]),
            ("h", &[&["p/a"], &["p/a"]], 1, &[&["p/a"], &["p/a"]]),
            (
                "h",
                &[&["p/a"], &[], &["p/a"]],
                2,
                &[&["p/a"], BOTH, &["p/a"]],
            ),
            ("", &[&[], &[]], 2, &[BOTH, BOTH]),
        ];
        for (hashout, places, times, want) in cases {
            let tmp = hcore::fsutil::tempdir()?;
            let (walks, listings) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
            let mut first = read_only_input();
            first.annotations.clear();
            first.artifact.content = Arc::new(Counted {
                content: crate::stage::tests::content(
                    "h",
                    &[("p/a", "a", false), ("p/b", "b", false)],
                ),
                hashout,
                walks: Arc::clone(&walks),
                listings: Arc::clone(&listings),
            });
            let target = TargetDef::default();
            let id = "t".to_string();
            let sandbox = tmp.path().join("sandbox");
            let mut req = RunRequest::new(&id, &target, sandbox.clone());
            for (at, filters) in places.iter().enumerate() {
                let mut input = first.clone();
                input.origin_id = format!("place|{at}");
                input.filters = filters.iter().map(|f| (*f).to_owned()).collect();
                req.inputs.push(input);
            }
            os(true, &tmp.path().join("stage"))
                .run_inner(req, &StdCancellationToken::new(), false)
                .await?;

            let ws = sandbox.join("ws");
            assert_eq!(fs::read_to_string(ws.join("p/a"))?, "a");
            assert_eq!(walks.load(Ordering::Relaxed), times, "{hashout} {places:?}");
            assert_eq!(
                listings.load(Ordering::Relaxed),
                times,
                "{hashout} {places:?}"
            );
            for (at, want) in want.iter().enumerate() {
                let list = fs::read_to_string(sandbox.join(format!("list/input_{at}.list")))?;
                let want: String = want
                    .iter()
                    .map(|file| format!("{}\n", ws.join(file).display()))
                    .collect();
                assert_eq!(list, want, "{places:?}");
            }
        }
        Ok(())
    }

    /// Of two read-only inputs that share a directory, the first linked lists
    /// the directory and the second its own file. Their content decides which
    /// is first, so the declared order, which no key holds, does not reach
    /// `$SRC`.
    #[tokio::test]
    async fn read_only_inputs_sharing_a_directory_list_the_same_in_any_order() -> anyhow::Result<()>
    {
        let (a, b) = (("h1", "sdk/a", true), ("h2", "sdk/b", true));
        let first = listed(&[a, b]).await?;
        assert_eq!(first, ["sdk", "sdk/b"]);
        assert_eq!(listed(&[b, a]).await?, first);
        Ok(())
    }

    /// An unhashed input is linked after the hashed ones, whatever its content
    /// and place: it must not change what a hashed one lists, since the key
    /// does not know of it.
    #[tokio::test]
    async fn an_unhashed_read_only_input_does_not_change_what_a_hashed_one_lists()
    -> anyhow::Result<()> {
        let (unhashed, hashed) = (("h1", "sdk/a", false), ("h2", "sdk/b", true));
        for inputs in [[unhashed, hashed], [hashed, unhashed]] {
            assert_eq!(listed(&inputs).await?, ["sdk", "sdk/a"], "{inputs:?}");
        }
        Ok(())
    }

    /// The order the read-only inputs `(id, hashed, filters)` are linked in, by
    /// id. The hashout is the id without its last character.
    fn linked(inputs: &[(&str, bool, &[&str])]) -> Vec<String> {
        let (mut run, declared): (Vec<RunInput>, Vec<Input>) = inputs
            .iter()
            .map(|(id, hashed, filters)| {
                let mut input = read_only_input();
                let hashout = id.split_at(id.len() - 1).0;
                input.artifact.content = crate::stage::tests::content(hashout, &[]);
                input.origin_id = (*id).to_string();
                input.filters = filters.iter().map(|f| (*f).to_string()).collect();
                let declared = Input {
                    r#ref: hplugin::driver::TargetAddr {
                        r#ref: input.source_addr.clone(),
                        output: None,
                        filters: input.filters.clone(),
                    },
                    mode: InputMode::Standard,
                    origin_id: (*id).to_string(),
                    annotations: BTreeMap::new(),
                    hashed: *hashed,
                    runtime: true,
                    origin: InputOrigin::Unspecified,
                    dep_name: String::new(),
                };
                (input, declared)
            })
            .unzip();
        order_subtree_links(&mut run, &declared);
        run.into_iter().map(|i| i.origin_id).collect()
    }

    /// Inputs are linked by content, an order the key holds, never in the order
    /// they are declared. The unhashed ones come after the hashed ones.
    #[test]
    fn inputs_are_linked_by_content_and_the_unhashed_last() {
        for declared in [["h0.", "h2.", "h1."], ["h1.", "h2.", "h0."]] {
            let inputs = declared.map(|id| (id, id != "h0.", &[][..]));
            assert_eq!(linked(&inputs), ["h1.", "h2.", "h0."], "{declared:?}");
        }
    }

    /// The place of an input keyed on what its target is built from does not
    /// depend on its content. The text that its consumer's key holds decides it.
    #[test]
    fn an_input_keyed_on_its_inputs_is_linked_by_what_the_key_holds() {
        let input = |id: &str, hashout: &str, hash: InputHash| {
            let mut input = read_only_input();
            input.artifact.content = crate::stage::tests::content(hashout, &[]);
            input.origin_id = id.to_string();
            input.hash = hash;
            input
        };
        let on = |text: &str| InputHash::KeyedOnInputs(text.into());
        // The contents of two builds: by hash, each has the inputs the other way round.
        for (a, b) in [("1", "9"), ("9", "1")] {
            let mut run = vec![
                input("b", b, on("hashin:b")),
                input("a", a, on("hashin:a")),
                input("content", "5", InputHash::OfContent),
            ];
            order_subtree_links(&mut run, &[]);
            let ids: Vec<_> = run.iter().map(|i| i.origin_id.as_str()).collect();
            assert_eq!(ids, ["content", "a", "b"], "{a} {b}");
        }
    }

    /// Unhashed inputs are linked by content too, also those whose hash the
    /// driver is not told. Another order would change `$SRC`.
    #[test]
    fn unhashed_inputs_are_linked_by_content() {
        let input = |id: &str, hashout: &str| {
            let mut input = read_only_input();
            input.artifact.content = crate::stage::tests::content(hashout, &[]);
            input.origin_id = id.to_string();
            input.hash = InputHash::Unhashed;
            input
        };
        for (a, b, want) in [("1", "9", ["a", "b"]), ("9", "1", ["b", "a"])] {
            let mut run = vec![input("a", a), input("b", b)];
            order_subtree_links(&mut run, &[]);
            let ids: Vec<_> = run.iter().map(|i| i.origin_id.as_str()).collect();
            assert_eq!(ids, want, "{a} {b}");
        }
    }

    /// Two inputs with the same content are ordered by their filters, sorted as
    /// the key sorts them. A filter list written in another order must not
    /// change the order of the links.
    #[test]
    fn equal_content_is_ordered_by_sorted_filters() {
        for respelled in [["a", "z"], ["z", "a"]] {
            assert_eq!(
                linked(&[("h_m", true, &["m"]), ("h_a", true, &respelled),]),
                ["h_a", "h_m"]
            );
        }
    }

    /// With every driver, a read-only input of an entrypoint is linked from the
    /// stage, as in a build, and held for as long as the run's guards.
    #[tokio::test]
    async fn entrypoint_read_only_input_is_linked_like_a_build() -> anyhow::Result<()> {
        let tmp = hcore::fsutil::tempdir()?;
        let stage = tmp.path().join("stage");
        let target = TargetDef {
            entrypoint: Some(hplugin::driver::targetdef::Entrypoint::new(
                false,
                hplugin::driver::targetdef::Workdir::Caller,
            )),
            ..TargetDef::default()
        };
        let id = "t".to_string();
        let ct = StdCancellationToken::new();
        let sandbox = tmp.path().join("ep");

        let mut req = RunRequest::new(&id, &target, sandbox.clone());
        req.inputs = vec![read_only_input()];
        let res = os(true, &stage).run_inner(req, &ct, false).await?;
        assert_eq!(res.sandbox_guards.len(), 1, "the staged entry is held");
        let file = sandbox.join("ws/sdk/bin/go");
        let real = std::fs::canonicalize(&file)
            .with_context(|| format!("the input at {}", file.display()))?;
        assert!(
            real.starts_with(std::fs::canonicalize(&stage)?),
            "linked from the stage: {}",
            real.display()
        );
        assert_eq!(crate::stage::clear_stage(&stage).0, 0, "held by the guard");
        drop(res);
        assert_eq!(crate::stage::clear_stage(&stage).0, 1, "released with it");
        Ok(())
    }
}
