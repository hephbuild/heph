use anyhow::Context as _;
use heph::engine::driver::Driver as SDKDriver;
use heph::engine::driver_managed::ManagedDriver as SDKManagedDriver;
use heph::engine::provider::Provider as SDKProvider;
use heph::engine::{
    Config, EResult, Engine, EngineTargetSpec, HomeDir, OutputMatcher, PluginInit, PluginParts,
    ResultOptions,
};
use heph::htaddr::{Addr, parse_addr};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
// Not `tempfile::TempDir`: an engine run stages and caches read-only trees in
// the workspace, which tempfile's drop cannot remove.
use hcore::fsutil::TempDir;

type SetupFn = Box<dyn FnOnce(&mut Engine) -> anyhow::Result<()>>;

pub struct WorkspaceBuilder {
    dir: TempDir,
    parallelism: Option<usize>,
    fs_skip: Vec<String>,
    keep_failed_sandboxes: bool,
    remote_cache: Option<String>,
    fuse: bool,
    remote_caches: Vec<heph::engine::RemoteCacheDef>,
    setups: Vec<SetupFn>,
}

/// A `file://` remote cache in a tempdir of its own, for several workspaces to
/// share: one builds and uploads, another (a "cold worker" with an empty
/// local cache) pulls. Pass [`uri`](Self::uri) to
/// [`WorkspaceBuilder::with_remote_cache`]; keep this alive as long as any
/// workspace using it.
#[derive(Debug)]
pub struct RemoteCache {
    dir: TempDir,
}

impl RemoteCache {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self {
            dir: hcore::fsutil::tempdir().context("create remote cache tempdir")?,
        })
    }

    pub fn uri(&self) -> String {
        format!("file://{}", self.dir.path().display())
    }

    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// How many objects (manifests and blobs) the remote holds.
    pub fn object_count(&self) -> usize {
        tree_stats(self.dir.path()).files
    }
}

impl WorkspaceBuilder {
    pub fn new() -> anyhow::Result<Self> {
        Ok(Self::from_dir(
            hcore::fsutil::tempdir().context("create workspace tempdir")?,
        ))
    }

    /// A `tempfile::TempDir` is taken over, so its read-only trees go too.
    pub fn from_dir(dir: impl Into<TempDir>) -> Self {
        Self {
            dir: dir.into(),
            parallelism: None,
            fs_skip: vec![],
            keep_failed_sandboxes: false,
            remote_cache: None,
            fuse: false,
            remote_caches: vec![],
            setups: vec![],
        }
    }

    /// Read from and write to the remote cache at `uri` (a [`RemoteCache`]'s,
    /// or any URI the engine accepts), as a `caches:` entry in `.hephconfig`
    /// would. Uploads run in the background: drop the request and wait for
    /// its `bg_pending` to reach zero before another workspace reads them.
    pub fn with_remote_cache(mut self, uri: impl Into<String>) -> Self {
        self.remote_cache = Some(uri.into());
        self
    }

    /// `fuse: { enabled: true }`: every managed run goes through the FUSE
    /// sandbox. `build` fails when the mount cannot be made, so check
    /// `heph::sandboxfuse::support_check()` first.
    pub fn with_fuse(mut self) -> Self {
        self.fuse = true;
        self
    }

    /// The config file's `caches:`. An `http://` cache may talk plaintext
    /// HTTP, so a test's local server needs no `HEPH_HTTP_ALLOW_HTTP`.
    /// They follow the [`Self::with_remote_cache`] entry, if any.
    pub fn with_remote_caches(mut self, caches: Vec<heph::engine::RemoteCacheDef>) -> Self {
        self.remote_caches = caches;
        self
    }

    pub fn with_parallelism(mut self, p: usize) -> Self {
        self.parallelism = Some(p);
        self
    }

    /// `--keep-failed-sandboxes`: a failed target's sandbox stays on disk
    /// instead of being removed once its failure is recorded.
    pub fn keeping_failed_sandboxes(mut self) -> Self {
        self.keep_failed_sandboxes = true;
        self
    }

