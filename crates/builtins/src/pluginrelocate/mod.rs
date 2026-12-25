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
use hcore::hartifactcontent::{Content as _, PathFilter, PathMapping, ViewContent};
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
use mapping::Options;
use rename::Rename;
use std::collections::{BTreeMap, BTreeSet};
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
    /// applied after it. One that matches nothing is fine.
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

#[derive(serde::Serialize)]
struct RelocateDef {
    options: Options,
}

/// The listed files of one of the dep's artifacts.
struct Listed<'a> {
    producer: &'a Addr,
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
    Ok(())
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
        }
        .checked()
        .with_context(|| format!("relocate {addr}"))?;
        let dep = TargetAddr::parse(&spec.dep, &addr.package)
            .with_context(|| format!("relocate {addr}: parsing `dep` {:?}", spec.dep))?;

        let def = RelocateDef { options };
        // Every field by name, so a new one is hashed or says why not.
        let RelocateDef { options } = &def;
        let mut h = Xxh3::new();
        h.update(DEF_FORMAT);
        h.update(addr.format().as_bytes());
        h.update(b"\0");
        // `Xxh3` is a `Hasher` whose `write` is `update`.
        std::hash::Hash::hash(options, &mut h);
        // Not the dep's address: its record in `hashin` binds its content and
        // paths, and a rename of the dep that moves neither moves no key.
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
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
        let options = &req.target.def::<RelocateDef>().options;
        let addr = &req.target.addr;

        let mut listed = Vec::with_capacity(req.inputs.len());
        for input in &req.inputs {
            let producer = &input.source_addr;
            let mut paths = input
                .artifact
                .content
                .entry_paths()
                .with_context(|| format!("relocate {addr}: listing the files of {producer}"))?;
            if matches!(input.artifact.r#type, inputartifact::Type::Dep) {
                let filter = PathFilter::new(&input.filters);
                paths.retain(|path| filter.matches(path));
            }
            listed.push(Listed { producer, paths });
        }

        // Support files keep their paths, so only the outputs are placed.
        let mut outputs = BTreeSet::new();
        for (input, dep) in req.inputs.iter().zip(&listed) {
            if matches!(input.artifact.r#type, inputartifact::Type::Dep) {
                for path in &dep.paths {
                    outputs.insert(path.to_str().with_context(|| {
                        format!("relocate {addr}: {path:?} of {} is not UTF-8", dep.producer)
                    })?);
                }
            }
        }
        let placed = options
            .place(&outputs)
            .with_context(|| format!("relocate {addr}"))?;

        let mappings: Vec<PathMapping> = req
            .inputs
            .iter()
            .zip(&listed)
            .map(|(input, dep)| {
                let paths = dep.paths.iter();
                match input.artifact.r#type {
                    inputartifact::Type::Support => paths.map(|p| (p.clone(), p.clone())).collect(),
                    inputartifact::Type::Dep => paths
                        .filter_map(|p| Some((p.clone(), placed.get(p.to_str()?)?.into())))
                        .collect(),
                }
            })
            .collect();
        refuse_collisions(listed.iter().zip(&mappings).flat_map(|(dep, mapping)| {
            mapping
                .pairs()
                .map(move |(src, dst)| (dep.producer, src, dst))
        }))
        .with_context(|| format!("relocate {addr}"))?;

        let mut artifacts = Vec::with_capacity(req.inputs.len());
        for (i, (input, mapping)) in req.inputs.iter().zip(mappings).enumerate() {
            // An artifact with no file left gives nothing, so what is in it
            // moves no consumer's key.
            if mapping.is_empty() {
                continue;
            }
            let (name, r#type) = match input.artifact.r#type {
                inputartifact::Type::Support => ("support", outputartifact::Type::SupportFile),
                inputartifact::Type::Dep => ("view", outputartifact::Type::Output),
            };
            let view = Arc::new(ViewContent::new(
                Arc::clone(&input.artifact.content),
                mapping,
            ));
            // The view's own hashout, not its source's: the engine hands the
            // view itself to consumers, and their `hashin` is keyed on this.
            let hashout = view.hashout().with_context(|| {
                format!(
                    "relocate {addr}: hashout of a view of {}",
                    input.source_addr
                )
            })?;
            artifacts.push(outputartifact::OutputArtifact {
                group: String::new(),
                name: format!("{name}_{i}"),
                r#type,
                hashout,
                content: outputartifact::Content::View(outputartifact::ContentView { view }),
            });
        }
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
