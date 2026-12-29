//! Tier B: the real, prebuilt `heph` binary spawned as a child process,
//! dlopening the real `go` plugin cdylib — the seam `crates/bin-e2e` exists
//! to cover and an in-process test structurally cannot reach.
//!
//! Only prebuilt artifacts are used, located the same way
//! `crates/bin-e2e/tests/common/mod.rs`'s `Dist` does: a normalized
//! directory (`heph`, `heph-<name>-plugin.<ext>`), never rebuilt here.
//!
//! Unlike Tier A, the thing under test here (the real `heph` binary) is
//! already a prebuilt artifact on both sides, and the code driving it
//! (this module) is always the current checkout's own — there is no
//! per-commit "subject" binary to keep a stable contract with. `prepare`/
//! `measure_once` still split the same way as `inprocess`'s for a uniform
//! orchestrator shape, not because a compatibility seam requires it here.

use crate::inprocess::{cache_dir, side_home, wipe_cache};
use anyhow::{Context, Result, bail};
use bench_corpus::CorpusManifest;
use clap::ValueEnum;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Instant;

const DYLIB_EXT: &str = if cfg!(target_os = "macos") {
    "dylib"
} else {
    "so"
};

pub struct Dist {
    root: PathBuf,
    /// The go plugin's manifest, written into `root` on first use: the probe
    /// behind it spawns `heph`, which every rep need not pay again.
    go_manifest: std::sync::OnceLock<PathBuf>,
}

impl Dist {
    pub fn locate(dir: &Path) -> Result<Self> {
        let heph = dir.join("heph");
        if !heph.is_file() {
            bail!("{} does not contain a `heph` binary", dir.display());
        }
        // Absolute: `build_go_tree` spawns `heph` with `current_dir(corpus)`,
        // so a relative `--dist` path (the common case — CI passes plain
        // `candidate-dist`) would silently resolve against the corpus dir
        // instead of the caller's cwd once that happens.
        let root = dir
            .canonicalize()
            .with_context(|| format!("canonicalize {}", dir.display()))?;
        Ok(Self {
            root,
            go_manifest: std::sync::OnceLock::new(),
        })
    }

    fn heph(&self) -> PathBuf {
        self.root.join("heph")
    }

    fn plugin(&self, name: &str) -> PathBuf {
        self.root.join(format!("heph-{name}-plugin.{DYLIB_EXT}"))
    }
}

fn host_os() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    }
}

fn host_arch() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "amd64"
    }
}

/// What `heph tool probe-native` prints: what the library requires of
/// `core.native`, and the component kinds its `create` returns. Each of the two
/// builds has a heph of its own, so either form comes: a heph from before
/// `requires` prints `abi` for every library.
#[derive(serde::Deserialize)]
struct NativeProbe {
    #[serde(alias = "abi")]
    requires: serde_json::Value,
    kinds: Vec<String>,
}

