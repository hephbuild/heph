//! Two paths can differ on Linux and be one file on a Mac
//! ([`hcore::case_clash`]). On a Mac, heph refuses a run that made such a pair.
//! The check covers all output groups and the support files together, because a
//! consumer of the whole target gets them in one directory. It runs once per
//! run, for every driver, before anything reads the artifacts. On Linux the
//! paths are two files, and nothing is checked.
//!
//! So a remote cache can hold an entry with such a pair, made on Linux. A Mac
//! checks each blob once, when it downloads it ([`check_downloaded`]), and does
//! not store a blob that has a pair. So every blob in its local cache is
//! checked. The two paths can still be in two blobs of one entry. Code that
//! writes several blobs into one directory checks for that itself, over the
//! paths that it lists anyway. The write-back of generated files does it with
//! [`check_restored`], and `heph run --copy-out` does it for what it copies.

use crate::engine::cache_codec;
use crate::engine::driver::RunResponse;
use crate::engine::driver::outputartifact::{Content, OutputArtifact, Type};
use crate::engine::local_cache::ManifestArtifactEncoding;
use anyhow::Context as _;
use hcore::hartifactcontent::Content as _;
use hcore::hartifactcontent::tar_index::TarIndex;
use hmodel::htaddr::Addr;
use hplugin::diagnostic::{Boundary, StageContext as _};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

/// On a Mac, fail an `Ok` run that made two paths that are one file there.
pub async fn fail_on_clash(
    addr: &Addr,
    run: anyhow::Result<RunResponse>,
) -> anyhow::Result<RunResponse> {
    if !hcore::case_clash::refused_here() {
        return run;
    }
    fail_on_clash_on_a_mac(addr, run).await
}

const NOT_YOURS: &str = "keep one of them out of the outputs";

/// Fail if `blob`, a downloaded archive of `addr`, holds two paths that are one
/// file on a Mac. `encoding` is how the archive is encoded. Call it on a Mac
/// only: on Linux both files are wanted.
pub(crate) fn check_downloaded(
    addr: &Addr,
    blob: &std::path::Path,
    encoding: &ManifestArtifactEncoding,
) -> anyhow::Result<()> {
    match downloaded_paths(blob, encoding) {
        Ok(paths) => check_restored(addr, paths.iter().map(|p| p.as_os_str().as_bytes())),
        // A blob that cannot be listed cannot be unpacked either, and the code
        // that unpacks it reports why.
        Err(e) => {
            tracing::debug!(%addr, error = ?e, "a downloaded blob cannot be listed");
            Ok(())
        }
    }
}

/// The paths in `blob`, from the headers alone.
fn downloaded_paths(
    blob: &std::path::Path,
    encoding: &ManifestArtifactEncoding,
) -> anyhow::Result<Vec<std::path::PathBuf>> {
    let file = std::fs::File::open(blob).with_context(|| format!("opening {blob:?}"))?;
    let tar = cache_codec::decode_seekable(Box::new(file), encoding)?;
    // `None` is gzip, which heph never reads.
    let tar = tar.context("its encoding is not read")?;
    Ok(TarIndex::build(tar)?.entry_paths())
}

/// Fail if two of `paths`, from `addr`'s cache entry, are one file on a Mac. A
/// Mac refuses a run that makes such a pair, so the entry was made on Linux.
pub(crate) fn check_restored<'a>(
    addr: &Addr,
    paths: impl Iterator<Item = &'a [u8]> + Clone,
) -> anyhow::Result<()> {
    match hcore::case_clash::find(paths) {
        None => Ok(()),
        Some(clash) => Err(anyhow::anyhow!(
            "the cache entry of {addr}, made on Linux, {}",
            clash.held_in(["", ""], NOT_YOURS)
        ))
        .stage(Boundary::Execute, addr),
    }
}

/// The check of [`fail_on_clash`], without the test for a Mac.
///
/// An `fs` glob is not cached, so every build checks it, with one artifact per
/// file. So artifacts that hold one path each are checked on the current
/// thread. The check moves to a blocking thread only if an artifact must be
/// listed first.
async fn fail_on_clash_on_a_mac(
    addr: &Addr,
    run: anyhow::Result<RunResponse>,
) -> anyhow::Result<RunResponse> {
    let mut res = run?;
    let not_yours = hbuiltins::pluginfs::how_to_leave_out(addr);
    let not_yours = not_yours.unwrap_or(NOT_YOURS);
    let checked = if res.artifacts.iter().any(has_a_listing) {
        let artifacts = std::mem::take(&mut res.artifacts);
        let (artifacts, checked) = hcore::blocking::run(move || {
            let listed: anyhow::Result<Vec<_>> = artifacts.iter().map(listed).collect();
            let checked = listed.and_then(|listed| check(&artifacts, &listed, not_yours));
            (artifacts, checked)
        })
        .await;
        res.artifacts = artifacts;
        checked
    } else {
        check(&res.artifacts, &[], not_yours)
    };
    checked
        .with_context(|| format!("checking the outputs of {addr}"))
        .stage(Boundary::Run, addr)?;
    Ok(res)
}

