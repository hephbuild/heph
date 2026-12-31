//! The origin ids the Go drivers give their `deps` inputs, and the lookup `run`
//! does with them.
//!
//! A group is a set, or it is ordered. The deps of a set share one id,
//! [`dep_origin`]`(group)`: the run reads their files by path, whichever dep
//! staged them. A run that reads a group's deps in declared order, or tells
//! them apart, gives each an id of its own, [`ordered_dep_origin`]`(group, i)`.
//!
//! `parse` records which groups are which in a [`DepGroups`] on the def. `run`
//! rebuilds the same ids from that record and finds each input by equality,
//! rather than decoding ids by prefix.

use crate::plugingo::pkg_analysis::{GoPackage, decode_go_package};
use crate::plugingo::toolchain::staged_listing;
use hdriver_support::driver_managed::{InputList, ManagedRunInput, ManagedRunRequest};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

/// The id every dep of the set `group` shares. Only this function writes it:
/// `parse` names the inputs with it and `run` looks them up by it.
///
/// The group comes last, here and in [`ordered_dep_origin`]. The author of a
/// target does not choose what comes before it, so no group name makes two ids
/// equal.
pub(crate) fn dep_origin(group: &str) -> String {
    format!("dep|{group}")
}

/// The id of the `i`-th dep of the ordered group `group`.
pub(crate) fn ordered_dep_origin(group: &str, i: usize) -> String {
    format!("ordered_dep|{i}|{group}")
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

/// The list of `origin`: the paths its deps staged. A support input can share
/// its dep's origin but has no list. Which of the two comes first is not in the
/// key, so this skips every input without a list.
pub(crate) fn staged_list<'i>(
    inputs: &'i [ManagedRunInput],
    origin: &str,
) -> Option<&'i InputList> {
    inputs
        .iter()
        .filter(|m| m.input.origin_id == origin)
        .find_map(|m| m.list_path.as_ref())
}

/// The targets whose files [`staged_list`] names, for a message: every dep of
/// the origin that has a list shares that one.
pub(crate) fn listed_producers(inputs: &[ManagedRunInput], origin: &str) -> String {
    let producers: std::collections::BTreeSet<String> = inputs
        .iter()
        .filter(|m| m.input.origin_id == origin && m.list_path.is_some())
        .map(|m| m.input.source_addr.format())
        .collect();
    producers.into_iter().collect::<Vec<_>>().join(", ")
}

/// The one file of `list` that `wanted` accepts, where a run reads exactly one
/// `what`. More than one is an error, and this never picks one: the order a
/// group lists its deps in reaches the list, but not the key of the target
/// that reads it. `producer` names the dep in an error, which shows paths
/// relative to `root`.
pub(crate) fn one_listed(
    list: &InputList,
    producer: &str,
    root: &Path,
    what: &str,
    wanted: impl Fn(&Path) -> bool,
) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    let mut found = list
        .paths()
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
    let list = staged_list(&req.inputs, origin).context("the golist dep staged nothing")?;
    let producers = listed_producers(&req.inputs, origin);
    let path = one_listed(list, &producers, &req.sandbox_ws_dir, "package.bin", |p| {
        p.file_name().is_some_and(|n| n == "package.bin")
    })?;
    let file = std::fs::File::open(&path)
        .with_context(|| format!("open the package.bin of {producers}"))?;
    decode_go_package(file).with_context(|| format!("decode the package.bin of {producers}"))
}

/// The input for the dep `ref`, of id `origin_id`.
fn dep_input(
    r#ref: hplugin::driver::TargetAddr,
    origin_id: String,
    shape: DepShape,
) -> hplugin::driver::targetdef::Input {
    hplugin::driver::targetdef::Input {
        dep_name: String::new(),
        r#ref,
        mode: hplugin::driver::targetdef::InputMode::Standard,
        origin_id,
        annotations: shape.annotations,
        hashed: true,
        runtime: shape.runtime,
        origin: hplugin::driver::targetdef::InputOrigin::Deps,
    }
}