/// Write the go plugin's `manifest: 1` beside its cdylib in the dist root
/// (a `local` asset must sit beside its manifest) and return its path.
/// `requires` and `entries` come from the dist's own `heph` probing the
/// library, the same answer `tools/pluginmanifest` publishes, so each side
/// of a comparison describes its own library.
fn write_go_manifest(dist: &Dist) -> Result<PathBuf> {
    let file = format!("heph-go-plugin.{DYLIB_EXT}");
    let dylib = dist.plugin("go");
    if !dylib.is_file() {
        bail!(
            "missing {} — the dist dir must contain the go plugin cdylib \
             ({file}), not just the `heph` binary",
            dylib.display()
        );
    }
    // Spawned directly rather than through `run_heph`: only stdout is the
    // probe's answer, and `run_heph` merges stderr into it.
    let out = Command::new(dist.heph())
        .args(["tool", "probe-native", "--options", r#"{"gotool":"host"}"#])
        .arg(&dylib)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .context("spawn heph tool probe-native")?;
    if !out.status.success() {
        bail!(
            "heph tool probe-native {} failed: status {}\n{}",
            dylib.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let probe: NativeProbe = serde_json::from_slice(&out.stdout).with_context(|| {
        format!(
            "reading the probe of {} (got {:?})",
            dylib.display(),
            String::from_utf8_lossy(&out.stdout)
        )
    })?;
    let entries: serde_json::Map<String, serde_json::Value> = probe
        .kinds
        .into_iter()
        .map(|kind| (kind, "lib".into()))
        .collect();
    let doc = serde_json::json!({
        "manifest": 1,
        "name": "go",
        "version": "bench",
        "host": {"name": "core.native", "requires": probe.requires},
        "entries": entries,
        "assets": {"lib": [{"os": host_os(), "arch": host_arch(), "local": file}]},
    });
    let manifest_path = dist.root.join("heph-go-plugin.json");
    std::fs::write(&manifest_path, serde_json::to_vec_pretty(&doc)?)
        .with_context(|| format!("write {}", manifest_path.display()))?;
    Ok(manifest_path)
}

/// Write the go-plugin manifest + a `.hephconfig` pointing at it, into
/// `corpus` — a real config a real `heph` invocation loads, forcing the
/// dlopen + ABI-negotiation + store path. `corpus` must already be
/// absolute (see `Dist::locate`'s comment for why).
fn write_go_config(corpus: &Path, dist: &Dist) -> Result<()> {
    let manifest_path = match dist.go_manifest.get() {
        Some(path) => path.clone(),
        None => {
            let path = write_go_manifest(dist)?;
            dist.go_manifest.get_or_init(|| path).clone()
        }
    };
    std::fs::write(
        corpus.join(".hephconfig"),
        go_config_yaml(&manifest_path, &side_home(&dist.root)),
    )
    .context("write .hephconfig")
}

/// The `.hephconfig` Tier B runs under. Every `builtin:` here must be one the
/// shipped `heph` registers (`bootstrap::register_builtin_factories`) — an
/// unknown one fails `prepare` before a single target runs; the test below
/// holds that.
///
/// `gotool: host` — the go provider requires an explicit choice (host /
/// pinned version / a toolchain-producing target) and has no default.
/// `host` uses the Go `actions/setup-go` already installed for
/// `tools/gorepogen`, so this stays offline and pays no extra hermetic-
/// SDK download — same choice `bin-e2e`'s own go-plugin fixture makes,
/// and for the same reason.
///
/// `bash` is not optional: the go provider's generated targets (stdlib
/// `build_lib` included) are bash-driven.
fn go_config_yaml(manifest_path: &Path, home: &str) -> String {
    format!(
        "homeDir: {home}\nplugins:\n  \
         - builtin: buildfile\n    options:\n      patterns:\n        - BUILD\n  \
         - builtin: exec\n  \
         - builtin: bash\n  \
         - path: {}\n    options:\n      gotool: \"host\"\n",
        manifest_path.display()
    )
}

/// The `.hephconfig` the codegen scenarios run under: the builtins the
/// corpus's bash and `copy` targets need, and no plugin cdylib, so either
/// side runs it whatever plugins its dist ships.
const CODEGEN_CONFIG: &str = "plugins:\n  \
     - builtin: buildfile\n    options:\n      patterns:\n        - BUILD\n  \
     - builtin: exec\n  \
     - builtin: bash\n";

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Scenario {
    Cold,
    FullHit,
    Incremental,
    /// Codegen corpus (`--codegen-files`): the root `glob("**")`
    /// (`//@heph/fs:glob@p=**`) with the walk cache (`fswalk.db`) removed
    /// before each rep. `prepare` has built every `copy` target, so the
    /// generated files are on disk and recorded.
    CodegenGlobCold,
    /// As `codegen-glob-cold`, keeping the walk cache across reps.
    CodegenGlobWarm,
    /// Codegen corpus: rebuild every `copy` target after `prepare`'s full
    /// build (all cache hits; each write-back finds nothing to do). Bar: <=
    /// 1.02 x N-1's warm build plus N-1's own spread. Its exact bars (0
    /// commits, 0 lock files) are `check-codegen`'s, on the candidate alone.
    CodegenWarmBuild,
}

impl Scenario {
    pub fn name(self) -> &'static str {
        match self {
            Scenario::Cold => "cold",
            Scenario::FullHit => "full-hit",
            Scenario::Incremental => "incremental",
            Scenario::CodegenGlobCold => "codegen-glob-cold",
            Scenario::CodegenGlobWarm => "codegen-glob-warm",
            Scenario::CodegenWarmBuild => "codegen-warm-build",
        }
    }

    /// Whether a candidate rep times index lookups, and so must start from a
    /// populated index ([`check_populated_index`]).
    pub fn times_index_lookups(self) -> bool {
        matches!(self, Scenario::CodegenGlobCold | Scenario::CodegenGlobWarm)
    }

    fn is_codegen(self) -> bool {
        match self {
            Scenario::Cold | Scenario::FullHit | Scenario::Incremental => false,
            Scenario::CodegenGlobCold | Scenario::CodegenGlobWarm | Scenario::CodegenWarmBuild => {
                true
            }
        }
    }
}

/// The label carried by the go plugin's compile targets (`build_lib`,
/// `build_test`, `build_xtest`). NOT `build` — that is a *target name* in the go
/// provider, not a label, and the bare `//pkg:build` magic group only resolves
/// for a `package main`, which this corpus has none of.
const GO_BUILD_LABEL: &str = "go-build";

/// Number of targets `heph` reported matching, parsed from its `matched N
/// targets` line. `None` if no such line was emitted.
fn matched_targets(stderr: &str) -> Option<u64> {
    count_after(stderr, "matched ")
}

/// The number right after the last `word` in `output`.
fn count_after(output: &str, word: &str) -> Option<u64> {
    let rest = output.rsplit_once(word)?.1;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Run `heph <args>` in `corpus` with a throwaway `HOME`: the elapsed
/// milliseconds and the combined stdout + stderr. A non-zero exit is an error
/// carrying that output.
fn run_heph(dist: &Dist, corpus: &Path, args: &[&str]) -> Result<(f64, String)> {
    let home = tempfile::tempdir().context("create HOME tempdir")?;
    let what = args.join(" ");
    let start = Instant::now();
    let out = Command::new(dist.heph())
        .args(args)
        .current_dir(corpus)
        .env("HOME", home.path())
        .env("HEPH_CWD", corpus)
        .env("HEPH_NO_SELF_UPDATE", "1")
        .env("HEPH_DISABLE_TELEMETRY", "1")
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("spawn heph {what}"))?;
    let ms = start.elapsed().as_secs_f64() * 1000.0;
    let output =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        bail!(
            "heph {what} failed: status {}\n--- output ---\n{output}",
            out.status,
        );
    }
    Ok((ms, output))
}

fn build_go_tree(dist: &Dist, corpus: &Path) -> Result<f64> {
    let (ms, stderr) = run_heph(dist, corpus, &["r", GO_BUILD_LABEL, "//go/..."])?;
    // A selection that matches nothing still exits 0, so without this a broken
    // corpus or a renamed label reads as a passing — and very fast — benchmark.
    // That is not hypothetical: this scenario spent its whole life matching zero
    // targets and timing only package discovery.
    match matched_targets(&stderr) {
        Some(0) | None => bail!(
            "heph r {GO_BUILD_LABEL} //go/... matched no targets — the corpus built nothing, so \
             this measures package discovery, not a build. Check that the corpus declares a go \
             variant and that `{GO_BUILD_LABEL}` is still the compile targets' label.\n\
             --- output ---\n{stderr}",
        ),
        Some(_) => {}
    }
    Ok(ms)
}

/// The root glob every codegen glob scenario resolves.
const ROOT_GLOB: &str = "//@heph/fs:glob@p=**";

/// Build every `copy` target of the codegen corpus (by its label), checking
/// the selection matched exactly the manifest's count.
fn build_codegen(dist: &Dist, corpus: &Path, expected: usize) -> Result<f64> {
    let (ms, output) = run_heph(dist, corpus, &["r", bench_corpus::CODEGEN_LABEL, "//..."])?;
    let matched = matched_targets(&output);
    if matched != u64::try_from(expected).ok() {
        bail!(
            "heph r {} //... matched {matched:?} targets, the corpus declares {expected} — \
             this would time something other than the copy targets\n--- output ---\n{output}",
            bench_corpus::CODEGEN_LABEL,
        );
    }
    Ok(ms)
}

fn glob_root(dist: &Dist, corpus: &Path) -> Result<f64> {
    let (ms, output) = run_heph(dist, corpus, &["r", ROOT_GLOB])?;
    if matched_targets(&output) != Some(1) {
        bail!("heph r {ROOT_GLOB} did not match the glob target\n--- output ---\n{output}");
    }
    Ok(ms)
}

/// Remove every file `prefix` names in `dir` (`fswalk.db`, its `-wal`,
/// `-shm` and lock siblings). A missing `dir` is nothing to remove.
fn remove_prefixed(dir: &Path, prefix: &str) -> Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("list {}", dir.display()))?;
        if entry.file_name().to_string_lossy().starts_with(prefix) {
            std::fs::remove_file(entry.path())
                .with_context(|| format!("remove {}", entry.path().display()))?;
        }
    }
    Ok(())
}

