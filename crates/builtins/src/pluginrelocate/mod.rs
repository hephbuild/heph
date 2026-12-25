//! The `relocate` driver: re-export the files of one dep at other paths.
//!
//! Its artifacts are [`ContentView`](outputartifact::ContentView)s: zero-copy
//! windows onto the dep's artifacts with rewritten paths. The target is not
//! cacheable, so no revision, blob or remote push is ever made for it; the dep
//! stays cached as it was, and the paths are worked out again on each build.
//!
//! It is a real target, never `transparent`: a transparent one is expanded away
//! before its consumers' `hashin` is computed, and a path option moves no
//! dep's hashout, so a consumer would reuse what it built with the old paths.
//! As a real target, its views' hashouts carry the paths into the key.
//!
//! Each run lists every artifact of the dep once, support files included even
//! when no path moves (`include` alone): a view is built from its files' paths,
//! and so is its hashout.
//!
//! [`functions()`] is `heph.relocate.files(...)`, which declares one of these per
//! dep and a `group` of them.

mod functions;
mod mapping;
mod rename;

pub use functions::functions;

#[cfg(test)]
mod tests;

use crate::pluginfs::is_fs_addr;
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hartifactcontent::{Content, PathFilter, PathMapping, ViewContent};
use hcore::hasync::Cancellable;
use hcore::htvalue::signature::ParamType;
use hmodel::htaddr::Addr;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse, TargetAddr, inputartifact, outputartifact,
    targetdef::{
        Input, InputMode, InputOrigin, InputSlot, Output, TargetDef,
        path::{CodegenMode, Content as PathContent, Path as OutputPath},
    },
};
use hplugin::htspec::Spec;
use hwalk::codegen_index::fold;
use mapping::Options;
use rename::Rename;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "relocate";

/// What the def hash holds, bumped when that changes.
const DEF_FORMAT: &[u8] = b"relocate-def-v1\0";

/// Config for a `relocate` target. `#[derive(Spec)]` provides the parser and
/// the LSP schema.
#[derive(Spec)]
struct RelocateSpec {
    /// Address of the one target whose files get new paths (required). `|group`
    /// and `[filter]` work. A `group` counts as one set of files.
    #[spec(required)]
    dep: String,
    /// Glob patterns of the files to keep, matched against each path as the dep
    /// emits it, from the workspace root (`**/*.so`). Empty keeps every file; a
    /// pattern that matches none is an error.
    include: Vec<String>,
    /// Glob patterns of the files to leave out, matched like `include` and
    /// applied after it. One that matches no path the dep emits is an error,
    /// unless it starts with `**` (`**/*.md`).
    exclude: Vec<String>,
    /// Leading directory removed from each path, from the workspace root
    /// (`tools/out`). Every file that is left and that `rename` does not place
    /// must be under it.
    #[spec(ty = ParamType::String)]
    strip_prefix: Option<String>,
    /// Directory the files are put under, from the workspace root (`lib`).
    /// Applied after `strip_prefix`.
    #[spec(ty = ParamType::String)]
    prefix: Option<String>,
    /// New paths, from the workspace root. A string (`"bin/yq"`) places the one
    /// file that is left, and is not combinable with `strip_prefix`/`prefix`. A
    /// dict maps exact emitted paths to destinations; the other files follow
    /// `strip_prefix`/`prefix`.
    rename: Rename,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 0 cpu: it reserves nothing. Never hashed.
    resources: hplugin::driver::Resources,
}

/// One of the dep's artifacts, owned so that a blocking job can hold it.
struct Source {
    producer: Addr,
    /// Support files, which no option applies to.
    support: bool,
    content: Arc<dyn Content>,
    /// The dep reference's `[filter]`.
    filters: Vec<String>,
    /// Its files, once listed.
    paths: Vec<PathBuf>,
}