/// The inputs for a target's `deps`, resolved against `pkg`. Groups are in
/// sorted order, so `HashMap` iteration order cannot reach the input list, and
/// each group's deps are in declared order. `ordered` names the groups whose
/// deps the run reads in that order or tells apart. Every other group is a set.
/// `shape` gives the `i`-th dep of a group its [`DepShape`].
///
/// The [`DepGroups`] is what the run finds the inputs by.
pub(crate) fn dep_inputs(
    deps: &HashMap<String, Vec<String>>,
    pkg: &hmodel::htpkg::PkgBuf,
    ordered: &[&str],
    shape: impl Fn(&str, usize) -> DepShape,
) -> anyhow::Result<(Vec<hplugin::driver::targetdef::Input>, DepGroups)> {
    use anyhow::Context as _;
    let mut groups: Vec<(&String, &Vec<String>)> = deps.iter().collect();
    groups.sort_unstable_by_key(|(group, _)| *group);
    let mut out = Vec::with_capacity(groups.iter().map(|(_, addrs)| addrs.len()).sum());
    let mut record = BTreeMap::new();
    for (group, addrs) in groups {
        if addrs.is_empty() {
            continue;
        }
        let kind = if ordered.contains(&group.as_str()) {
            DepGroup::Ordered(addrs.len())
        } else {
            DepGroup::Set
        };
        record.insert(group.clone(), kind);
        for (i, addr) in addrs.iter().enumerate() {
            let r#ref = hplugin::driver::TargetAddr::parse(addr, pkg)
                .with_context(|| format!("parse dep addr {addr}"))?;
            let origin_id = match kind {
                DepGroup::Set => dep_origin(group),
                DepGroup::Ordered(_) => ordered_dep_origin(group, i),
            };
            out.push(dep_input(r#ref, origin_id, shape(group, i)));
        }
    }
    Ok((out, DepGroups(record)))
}

/// How the run finds the deps of a group that declared at least one.
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize)]
enum DepGroup {
    /// All under one id.
    Set,
    /// This many, each under the id of its position.
    Ordered(usize),
}

/// The groups of a target's `deps`, kept on the def so `run` can rebuild every
/// id `parse` handed out.
///
/// Never hashed. The key holds the content and the id of each dep that staged
/// something. So the key changes when a member moves from one transparent group
/// of an ordered group to the next. A dep that staged nothing is not in the key
/// and reads as an empty entry. A driver that pairs the deps with a list of its
/// own hashes that list.
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct DepGroups(BTreeMap<String, DepGroup>);

impl DepGroups {
    /// The ids of `group`'s deps, in declaration order: one for a set, however
    /// many deps it has, and none for a group without deps.
    pub(crate) fn origins<'s>(&'s self, group: &'s str) -> impl Iterator<Item = String> + 's {
        let (set, n) = match self.0.get(group) {
            None => (false, 0),
            Some(DepGroup::Set) => (true, 0),
            Some(DepGroup::Ordered(n)) => (false, *n),
        };
        set.then(|| dep_origin(group))
            .into_iter()
            .chain((0..n).map(move |i| ordered_dep_origin(group, i)))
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

    /// Every file `group`'s deps staged. The files of a set are sorted by path.
    /// An ordered group's files come dep by dep (Go is given a package's
    /// `GoFiles` before its `TestGoFiles`), and each dep's are sorted by path.
    ///
    /// The list is read per origin, not per input. The deps of a set, and the
    /// artifacts of a dep that produces several (an fs glob, a `group`), reach
    /// the driver as several inputs with one origin. That origin's one list file
    /// already names every file, so reading it once per input would give each
    /// file once per artifact.
    ///
    /// An origin with no staged input contributes nothing. The engine leaves out
    /// a dep that produced no artifacts (a query that matched nothing), and a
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

    /// [`Self::staged_paths`], one entry per id of `group`. For an ordered
    /// group, the `i`-th entry is what the `i`-th dep staged, and is empty for a
    /// dep that staged nothing. It serves a driver that pairs each dep with
    /// something its spec says about that dep.
    ///
    /// An entry is sorted by path: the order a group lists its deps in, and the
    /// order of a set's deps, reach the list file but not this target's key
    /// ([`origin_id`](hplugin::driver::targetdef::Input::origin_id)).
    pub(crate) fn staged_paths_by_dep(
        &self,
        req: &ManagedRunRequest<'_, '_>,
        group: &str,
    ) -> anyhow::Result<Vec<Vec<String>>> {
        use anyhow::Context as _;
        let mut by_dep: Vec<Vec<String>> = Vec::new();
        for origin in self.origins(group) {
            let Some(list) = staged_list(&req.inputs, &origin) else {
                by_dep.push(Vec::new());
                continue;
            };
            let producers = || listed_producers(&req.inputs, &origin);
            let mut out = list
                .texts()
                .with_context(|| format!("open the dep list of {}", producers()))?;
            out.sort_unstable();
            by_dep.push(out);
        }
        Ok(by_dep)
    }

    /// The first file, by path, that `group`'s deps staged: the one path of a
    /// one-output group (a lib archive, its facts, a tool binary). Errors when
    /// the group staged nothing.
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
            let e = run(dir.path(), input(&dep_origin("golist"), Some(list)))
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
                hash: Default::default(),
                origin_id: origin.to_string(),
                source_addr: hmodel::htaddr::parse_addr("//dep:x").expect("addr"),
                filters: vec![],
                annotations: Default::default(),
            },
            list_path: list.map(Into::into),
            unpack_root: std::path::PathBuf::new(),
            stage: None,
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
    /// is `group` (`None`: it declared no dep).
    fn single(inputs: Vec<ManagedRunInput>, group: Option<DepGroup>) -> anyhow::Result<String> {
        with_deps(inputs, group, |deps, req| {
            deps.single_staged_path(req, "lib")
        })
    }

