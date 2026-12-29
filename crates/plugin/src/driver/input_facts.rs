//! What an [`Input`]'s annotations and origin say to heph.
//!
//! heph's type carries several facts as pairs of strings. They are read in
//! this one place, for the cache key and for the plugin protocol alike, so
//! that what a key holds of an input and what a plugin is sent of it can't
//! disagree.

use super::targetdef::{Input, InputOrigin, SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION};
use anyhow::bail;
use std::collections::BTreeMap;

/// Whether the run gets links it may not write through, `"true"` or
/// `"false"`. Not said is not the same as `"false"`: only what is said wins
/// over a group's member (see [`merge_annotations`]).
pub const READ_ONLY_ANNOTATION: &str = "read_only";
/// With [`READ_ONLY_ANNOTATION`], `"true"` for a link for each file.
pub const STAGE_PER_FILE_ANNOTATION: &str = "stage_per_file";
/// The one directory of the sandbox that the input is unpacked in.
pub const UNPACK_ROOT_ANNOTATION: &str = "unpack_root";
/// `"true"` for a [`Role::Scratch`].
pub const SCRATCH_ANNOTATION: &str = "scratch";
/// `"true"` for a [`Role::Credential`].
pub const CREDENTIAL_ANNOTATION: &str = "credential";
/// There, and empty, for a [`Role::Src`].
pub const DEFERRED_SRC_ANNOTATION: &str = "heph.deferred.src";

/// The annotations that heph reads itself. All others are the driver's own.
pub const TYPED_ANNOTATIONS: [&str; 8] = [
    READ_ONLY_ANNOTATION,
    STAGE_PER_FILE_ANNOTATION,
    UNPACK_ROOT_ANNOTATION,
    SOURCE_MAP_ANNOTATION,
    TOOL_HINT_ANNOTATION,
    SCRATCH_ANNOTATION,
    CREDENTIAL_ANNOTATION,
    DEFERRED_SRC_ANNOTATION,
];

/// How an input's files get into the sandbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Staging {
    /// The run has files of its own, which it may change.
    Copied,
    /// Links to files that several runs share.
    ReadOnly,
    /// The same, with a link for each file.
    ReadOnlyPerFile,
}

impl Staging {
    /// Its number in the plugin protocol's schema and in every cache key:
    /// never changed, and never above 255.
    pub fn number(self) -> u8 {
        match self {
            Self::Copied => 1,
            Self::ReadOnly => 2,
            Self::ReadOnlyPerFile => 3,
        }
    }
}

/// What an input is to heph.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(feature = "in-tree"), non_exhaustive)]
pub enum Role {
    /// A dependency, a tool, or a `${read://…}` in an option.
    Dep,
    Scratch,
    Credential,
    Runner,
    RuntimeRead,
    /// A `${src://…}` in an option.
    Src,
    /// An input that only its driver knows of.
    Driver,
}

impl Role {
    /// Its number in the plugin protocol's schema and in every cache key:
    /// never changed, never 0, and never above 255.
    pub fn number(self) -> u8 {
        match self {
            Self::Dep => 1,
            Self::Scratch => 2,
            Self::Credential => 3,
            Self::Runner => 4,
            Self::RuntimeRead => 5,
            Self::Src => 6,
            Self::Driver => 7,
        }
    }

    /// As the schema spells it, for an error.
    fn name(self) -> &'static str {
        match self {
            Self::Dep => "DEP",
            Self::Scratch => "SCRATCH",
            Self::Credential => "CREDENTIAL",
            Self::Runner => "RUNNER",
            Self::RuntimeRead => "RUNTIME_READ",
            Self::Src => "SRC",
            Self::Driver => "DRIVER",
        }
    }
}

/// An [`Input`]'s annotations and origin, read. Borrowed: reading one
/// allocates nothing.
#[derive(Debug, Clone, Copy)]
pub struct InputFacts<'a> {
    /// `None`: not said, which stages as [`Staging::Copied`] does.
    pub staging: Option<Staging>,
    /// As it is annotated. That it names one directory is not checked here.
    pub unpack_root: Option<&'a str>,
    pub source_map: bool,
    /// Never empty.
    pub tool_hint: Option<&'a str>,
    pub role: Role,
    annotations: &'a BTreeMap<String, String>,
}