fn has_a_listing(artifact: &OutputArtifact) -> bool {
    artifact.r#type != Type::Log
        && matches!(artifact.content, Content::View(_) | Content::TarPath(_))
}

/// The paths in an artifact that [`has_a_listing`]. Empty for any other.
fn listed(artifact: &OutputArtifact) -> anyhow::Result<Vec<Vec<u8>>> {
    if artifact.r#type == Type::Log {
        return Ok(Vec::new());
    }
    match &artifact.content {
        Content::View(view) => {
            let paths = view.view.entry_paths().context("listing a view")?;
            let paths = paths.into_iter().map(|p| p.into_os_string().into_vec());
            Ok(paths.collect())
        }
        Content::TarPath(tar) => {
            archive_paths(&tar.path).with_context(|| format!("listing the archive {}", tar.path))
        }
        _ => Ok(Vec::new()),
    }
}

/// The path of an artifact that is one file.
fn own_path(artifact: &OutputArtifact) -> Option<&[u8]> {
    match &artifact.content {
        _ if artifact.r#type == Type::Log => None,
        Content::File(file) => Some(file.out_path.as_bytes()),
        Content::Raw(raw) => Some(raw.path.as_bytes()),
        Content::View(_) | Content::TarPath(_) => None,
        // `InProcess` is not from a run's own files, and nothing reads
        // `CpioPath`.
        Content::InProcess(_) | Content::CpioPath(_) => None,
    }
}

/// `listed` holds the listed paths of each of `artifacts`, in the same order. It
/// is empty if no artifact has a listing. For `not_yours` see
/// [`hcore::case_clash::CaseClash::held_in`].
fn check(
    artifacts: &[OutputArtifact],
    listed: &[Vec<Vec<u8>>],
    not_yours: &str,
) -> anyhow::Result<()> {
    let made = artifacts.iter().enumerate().flat_map(|(at, artifact)| {
        let listed = listed.get(at).into_iter().flatten().map(Vec::as_slice);
        let paths = own_path(artifact).into_iter().chain(listed);
        paths.map(move |path| (artifact, path))
    });
    let Some(clash) = hcore::case_clash::find(made.clone().map(|(_, path)| path)) else {
        return Ok(());
    };
    // The group of the first artifact that has `name`, or something below it.
    let group_of = |name: &str| {
        let has = |path: &[u8]| {
            let path = String::from_utf8_lossy(path);
            let below = path.strip_prefix(name);
            below.is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        };
        let (of, _) = made.clone().find(|(_, path)| has(path))?;
        let kind = match of.r#type {
            Type::SupportFile => "support files",
            _ => "output",
        };
        Some(match &*of.group {
            "" => format!("the unnamed {kind} group"),
            group => format!("the {kind} group {group:?}"),
        })
    };
    let first = group_of(&clash.first).context("the first path has no artifact")?;
    let second = group_of(&clash.second).context("the second path has no artifact")?;
    if first == second {
        anyhow::bail!("{first} {}", clash.held_in(["", ""], not_yours));
    }
    let places = [&*format!(" of {first}"), &*format!(" of {second}")];
    anyhow::bail!("the target {}", clash.held_in(places, not_yours))
}