    /// `groups`, each a set.
    pub(crate) fn sets(groups: &[&str]) -> DepGroups {
        DepGroups(
            groups
                .iter()
                .map(|g| (g.to_string(), DepGroup::Set))
                .collect(),
        )
    }

    /// `read` over a run given `inputs`, for a def whose `lib` group is
    /// `group`.
    fn with_deps<T>(
        inputs: Vec<ManagedRunInput>,
        group: Option<DepGroup>,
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
        let deps = DepGroups(group.map(|g| ("lib".to_string(), g)).into_iter().collect());
        read(&deps, &req)
    }

    /// The ids `parse` gives `deps`, and those `run` looks them up by.
    fn ids(
        deps: &[(&str, &[&str])],
        ordered: &[&str],
    ) -> (Vec<(String, String)>, Vec<Vec<String>>) {
        let spec = deps
            .iter()
            .map(|(g, a)| (g.to_string(), a.iter().map(|a| a.to_string()).collect()))
            .collect();
        let pkg = hmodel::htpkg::PkgBuf::from("p");
        let (inputs, groups) =
            dep_inputs(&spec, &pkg, ordered, |_, _| DepShape::staged(&[])).expect("inputs");
        let given = inputs
            .into_iter()
            .map(|i| (i.r#ref.r#ref.format(), i.origin_id))
            .collect();
        let read = deps
            .iter()
            .map(|(g, _)| groups.origins(g).collect())
            .collect();
        (given, read)
    }

    /// The deps of a set share an id, so listing them in another order changes
    /// no id. An ordered group's ids follow the order.
    #[test]
    fn only_an_ordered_group_puts_a_position_in_an_id() {
        let sorted = |ordered: &[&str], addrs: &[&str]| {
            let (mut given, _) = ids(&[("srcs", addrs)], ordered);
            given.sort();
            given
        };
        assert_eq!(
            sorted(&[], &["//p:a", "//p:b"]),
            sorted(&[], &["//p:b", "//p:a"])
        );
        assert_ne!(
            sorted(&["srcs"], &["//p:a", "//p:b"]),
            sorted(&["srcs"], &["//p:b", "//p:a"])
        );
    }

    /// No group name makes the ids of two groups equal, and `run` rebuilds
    /// every id `parse` gave out.
    #[test]
    fn no_two_groups_share_an_id() {
        let names = [
            "",
            "a",
            "0|a",
            "a|0",
            "|a",
            "1|",
            "dep|a",
            "ordered_dep|0|a",
        ];
        let deps: Vec<(&str, &[&str])> = names
            .iter()
            .map(|n| (*n, &["//p:a", "//p:b"] as &[&str]))
            .collect();
        for ordered in [&["", "a", "a|0"] as &[&str], &["0|a", "1|"], &names, &[]] {
            let (given, read) = ids(&deps, ordered);
            let distinct: std::collections::BTreeSet<&String> = read.iter().flatten().collect();
            assert_eq!(
                distinct.len(),
                read.iter().map(Vec::len).sum::<usize>(),
                "{read:?}"
            );
            assert_eq!(distinct, given.iter().map(|(_, id)| id).collect());
        }
    }

    /// Several deps of a set share one list, read once and by path.
    #[test]
    fn a_set_is_read_once_and_by_path() {
        let dir = tempfile::tempdir().expect("tempdir");
        for files in [["lib/z.go", "lib/b.go"], ["lib/b.go", "lib/z.go"]] {
            let list = list_file(dir.path(), "set.list", &files);
            let origin = dep_origin("lib");
            let got = with_deps(
                vec![
                    input(&origin, Some(list.clone())),
                    input(&origin, Some(list)),
                ],
                Some(DepGroup::Set),
                |deps, req| deps.staged_paths(req, "lib"),
            )
            .expect("staged");
            assert_eq!(got, ["lib/b.go", "lib/z.go"]);
        }
    }

    /// Every reader of a list gives the same answer for a list file and for what
    /// a plugin on the numbered protocol has.
    #[test]
    fn both_ways_of_listing_read_the_same() {
        let dir = tempfile::tempdir().expect("tempdir");
        let read = |files: &[&str], by_file: bool| {
            let file = list_file(dir.path(), "both.list", files);
            let mut input = input(&dep_origin("lib"), Some(file));
            if by_file {
                let list = input.require_list_path().expect("a list");
                input.list_path = Some(list.by_file().expect("by file"));
            }
            input.unpack_root = "/sb".into();
            with_deps(vec![input], Some(DepGroup::Set), |deps, req| {
                let list = staged_list(&req.inputs, &dep_origin("lib")).expect("a list");
                let one = one_listed(list, "//dep:x", Path::new("/sb"), "archive", |p| {
                    p.extension().is_some_and(|e| e == "a")
                });
                let toolchain =
                    crate::plugingo::toolchain::ToolchainInput::from_inputs(&req.inputs, "dep|lib")
                        .expect("a toolchain")
                        .classify();
                (
                    deps.staged_paths(req, "lib").expect("staged"),
                    deps.single_staged_path(req, "lib").ok(),
                    one.map_err(|e| format!("{e:#}")),
                    toolchain.map_err(|e| format!("{e:#}")),
                )
            })
        };
        for files in [
            &["/sb/bin/go", "/sb/bin/gofmt", "/sb/lib/x.a"][..],
            &["/sb/b/go", "/sb/z.a", "/sb/a/go", "/sb/b.a"],
            &[],
        ] {
            assert_eq!(read(files, false), read(files, true), "{files:?}");
        }
    }

    /// Several inputs can share one origin: a dep that produced several
    /// artifacts, or a support input beside it. The first list file found is the
    /// origin's, and a support input without one is skipped.
    #[test]
    fn shared_origin_reads_the_list_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let list = list_file(dir.path(), "a.list", &["lib/a.a", "lib/b.a"]);
        let origin = dep_origin("lib");
        let got = single(
            vec![
                input(&origin, None),
                input(&origin, Some(list.clone())),
                input(&origin, Some(list)),
            ],
            Some(DepGroup::Set),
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
                input(&ordered_dep_origin("lib", 0), Some(go)),
                input(&ordered_dep_origin("lib", 2), Some(test)),
            ],
            Some(DepGroup::Ordered(3)),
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

    /// When the group's first dep staged nothing (the engine left it out, or its
    /// list is empty), the path comes from the next one.
    #[test]
    fn empty_first_origin_falls_through() {
        let dir = tempfile::tempdir().expect("tempdir");
        let empty = list_file(dir.path(), "empty.list", &[]);
        let second = list_file(dir.path(), "second.list", &["lib/second.a"]);
        let got = single(
            vec![
                input(&ordered_dep_origin("lib", 0), Some(empty)),
                input(&ordered_dep_origin("lib", 2), Some(second)),
            ],
            Some(DepGroup::Ordered(3)),
        )
        .expect("staged");
        assert_eq!(got, "lib/second.a");
    }

    /// When no input carries the group's origin, or the group declared no deps,
    /// the error names the group.
    #[test]
    fn absent_origin_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let other = list_file(dir.path(), "other.list", &["other/x.a"]);
        for group in [None, Some(DepGroup::Set)] {
            let err = single(
                vec![input(&dep_origin("other"), Some(other.clone()))],
                group,
            )
            .expect_err("nothing staged for lib");
            assert_eq!(err.to_string(), "no staged file for dep group lib");
        }
    }

    /// The error for a list that cannot be opened names its producer, never the
    /// input's internal origin id.
    #[test]
    fn an_unreadable_list_names_its_producer() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("gone.list");
        let err = single(
            vec![input(&dep_origin("lib"), Some(gone))],
            Some(DepGroup::Set),
        )
        .expect_err("the list is gone");
        let said = format!("{err:#}");
        assert!(said.contains("//dep:x"), "{said}");
        assert!(!said.contains(&dep_origin("lib")), "{said}");
    }

    /// The deps of a set share one list, so an unreadable one names them all,
    /// each once, and not a dep that staged only support files.
    #[test]
    fn an_unreadable_list_names_every_dep_of_a_set() {
        let dir = tempfile::tempdir().expect("tempdir");
        let gone = dir.path().join("gone.list");
        let from = |addr: &str, list: Option<PathBuf>| {
            let mut i = input(&dep_origin("lib"), list);
            i.input.source_addr = hmodel::htaddr::parse_addr(addr).expect("addr");
            i
        };
        let err = single(
            vec![
                from("//dep:b", Some(gone.clone())),
                from("//dep:a", Some(gone.clone())),
                from("//dep:b", Some(gone)),
                from("//dep:support", None),
            ],
            Some(DepGroup::Set),
        )
        .expect_err("the list is gone");
        assert_eq!(err.to_string(), "open the dep list of //dep:a, //dep:b");
    }
}