impl<'a> InputFacts<'a> {
    /// Fails for an annotation of heph's with a value that heph never
    /// writes: it means nothing, so it can neither be sent to a plugin nor
    /// be left out of a key in silence.
    pub fn of(input: &'a Input) -> anyhow::Result<Self> {
        let annotations = &input.annotations;
        let (mut read_only, mut per_file) = (None, None);
        let (mut unpack_root, mut tool_hint) = (None, None);
        let (mut source_map, mut scratch, mut credential, mut src) = (false, false, false, false);
        for (name, value) in annotations {
            let value = value.as_str();
            match name.as_str() {
                READ_ONLY_ANNOTATION => read_only = Some(value),
                STAGE_PER_FILE_ANNOTATION => per_file = Some(value),
                UNPACK_ROOT_ANNOTATION => unpack_root = Some(value),
                TOOL_HINT_ANNOTATION => tool_hint = Some(value).filter(|hint| !hint.is_empty()),
                SOURCE_MAP_ANNOTATION => source_map = flag(name, value, "true")?,
                SCRATCH_ANNOTATION => scratch = flag(name, value, "true")?,
                CREDENTIAL_ANNOTATION => credential = flag(name, value, "true")?,
                DEFERRED_SRC_ANNOTATION => src = flag(name, value, "")?,
                _ => {}
            }
        }
        let staging = match (read_only, per_file) {
            (None, None) => None,
            (Some("false"), None) => Some(Staging::Copied),
            (Some("true"), None) => Some(Staging::ReadOnly),
            (Some("true"), Some("true")) => Some(Staging::ReadOnlyPerFile),
            _ => bail!(
                "its annotations {READ_ONLY_ANNOTATION:?} and {STAGE_PER_FILE_ANNOTATION:?} are \
                 {read_only:?} and {per_file:?}, which is no way to stage an input"
            ),
        };
        let from_origin = match input.origin {
            InputOrigin::Runner => Some(Role::Runner),
            InputOrigin::RuntimeRead => Some(Role::RuntimeRead),
            InputOrigin::Driver => Some(Role::Driver),
            InputOrigin::Unspecified
            | InputOrigin::Deps
            | InputOrigin::RuntimeDeps
            | InputOrigin::HashDeps
            | InputOrigin::Tools
            | InputOrigin::Scratch
            | InputOrigin::Credentials
            | InputOrigin::Read
            | InputOrigin::Src => None,
        };
        let mut roles = [
            scratch.then_some(Role::Scratch),
            credential.then_some(Role::Credential),
            src.then_some(Role::Src),
            from_origin,
        ]
        .into_iter()
        .flatten();
        let role = roles.next().unwrap_or(Role::Dep);
        if let Some(other) = roles.next() {
            bail!(
                "it is marked as a {} and as a {}",
                role.name(),
                other.name()
            );
        }
        Ok(Self {
            staging,
            unpack_root,
            source_map,
            tool_hint,
            role,
            annotations,
        })
    }

    /// The driver's own annotations, sorted by name.
    pub fn own(&self) -> impl Iterator<Item = (&'a str, &'a str)> + Clone + use<'a> {
        self.annotations
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .filter(|(name, _)| !TYPED_ANNOTATIONS.contains(name))
    }
}

/// `true`, or an error unless `value` is the one that heph takes for a yes.
fn flag(name: &str, value: &str, yes: &str) -> anyhow::Result<bool> {
    if value != yes {
        bail!("its annotation {name:?} is {value:?}, which means nothing to heph");
    }
    Ok(true)
}

/// The annotations of `member`, an input of a transparent group, where
/// `consumer` is the input that names the group.
///
/// - What marks a [`Role`] is the consumer's alone.
/// - The two that say a [`Staging`] are one value: the consumer's if it says
///   either, since its driver relies on what it asked for, else the member's.
/// - The unpack root is the consumer's if it says one, for the same reason,
///   else the member's.
/// - Of the others, name by name, the member's wins.
pub fn merge_annotations(
    consumer: &BTreeMap<String, String>,
    member: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let says_staging = consumer.contains_key(READ_ONLY_ANNOTATION)
        || consumer.contains_key(STAGE_PER_FILE_ANNOTATION);
    let mut merged = consumer.clone();
    merged.extend(
        member
            .iter()
            .filter(|(name, _)| match name.as_str() {
                READ_ONLY_ANNOTATION | STAGE_PER_FILE_ANNOTATION => !says_staging,
                UNPACK_ROOT_ANNOTATION => !consumer.contains_key(UNPACK_ROOT_ANNOTATION),
                SCRATCH_ANNOTATION | CREDENTIAL_ANNOTATION | DEFERRED_SRC_ANNOTATION => false,
                _ => true,
            })
            .map(|(name, value)| (name.clone(), value.clone())),
    );
    merged
}
