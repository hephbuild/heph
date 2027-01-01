//! A file that another target built is never written into the tree as a source.
//!
//! An `in_place` target updates files it reads from the tree. Its outputs are
//! often globs, so a built file that one of its deps brings under the same glob
//! is collected with them. Written back, that file would be a source from then
//! on, and the next run would get it twice: from the tree, and from the target
//! that builds it. So the run is refused instead ([`BuiltInputs::refuse`]).
//!
//! Only for an output the target also reads from the tree
//! ([`BuiltInputs::is_read`]), judged for each declared output path. Another
//! `in_place` output may bring a built file into the tree: some targets exist
//! to do that.
//!
//! A source file that a target hands on at its own path, as a `relocate` that
//! only leaves other files out, is no built file: it is the tree's
//! ([`StagedInput::tree_files`]). One that it moved is a built file.
//!
//! A path that its builder declares as a `copy` output is not refused: it is
//! left to its owner. The builder's def says so, never the codegen index: that
//! is local to a checkout while the result is not, so one run would pass on one
//! machine and fail on another.
//!
//! Checked when a target runs. No cached result is checked when it is written
//! back, whoever cached it: an older heph, or a run from before the target's
//! outputs became `in_place`, which is not in its key.

use crate::engine::Engine;
use crate::engine::driver::RunInput;
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::driver::targetdef::path;
use crate::engine::expand::ExpandedInputs;
use crate::engine::link::LinkedTargetDef;
use crate::engine::local_cache::ManifestArtifactType;
use crate::engine::request_state::RequestState;
use crate::engine::result::{OutputPaths, ResultArtifact, codegen_rel, has_in_place_output};
use anyhow::Context as _;
use hcore::hartifactcontent::{Content, Origin, PathFilter};
use hmodel::htaddr::Addr;
use hplugin::driver::input_facts::UNPACK_ROOT_ANNOTATION;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// How many other builders a refusal names.
const OTHER_BUILDERS_CAP: usize = 3;

/// The refusal itself. Typed, so a failed run's write-back can tell it from a
/// check that could not run.
#[derive(Debug)]
pub(crate) struct BuiltFileError(String);

impl std::fmt::Display for BuiltFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for BuiltFileError {}

/// The inputs of a run with an `in_place` output, some built by other targets.
pub(crate) struct BuiltInputs {
    target: Arc<TargetDef>,
    root: PathBuf,
    /// The target's inputs, groups expanded.
    declared: Arc<ExpandedInputs>,
    /// What is staged at the paths where the outputs are collected.
    from_tree: Vec<StagedInput>,
    built: Vec<StagedInput>,
    /// What builds them.
    producers: Vec<Arc<TargetDef>>,
}

struct StagedInput {
    source: Addr,
    filters: Vec<String>,
    content: Arc<dyn Content>,
}

impl StagedInput {
    /// The root-relative path of each file it stages.
    fn files(&self, root: &Path) -> anyhow::Result<Vec<Vec<u8>>> {
        let filter = PathFilter::new(&self.filters);
        self.content
            .entry_paths()
            .with_context(|| format!("listing the files of {}", self.source))?
            .iter()
            .filter(|path| filter.matches(path))
            .map(|path| codegen_rel(root, path))
            .collect()
    }

    /// Those of [`files`](Self::files) that are read from the tree, at the very
    /// path where they are staged.
    fn tree_files(&self, root: &Path) -> anyhow::Result<FxHashSet<Vec<u8>>> {
        let Some(origin) = self.content.origin() else {
            return Ok(FxHashSet::default());
        };
        let in_tree = files_read(&origin)
            .into_iter()
            .filter(|(at, file)| root.join(at) == *file)
            .map(|(at, _)| codegen_rel(root, at))
            .collect::<anyhow::Result<FxHashSet<_>>>()?;
        let mut files = self.files(root)?;
        files.retain(|rel| in_tree.contains(rel));
        Ok(files.into_iter().collect())
    }
}

/// Each file that a content reads in place, never from a cache: the path it
/// presents the file at, then the file.
fn files_read(origin: &Origin) -> Vec<(&Path, &Path)> {
    match origin {
        Origin::Cache { .. } => Vec::new(),
        Origin::File { path, out_path, .. } => vec![(Path::new(out_path), path)],
        Origin::View { source, paths } => {
            let source: FxHashMap<&Path, &Path> = files_read(source).into_iter().collect();
            paths
                .iter()
                .filter_map(|(from, at)| Some((at.as_path(), *source.get(from.as_path())?)))
                .collect()
        }
    }
}

