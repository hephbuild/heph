//! The origin ids the Go drivers give their `deps` inputs, and the lookup `run`
//! does with them.
//!
//! `parse` names the `i`-th dep of group `group` [`dep_origin`]`(group, i)`, and
//! records how many deps each group declared in a [`DepGroups`] on the def. `run`
//! rebuilds the same origins from that record and finds each input by equality,
//! rather than decoding origin ids by prefix.

use crate::plugingo::pkg_analysis::{GoPackage, decode_go_package};
use crate::plugingo::toolchain::staged_listing;
use hdriver_support::driver_managed::{ManagedRunInput, ManagedRunRequest};
use std::collections::{BTreeMap, HashMap};
use std::io::BufRead;
use std::path::{Path, PathBuf};

/// Origin id of the `i`-th dep of group `group`. The one place it is spelled:
/// `parse` names the input with it and `run` looks the input up by it.
pub(crate) fn dep_origin(group: &str, i: usize) -> String {
    format!("dep|{group}|{i}")
}

/// How `parse` declares one dep: the annotations it carries and whether it is
/// staged. Every dep is hashed.
pub(crate) struct DepShape {
    pub(crate) annotations: BTreeMap<String, String>,
    /// `false` for a hash-only dep: it keys the target but is never staged.
    pub(crate) runtime: bool,
}

impl DepShape {
    /// A staged dep with each of `flags` (a `stage` annotation) set to `"true"`.
    pub(crate) fn staged(flags: &[&str]) -> Self {
        Self {
            annotations: flags
                .iter()
                .map(|f| (f.to_string(), "true".to_string()))
                .collect(),
            runtime: true,
        }
    }
}

/// Annotation of every dep input: the index of the dep it was declared as, in
/// its group. Nothing reads it back. It is there for the key, which holds the
/// annotations: a run reads a group's deps in declaration order and tells them
/// apart ([`DepGroups::staged_paths_by_dep`]). The members of a transparent
/// group are one dep and share its index.
const DEP_INDEX_ANNOTATION: &str = "dep_index";

/// The list file of `origin`'s dep: the paths it staged, and an input that has
/// it. A support input can share its dep's origin but has no list, and which
/// comes first is not in the key, so those are passed over.
pub(crate) fn staged_list<'i>(
    inputs: &'i [ManagedRunInput],
    origin: &str,
) -> Option<(&'i ManagedRunInput, &'i Path)> {
    inputs
        .iter()
        .filter(|m| m.input.origin_id == origin)
        .find_map(|m| Some((m, m.list_path.as_deref()?)))
}

/// The one file of `list` that `wanted` accepts, where a run reads exactly one
/// `what`. More than one is refused, never picked from: the order a relocating
/// group lists its deps in reaches the list, but not the key of the target
/// that reads it. `producer` names the dep in an error, which shows paths
/// relative to `root`.
pub(crate) fn one_listed(
    list: &Path,
    producer: &str,
    root: &Path,
    what: &str,
    wanted: impl Fn(&Path) -> bool,
) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    let mut found = hdriver_support::driver_managed::read_listed_paths(list)
        .with_context(|| format!("read the files {producer} staged"))?;
    found.retain(|p| wanted(p));
    found.sort_unstable();
    found.dedup();
    if found.len() > 1 {
        anyhow::bail!(
            "{producer} staged {n} files where one {what} is expected:{listing}",
            n = found.len(),
            listing = staged_listing(&found, root),
        );
    }
    found
        .pop()
        .ok_or_else(|| anyhow::anyhow!("{producer} staged no {what}"))
}

/// The package a `_golist` target decoded, from the `package.bin` the dep of
/// `origin` staged.
pub(crate) fn read_golist(
    req: &ManagedRunRequest<'_, '_>,
    origin: &str,
) -> anyhow::Result<GoPackage> {
    use anyhow::Context as _;
    let (_, list) = staged_list(&req.inputs, origin).context("the golist dep staged nothing")?;
    // Every member of a transparent group shares the list: name them all.
    let producers: std::collections::BTreeSet<String> = req
        .inputs
        .iter()
        .filter(|m| m.input.origin_id == origin)
        .map(|m| m.input.source_addr.format())
        .collect();
    let producers = producers.into_iter().collect::<Vec<_>>().join(", ");
    let path = one_listed(list, &producers, &req.sandbox_ws_dir, "package.bin", |p| {
        p.file_name().is_some_and(|n| n == "package.bin")
    })?;
    let file = std::fs::File::open(&path)
        .with_context(|| format!("open the package.bin of {producers}"))?;
    decode_go_package(file).with_context(|| format!("decode the package.bin of {producers}"))
}