    /// Mirrors the config file's `fs.skip`: directories/globs every tree-walking
    /// plugin prunes. The engine splits these into literal dirs and globs.
    pub fn with_fs_skip(mut self, skip: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.fs_skip = skip.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_provider(
        mut self,
        factory: impl FnOnce(&PluginInit) -> Box<dyn SDKProvider> + 'static,
    ) -> Self {
        self.setups
            .push(Box::new(move |e: &mut Engine| e.register_provider(factory)));
        self
    }

    /// Register a named plugin: its parts are built with the engine's
    /// [`PluginInit`] (its root, its resolved home, …) and named after `name`
    /// (`<name>` / `<name>.<local>`), as a shipped builtin or cdylib is.
    pub fn with_plugin(
        mut self,
        name: &'static str,
        build: impl FnOnce(&PluginInit) -> anyhow::Result<PluginParts> + 'static,
    ) -> Self {
        self.setups.push(Box::new(move |e: &mut Engine| {
            e.register_plugin(name, build)
        }));
        self
    }

    pub fn with_managed_driver(mut self, driver: Box<dyn SDKManagedDriver>) -> Self {
        self.setups.push(Box::new(move |e: &mut Engine| {
            e.register_managed_driver(|_| driver)
        }));
        self
    }

    /// Register an exec runner beside the builtins. A cdylib does this through
    /// `NamedRunner`; an in-process harness does it directly.
    pub fn with_exec_runner(mut self, runner: Arc<dyn hexecrunner::registry::ExecRunner>) -> Self {
        self.setups.push(Box::new(move |e: &mut Engine| {
            e.register_exec_runner(runner)
        }));
        self
    }

    pub fn with_driver(mut self, driver: Box<dyn SDKDriver>) -> Self {
        self.setups.push(Box::new(move |e: &mut Engine| {
            e.register_driver(|_| driver)
        }));
        self
    }

    /// Configure the engine before it is shared, as the `register_*` calls
    /// above do: a test-only gate or delay (`Engine::set_*`).
    pub fn with_engine(mut self, setup: impl FnOnce(&mut Engine) + 'static) -> Self {
        self.setups.push(Box::new(move |e: &mut Engine| {
            setup(e);
            Ok(())
        }));
        self
    }

    pub fn build(self) -> anyhow::Result<Workspace> {
        let root = self.dir.path().to_path_buf();
        let (engine, dir) = self.engine_at(&root)?;
        Ok(Workspace { dir, engine })
    }

    /// A second engine on `ws`'s root and home, as another `heph` process in
    /// that workspace has: the two share the lock files and the local cache,
    /// and nothing in memory. This builder's own directory is not used.
    pub fn build_beside(self, ws: &Workspace) -> anyhow::Result<Arc<Engine>> {
        Ok(self.engine_at(ws.dir.path())?.0)
    }

    fn engine_at(self, root: &Path) -> anyhow::Result<(Arc<Engine>, TempDir)> {
        let remote_caches = self
            .remote_cache
            .map(|uri| heph::engine::RemoteCacheDef {
                name: "shared".to_string(),
                uri,
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            })
            .into_iter()
            .chain(self.remote_caches)
            .collect();
        let mut e = Engine::new(Config {
            parallelism: self.parallelism,
            fs_skip: self.fs_skip,
            keep_failed_sandboxes: self.keep_failed_sandboxes,
            remote_caches,
            remote_cache_allow_http: true,
            // Per-user state (sign-in) under the test's own directory, never
            // the real `~/.heph`.
            user_home: Some(root.join(".heph").join("user-home")),
            fuse: heph::engine::FuseConfig {
                enabled: self
                    .fuse
                    .then_some(heph::engine::config_yaml::FuseEnabled::On),
            },
            ..Config::new(root.to_path_buf(), HomeDir::resolve(root, None)?)
        })?;
        for setup in self.setups {
            setup(&mut e)?;
        }
        let engine = Arc::new(e);
        // Same call the CLI makes right after `Arc::new`: without it a target
        // naming a runner fails with "no runner host is installed".
        engine.install_exec_runner_host();
        // Registration is over: seal the function registry, so a test driving
        // a provider directly (no request, which would seal it) still sees
        // `heph.<plugin>.<fn>`.
        let _sealed = engine.function_registry();
        Ok((engine, self.dir))
    }
}

pub struct Workspace {
    pub dir: TempDir,
    pub engine: Arc<Engine>,
}

impl Workspace {
    pub fn write_build_file(&self, pkg: &str, content: &str) {
        let pkg_dir = if pkg.is_empty() {
            self.dir.path().to_path_buf()
        } else {
            self.dir.path().join(pkg)
        };
        std::fs::create_dir_all(&pkg_dir).expect("create pkg dir");
        std::fs::write(pkg_dir.join("BUILD"), content).expect("write BUILD file");
    }