impl Engine {
    /// What [`BuiltInputs::refuse`] needs to know of `def`'s run, which stages
    /// `staged`. `None` for a run that has nothing to refuse, as any without an
    /// `in_place` output.
    pub(crate) async fn built_inputs(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &LinkedTargetDef,
        staged: &[RunInput],
    ) -> anyhow::Result<Option<Arc<BuiltInputs>>> {
        if !has_in_place_output(&def.target.outputs) {
            return Ok(None);
        }
        let (from_tree, built): (Vec<_>, Vec<_>) = staged
            .iter()
            // A tool is staged in a directory of its own, where no output is.
            .filter(|input| !input.annotations.contains_key(UNPACK_ROOT_ANNOTATION))
            .map(|input| StagedInput {
                source: input.source_addr.clone(),
                filters: input.filters.clone(),
                content: Arc::clone(&input.artifact.content),
            })
            .partition(|input| hbuiltins::pluginfs::is_fs_addr(&input.source));
        if built.is_empty() {
            return Ok(None);
        }
        // Memoized on this request: the run already expanded these.
        let declared = Arc::clone(self)
            .expanded_inputs_for(Arc::clone(rs), &def.target.addr)
            .await?;
        Ok(Some(Arc::new(BuiltInputs {
            target: Arc::clone(&def.target),
            root: self.root().to_path_buf(),
            declared,
            from_tree,
            built,
            producers: def.inputs.iter().map(|i| Arc::clone(&i.target)).collect(),
        })))
    }
}

