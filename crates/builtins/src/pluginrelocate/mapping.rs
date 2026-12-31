//! Where a `relocate` puts each file: a pure function of the files' emitted
//! paths and the target's options. It never sees a package, an address or the
//! order of anything.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Context as _;
use wax::Program as _;

use super::rename::Rename;

/// Stands for the package of each dep, in the function's options alone.
pub(super) const PLACEHOLDER: &str = "{package}";

/// The path options of a `relocate` target, checked by [`Options::checked`].
/// `Hash` is over what the author wrote, each destination in its one spelling,
/// so the driver folds it into the def hash as it is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, serde::Serialize)]
pub(super) struct Options {
    pub(super) include: Vec<String>,
    pub(super) exclude: Vec<String>,
    pub(super) strip_prefix: Option<String>,
    pub(super) prefix: Option<String>,
    pub(super) rename: Rename,
}

impl Options {
    /// The first option with a `{package}` in it, and what it is set to.
    pub(super) fn placeholder(&self) -> Option<(&'static str, &String)> {
        let paths = [
            ("strip_prefix", &self.strip_prefix),
            ("prefix", &self.prefix),
        ];
        let patterns = [("include", &self.include), ("exclude", &self.exclude)];
        let rename: Vec<&String> = match &self.rename {
            Rename::None => vec![],
            Rename::Sole(dst) => vec![dst],
            Rename::Exact(map) => map.iter().flat_map(|(src, dst)| [src, dst]).collect(),
        };
        patterns
            .into_iter()
            .flat_map(|(option, values)| values.iter().map(move |v| (option, v)))
            .chain(
                paths
                    .into_iter()
                    .flat_map(|(option, value)| value.iter().map(move |v| (option, v))),
            )
            .chain(rename.into_iter().map(|v| ("rename", v)))
            .find(|(_, value)| value.contains(PLACEHOLDER))
    }

    /// Refuse a literal `{package}`, which only the function replaces: in a
    /// pattern it would be a choice of the one name `package`, and in a path a
    /// directory of that name. The function escapes the braces of a package it
    /// puts in a pattern, so its patterns pass.
    pub(super) fn refuse_placeholder(&self) -> anyhow::Result<()> {
        if let Some((option, value)) = self.placeholder() {
            anyhow::bail!(
                "`{option}` {value:?}: only heph.relocate.files replaces `{PLACEHOLDER}`. Write \
                 the dep's package out here (a directory really called `{PLACEHOLDER}` cannot \
                 be written in a relocate)"
            );
        }
        Ok(())
    }

    /// These options with each path in its one spelling. Everything that can be
    /// refused without the dep's files is refused here.
    pub(super) fn checked(self) -> anyhow::Result<Self> {
        if self == Self::default() {
            anyhow::bail!(
                "no option is set, so it would change nothing: depend on the target directly, \
                 or set one of `include`, `exclude`, `strip_prefix`, `prefix`, `rename`"
            );
        }
        compile("include", &self.include)?;
        compile("exclude", &self.exclude)?;
        self.checked_paths()
    }

    /// [`checked`](Self::checked), but for the patterns.
    pub(super) fn checked_paths(mut self) -> anyhow::Result<Self> {
        for (option, value) in [
            ("strip_prefix", &mut self.strip_prefix),
            ("prefix", &mut self.prefix),
        ] {
            if let Some(path) = value {
                *path = one_spelling(path)
                    .with_context(|| format!("`{option}` {path:?} is no path in a sandbox"))?;
            }
        }
        match &mut self.rename {
            Rename::None => {}
            Rename::Sole(dst) => {
                if self.strip_prefix.is_some() || self.prefix.is_some() {
                    anyhow::bail!(
                        "a string `rename` is the whole destination, so `strip_prefix` and \
                         `prefix` cannot be set with it: drop them, or use the dict form of \
                         `rename`, which leaves the other files to them"
                    );
                }
                *dst = one_spelling(dst)
                    .with_context(|| format!("`rename` {dst:?} is no path in a sandbox"))?;
            }
            Rename::Exact(map) => {
                for (src, dst) in map {
                    *dst = one_spelling(dst).with_context(|| {
                        format!("`rename` {dst:?} (of {src:?}) is no path in a sandbox")
                    })?;
                }
            }
        }
        Ok(self)
    }