    pub fn write_file(&self, rel_path: &str, content: &str) {
        let full = self.dir.path().join(rel_path);
        std::fs::create_dir_all(full.parent().expect("parent dir")).expect("create dirs");
        std::fs::write(full, content).expect("write file");
    }

    pub async fn run(&self, addr_str: &str) -> anyhow::Result<Arc<EResult>> {
        let addr = parse_addr(addr_str)?;
        self.run_addr(addr).await
    }

    /// Resolve a single addr restricted to a subset of its outputs, by the same
    /// path as `heph run --output NAME`. Returns the engine error as it is
    /// (e.g. "output not found") without the failure-registry rewrite, so callers
    /// can assert on validation failures.
    pub async fn run_addr_outputs(
        &self,
        addr_str: &str,
        outputs: &[&str],
    ) -> anyhow::Result<Arc<EResult>> {
        let addr = parse_addr(addr_str)?;
        let e = self.engine.clone();
        let rs = e.new_state();
        let matcher = OutputMatcher::Exact(outputs.iter().map(|s| s.to_string()).collect());
        e.result_addr(rs, &addr, matcher, &ResultOptions::default())
            .await
    }

    pub async fn run_addr(&self, addr: Addr) -> anyhow::Result<Arc<EResult>> {
        self.run_addr_in(self.engine.new_state(), addr).await
    }

    /// [`run`](Self::run), then wait for the request's background work
    /// (remote uploads, cache trims) to finish, as `heph run` does before it
    /// exits: what the run uploaded is on the remote when this returns.
    pub async fn run_drained(&self, addr_str: &str) -> anyhow::Result<Arc<EResult>> {
        let addr = parse_addr(addr_str)?;
        let rs = self.engine.new_state();
        let result = self.run_addr_in(Arc::clone(&rs), addr).await;
        let bg = rs.bg_pending();
        // Some background work is only submitted when the request drops.
        drop(rs);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while bg.load(std::sync::atomic::Ordering::Acquire) > 0 {
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "background work never drained"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        result
    }

    /// The local cache directory (`<home>/cache`), which a cold worker
    /// starts without.
    pub fn local_cache_dir(&self) -> PathBuf {
        self.engine.home.join("cache")
    }

    /// Bytes under [`local_cache_dir`](Self::local_cache_dir): how much a run
    /// built or pulled. A file is counted at its length, so a reflink or
    /// hardlink counts as a copy.
    pub fn local_cache_bytes(&self) -> u64 {
        tree_stats(&self.local_cache_dir()).bytes
    }

    async fn run_addr_in(
        &self,
        rs: Arc<heph::engine::request_state::RequestState>,
        addr: Addr,
    ) -> anyhow::Result<Arc<EResult>> {
        let e = self.engine.clone();
        match e
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
        {
            Ok(r) => Ok(r),
            // result_addr returns only an `UpstreamFailed` marker. The root cause
            // is in the request's failure registry, which the CLI drains and
            // renders at the end of a run. Do the same here, so that a test gets
            // the actual cause and not "dependency failed".
            Err(err) => {
                let failures = rs.take_failures();
                if failures.is_empty() {
                    return Err(err);
                }
                let mut msg = String::new();
                for f in &failures {
                    msg.push_str(&format!(
                        "{}: {}",
                        f.addr.format(),
                        f.record.diagnostic.message
                    ));
                    let tail = f.record.log.as_ref().and_then(|log| {
                        hcore::failure_log::read_tail(
                            log,
                            hcore::failure_log::TAIL_LINES_CAP,
                            hcore::failure_log::TAIL_MAX_BYTES,
                        )
                    });
                    if let Some(tail) = tail {
                        msg.push_str(&format!("\nlast log lines:\n{}", tail.text));
                    }
                    msg.push('\n');
                }
                Err(anyhow::anyhow!("{}", msg.trim_end()))
            }
        }
    }

    /// Build every target matching `matcher` as one batch, by the same path as
    /// `heph r build ./pkg` (a Label/Package query, not a single addr). It
    /// resolves the whole graph concurrently, so it also shows cycle bugs that
    /// need many targets at once. The failures of all addrs come back as one
    /// error; the results come back only when every target succeeds.
    pub async fn run_matcher(
        &self,
        matcher: &heph::htmatcher::Matcher,
    ) -> anyhow::Result<Vec<Arc<EResult>>> {
        self.run_matcher_with(matcher, &ResultOptions::default())
            .await
    }

    /// [`run_matcher`](Self::run_matcher) with explicit options: `force: true`
    /// is `heph r <selector> --force`.
    pub async fn run_matcher_with(
        &self,
        matcher: &heph::htmatcher::Matcher,
        opts: &ResultOptions,
    ) -> anyhow::Result<Vec<Arc<EResult>>> {
        let e = self.engine.clone();
        let rs = e.new_state();
        let batch = e.result(rs, matcher, OutputMatcher::All, opts).await?;
        if !batch.errors.is_empty() {
            let mut msg = String::new();
            for (addr, err) in &batch.errors {
                msg.push_str(&format!("{}: {:#}\n", addr.format(), err));
            }
            return Err(anyhow::anyhow!("{}", msg.trim_end()));
        }
        Ok(batch.ok.into_iter().map(|(_, result)| result).collect())
    }

    pub async fn get_spec(&self, addr_str: &str) -> anyhow::Result<Arc<EngineTargetSpec>> {
        let addr = parse_addr(addr_str)?;
        let rs = self.engine.new_state();
        self.engine.clone().get_spec(rs, &addr).await
    }
}

pub fn artifact_bytes(result: &EResult) -> Vec<u8> {
    use heph::hartifactcontent::WalkEntryKind;
    use std::io::Read as _;
    let mut out = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                data.read_to_end(&mut out).expect("read artifact");
            }
        }
    }
    out
}