/// The codegen config with the default home (`.heph`): `check-codegen`'s,
/// which runs one engine and has no second binary to keep apart from.
pub(crate) fn write_codegen_config(corpus: &Path) -> Result<()> {
    std::fs::write(corpus.join(".hephconfig"), CODEGEN_CONFIG).context("write .hephconfig")
}

/// The codegen config for `dist`'s binary, with its own home
/// ([`side_home`]): in a shared one the baseline's prepare also deleted the
/// candidate's `<home>/codegen` db. Written before each of its prepares and reps, so
/// `cache_dir` resolves the home of the binary about to run.
fn write_dist_codegen_config(dist: &Dist, corpus: &Path) -> Result<()> {
    let config = format!("{CODEGEN_CONFIG}homeDir: {}\n", side_home(&dist.root));
    std::fs::write(corpus.join(".hephconfig"), config).context("write .hephconfig")
}

/// Fail unless `dist`'s codegen index db exists and holds a settled row
/// (recorded, not pending) for every corpus output: the state every
/// candidate `codegen-glob-cold`/`-warm` rep must time its lookups against.
/// Run before each such rep, outside the timed region.
pub fn check_populated_index(dist: &Dist, corpus: &Path, manifest: &CorpusManifest) -> Result<()> {
    write_dist_codegen_config(dist, corpus)?;
    let home = cache_dir(corpus)?;
    check_index_rows(corpus, &home, manifest.codegen_outputs.len())
}