/// The input for the `i`-th dep of `group`, origin [`dep_origin`]`(group, i)`.
pub(crate) fn dep_input(
    r#ref: hplugin::driver::TargetAddr,
    group: &str,
    i: usize,
    shape: DepShape,
) -> hplugin::driver::targetdef::Input {
    let mut annotations = shape.annotations;
    annotations.insert(DEP_INDEX_ANNOTATION.to_string(), i.to_string());
    hplugin::driver::targetdef::Input {
        dep_name: String::new(),
        // Unordered: the order of the deps is in `DEP_INDEX_ANNOTATION`, and
        // the order of the inputs of one dep (a transparent group's members)
        // reaches no run, since every reader sorts one dep's files by path or
        // refuses more than one ([`one_listed`]).
        slot: Some(hplugin::driver::targetdef::InputSlot::unordered(
            "deps", group,
        )),
        r#ref,
        mode: hplugin::driver::targetdef::InputMode::Standard,
        origin_id: dep_origin(group, i),
        annotations,
        hashed: true,
        runtime: shape.runtime,
        origin: hplugin::driver::targetdef::InputOrigin::Deps,
    }
}

/// The inputs for a target's `deps`, resolved against `pkg`: groups in sorted
/// order, so `HashMap` iteration order cannot reach the input list (or a def
/// hash that folds it in), and each group's deps in declared order. `shape`
/// gives the `i`-th dep of a group its [`DepShape`].
pub(crate) fn dep_inputs(
    deps: &HashMap<String, Vec<String>>,
    pkg: &hmodel::htpkg::PkgBuf,
    shape: impl Fn(&str, usize) -> DepShape,
) -> anyhow::Result<Vec<hplugin::driver::targetdef::Input>> {
    use anyhow::Context as _;
    let mut groups: Vec<(&String, &Vec<String>)> = deps.iter().collect();
    groups.sort_unstable_by_key(|(group, _)| *group);
    let mut out = Vec::with_capacity(groups.iter().map(|(_, addrs)| addrs.len()).sum());
    for (group, addrs) in groups {
        for (i, addr) in addrs.iter().enumerate() {
            let r#ref = hplugin::driver::TargetAddr::parse(addr, pkg)
                .with_context(|| format!("parse dep addr {addr}"))?;
            out.push(dep_input(r#ref, group, i, shape(group, i)));
        }
    }
    Ok(out)
}

/// How many deps each group of a target's `deps` declared, kept on the def so
/// `run` can rebuild every origin `parse` handed out.
///
/// Never hashed. The key holds each dep that staged something: its content, its
/// group and, in [`DEP_INDEX_ANNOTATION`], which dep of the group it is, so
/// moving a member from one transparent group to the next moves the key. A
/// dep that staged nothing is not in the key and reads as an empty entry; a
/// driver that pairs the deps with a list of its own hashes that list.
/// `#[serde(default)]` at each use, so a def serialized before the field existed
/// still decodes (to "no deps", which `run` reads as nothing staged).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DepGroups(BTreeMap<String, usize>);

impl DepGroups {
    pub(crate) fn of(deps: &HashMap<String, Vec<String>>) -> Self {
        Self(deps.iter().map(|(g, a)| (g.clone(), a.len())).collect())
    }

    /// The origins of `group`'s deps, in declaration order.
    pub(crate) fn origins<'s>(&'s self, group: &'s str) -> impl Iterator<Item = String> + 's {
        let n = self.0.get(group).copied().unwrap_or(0);
        (0..n).map(move |i| dep_origin(group, i))
    }

    /// The address of the target behind `group`'s first staged dep, as the
    /// engine reported it on the input: for a message that names where a
    /// staged file came from. `None` when nothing of `group` was staged.
    pub(crate) fn producer(&self, req: &ManagedRunRequest<'_, '_>, group: &str) -> Option<String> {
        self.origins(group).find_map(|origin| {
            req.inputs
                .iter()
                .find(|m| m.input.origin_id == origin)
                .map(|m| m.input.source_addr.format())
        })
    }

    /// Every file `group`'s deps staged: the deps in declaration order (Go is
    /// given a package's `GoFiles` before its `TestGoFiles`), each dep's files
    /// by path.
    ///
    /// Per origin, not per input: a dep that produces several artifacts (an fs
    /// glob, a `group`) reaches the driver as several inputs sharing one origin,
    /// and that origin's one list file already names every file. Reading the list
    /// once per input yields each file once per artifact.
    ///
    /// An origin with no staged input contributes nothing: the engine elides a
    /// dep that produced no artifacts (a query that matched nothing), and a
    /// hash-only (`runtime: false`) dep is never staged.
    pub(crate) fn staged_paths(
        &self,
        req: &ManagedRunRequest<'_, '_>,
        group: &str,
    ) -> anyhow::Result<Vec<String>> {
        Ok(self
            .staged_paths_by_dep(req, group)?
            .into_iter()
            .flatten()
            .collect())
    }

    /// [`Self::staged_paths`], one entry per declared dep of `group`, in
    /// declaration order: the `i`-th entry is what the `i`-th dep staged, and is
    /// empty for a dep that staged nothing. For a driver that pairs each dep with
    /// something its spec says about that dep.
    ///
    /// An entry is sorted by path: the order a group, transparent or
    /// relocating, lists its deps in reaches the list file but not this
    /// target's key
    /// ([`InputSlot::ordered`](hplugin::driver::targetdef::InputSlot::ordered)).
    pub(crate) fn staged_paths_by_dep(
        &self,
        req: &ManagedRunRequest<'_, '_>,
        group: &str,
    ) -> anyhow::Result<Vec<Vec<String>>> {
        use anyhow::Context as _;
        let mut by_dep: Vec<Vec<String>> = Vec::new();
        for origin in self.origins(group) {
            let mut out: Vec<String> = Vec::new();
            let Some((m, list_path)) = staged_list(&req.inputs, &origin) else {
                by_dep.push(out);
                continue;
            };
            // Named by its producer, never by the list's path, which is
            // internal to the sandbox and says nothing about the dep (O1).
            let producer = m.input.source_addr.format();
            let f = std::fs::File::open(list_path)
                .with_context(|| format!("open the dep list of {producer}"))?;
            for line in std::io::BufReader::new(f).lines() {
                let line = line.with_context(|| format!("read the dep list of {producer}"))?;
                if !line.is_empty() {
                    out.push(line);
                }
            }
            out.sort_unstable();
            by_dep.push(out);
        }
        Ok(by_dep)
    }

    /// The first file `group`'s deps staged: the one path of a one-output
    /// group (a lib archive, its facts, a tool binary). Errors when the group
    /// staged nothing.
    pub(crate) fn single_staged_path(
        &self,
        req: &ManagedRunRequest<'_, '_>,
        group: &str,
    ) -> anyhow::Result<String> {
        self.staged_paths(req, group)?
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("no staged file for dep group {group}"))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use hdriver_support::driver_managed::ManagedRunInput;
    use hplugin::driver::inputartifact::{InputArtifact, Type};
    use hplugin::driver::targetdef::TargetDef;

    /// The error of `run`, a run whose golist dep (`//dep:x`) stages the
    /// packages `one` and `two`, asserted to refuse them in either order.
    pub(crate) fn assert_two_golists_refused<E: std::fmt::Display>(
        run: impl Fn(&std::path::Path, ManagedRunInput) -> Result<(), E>,
    ) {
        for order in [["one", "two"], ["two", "one"]] {
            let dir = tempfile::tempdir().expect("tempdir");
            let files = order.map(|name| {
                let file = dir.path().join(name).join("package.bin");
                std::fs::create_dir_all(file.parent().expect("parent")).expect("mkdir");
                let pkg = crate::plugingo::pkg_analysis::GoPackage {
                    import_path: format!("example.com/{name}"),
                    ..Default::default()
                };
                let bytes = crate::plugingo::pkg_analysis::encode_go_package(&pkg).expect("encode");
                std::fs::write(&file, bytes).expect("write package.bin");
                file.display().to_string()
            });
            let list = list_file(
                dir.path(),
                "golist.list",
                &files.each_ref().map(String::as_str),
            );
            let e = run(dir.path(), input(&dep_origin("golist", 0), Some(list)))
                .expect_err("two package.bin, picked by the order they are listed in");
            let e = format!("{e:#}");
            assert!(
                ["//dep:x", "one/package.bin", "two/package.bin"]
                    .iter()
                    .all(|want| e.contains(want)),
                "{e}"
            );
        }
    }

    /// A staged input of origin `origin`, its list file at `list` (`None` for a
    /// support input, which has none).
    pub(crate) fn input(origin: &str, list: Option<std::path::PathBuf>) -> ManagedRunInput {
        ManagedRunInput {
            input: hplugin::driver::RunInput {
                artifact: InputArtifact {
                    r#type: Type::Dep,
                    origin_id: origin.to_string(),
                    // Never read: the lookup goes through the list file.
                    content: std::sync::Arc::new(hcore::hartifactcontent::FileContent::new(
                        "unused",
                    )),
                },
                origin_id: origin.to_string(),
                source_addr: hmodel::htaddr::parse_addr("//dep:x").expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: list,
            unpack_root: std::path::PathBuf::new(),
        }
    }

    pub(crate) fn list_file(
        dir: &std::path::Path,
        name: &str,
        lines: &[&str],
    ) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n")).expect("write list");
        p
    }

    /// `single_staged_path` over `inputs`, for a def whose `lib` group
    /// declared `n` deps.
    fn single(inputs: Vec<ManagedRunInput>, n: usize) -> anyhow::Result<String> {
        with_deps(inputs, n, |deps, req| deps.single_staged_path(req, "lib"))
    }

    /// `read` over a run given `inputs`, for a def whose `lib` group declared
    /// `n` deps.
    fn with_deps<T>(
        inputs: Vec<ManagedRunInput>,
        n: usize,
        read: impl FnOnce(&DepGroups, &ManagedRunRequest<'_, '_>) -> T,
    ) -> T {
        let def = TargetDef::default();
        let id = "t".to_string();
        let req = ManagedRunRequest {
            request: hplugin::driver::RunRequest::new(&id, &def, std::path::PathBuf::new()),
            sandbox_dir: std::path::PathBuf::new(),
            sandbox_ws_dir: std::path::PathBuf::new(),
            sandbox_pkg_dir: std::path::PathBuf::new(),
            inputs,
        };
        read(&DepGroups(BTreeMap::from([("lib".to_string(), n)])), &req)
    }

    /// Several inputs sharing one origin (a dep that produced several
    /// artifacts, or a support input beside it): the first list file found is
    /// the origin's, and a support input without one is passed over.
    #[test]
    fn shared_origin_reads_the_list_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let list = list_file(dir.path(), "a.list", &["lib/a.a", "lib/b.a"]);
        let origin = dep_origin("lib", 0);
        let got = single(
            vec![
                input(&origin, None),
                input(&origin, Some(list.clone())),
                input(&origin, Some(list)),
            ],
            1,
        )
        .expect("staged");
        assert_eq!(got, "lib/a.a");
    }

    /// Files are sorted inside one dep, never across deps.
    #[test]
    fn files_are_sorted_within_a_dep_only() {
        let dir = tempfile::tempdir().expect("tempdir");
        let go = list_file(dir.path(), "go.list", &["lib/z.go", "lib/b.go"]);
        let test = list_file(dir.path(), "test.list", &["lib/a_test.go"]);
        let got = with_deps(
            vec![
                input(&dep_origin("lib", 0), Some(go)),
                input(&dep_origin("lib", 2), Some(test)),
            ],
            3,
            |deps, req| deps.staged_paths_by_dep(req, "lib"),
        )
        .expect("staged");
        assert_eq!(
            got,
            vec![
                vec!["lib/b.go".to_string(), "lib/z.go".to_string()],
                vec![],
                vec!["lib/a_test.go".to_string()],
            ]
        );
    }

    /// The group's first dep staged nothing (elided by the engine, or its list
    /// is empty): the path comes from the next one.
    #[test]
    fn empty_first_origin_falls_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = list_file(dir.path(), "empty.list", &[]);
        let second = list_file(dir.path(), "second.list", &["lib/second.a"]);
        let got = single(
            vec![
                input(&dep_origin("lib", 0), Some(empty)),
                input(&dep_origin("lib", 2), Some(second)),
            ],
            3,
        )
        .expect("staged");
        assert_eq!(got, "lib/second.a");
    }

    /// No input carries the group's origin (or the group declared no deps):
    /// the error names the group.
    #[test]
    fn absent_origin_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other = list_file(dir.path(), "other.list", &["other/x.a"]);
        for n in [0, 1] {
            let err = single(vec![input(&dep_origin("other", 0), Some(other.clone()))], n)
                .expect_err("nothing staged for lib");
            assert_eq!(err.to_string(), "no staged file for dep group lib");
        }
    }

    /// O1: a list that cannot be opened is named by its producer, never by
    /// the input's internal origin id.
    #[test]
    fn an_unreadable_list_names_its_producer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("gone.list");
        let err = single(vec![input(&dep_origin("lib", 0), Some(gone))], 1)
            .expect_err("the list is gone");
        let said = format!("{err:#}");
        assert!(said.contains("//dep:x"), "{said}");
        assert!(!said.contains(&dep_origin("lib", 0)), "{said}");
    }
}