    /// The destination of each of `paths` that is left; one that is filtered
    /// out is absent. An option that applies to none of them is an error, but
    /// for an `exclude` pattern that starts with `**`.
    pub(super) fn place<'p>(
        &'p self,
        paths: &BTreeSet<&'p str>,
    ) -> anyhow::Result<BTreeMap<&'p str, Cow<'p, str>>> {
        if paths.is_empty() {
            anyhow::bail!("the dep has no output file to relocate");
        }
        let left = self.filter(paths)?;

        self.check_rename(paths, &left)?;

        let mut placed = BTreeMap::new();
        let mut unstripped = BTreeSet::new();
        let mut renamed_all = true;
        for path in left {
            let renamed = match &self.rename {
                Rename::None => None,
                Rename::Sole(dst) => Some(dst),
                Rename::Exact(map) => map.get(path),
            };
            if let Some(dst) = renamed {
                placed.insert(path, Cow::Borrowed(dst.as_str()));
                continue;
            }
            renamed_all = false;
            let stripped = match &self.strip_prefix {
                None => path,
                // At a `/`, so `a/out` is no prefix of `a/output/x`.
                Some(dir) => match path
                    .strip_prefix(dir.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
                {
                    Some(stripped) => stripped,
                    None => {
                        unstripped.insert(path);
                        continue;
                    }
                },
            };
            let dst = match &self.prefix {
                None => Cow::Borrowed(stripped),
                Some(prefix) => Cow::Owned(format!("{prefix}/{stripped}")),
            };
            placed.insert(path, dst);
        }
        for (option, set) in [
            ("strip_prefix", self.strip_prefix.is_some()),
            ("prefix", self.prefix.is_some()),
        ] {
            if renamed_all && set {
                anyhow::bail!(
                    "`{option}` applies to no file: `rename` places every one that is left"
                );
            }
        }
        if !unstripped.is_empty() {
            anyhow::bail!(
                "not under `strip_prefix` {:?}: {}. Every file that is left must be: leave the \
                 others out with `include`/`exclude`, or place them with `rename`",
                self.strip_prefix.as_deref().unwrap_or_default(),
                sample(&unstripped),
            );
        }
        Ok(placed)
    }

    /// Refuse a `rename` that does not fit the files that are `left` of
    /// `paths`.
    fn check_rename(&self, paths: &BTreeSet<&str>, left: &BTreeSet<&str>) -> anyhow::Result<()> {
        match &self.rename {
            Rename::Sole(_) if left.len() != 1 => anyhow::bail!(
                "a string `rename` places one file, and {} are left: {}. Narrow them with \
                 `include`/`exclude`, use a dict to name each path, or move them together with \
                 `strip_prefix`/`prefix`",
                left.len(),
                sample(left),
            ),
            Rename::None | Rename::Sole(_) => {}
            Rename::Exact(map) => {
                if let Some(key) = map.keys().find(|key| !left.contains(key.as_str())) {
                    if paths.contains(key.as_str()) {
                        anyhow::bail!(
                            "`rename` key {key:?} is left out by `include`/`exclude`: keep it \
                             there, or drop the key"
                        );
                    }
                    anyhow::bail!(
                        "`rename` key {key:?} is not a path the dep emits; it emits: {}",
                        sample(paths),
                    );
                }
            }
        }
        Ok(())
    }

    /// The paths `include` and `exclude` leave.
    fn filter<'p>(&self, paths: &BTreeSet<&'p str>) -> anyhow::Result<BTreeSet<&'p str>> {
        let include = compile("include", &self.include)?;
        let exclude = compile("exclude", &self.exclude)?;
        for (option, patterns, globs, guards) in [
            ("include", &self.include, &include, false),
            ("exclude", &self.exclude, &exclude, true),
        ] {
            for (pattern, glob) in patterns.iter().zip(globs) {
                // `**/*.md` guards against files that may not be there. Any
                // other pattern names a place, and a wrong one would let
                // through the files it was written to leave out.
                let may_miss = guards && pattern.starts_with("**");
                if !may_miss && !paths.iter().any(|path| glob.is_match(*path)) {
                    anyhow::bail!(
                        "`{option}` {pattern:?} matches no file. It is matched against each path \
                         as the dep emits it, from the workspace root: {}",
                        sample(paths),
                    );
                }
            }
        }
        let included = || {
            paths.iter().copied().filter(|path| {
                include.is_empty() || include.iter().any(|glob| glob.is_match(*path))
            })
        };
        let left: BTreeSet<&str> = included()
            .filter(|path| !exclude.iter().any(|glob| glob.is_match(*path)))
            .collect();
        if left.is_empty() {
            anyhow::bail!(
                "`exclude` leaves no file of: {}",
                sample(&included().collect())
            );
        }
        Ok(left)
    }
}

pub(super) fn compile(
    option: &str,
    patterns: &[String],
) -> anyhow::Result<Vec<wax::Glob<'static>>> {
    patterns
        .iter()
        .map(|p| {
            wax::Glob::new(p)
                .map(wax::Glob::into_owned)
                .with_context(|| format!("`{option}`: invalid glob pattern {p:?}"))
        })
        .collect()
}

/// `path` with no `.` component and no repeated or trailing slash. Refuses one
/// that is absolute, has a `..` or a NUL, or names nothing. Joined to the root
/// of a sandbox, such a path could leave the sandbox, or be the root itself.
fn one_spelling(path: &str) -> anyhow::Result<String> {
    if path.contains('\0') {
        anyhow::bail!("it has a NUL byte");
    }
    if path.starts_with('/') {
        anyhow::bail!("it is absolute: write it relative to the workspace root");
    }
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => anyhow::bail!("it has a `..`: write the path it leads to"),
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        anyhow::bail!("it is empty: name a path, or drop the option");
    }
    Ok(parts.join("/"))
}

/// The first few of `paths`, for an error.
fn sample(paths: &BTreeSet<&str>) -> String {
    const SHOWN: usize = 8;
    let shown: Vec<&str> = paths.iter().copied().take(SHOWN).collect();
    let more = match paths.len().saturating_sub(SHOWN) {
        0 => String::new(),
        n => format!(" (and {n} more)"),
    };
    format!("{}{more}", shown.join(", "))
}