fn check_index_rows(corpus: &Path, home: &Path, expected: usize) -> Result<()> {
    use heph::htwalk::codegen_index::{Store, StoreOptions, db_path};
    let db = db_path(corpus, home);
    if !db.is_file() {
        bail!(
            "no codegen index db at {}: the rep would time lookups against an empty index",
            db.display()
        );
    }
    let (_, rows) = Store::open(&db, &StoreOptions::default())
        .and_then(|store| store.load_all())
        .with_context(|| format!("read the codegen index {}", db.display()))?;
    let settled = rows
        .iter()
        .filter(|r| r.record.is_some() && r.pending_hash.is_none())
        .count();
    if rows.len() != expected || settled != expected {
        bail!(
            "codegen index {} has {} rows ({settled} settled), the corpus has {expected} \
             outputs: the rep would not time lookups against a populated index",
            db.display(),
            rows.len(),
        );
    }
    Ok(())
}

/// Codegen scenarios' prepare: a wiped home and one full build of every
/// `copy` target, which writes the files back and records (N-1: stamps) them.
fn prepare_codegen(dist: &Dist, corpus: &Path, manifest: &CorpusManifest) -> Result<()> {
    write_dist_codegen_config(dist, corpus)?;
    if manifest.codegen_addrs.is_empty() {
        bail!("corpus has no copy targets (generate with --codegen-files > 0)");
    }
    wipe_cache(corpus)?;
    build_codegen(dist, corpus, manifest.codegen_addrs.len())?;
    Ok(())
}

fn measure_codegen(
    dist: &Dist,
    corpus: &Path,
    manifest: &CorpusManifest,
    scenario: Scenario,
) -> Result<f64> {
    if manifest.codegen_addrs.is_empty() {
        bail!("corpus has no copy targets (generate with --codegen-files > 0)");
    }
    write_dist_codegen_config(dist, corpus)?;
    match scenario {
        Scenario::CodegenGlobCold => {
            remove_prefixed(&cache_dir(corpus)?.join("cache"), "fswalk.db")?;
            glob_root(dist, corpus)
        }
        Scenario::CodegenGlobWarm => glob_root(dist, corpus),
        Scenario::CodegenWarmBuild => build_codegen(dist, corpus, manifest.codegen_addrs.len()),
        Scenario::Cold | Scenario::FullHit | Scenario::Incremental => {
            bail!("{} is not a codegen scenario", scenario.name())
        }
    }
}

/// `corpus` must already be absolute (canonicalize before calling — see
/// `write_go_config`'s comment on why a relative path breaks once `heph`
/// runs with `current_dir(corpus)`).
pub fn prepare(
    dist: &Dist,
    corpus: &Path,
    manifest: &CorpusManifest,
    scenario: Scenario,
) -> Result<()> {
    if scenario.is_codegen() {
        return prepare_codegen(dist, corpus, manifest);
    }
    write_go_config(corpus, dist)?;
    wipe_cache(corpus)?;
    build_go_tree(dist, corpus)?;
    Ok(())
}