/// Everything a consumer sees of what `addr` built, one fact each: for every
/// artifact its kind, group, name and `hashout`, and for every entry in it the
/// path, the exec bit, the size and the digest of its bytes. The entries are
/// there because a driver can hand its artifacts over with a `hashout` of its
/// own making, which stays right when the bytes do not.
///
/// `result` is what `engine` answered for `addr`.
pub fn output_facts(
    engine: &Engine,
    addr: &Addr,
    result: &EResult,
) -> anyhow::Result<BTreeMap<String, String>> {
    use heph::hartifactcontent::WalkEntryKind;
    use hplugin::eresult::{ArtifactMeta, MetaKind};
    use std::io::Read as _;
    let names = engine.named_artifacts(addr)?;
    let mut facts = BTreeMap::new();
    // What a consumer's key holds. A group hands on every hash of its members,
    // and only the artifacts it selects.
    for (i, meta) in result.artifacts_meta.iter().enumerate() {
        // `<layout>.<generation>.<name>`: only the last is the same every time.
        let name = names.iter().find(|(_, m)| m == meta).map(|(n, _)| n);
        let name = name.map(|n| n.splitn(3, '.').nth(2).context("a cached artifact's name"));
        let name = name.transpose()?;
        let name = name.map_or_else(|| "not cached".to_owned(), |n| format!("name {n:?}"));
        let hash = format!(
            "hash {i:02}, {:?} of group {:?}, {name}",
            meta.kind, meta.group
        );
        facts.insert(hash, meta.hashout.clone());
    }
    for (kind, meta_kind, contents) in [
        ("output", MetaKind::Output, &result.artifacts),
        ("support", MetaKind::Support, &result.support_artifacts),
    ] {
        for (i, content) in contents.iter().enumerate() {
            let hashout = content.hashout()?;
            let known = |m: &ArtifactMeta| m.kind == meta_kind && m.hashout == hashout;
            anyhow::ensure!(
                result.artifacts_meta.iter().any(known),
                "no consumer's key holds {kind} {i}"
            );
            let artifact = format!("{kind} {i:02}");
            for (n, entry) in content.walk()?.enumerate() {
                let entry = entry?;
                let what = match entry.kind {
                    WalkEntryKind::Symlink { target } => format!("link to {}", target.display()),
                    WalkEntryKind::File { mut data, x, size } => {
                        let mut bytes = Vec::new();
                        data.read_to_end(&mut bytes)?;
                        anyhow::ensure!(
                            size == bytes.len() as u64,
                            "a size that is not the file's"
                        );
                        let digest = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
                        let exec = if x { "executable" } else { "file" };
                        format!("{exec}, {size} bytes, sha256 {}", hex::encode(digest))
                    }
                };
                let entry = format!("{artifact}, entry {n:02} {}", entry.path.display());
                facts.insert(entry, what);
            }
            facts.insert(artifact, hashout);
        }
    }
    Ok(facts)
}