/// The path of every entry of the archive at `path`, from the headers alone.
fn archive_paths(path: &str) -> anyhow::Result<Vec<Vec<u8>>> {
    let mut to = Vec::new();
    let file = std::fs::File::open(path).context("opening it")?;
    let mut archive = tar::Archive::new(file);
    for entry in archive.entries_with_seek().context("reading it")? {
        let mut path = entry.context("reading an entry")?.path_bytes().into_owned();
        // The path of a directory ends in `/`.
        if path.last() == Some(&b'/') {
            path.pop();
        }
        to.push(path);
    }
    Ok(to)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::driver::outputartifact::{
        ContentFile, ContentPath, ContentRaw, ContentView,
    };
    use crate::engine::driver::targetdef::path::{CodegenMode, Content as OutPath, Path as Out};
    use crate::engine::driver::targetdef::{CacheConfig, Output, TargetDef};
    use crate::engine::driver::{
        ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, Driver,
        DriverSchema, ParseRequest, ParseResponse, RunRequest,
    };
    use crate::engine::{Config, EResult, Engine, OutputMatcher, ResultOptions};
    use hbuiltins::pluginstatictarget;
    use hcore::hartifactcontent::ViewContent;
    use hcore::hasync::Cancellable;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A driver whose run returns `artifacts`, and that declares each of their
    /// paths.
    struct HandsOver {
        artifacts: Vec<OutputArtifact>,
        cache: CacheConfig,
        codegen: CodegenMode,
        runs: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Driver for HandsOver {
        fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "hands_over".to_owned(),
            })
        }
        fn schema(&self) -> DriverSchema {
            DriverSchema::default()
        }
        async fn parse(
            &self,
            req: ParseRequest,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<ParseResponse> {
            let mut outputs: BTreeMap<&str, Vec<Out>> = BTreeMap::new();
            for artifact in &self.artifacts {
                let paths = outputs.entry(&artifact.group).or_default();
                if let Content::Raw(raw) = &artifact.content {
                    paths.push(Out {
                        content: OutPath::FilePath(raw.path.clone()),
                        codegen_tree: self.codegen.clone(),
                        collect: false,
                    });
                }
            }
            let output = |(group, paths): (&str, _)| Output {
                group: group.to_owned(),
                paths,
            };
            Ok(ParseResponse {
                target_def: TargetDef {
                    addr: req.target_spec.addr.clone(),
                    outputs: outputs.into_iter().map(output).collect(),
                    cache: self.cache,
                    hash: vec![1],
                    ..Default::default()
                },
            })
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
            _: RunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Ok(RunResponse {
                artifacts: self.artifacts.clone(),
                ..Default::default()
            })
        }
        async fn run_shell<'a, 'io>(
            &self,
            _: RunRequest<'a, 'io>,
            _: &(dyn Cancellable + Send + Sync),
        ) -> anyhow::Result<RunResponse> {
            anyhow::bail!("no shell")
        }
    }

    /// `//pkg:t`, made by [`HandsOver`].
    struct Built {
        engine: Arc<Engine>,
        runs: Arc<AtomicUsize>,
        root: hcore::fsutil::TempDir,
    }

    impl Built {
        fn new(artifacts: &[OutputArtifact], cache: CacheConfig, codegen: CodegenMode) -> Self {
            let root = hcore::fsutil::tempdir().expect("a directory");
            let mut engine = Engine::new(Config::for_tests(root.path())).expect("an engine");
            let runs = Arc::default();
            let driver = HandsOver {
                artifacts: artifacts.to_vec(),
                cache,
                codegen,
                runs: Arc::clone(&runs),
            };
            engine
                .register_driver(move |_| Box::new(driver))
                .expect("the driver");
            let provider = pluginstatictarget::Provider::new(vec![pluginstatictarget::Target {
                addr: "//pkg:t".to_owned(),
                driver: "hands_over".to_owned(),
                ..Default::default()
            }]);
            let provider = provider.expect("a provider");
            engine
                .register_provider(move |_| Box::new(provider))
                .expect("the provider");
            Self {
                engine: Arc::new(engine),
                runs,
                root,
            }
        }

        fn addr() -> Addr {
            hmodel::htaddr::parse_addr("//pkg:t").expect("an address")
        }

        async fn build(&self) -> anyhow::Result<Arc<EResult>> {
            let options = ResultOptions::default();
            Arc::clone(&self.engine)
                .result_addr(
                    self.engine.new_state(),
                    &Self::addr(),
                    OutputMatcher::All,
                    &options,
                )
                .await
        }
    }

    async fn build(artifacts: &[OutputArtifact]) -> anyhow::Result<Arc<EResult>> {
        Built::new(artifacts, CacheConfig::on(false), CodegenMode::None)
            .build()
            .await
    }

    fn made(group: &str, content: Content) -> OutputArtifact {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let name = format!("a{}", NEXT.fetch_add(1, Ordering::SeqCst));
        OutputArtifact {
            group: group.to_owned(),
            hashout: name.clone(),
            name,
            r#type: Type::Output,
            content,
        }
    }

    fn raw(group: &str, path: &str) -> OutputArtifact {
        let raw = ContentRaw {
            data: b"x".to_vec(),
            path: path.to_owned(),
            x: false,
        };
        made(group, Content::Raw(raw))
    }

    fn support(mut artifact: OutputArtifact) -> OutputArtifact {
        artifact.r#type = Type::SupportFile;
        artifact
    }

    /// An archive with these paths. A path that ends in `/` is a directory.
    fn archive(dir: &Path, group: &str, paths: &[&str]) -> OutputArtifact {
        let mut archive = tar::Builder::new(Vec::new());
        for path in paths {
            let mut header = tar::Header::new_gnu();
            header.set_mode(0o755);
            let data: &[u8] = if path.ends_with('/') {
                header.set_entry_type(tar::EntryType::Directory);
                b""
            } else {
                b"some data"
            };
            header.set_size(data.len() as u64);
            archive
                .append_data(&mut header, path, data)
                .expect("an entry");
        }
        let mut artifact = made(group, Content::TarPath(ContentPath::borrowed("")));
        let at = dir.join(&artifact.name);
        std::fs::write(&at, archive.into_inner().expect("an archive")).expect("the archive");
        let at = at.to_str().expect("a path").to_owned();
        artifact.content = Content::TarPath(ContentPath::borrowed(at));
        artifact
    }

    fn file(dir: &Path, path: &str) -> OutputArtifact {
        let source = dir.join("source");
        std::fs::write(&source, "x").expect("the source");
        made(
            "",
            Content::File(ContentFile {
                source_path: source.to_str().expect("a path").to_owned(),
                out_path: path.to_owned(),
                x: false,
                passthrough: false,
            }),
        )
    }

    fn view(of: OutputArtifact, places: &[(&str, &str)]) -> OutputArtifact {
        let places = places.iter().map(|(from, to)| (from.into(), to.into()));
        let view = Arc::new(ViewContent::new(Arc::new(of), places.collect()));
        made("", Content::View(ContentView { view }))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_clash_fails_the_run_whatever_holds_it() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let dir = dir.path();
        let two = archive(dir, "", &["p/x", "p/y"]);
        for (artifacts, output, both) in [
            (
                vec![archive(dir, "", &["p/A.h", "p/b", "p/a.h"])],
                "unnamed output group",
                "p/A.h and p/a.h",
            ),
            (
                vec![archive(dir, "hdrs", &["p/A/", "p/a/y"])],
                "output group \"hdrs\"",
                "p/A and p/a",
            ),
            (
                vec![raw("", "p/A.h"), raw("", "p/a.h")],
                "unnamed output group",
                "p/A.h and p/a.h",
            ),
            (
                vec![file(dir, "p/A/x"), file(dir, "p/a/y")],
                "unnamed output group",
                "p/A and p/a",
            ),
            (
                vec![view(two, &[("p/x", "q/X"), ("p/y", "q/x")])],
                "unnamed output group",
                "q/X and q/x",
            ),
            // A pair in two artifacts of one group, with an artifact of another
            // group between them.
            (
                vec![
                    archive(dir, "g", &["p/A.h"]),
                    raw("other", "p/b"),
                    raw("g", "p/a.h"),
                ],
                "output group \"g\"",
                "p/A.h and p/a.h",
            ),
            (
                vec![
                    raw("", "p/a.h"),
                    support(raw("", "p/B.so")),
                    support(raw("", "p/b.so")),
                ],
                "unnamed support files group",
                "p/B.so and p/b.so",
            ),
            // A consumer of the whole target gets both in one directory.
            (
                vec![raw("a", "p/A.h"), raw("b", "p/a.h")],
                "target",
                "p/A.h of the output group \"a\" and p/a.h of the output group \"b\"",
            ),
            (
                vec![
                    raw("b", "p/other"),
                    archive(dir, "b", &["p/lib/x"]),
                    file(dir, "p/Lib"),
                ],
                "target",
                "p/lib of the output group \"b\" and p/Lib of the unnamed output group",
            ),
            (
                vec![raw("", "p/A.h"), support(raw("", "p/a.h"))],
                "target",
                "p/A.h of the unnamed output group and p/a.h of the unnamed support files group",
            ),
        ] {
            let why = format!(
                "the {output} holds {both}, which are one name after Unicode normalization and \
                 case folding: on a Mac they are one file, so heph refuses them there. On Linux \
                 they are two files, and this works. To build it on a Mac too, rename one, or, if \
                 they are not yours to rename, keep one of them out of the outputs"
            );
            // What a Mac answers. This runs on Linux too.
            let run = RunResponse {
                artifacts: artifacts.clone(),
                ..Default::default()
            };
            let failed = fail_on_clash_on_a_mac(&Built::addr(), Ok(run)).await;
            let mut refusals = vec![failed.err().expect("a refusal")];
            // What the current system answers, for a whole build.
            match build(&artifacts).await {
                Err(failed) if hcore::case_clash::refused_here() => refusals.push(failed),
                Err(failed) => panic!("Linux takes both: {failed:#}"),
                Ok(_) => assert!(!hcore::case_clash::refused_here(), "{why}"),
            }
            for failed in refusals {
                let says = format!("{failed:#}");
                assert!(says.contains("//pkg:t"), "{says}");
                assert!(says.ends_with(&why), "no {why:?} in {says}");
            }
        }
    }

    /// Two groups of an entry made on Linux. Each group alone has no clash.
    #[test]
    fn a_name_in_two_restored_artifacts_is_refused_on_a_mac() {
        let check = |paths: &[&str]| {
            let paths = paths.iter().map(|path| path.as_bytes());
            check_restored(&Built::addr(), paths).map_err(|e| format!("{e:#}"))
        };
        let why = check(&["p/A.h", "p/b.h", "p/a.h"]).expect_err("a refusal");
        assert!(why.contains("the cache entry of //pkg:t"), "{why}");
        assert!(why.contains("holds p/A.h and p/a.h,"), "{why}");
        assert_eq!(check(&["p/A.h", "p/b.h"]), Ok(()));
    }

    /// A glob does not choose the names of its files, so the message says how to
    /// exclude one.
    #[tokio::test]
    async fn a_glob_says_how_to_leave_one_out() {
        let addr = hbuiltins::pluginfs::glob_addr("p/*.h", &[]);
        let made = RunResponse {
            artifacts: vec![raw("", "p/A.h"), raw("", "p/a.h")],
            ..Default::default()
        };
        let failed = fail_on_clash_on_a_mac(&addr, Ok(made)).await;
        let says = format!("{:#}", failed.err().expect("a refusal"));
        assert!(
            says.ends_with(
                "the unnamed output group holds p/A.h and p/a.h, which are one name after Unicode \
                 normalization and case folding: on a Mac they are one file, so heph refuses them \
                 there. On Linux they are two files, and this works. To build it on a Mac too, \
                 rename one, or, if they are not yours to rename, leave one out: \
                 `glob(…, exclude = […])`"
            ),
            "{says}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn what_is_two_files_on_a_mac_passes() {
        let dir = hcore::fsutil::tempdir().expect("a directory");
        let dir = dir.path();
        for artifacts in [
            vec![raw("", "p/README")],
            vec![archive(dir, "", &["A/", "A/x", "A/y"])],
            vec![archive(dir, "", &["A/x"]), archive(dir, "", &["A/y"])],
            // One path in two groups is one file everywhere.
            vec![raw("a", "p/A.h"), raw("b", "p/A.h")],
            vec![raw("a", "p/A/x"), support(raw("", "p/A/y"))],
        ] {
            build(&artifacts).await.expect("no clash");
        }
    }

    /// The clash is a failure of the target: its log is kept, and nothing is
    /// cached.
    #[tokio::test(flavor = "multi_thread")]
    #[cfg_attr(target_os = "linux", ignore = "Linux takes such names")]
    async fn it_is_a_failure_of_the_target() {
        let log = OutputArtifact {
            r#type: Type::Log,
            ..raw("", "log")
        };
        let artifacts = [raw("", "p/A.h"), raw("", "p/a.h"), log];
        for cache in [CacheConfig::on(false), CacheConfig::off()] {
            let built = Built::new(&artifacts, cache, CodegenMode::None);
            for runs in 1..3 {
                assert!(built.build().await.is_err());
                assert_eq!(built.runs.load(Ordering::SeqCst), runs);
            }
            let slot = built.engine.failure_slots().slot_dir(&Built::addr());
            let log = std::fs::read_to_string(slot.join("log.txt"));
            assert_eq!(log.expect("the log"), "x");
        }
    }

    /// A Mac refuses the target, so it writes neither file. Linux writes both.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_generated_file_is_written_back() {
        let written = async |paths: [&str; 2]| {
            let artifacts = paths.map(|path| raw("", path));
            let built = Built::new(&artifacts, CacheConfig::on(false), CodegenMode::Copy);
            let done = built.build().await.is_ok();
            (done, built.root.path().join(paths[0]).exists())
        };
        let taken = !hcore::case_clash::refused_here();
        assert_eq!(written(["pkg/A.h", "pkg/a.h"]).await, (taken, taken));
        assert_eq!(written(["pkg/A.h", "pkg/ab.h"]).await, (true, true));
    }
}