/// Refuse two different files on one path, or one under the path of another.
///
/// `files` holds the producer, source path and destination of every file, the
/// support files included. One source path of one producer is one file, however
/// often it is reached, and so is one of two fs targets, which only expose the
/// workspace: the rule a sandbox has for its inputs. A consumer's own check
/// cannot stand in for this one, since it sees every file here as this
/// target's.
fn refuse_collisions<'a>(
    files: impl Iterator<Item = (&'a Addr, &'a Path, &'a Path)>,
) -> anyhow::Result<()> {
    let advice = "place one elsewhere with `rename`, leave one out, or relocate the two in \
                  targets of their own";
    let mut placed: BTreeMap<&Path, (&Addr, &Path)> = BTreeMap::new();
    for (producer, src, dst) in files {
        let Some((other, other_src)) = placed.insert(dst, (producer, src)) else {
            continue;
        };
        let same_producer = other == producer || (is_fs_addr(other) && is_fs_addr(producer));
        if other_src != src || !same_producer {
            anyhow::bail!(
                "path collision: '{}' of {other} and '{}' of {producer} both land on '{}': \
                 {advice}",
                other_src.display(),
                src.display(),
                dst.display(),
            );
        }
    }
    // Paths sort by component, so what is under a path comes right after it.
    let mut above: Option<(&Path, &(&Addr, &Path))> = None;
    for (dst, file) in &placed {
        if let Some((dir, (dir_producer, dir_src))) = above
            && dst.starts_with(dir)
        {
            anyhow::bail!(
                "path collision: '{}' of {} lands on '{}', under the file '{}' that '{}' of \
                 {dir_producer} lands on: {advice}",
                file.1.display(),
                file.0,
                dst.display(),
                dir.display(),
                dir_src.display(),
            );
        }
        above = Some((*dst, file));
    }
    refuse_case_clashes(&placed)
}

/// Whether `a` and `b` part at two names that differ only by case or Unicode
/// normalization: one path on macOS, two on Linux.
fn case_clash(a: &Path, b: &Path) -> bool {
    a.iter().zip(b).find(|(a, b)| a != b).is_some_and(|(a, b)| {
        fold::fold_bytes(a.as_encoded_bytes()) == fold::fold_bytes(b.as_encoded_bytes())
    })
}

/// Refuse a [`case_clash`] of two new paths, files or directories, whose
/// sources do not clash that way: the same tree everywhere or an error
/// everywhere. One hash per path; paths are folded only when two hashes meet.
fn refuse_case_clashes(placed: &BTreeMap<&Path, (&Addr, &Path)>) -> anyhow::Result<()> {
    if placed.iter().all(|(dst, (_, src))| dst == src) {
        return Ok(());
    }
    // Fold key of a file or directory → its spelling, and the file it is of.
    let mut seen = HashMap::new();
    for (dst, (producer, src)) in placed {
        for path in dst.ancestors().filter(|p| !p.as_os_str().is_empty()) {
            let key = fold::fold_hash(path.as_os_str().as_encoded_bytes());
            let (spelled, other, other_producer, other_src) =
                *seen.entry(key).or_insert((path, *dst, *producer, *src));
            if spelled == path && other != *dst {
                // What is above it has been seen with it.
                break;
            }
            if case_clash(dst, other) && !case_clash(src, other_src) {
                anyhow::bail!(
                    "'{}' of {other_producer} lands on '{}' and '{}' of {producer} on '{}': two \
                     paths that differ only by case or Unicode normalization are one path on \
                     macOS and two on Linux. Place one elsewhere with `rename`, or leave one out",
                    other_src.display(),
                    other.display(),
                    src.display(),
                    dst.display(),
                );
            }
        }
    }
    Ok(())
}