impl BuiltInputs {
    /// Fail with a [`BuiltFileError`] if `outputs`, all that the run collected,
    /// has a file that another target built, at the path where the input brought
    /// it, and an `in_place` output the target reads from the tree matches it.
    pub(crate) async fn refuse(
        self: &Arc<Self>,
        outputs: impl Iterator<Item = ResultArtifact>,
    ) -> anyhow::Result<()> {
        let outputs: Vec<_> = outputs
            .filter(|o| o.r#type == ManifestArtifactType::Output)
            .collect();
        let this = Arc::clone(self);
        hcore::blocking::run(move || this.refuse_blocking(&outputs)).await
    }

    fn refuse_blocking(&self, outputs: &[ResultArtifact]) -> anyhow::Result<()> {
        let mut refused = self.collected_built_files(outputs)?;
        // Most runs end here, so what the target reads is worked out only now.
        if refused.is_empty() {
            return Ok(());
        }
        let read = self.read_outputs()?;
        refused.retain(|(rel, _)| read.contains(rel));
        // Two artifacts can hold one path, always of one producer: staging
        // refuses a path of two.
        refused.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        refused.dedup_by(|a, b| a.0 == b.0);
        match refused.split_first() {
            None => Ok(()),
            Some((first, more)) => Err(self.refusal(first, more).into()),
        }
    }

    /// The files that an `in_place` output collected and an input brought at the
    /// same path from the target that built them, each with that target. Without
    /// those it writes to the tree itself, as a `copy` output.
    fn collected_built_files(
        &self,
        outputs: &[ResultArtifact],
    ) -> anyhow::Result<Vec<(Vec<u8>, &Addr)>> {
        let mut in_place = OutputPaths::default();
        for (group, path) in self.in_place_paths() {
            in_place.add(group, &path.content)?;
        }
        let mut collected = FxHashSet::default();
        for output in outputs {
            let paths = output.content.entry_paths();
            for path in
                paths.with_context(|| format!("listing the outputs of {}", self.target.addr))?
            {
                let rel = codegen_rel(&self.root, &path)?;
                if in_place.contains(&rel) {
                    collected.insert(rel);
                }
            }
        }
        let mut found = Vec::new();
        if collected.is_empty() {
            return Ok(found);
        }
        for input in &self.built {
            let mut files = input.files(&self.root)?;
            files.retain(|rel| collected.contains(rel));
            if files.is_empty() {
                continue;
            }
            let own = input.tree_files(&self.root)?;
            files.retain(|rel| !own.contains(rel));
            found.extend(files.into_iter().map(|rel| (rel, &input.source)));
        }
        if found.is_empty() {
            return Ok(found);
        }
        let defs: FxHashMap<&Addr, &TargetDef> = self
            .producers
            .iter()
            .map(|def| (&def.addr, def.as_ref()))
            .collect();
        let mut copied: FxHashMap<&Addr, OutputPaths> = FxHashMap::default();
        for (_, producer) in &found {
            if !copied.contains_key(producer)
                && let Some(def) = defs.get(producer)
            {
                copied.insert(producer, OutputPaths::copy_of(def)?);
            }
        }
        found.retain(|(rel, producer)| !copied.get(producer).is_some_and(|c| c.contains(rel)));
        Ok(found)
    }

    /// The `in_place` output paths that the target also reads from the tree.
    fn read_outputs(&self) -> anyhow::Result<OutputPaths> {
        let declared: FxHashSet<&Addr> = self.declared.iter().map(|i| &i.r#ref.r#ref).collect();
        let mut files = FxHashSet::default();
        for input in &self.from_tree {
            files.extend(input.files(&self.root)?);
        }
        for input in &self.built {
            files.extend(input.tree_files(&self.root)?);
        }
        let mut read = OutputPaths::default();
        for (group, path) in self.in_place_paths() {
            if Self::is_read(&path.content, &declared, &files)? {
                read.add(group, &path.content)?;
            }
        }
        Ok(read)
    }

    /// Whether the target reads the output path `content` from the tree: one of
    /// its inputs, `declared`, is that very path, even if no file is there yet,
    /// or one of the source `files` it is given matches it, whichever input
    /// brought that.
    fn is_read(
        content: &path::Content,
        declared: &FxHashSet<&Addr>,
        files: &FxHashSet<Vec<u8>>,
    ) -> anyhow::Result<bool> {
        // An output glob with no fs spelling is no input's address.
        if hbuiltins::pluginfs::output_fs_addr(content).is_ok_and(|a| declared.contains(&a)) {
            return Ok(true);
        }
        if let path::Content::FilePath(p) = content {
            return Ok(files.contains(p.as_bytes()));
        }
        let mut one = OutputPaths::default();
        one.add("", content)?;
        Ok(files.iter().any(|rel| one.contains(rel)))
    }

    /// Each `in_place` output path, with its output's group.
    fn in_place_paths(&self) -> impl Iterator<Item = (&str, &path::Path)> {
        self.target.outputs.iter().flat_map(|output| {
            output
                .paths
                .iter()
                .filter(|p| matches!(p.codegen_tree, path::CodegenMode::InPlace { .. }))
                .map(|p| (output.group.as_str(), p))
        })
    }

    fn refusal(
        &self,
        (rel, producer): &(Vec<u8>, &Addr),
        more: &[(Vec<u8>, &Addr)],
    ) -> BuiltFileError {
        let path = String::from_utf8_lossy(rel);
        let addr = &self.target.addr;
        BuiltFileError(format!(
            "{path} is built by {producer}, and {addr} would write it into the tree, where it \
             becomes a source file that clashes with {producer} in later runs; nothing was \
             written{}. If the file belongs in the tree, set `codegen = \"copy\"` on that output \
             of {producer}. If not, take {producer} out of what {addr} depends on, or narrow the \
             `in_place` output of {addr} so it does not match {path}",
            also_refused(producer, more)
        ))
    }
}

/// What a refusal says of the files after the first, `more`: how many, and who
/// else builds them than `producer`.
fn also_refused(producer: &Addr, more: &[(Vec<u8>, &Addr)]) -> String {
    let files = match more.len() {
        0 => return String::new(),
        1 => "1 more built file was refused too".to_string(),
        n => format!("{n} more built files were refused too"),
    };
    let others: BTreeSet<String> = more
        .iter()
        .filter(|(_, p)| *p != producer)
        .map(|(_, p)| p.format())
        .collect();
    if others.is_empty() {
        return format!(" ({files})");
    }
    let named: Vec<&str> = others
        .iter()
        .take(OTHER_BUILDERS_CAP)
        .map(String::as_str)
        .collect();
    let rest = match others.len() - named.len() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    format!(" ({files}, also from {}{rest})", named.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hmodel::htaddr::parse_addr;

    #[test]
    fn a_refusal_names_the_other_builders_up_to_a_cap() -> anyhow::Result<()> {
        let addrs = ["//p:a", "//p:b", "//p:c", "//p:d", "//p:e"]
            .into_iter()
            .map(parse_addr)
            .collect::<anyhow::Result<Vec<_>>>()?;
        let first = &addrs[0];
        let of = |builders: &[usize]| {
            let more: Vec<_> = builders.iter().map(|i| (vec![], &addrs[*i])).collect();
            also_refused(first, &more)
        };
        assert_eq!(of(&[]), "");
        assert_eq!(of(&[0]), " (1 more built file was refused too)");
        assert_eq!(
            of(&[0, 2, 1, 2]),
            " (4 more built files were refused too, also from //p:b, //p:c)"
        );
        assert_eq!(
            of(&[1, 2, 3, 4]),
            " (4 more built files were refused too, also from //p:b, //p:c, //p:d and 1 more)"
        );
        Ok(())
    }
}