/// The edit an `incremental` round starts with; nothing for the others. Once
/// per round, not per side: each side has its own cache, so an edit made for
/// one is a rebuild for the other too. The caller varies `seed` per round, or
/// every round edits the same files.
pub fn mutate(corpus: &Path, scenario: Scenario, seed: u64) -> Result<()> {
    if let Scenario::Incremental = scenario {
        // Mutates the go/ subtree being built here, not the bash pkgN
        // packages `bench_corpus::incrementalize` touches — Tier B only
        // builds `//go/...`.
        bench_corpus::incrementalize_go(&corpus.join("go"), 0.01, 0xDEC1 ^ seed)
            .context("mutate go corpus for incremental scenario")?;
    }
    Ok(())
}

/// One measured rep over the corpus as it stands: it edits no source.
/// `corpus` must already be absolute, same as `prepare`.
pub fn measure_once(
    dist: &Dist,
    corpus: &Path,
    manifest: &CorpusManifest,
    scenario: Scenario,
) -> Result<f64> {
    if scenario.is_codegen() {
        return measure_codegen(dist, corpus, manifest, scenario);
    }
    if manifest.go_package_count == 0 {
        bail!(
            "corpus has no go/ subtree (generate with --go-packages > 0) — nothing for Tier B to build"
        );
    }
    write_go_config(corpus, dist)?;

    if let Scenario::Cold = scenario {
        wipe_cache(corpus)?;
    }
    build_go_tree(dist, corpus)
}

#[cfg(test)]
mod tests {
    use super::matched_targets;

    /// Of a heph from before `requires`, and of one that has it.
    #[test]
    fn either_probe_is_what_the_manifest_requires() {
        use std::os::unix::fs::PermissionsExt as _;
        for (probe, requires) in [
            (
                r#"{"abi":"0.28.1","kinds":["drivers"]}"#,
                serde_json::json!("0.28.1"),
            ),
            (
                r#"{"requires":{"protocol":[1,1]},"kinds":["drivers"]}"#,
                serde_json::json!({"protocol": [1, 1]}),
            ),
        ] {
            let dir = tempfile::tempdir().expect("tempdir");
            let root = dir.path().to_path_buf();
            let go_manifest = std::sync::OnceLock::new();
            let dist = super::Dist { root, go_manifest };
            std::fs::write(dist.plugin("go"), "").expect("write library");
            std::fs::write(dist.heph(), format!("#!/bin/sh\necho '{probe}'\n"))
                .expect("write heph");
            std::fs::set_permissions(dist.heph(), std::fs::Permissions::from_mode(0o755))
                .expect("chmod");
            let written = super::write_go_manifest(&dist).expect("a manifest");
            let written = std::fs::read(written).expect("read manifest");
            let doc: serde_json::Value = serde_json::from_slice(&written).expect("JSON");
            assert_eq!(doc["host"]["requires"], requires);
            assert_eq!(doc["entries"], serde_json::json!({"drivers": "lib"}));
        }
    }

    /// Two binaries get two homes, each pruned from every walk by its
    /// `.heph` prefix, and the written config resolves `cache_dir` to the
    /// home of the binary it was written for: a baseline prepare's wipe
    /// cannot reach the candidate's db.
    #[test]
    fn each_binary_gets_its_own_home() {
        use super::{Dist, side_home, write_dist_codegen_config, write_go_config};
        let corpus = tempfile::tempdir().expect("tempdir");
        let dists = ["candidate", "baseline"].map(|name| {
            let root = corpus.path().join(name);
            std::fs::create_dir(&root).expect("create dist dir");
            // The manifest is already written, so no heph is spawned to
            // probe a library.
            let go_manifest = std::sync::OnceLock::from(root.join("heph-go-plugin.json"));
            Dist { root, go_manifest }
        });
        let [candidate, baseline] = &dists;
        assert_ne!(side_home(&candidate.root), side_home(&baseline.root));
        for dist in &dists {
            let name = side_home(&dist.root);
            assert!(name.starts_with(".heph"), "{name} is not pruned");
            for write in [
                write_dist_codegen_config as fn(&Dist, &std::path::Path) -> _,
                |dist, corpus| write_go_config(corpus, dist),
            ] {
                std::fs::write(corpus.path().join(".hephconfig"), "").expect("reset config");
                write(dist, corpus.path()).expect("config");
                let home = crate::inprocess::cache_dir(corpus.path()).expect("home");
                assert_eq!(&*home, corpus.path().join(&name));
            }
        }
    }

