//! What a run sees of its target's def.

use super::TargetAddr;
use super::targetdef::path::{Content, Path};
use super::targetdef::{Entrypoint, Input, InputMode, InputOrigin, Output, RawDef, TargetDef};
use hmodel::htaddr::Addr;
use std::collections::BTreeMap;

/// The def of [`RunRequest::target`](super::RunRequest::target): what the
/// target's cache key covers, and the driver's own `raw_def`, whose hash the
/// driver answers for.
///
/// `labels`, `cache`, `resources`, `timeout`, `failure_outputs`,
/// `strict_references`, a path's `codegen_tree`, and an input's `origin` and
/// `dep_name` are not here. No key holds them, so an output made from one is
/// served after it changed. A driver whose run needs one keeps it in its
/// `raw_def`, and hashes it.
#[derive(Clone, Copy)]
pub struct RunDef<'a> {
    pub addr: &'a Addr,
    pub raw_def: &'a dyn RawDef,
    pub entrypoint: Option<&'a Entrypoint>,
    pub hash: &'a [u8],
    pub transparent: bool,
    def: &'a TargetDef,
    is_whole: bool,
}

impl<'a> From<&'a TargetDef> for RunDef<'a> {
    /// Of a def that is whole.
    fn from(def: &'a TargetDef) -> Self {
        Self {
            addr: &def.addr,
            raw_def: &*def.raw_def,
            entrypoint: def.entrypoint.as_ref(),
            hash: &def.hash,
            transparent: def.transparent,
            def,
            is_whole: true,
        }
    }
}

impl<'a> RunDef<'a> {
    /// Of a def that heph sent for a run, whose other fields hold nothing that
    /// the target said.
    pub fn sent(def: &'a TargetDef) -> Self {
        Self {
            is_whole: false,
            ..Self::from(def)
        }
    }

    /// All of it, for heph's own half of a run. Fails in a loaded plugin,
    /// which gets no more than this type shows.
    pub fn whole(&self) -> anyhow::Result<&'a TargetDef> {
        anyhow::ensure!(
            self.is_whole,
            "{}: a loaded plugin's run asked for the whole def, and has only what the cache key \
             covers. Keep what the run needs in the driver's own `raw_def`",
            self.addr.format()
        );
        Ok(self.def)
    }

    /// As [`TargetDef::def`].
    pub fn def<T: 'static>(&self) -> &'a T {
        self.def.def()
    }

    /// As [`TargetDef::def_de`].
    pub fn def_de<T>(&self) -> &'a T
    where
        T: serde::de::DeserializeOwned + Send + Sync + 'static,
    {
        self.def.def_de()
    }

    pub fn inputs(&self) -> impl ExactSizeIterator<Item = RunDefInput<'a>> + use<'a> {
        self.def.inputs.iter().map(RunDefInput::of)
    }

    pub fn outputs(&self) -> impl ExactSizeIterator<Item = RunDefOutput<'a>> + use<'a> {
        self.def.outputs.iter().map(RunDefOutput)
    }

    pub fn support_files(&self) -> impl ExactSizeIterator<Item = RunDefPath<'a>> + use<'a> {
        self.def.support_files.iter().map(RunDefPath::of)
    }
}

/// An [`Input`] of the target, as a run sees it.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RunDefInput<'a> {
    pub r#ref: &'a TargetAddr,
    pub mode: &'a InputMode,
    pub origin_id: &'a str,
    pub annotations: &'a BTreeMap<String, String>,
    pub hashed: bool,
    pub runtime: bool,
    /// Whether it is the exec runner of the target's command.
    pub is_runner: bool,
}

impl<'a> RunDefInput<'a> {
    pub fn of(input: &'a Input) -> Self {
        let Input {
            r#ref,
            mode,
            origin_id,
            annotations,
            hashed,
            runtime,
            origin,
            dep_name: _,
        } = input;
        Self {
            r#ref,
            mode,
            origin_id,
            annotations,
            hashed: *hashed,
            runtime: *runtime,
            is_runner: *origin == InputOrigin::Runner,
        }
    }
}

/// An [`Output`] of the target, as a run sees it.
#[derive(Clone, Copy)]
pub struct RunDefOutput<'a>(&'a Output);

impl<'a> RunDefOutput<'a> {
    pub fn group(&self) -> &'a str {
        &self.0.group
    }

    pub fn paths(&self) -> impl ExactSizeIterator<Item = RunDefPath<'a>> + use<'a> {
        self.0.paths.iter().map(RunDefPath::of)
    }
}

/// A [`Path`] of the target, as a run sees it.
#[derive(Clone, Copy)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub struct RunDefPath<'a> {
    pub content: &'a Content,
    pub collect: bool,
}

impl<'a> RunDefPath<'a> {
    pub fn of(path: &'a Path) -> Self {
        let Path {
            content,
            codegen_tree: _,
            collect,
        } = path;
        Self {
            content,
            collect: *collect,
        }
    }
}