pub fn artifact_string(result: &EResult) -> String {
    String::from_utf8(artifact_bytes(result)).expect("artifact is utf8")
}

pub fn artifact_paths(result: &EResult) -> Vec<PathBuf> {
    result
        .artifacts
        .iter()
        .flat_map(|a| {
            a.walk()
                .expect("walk artifacts")
                .map(|e| e.expect("artifact entry").path)
                .collect::<Vec<_>>()
        })
        .collect()
}

pub fn root(ws: &Workspace) -> &Path {
    ws.dir.path()
}

#[derive(Debug, Default)]
struct TreeStats {
    files: usize,
    bytes: u64,
}

/// Files and their bytes under `dir`, links not followed; a missing `dir` is
/// empty.
fn tree_stats(dir: &Path) -> TreeStats {
    let mut stats = TreeStats::default();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return stats;
    };
    for entry in entries.flatten() {
        let Ok(ty) = entry.file_type() else { continue };
        if ty.is_dir() {
            let sub = tree_stats(&entry.path());
            stats.files += sub.files;
            stats.bytes += sub.bytes;
        } else if let Ok(meta) = entry.metadata() {
            stats.files += 1;
            stats.bytes += meta.len();
        }
    }
    stats
}

/// A shell fragment that waits until `gate` exists, and exits with code 7 after
/// at least two minutes. A gate loop without a limit runs forever when the test
/// process is killed before it opens the gate.
///
/// It needs no escape inside a double-quoted BUILD string, runs under
/// `set -eu -o pipefail`, and uses the shell variable `i`.
pub fn wait_for_gate(gate: &Path) -> String {
    wait_for_gate_polls(gate, 6000)
}

fn wait_for_gate_polls(gate: &Path, polls: u32) -> String {
    format!(
        "i=0; while [ ! -e '{}' ]; do [ $i -lt {polls} ] || exit 7; i=$((i+1)); sleep 0.02; done",
        gate.display()
    )
}

pub fn copy_dir_to_tempdir(src: &Path) -> anyhow::Result<TempDir> {
    let tmp = hcore::fsutil::tempdir().context("create tempdir")?;
    copy_dir_all(src, tmp.path())?;
    Ok(tmp)
}

fn copy_dir_all(src: &Path, dst: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("create dir {}", dst.display()))?;
    for entry in std::fs::read_dir(src).with_context(|| format!("read dir {}", src.display()))? {
        let entry = entry.context("read dir entry")?;
        let ty = entry.file_type().context("get file type")?;
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst.join(entry.file_name()))?;
        } else {
            std::fs::copy(entry.path(), dst.join(entry.file_name()))
                .with_context(|| format!("copy {}", entry.path().display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs the fragment, then `printf after`, in the shells that targets and
    /// credential commands use, and checks the exit code and the output.
    fn assert_gate(gate: &Path, polls: u32, code: i32, stdout: &str) {
        let script = format!("{}; printf after", wait_for_gate_polls(gate, polls));
        for shell in [&["sh", "-eu"][..], &["bash", "-eu", "-o", "pipefail"][..]] {
            let (program, flags) = shell.split_first().expect("a shell");
            let out = std::process::Command::new(program)
                .args(flags)
                .args(["-c", &script])
                .output()
                .expect("run the shell");
            assert_eq!(out.status.code(), Some(code), "{shell:?}: {out:?}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), stdout, "{shell:?}");
            assert!(out.stderr.is_empty(), "{shell:?}: {out:?}");
        }
    }

    #[test]
    fn an_open_gate_lets_the_script_go_on_at_once() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let gate = dir.path().join("gate");
        std::fs::write(&gate, "").expect("open the gate");
        // No polls are allowed, so one wait would end with code 7.
        assert_gate(&gate, 0, 0, "after");
    }

    #[test]
    fn a_gate_that_never_opens_ends_the_script() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        assert_gate(&dir.path().join("gate"), 3, 7, "");
    }

    #[test]
    fn a_gate_that_opens_later_lets_the_script_go_on() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let gate = dir.path().join("gate");
        let script = wait_for_gate(&gate);
        let mut child = std::process::Command::new("sh")
            .args(["-eu", "-c", &script])
            .spawn()
            .expect("run the shell");
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(child.try_wait().expect("poll the shell").is_none());
        std::fs::write(&gate, "").expect("open the gate");
        assert!(child.wait().expect("wait for the shell").success());
    }
}