    /// The check passes only on a db holding a settled row per output: no
    /// db, too few rows, and a row still pending each fail it.
    #[test]
    fn index_check_wants_a_settled_row_per_output() {
        use super::check_index_rows;
        use heph::htwalk::codegen_index::{
            ImportLockGuard, Record, Row, RowKind, db_path, store::create_with_rows,
        };
        let row = |path: &str, settled: bool| {
            let mut row = Row::new(path.as_bytes(), "//p:gen", RowKind::File);
            if settled {
                row.record = Some(Record {
                    hash: "h".into(),
                    size: 1,
                    mtime_ns: 1,
                    ino: 1,
                    dev: 1,
                    mode: 0o100644,
                    written_at_ns: 2,
                });
            } else {
                row.pending_hash = Some("h".into());
            }
            row
        };
        let corpus = tempfile::tempdir().expect("tempdir");
        let home = corpus.path().join(".heph-bench-x");
        let err = check_index_rows(corpus.path(), &home, 2).expect_err("no db");
        assert!(
            format!("{err:#}").contains("no codegen index db"),
            "{err:#}"
        );

        let db = db_path(corpus.path(), &home);
        let rows = [row("p/a.txt", true), row("p/b.txt", false)];
        create_with_rows(&db, &ImportLockGuard::new(Box::new(())), &rows).expect("create");
        let err = check_index_rows(corpus.path(), &home, 2).expect_err("one row pending");
        assert!(format!("{err:#}").contains("2 rows (1 settled)"), "{err:#}");
        let err = check_index_rows(corpus.path(), &home, 3).expect_err("a row short");
        assert!(format!("{err:#}").contains("3 outputs"), "{err:#}");

        let settled = tempfile::tempdir().expect("tempdir");
        let home = settled.path().join(".heph-bench-x");
        let db = db_path(settled.path(), &home);
        let rows = [row("p/a.txt", true), row("p/b.txt", true)];
        create_with_rows(&db, &ImportLockGuard::new(Box::new(())), &rows).expect("create");
        check_index_rows(settled.path(), &home, 2).expect("populated");
    }

    #[test]
    fn reads_the_match_count_heph_reports() {
        assert_eq!(
            matched_targets(" INFO matched 500 targets\n INFO matched 500 / 500, done 11713\n"),
            Some(500)
        );
    }

    #[test]
    fn a_zero_match_is_reported_as_zero_not_as_absent() {
        // The whole point of the guard: this run exits 0 and must still fail.
        assert_eq!(matched_targets(" INFO matched 0 targets\n"), Some(0));
    }

    #[test]
    fn absent_line_is_none() {
        assert_eq!(matched_targets("no such line here\n"), None);
    }

    /// Every `builtin:` in the generated config must be one `heph` registers.
    /// Removing the `sh` driver left `builtin: sh` here, and Tier B failed at
    /// `prepare` on every master push with `unknown builtin plugin 'sh'`.
    #[tokio::test]
    async fn generated_config_names_only_registered_builtins() {
        use heph::engine::config_yaml::{self, PluginIdentifier};
        use heph::engine::{Config, Engine};

        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join(".hephconfig");
        std::fs::write(
            &path,
            super::go_config_yaml(&dir.path().join("heph-go-plugin.json"), ".heph-bench-x"),
        )
        .expect("write config");
        let file = config_yaml::load(&path).expect("parse generated config");

        let mut e = Engine::new(Config::new(
            dir.path().to_path_buf(),
            crate::inprocess::cache_dir(dir.path()).expect("home dir"),
        ))
        .expect("engine");
        heph::commands::bootstrap::register_builtin_factories(&mut e, dir.path())
            .expect("register");

        // Through the path a run takes. The manifest entries point at the
        // prepared dist's plugins, which a unit test has none of: only the
        // builtins are applied.
        let builtins: Vec<_> = file
            .plugins
            .iter()
            .filter(|spec| matches!(spec.identifier, PluginIdentifier::Builtin(_)))
            .cloned()
            .collect();
        assert!(
            !builtins.is_empty(),
            "config lists no builtins: {:?}",
            file.plugins
        );
        let load = heph::engine::PluginLoad::new(
            &dir.path().join("store"),
            heph::engine::plugin_manifest::Platform::host(),
        );
        e.register_plugins_with(&builtins, &load)
            .unwrap_or_else(|err| panic!("builtins: {err:#}"));
    }
}