/// The views of `sources`, one per artifact with a file left, at the paths
/// `options` gives. Blocking: it lists each artifact, once.
fn views(
    options: &Options,
    mut sources: Vec<Source>,
) -> anyhow::Result<Vec<outputartifact::OutputArtifact>> {
    for source in &mut sources {
        source.paths = source
            .content
            .entry_paths()
            .with_context(|| format!("listing the files of {}", source.producer))?;
        if !source.support {
            let filter = PathFilter::new(&source.filters);
            source.paths.retain(|path| filter.matches(path));
        }
    }

    // Support files keep their paths, so only the outputs are placed.
    let mut outputs = BTreeSet::new();
    for source in sources.iter().filter(|s| !s.support) {
        for path in &source.paths {
            outputs.insert(
                path.to_str()
                    .with_context(|| format!("{path:?} of {} is not UTF-8", source.producer))?,
            );
        }
    }
    let placed = options.place(&outputs)?;

    let mapped: Vec<(&Source, PathMapping)> = sources
        .iter()
        .map(|source| {
            let new_path = |path: &PathBuf| match source.support {
                true => Some(path.clone()),
                false => Some(PathBuf::from(placed.get(path.to_str()?)?.as_ref())),
            };
            let pairs = source.paths.iter();
            let mapping = pairs.filter_map(|p| Some((p.clone(), new_path(p)?)));
            (source, mapping.collect())
        })
        .collect();
    refuse_collisions(mapped.iter().flat_map(|(source, mapping)| {
        mapping
            .pairs()
            .map(move |(src, dst)| (&source.producer, src, dst))
    }))?;

    let mut artifacts = Vec::with_capacity(mapped.len());
    for (i, (source, mapping)) in mapped.into_iter().enumerate() {
        // An artifact with no file left gives nothing, so what is in it
        // moves no consumer's key.
        if mapping.is_empty() {
            continue;
        }
        let (name, r#type) = match source.support {
            true => ("support", outputartifact::Type::SupportFile),
            false => ("view", outputartifact::Type::Output),
        };
        let view = Arc::new(ViewContent::new(Arc::clone(&source.content), mapping));
        // The view's own hashout, not its source's: the engine hands the
        // view itself to consumers, and their `hashin` is keyed on this.
        let hashout = view
            .hashout()
            .with_context(|| format!("hashout of a view of {}", source.producer))?;
        if hashout.is_empty() {
            anyhow::bail!(
                "{} gives its files no content hash, so their new paths would be in no \
                 consumer's cache key",
                source.producer
            );
        }
        artifacts.push(outputartifact::OutputArtifact {
            group: String::new(),
            name: format!("{name}_{i}"),
            r#type,
            hashout,
            content: outputartifact::Content::View(outputartifact::ContentView { view }),
        });
    }
    Ok(artifacts)
}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        RelocateSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let spec = RelocateSpec::from(&req.target_spec.config).context("parse relocate config")?;
        let options = Options {
            include: spec.include,
            exclude: spec.exclude,
            strip_prefix: spec.strip_prefix,
            prefix: spec.prefix,
            rename: spec.rename,
        };
        let options = options
            .refuse_placeholder()
            .and_then(|()| options.checked())
            .with_context(|| format!("relocate {addr}"))?;
        let dep = TargetAddr::parse(&spec.dep, &addr.package)
            .with_context(|| format!("relocate {addr}: parsing `dep` {:?}", spec.dep))?;

        let mut h = Xxh3::new();
        h.update(DEF_FORMAT);
        h.update(addr.format().as_bytes());
        h.update(b"\0");
        // `Xxh3` is a `Hasher` whose `write` is `update`. `Options` derives
        // `Hash`, so a new option is hashed.
        std::hash::Hash::hash(&options, &mut h);
        // Not the dep's address: its record in `hashin` binds its content and
        // paths, and a rename of the dep that moves neither moves no key.
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(options),
                inputs: vec![Input {
                    r#ref: dep,
                    mode: InputMode::Standard,
                    origin_id: "relocate:dep".to_string(),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                    origin: InputOrigin::Unspecified,
                    dep_name: String::new(),
                    slot: Some(InputSlot::new("dep", "")),
                }],
                // Descriptive only: the dep's files decide what is emitted.
                outputs: vec![Output {
                    group: String::new(),
                    paths: vec![OutputPath {
                        content: PathContent::Glob("**".to_string()),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                }],
                hash,
                // Not in `hash` above: a declaration moves no key.
                resources: spec
                    .resources
                    .advertise(
                        hplugin::provider::PoolName::cpu(),
                        hplugin::driver::Resources::VIEW_CPU,
                    )
                    .context("relocate resources")?,
                // `cache` stays at the default, off: the target owns no bytes,
                // its artifacts borrow its dep's.
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }

    /// A relocated tool still needs what the tool hands down.
    fn forwards_transitive(&self) -> bool {
        true
    }

    /// Lists the dep's artifacts, each once, places all their files at once,
    /// and gives one view per artifact. No sandbox is made and no file is read.
    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        // `def` (in-process downcast), not `def_de`: a view could not cross the
        // plugin ABI anyway.
        let options = req.target.def::<Options>().clone();
        let addr = req.target.addr.clone();
        let sources = req
            .inputs
            .iter()
            .map(|input| Source {
                producer: input.source_addr.clone(),
                support: matches!(input.artifact.r#type, inputartifact::Type::Support),
                content: Arc::clone(&input.artifact.content),
                filters: input.filters.clone(),
                paths: Vec::new(),
            })
            .collect();
        // Listing an artifact scans it in the cache and can wait for a write
        // to it, which must park no runtime worker.
        let artifacts = hcore::blocking::run(move || {
            views(&options, sources).with_context(|| format!("relocate {addr}"))
        })
        .await?;
        Ok(RunResponse {
            artifacts,
            ..Default::default()
        })
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("a relocate target runs no command, so it has no shell")
    }
}
