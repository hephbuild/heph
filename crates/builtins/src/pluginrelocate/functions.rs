//! `heph.relocate.files(...)`: the files of many deps at other paths, under one
//! name.
//!
//! It puts the deps in buckets, and declares one `relocate` per bucket. A bucket
//! is one set of files, so a file that two of its deps reach is one file. There
//! is a bucket per name of `deps`, and, only if an option uses `{package}`, one
//! per package.
//!
//! The declared targets hold the package itself, so the driver never sees
//! `{package}`. Where it puts a file stays a function of the paths and the
//! options alone.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::htaddr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::{Resources, TargetAddr};
use hplugin::function::{
    DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef, spec_params,
    spec_params_doc,
};
use hplugin::htspec::Spec;

use super::mapping::{Options, PLACEHOLDER, compile};
use super::rename::Rename;
use crate::pluginfs::escape_fs_literal;
use crate::plugingroup::{self, GroupDeps};

/// The first component of the packages that are the host's own (`@heph/fs`,
/// `@heph/bin`), where no BUILD file is.
const BUILTIN: &str = "@heph";

/// The arguments of `files`. The function's signature and its hover doc derive
/// from this struct.
#[derive(Spec)]
struct FilesArgs {
    /// The target name; the function returns `//<pkg>:<name>`.
    #[spec(required)]
    name: String,
    /// The targets whose files get new paths: a list, which is one set of
    /// files, or a dict of several (`{"lib": [...]}`) so that `:<name>|lib`
    /// takes one name's.
    #[spec(required)]
    deps: HashMap<String, Vec<String>>,
    /// Glob patterns of the files to keep, matched against each path from the
    /// workspace root. Each must match a file of every set.
    include: Vec<String>,
    /// Glob patterns of the files to leave out, applied after `include`. Each
    /// must match a file of every set, unless it starts with `**`.
    exclude: Vec<String>,
    /// Leading directory removed from each path (`{package}/out`). Every file
    /// that is left must be under it.
    #[spec(ty = ParamType::String)]
    strip_prefix: Option<String>,
    /// Directory the files are put under, after `strip_prefix`
    /// (`etc/{package}`).
    #[spec(ty = ParamType::String)]
    prefix: Option<String>,
    /// With one set only: the new path of its one file that is left, or a dict
    /// of exact paths to new ones.
    rename: Rename,
    /// What each `relocate` reserves while it runs. Default: nothing.
    resources: Resources,
    /// Labels of the target called `name`.
    labels: Vec<String>,
    /// Description of the target called `name`.
    #[spec(ty = ParamType::String)]
    doc: Option<String>,
}

/// The functions of the `relocate` plugin.
pub fn functions() -> Vec<PluginFnDef> {
    let mut named = spec_params::<FilesArgs>();
    named.sort_by(|a, b| a.name.cmp(&b.name));
    vec![PluginFnDef {
        name: "files".to_string(),
        signature: FnSignature {
            positional: vec![],
            named,
            variadic: None,
            returns: ParamType::String,
        },
        doc: format!(
            "Give the files of many targets new paths, without copying them, under one target \
             called `name`; returns its address. The deps are one set of files. A dict of deps \
             makes one set per name, and `{PLACEHOLDER}` in a path option, which stands for the \
             package of each dep, one set per package.\n\n{}",
            spec_params_doc(&FilesArgs::schema())
        ),
        func: Arc::new(Files),
    }]
}

struct Files;

#[async_trait]
impl PluginFn for Files {
    async fn call(&self, ctx: &FnCallContext<'_>, args: FnArgs) -> anyhow::Result<FnOutcome> {
        files(ctx.pkg, &args).context("heph.relocate.files")
    }
}

fn files(pkg: &str, args: &FnArgs) -> anyhow::Result<FnOutcome> {
    let FilesArgs {
        name,
        deps,
        include,
        exclude,
        strip_prefix,
        prefix,
        rename,
        resources,
        labels,
        doc,
    } = FilesArgs::from(&args.named)?;
    // Decoded, so that a bad one fails here, but forwarded as it was written.
    let resources = args
        .named
        .get("resources")
        .filter(|_| resources != Resources::default());
    htaddr::check_name(&name).context("`name`")?;
    let deps = GroupDeps::new(deps).context("`deps`")?;
    if let Some(empty) = deps.empty_name() {
        bail!(
            "`deps`: deps[{empty:?}] is empty; a named dep list needs at least one dep (drop the \
             name)"
        );
    }
    // Before `{package}` is replaced, so an error quotes what was written.
    let options = Options {
        include,
        exclude,
        strip_prefix,
        prefix,
        rename,
    }
    .checked()?;

    let base = PkgBuf::from(pkg);
    let placeholder = options.placeholder();
    let mut buckets: BTreeMap<(&str, Option<String>), Vec<&str>> = BTreeMap::new();
    for (key, dep) in deps.iter() {
        let addr = TargetAddr::parse(dep, &base)
            .with_context(|| format!("`deps`: parsing {dep:?}"))?
            .r#ref;
        let package = &addr.package;
        if let Some((option, value)) = placeholder
            && package.components().next() == Some(BUILTIN)
        {
            bail!(
                "`{option}` {value:?}: `{PLACEHOLDER}` would be \"{package}\" for the dep \
                 {dep:?}, which is not where its files are (a `glob()` or a `file()` is a target \
                 of `@heph/fs`). Write the package out instead of `{PLACEHOLDER}`"
            );
        }
        let package = placeholder.map(|_| package.as_str().to_owned());
        buckets.entry((key, package)).or_default().push(dep);
    }
    let Some(((first, _), _)) = buckets.first_key_value() else {
        bail!("`deps` is empty: it needs at least one dep");
    };
    if buckets.len() > 1 && options.rename != Rename::None {
        bail!(
            "`rename` places the files of one set, and `deps` makes {}: one per name of a dict, \
             and one per package if an option uses `{PLACEHOLDER}`. Call the function once for \
             each, or give a list and write the package out",
            buckets.len()
        );
    }
    let sole = buckets.len() == 1 && first.is_empty();

    let mut outcome = FnOutcome::from(Value::String(format!("//{pkg}:{name}")));
    let mut members: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for (n, ((key, package), deps)) in buckets.iter().enumerate() {
        let members = members.entry(key).or_default();
        let options = match package {
            Some(package) => for_package(&options, package)
                .with_context(|| format!("for the deps of package {package:?}"))?,
            None => options.clone(),
        };
        // Emptied with the root package: the files stay where they are.
        if options == Options::default() {
            members.extend(deps.iter().map(|dep| (*dep).to_owned()));
            continue;
        }
        let part = format!("{name}_relocate_{n}");
        let dep = match deps.as_slice() {
            [dep] => (*dep).to_owned(),
            deps => {
                outcome.declare_target(group(format!("{part}_deps"), strings(deps)));
                format!(":{part}_deps")
            }
        };
        let relocate = |name| relocate(name, dep, options, resources);
        if sole {
            let top = relocate(name);
            outcome.declare_target(DeclaredTarget { labels, doc, ..top });
            return Ok(outcome);
        }
        members.push(format!(":{part}"));
        outcome.declare_target(relocate(part));
    }
    let deps = match members.get("") {
        Some(deps) => strings(deps),
        None => map(members.iter().map(|(key, deps)| (*key, strings(deps)))),
    };
    let top = group(name, deps);
    outcome.declare_target(DeclaredTarget { labels, doc, ..top });
    Ok(outcome)
}

fn strings<S: ToString>(items: &[S]) -> Value {
    Value::List(items.iter().map(|s| Value::String(s.to_string())).collect())
}

fn map<K: ToString>(entries: impl IntoIterator<Item = (K, Value)>) -> Value {
    Value::Map(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    )
}

fn group(name: String, deps: Value) -> DeclaredTarget {
    DeclaredTarget {
        name,
        driver: plugingroup::DRIVER_NAME.to_string(),
        config: [("deps".to_string(), deps)].into(),
        ..Default::default()
    }
}

fn relocate(
    name: String,
    dep: String,
    options: Options,
    resources: Option<&Value>,
) -> DeclaredTarget {
    // By field, so an option added to the driver is forwarded or fails to
    // compile here.
    let Options {
        include,
        exclude,
        strip_prefix,
        prefix,
        rename,
    } = options;
    let patterns = |patterns: Vec<String>| (!patterns.is_empty()).then(|| strings(&patterns));
    let config = [
        ("dep", Some(Value::String(dep))),
        ("include", patterns(include)),
        ("exclude", patterns(exclude)),
        ("strip_prefix", strip_prefix.map(Value::String)),
        ("prefix", prefix.map(Value::String)),
        (
            "rename",
            match rename {
                Rename::None => None,
                Rename::Sole(dst) => Some(Value::String(dst)),
                Rename::Exact(paths) => {
                    let paths = paths.into_iter();
                    Some(map(paths.map(|(src, dst)| (src, Value::String(dst)))))
                }
            },
        ),
        ("resources", resources.cloned()),
    ]
    .into_iter()
    .filter_map(|(option, value)| Some((option.to_owned(), value?)))
    .collect();
    DeclaredTarget {
        name,
        driver: super::DRIVER_NAME.to_string(),
        config,
        ..Default::default()
    }
}

/// `options`, checked, with `{package}` replaced by `package`. A directory that
/// is then empty is not set. A pattern that is then empty is refused: without
/// it, an `include` would keep every file.
fn for_package(options: &Options, package: &str) -> anyhow::Result<Options> {
    let in_glob = escape_fs_literal(package);
    let patterns = |option: &str, patterns: &[String]| -> anyhow::Result<Vec<String>> {
        let mut replaced = patterns.to_vec();
        for pattern in &mut replaced {
            if pattern.contains(PLACEHOLDER) {
                let written = std::mem::take(pattern);
                *pattern = replace_package(&written, &in_glob);
                if pattern.is_empty() {
                    bail!(
                        "`{option}` {written:?} is empty for the root package, and a pattern \
                         matches files, not a directory: write `{PLACEHOLDER}/**`"
                    );
                }
                compile(option, std::slice::from_ref(pattern))?;
            }
        }
        Ok(replaced)
    };
    let path = |path: &str| replace_package(path, package);
    let dir = |dir: &Option<String>| dir.as_deref().map(path).filter(|dir| !dir.is_empty());
    let rename = match &options.rename {
        Rename::None => Rename::None,
        Rename::Sole(dst) => Rename::Sole(path(dst)),
        Rename::Exact(paths) => {
            let mut replaced = BTreeMap::new();
            for (src, dst) in paths {
                let src = path(src);
                if replaced.insert(src.clone(), path(dst)).is_some() {
                    bail!("`rename` has the key {src:?} twice");
                }
            }
            Rename::Exact(replaced)
        }
    };
    Options {
        include: patterns("include", &options.include)?,
        exclude: patterns("exclude", &options.exclude)?,
        strip_prefix: dir(&options.strip_prefix),
        prefix: dir(&options.prefix),
        rename,
    }
    .checked_paths()
}

/// `template` with each `{package}` replaced. An empty `package`, the root's,
/// takes a `/` beside it along: `etc/{package}/x` is `etc/x`.
fn replace_package(template: &str, package: &str) -> String {
    if !package.is_empty() {
        return template.replace(PLACEHOLDER, package);
    }
    template
        .split('/')
        .filter(|component| *component != PLACEHOLDER)
        .map(|component| component.replace(PLACEHOLDER, ""))
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hplugin::driver::{Driver as _, ParseRequest};
    use hplugin::provider::TargetSpec;

    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }

    fn list(items: &[&str]) -> Value {
        strings(items)
    }

    fn dict(entries: &[(&str, Value)]) -> Value {
        map(entries.iter().cloned())
    }

    fn call(pkg: &str, deps: Value, options: &[(&str, Value)]) -> anyhow::Result<FnOutcome> {
        // As the host calls it: an argument left out is there, as `None`.
        let mut named: HashMap<String, Value> = spec_params::<FilesArgs>()
            .iter()
            .map(|p| (p.name.to_string(), Value::Null()))
            .collect();
        named.insert("name".to_string(), s("etc"));
        named.insert("deps".to_string(), deps);
        named.extend(options.iter().map(|(k, v)| ((*k).to_string(), v.clone())));
        files(
            pkg,
            &FnArgs {
                positional: vec![],
                named,
            },
        )
    }

    /// What `call` in `//<pkg>` declares, `name` last. The host's own drivers
    /// must take every one of them.
    async fn declared_in(
        pkg: &str,
        deps: Value,
        options: &[(&str, Value)],
    ) -> Vec<(String, String, HashMap<String, Value>)> {
        let outcome = call(pkg, deps, options).expect("declared");
        assert_eq!(outcome.value(), &s(&format!("//{pkg}:etc")));
        let mut targets = Vec::new();
        for t in outcome.targets() {
            let req = ParseRequest {
                request_id: "test".to_string(),
                target_spec: Arc::new(TargetSpec {
                    addr: htaddr::parse_addr(&format!("//{pkg}:{}", t.name)).expect("addr"),
                    driver: t.driver.clone(),
                    config: t.config.clone(),
                    ..Default::default()
                }),
            };
            let ctoken = StdCancellationToken::new();
            match t.driver.as_str() {
                "relocate" => super::super::Driver.parse(req, &ctoken).await,
                "group" => plugingroup::Driver.parse(req, &ctoken).await,
                other => panic!("driver {other}"),
            }
            .expect("a config its driver takes");
            targets.push((t.name.clone(), t.driver.clone(), t.config.clone()));
        }
        targets
    }

    async fn declared(
        deps: Value,
        options: &[(&str, Value)],
    ) -> Vec<(String, String, HashMap<String, Value>)> {
        declared_in("pkg", deps, options).await
    }

    fn target(
        name: &str,
        driver: &str,
        config: &[(&str, Value)],
    ) -> (String, String, HashMap<String, Value>) {
        (
            name.to_string(),
            driver.to_string(),
            config
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )
    }

    /// The group `name` of `deps`.
    fn grouped(name: &str, deps: Value) -> (String, String, HashMap<String, Value>) {
        target(name, "group", &[("deps", deps)])
    }

    /// The `relocate` `name` of `dep`, with one option.
    fn moved(
        name: &str,
        dep: &str,
        option: &str,
        value: &str,
    ) -> (String, String, HashMap<String, Value>) {
        target(name, "relocate", &[("dep", s(dep)), (option, s(value))])
    }

    fn error(pkg: &str, deps: Value, options: &[(&str, Value)]) -> String {
        match call(pkg, deps, options) {
            Ok(_) => panic!("{options:?} must be refused"),
            Err(e) => format!("{e:#}"),
        }
    }

    /// The options `options` become for the one dep `dep`.
    fn expanded(dep: &str, options: &[(&str, Value)]) -> HashMap<String, Value> {
        let outcome = call("pkg", list(&[dep]), options).expect("declared");
        let [target] = outcome.targets() else {
            panic!("one dep is one target");
        };
        let mut config = target.config.clone();
        config.remove("dep");
        config
    }

    #[test]
    fn the_function_takes_named_arguments() {
        let functions = functions();
        let [files] = functions.as_slice() else {
            panic!("one function");
        };
        let named: Vec<&str> = files.signature.named.iter().map(|p| &*p.name).collect();
        assert_eq!(
            named,
            [
                "deps",
                "doc",
                "exclude",
                "include",
                "labels",
                "name",
                "prefix",
                "rename",
                "resources",
                "strip_prefix"
            ]
        );
    }

    /// One dep is relocated itself; several are through a group, references as
    /// they were written.
    #[tokio::test]
    async fn a_list_is_one_relocate() {
        let prefix = [("prefix", s("lib"))];
        for deps in [
            list(&["//a:t|x[*.so]"]),
            s("//a:t|x[*.so]"),
            dict(&[("", list(&["//a:t|x[*.so]"]))]),
        ] {
            assert_eq!(
                declared(deps, &prefix).await,
                [moved("etc", "//a:t|x[*.so]", "prefix", "lib")]
            );
        }
        for pkg in ["pkg", ""] {
            let deps = list(&["//b:t|x[*.so]", ":t", "//@heph/fs:glob@p=conf/*", "//b:t"]);
            assert_eq!(
                declared_in(pkg, deps.clone(), &prefix).await,
                [
                    grouped("etc_relocate_0_deps", deps),
                    moved("etc", ":etc_relocate_0_deps", "prefix", "lib"),
                ]
            );
        }
    }

    #[tokio::test]
    async fn a_dict_is_a_relocate_per_name() {
        assert_eq!(
            declared(
                dict(&[("z", list(&["//a:t", "//b:t"])), ("lib", list(&["//a:t"]))]),
                &[("prefix", s("lib"))]
            )
            .await,
            [
                moved("etc_relocate_0", "//a:t", "prefix", "lib"),
                grouped("etc_relocate_1_deps", list(&["//a:t", "//b:t"])),
                moved("etc_relocate_1", ":etc_relocate_1_deps", "prefix", "lib"),
                grouped(
                    "etc",
                    dict(&[
                        ("lib", list(&[":etc_relocate_0"])),
                        ("z", list(&[":etc_relocate_1"])),
                    ])
                ),
            ]
        );
        // One name needs the group too, for `:etc|lib` to work.
        assert_eq!(
            declared(dict(&[("lib", s(":t"))]), &[("prefix", s("lib"))]).await,
            [
                moved("etc_relocate_0", ":t", "prefix", "lib"),
                grouped("etc", dict(&[("lib", list(&[":etc_relocate_0"]))])),
            ]
        );
    }

    #[tokio::test]
    async fn package_makes_a_relocate_per_package() {
        let prefix = [("prefix", s("etc/{package}"))];
        // One package is one relocate, called from the root too.
        assert_eq!(
            declared_in("", list(&["//a:t", "./a:u"]), &prefix).await,
            [
                grouped("etc_relocate_0_deps", list(&["//a:t", "./a:u"])),
                moved("etc", ":etc_relocate_0_deps", "prefix", "etc/a"),
            ]
        );
        assert_eq!(
            declared(list(&[":own", "//b/c:t|x", "//a:t", "//b/c:u"]), &prefix).await,
            [
                moved("etc_relocate_0", "//a:t", "prefix", "etc/a"),
                grouped("etc_relocate_1_deps", list(&["//b/c:t|x", "//b/c:u"])),
                moved(
                    "etc_relocate_1",
                    ":etc_relocate_1_deps",
                    "prefix",
                    "etc/b/c"
                ),
                moved("etc_relocate_2", ":own", "prefix", "etc/pkg"),
                grouped(
                    "etc",
                    list(&[":etc_relocate_0", ":etc_relocate_1", ":etc_relocate_2"])
                ),
            ]
        );
        // In a dict, per name and package.
        assert_eq!(
            declared(
                dict(&[("y", list(&["//b:t", "//a:t"])), ("x", list(&["//a:t"]))]),
                &prefix
            )
            .await,
            [
                moved("etc_relocate_0", "//a:t", "prefix", "etc/a"),
                moved("etc_relocate_1", "//a:t", "prefix", "etc/a"),
                moved("etc_relocate_2", "//b:t", "prefix", "etc/b"),
                grouped(
                    "etc",
                    dict(&[
                        ("x", list(&[":etc_relocate_0"])),
                        ("y", list(&[":etc_relocate_1", ":etc_relocate_2"])),
                    ])
                ),
            ]
        );
    }

    /// Every `relocate` has the options that need no package, and `resources`.
    #[tokio::test]
    async fn every_relocate_has_the_options() {
        let shared = [
            ("exclude", list(&["**/*.md"])),
            ("resources", dict(&[("cpu", Value::Int(1))])),
        ];
        let mut options = shared.to_vec();
        options.push(("strip_prefix", s("{package}/out")));
        let targets = declared(list(&["//a:t", "//b:t"]), &options).await;
        for (target, package) in targets.iter().zip(["a", "b"]) {
            for (option, value) in &shared {
                assert_eq!(target.2.get(*option), Some(value), "{option}");
            }
            assert_eq!(target.2["strip_prefix"], s(&format!("{package}/out")));
        }
    }

    /// The dict arrives as a `HashMap`, so its order is random.
    #[tokio::test]
    async fn what_is_declared_does_not_depend_on_map_order() {
        let names = ["h", "c", "a", "j", "e", "b", "i", "d", "g", "f"];
        let deps = || {
            let mut entries = names.map(|n| (n, list(&["//b:t", "//a:t"]))).to_vec();
            entries.push(("k", list(&["//a:t", "//a:u"])));
            dict(&entries)
        };
        let options = [("prefix", s("{package}"))];
        let first = declared(deps(), &options).await;
        for _ in 0..8 {
            assert_eq!(declared(deps(), &options).await, first);
        }
        let mut distinct: Vec<&String> = first.iter().map(|(name, _, _)| name).collect();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), first.len());
    }

    #[test]
    fn labels_and_doc_are_those_of_name_alone() {
        for (deps, count) in [
            (list(&["//a:t"]), 1),
            (list(&["//a:t", "//b:t"]), 2),
            (dict(&[("x", list(&["//a:t", "//b:t"]))]), 3),
        ] {
            for (labels, want) in [(s("a"), vec!["a"]), (list(&["a", "b"]), vec!["a", "b"])] {
                let options = [("prefix", s("x")), ("labels", labels), ("doc", s("Conf."))];
                let outcome = call("pkg", deps.clone(), &options).expect("declared");
                assert_eq!(outcome.targets().len(), count);
                for t in outcome.targets() {
                    let (labels, doc) = match t.name == "etc" {
                        true => (want.clone(), Some("Conf.")),
                        false => (vec![], None),
                    };
                    assert_eq!(t.labels, labels, "{}", t.name);
                    assert_eq!(t.doc.as_deref(), doc, "{}", t.name);
                }
            }
        }
    }

    /// A `rename` is of one set of files, however many deps make it.
    #[tokio::test]
    async fn rename_places_the_files_of_one_set() {
        let paths = dict(&[("a/x", s("x")), ("b/x", s("y"))]);
        for rename in [s("bin/x"), paths] {
            let targets = declared(list(&["//a:t", "//b:t"]), &[("rename", rename.clone())]).await;
            assert_eq!(targets.last().expect("etc").2["rename"], rename);
        }
        for (deps, rename) in [
            (list(&["//a:t", "//b:t"]), "{package}/x"),
            (dict(&[("x", s("//a:t")), ("y", s("//a:t"))]), "x"),
        ] {
            let err = error("pkg", deps, &[("rename", s(rename))]);
            for part in [
                "`rename` places the files of one set, and `deps` makes 2",
                "Call the function once for each, or give a list and write the package out",
            ] {
                assert!(err.contains(part), "{part} is not in: {err}");
            }
        }
    }

    /// The package of a `glob()` is not where its files are.
    #[test]
    fn package_of_a_builtin_dep_is_refused() {
        for dep in ["//@heph/fs:glob@p=conf/*", "//@heph/bin:sh"] {
            for deps in [list(&["//a:t", dep]), dict(&[("x", list(&[dep]))])] {
                let err = error("pkg", deps, &[("include", s("{package}/*"))]);
                for part in [
                    "`include` \"{package}/*\"",
                    dep,
                    "Write the package out instead of `{package}`",
                ] {
                    assert!(err.contains(part), "{part} is not in: {err}");
                }
            }
        }
        // By component: this one is the user's.
        let options = [("prefix", s("{package}"))];
        assert_eq!(
            expanded("//@hephaestus/x:t", &options)["prefix"],
            s("@hephaestus/x")
        );
    }

    #[test]
    fn package_is_replaced_in_every_path() {
        for (dep, options, want) in [
            // The reference as written, relative ones from the calling package.
            (
                "../x/y:t",
                [("prefix", s("{package}"))],
                [("prefix", s("x/y"))],
            ),
            (
                "./y:t",
                [("prefix", s("{package}"))],
                [("prefix", s("pkg/y"))],
            ),
            (
                "//a:t@p=//b:u",
                [("strip_prefix", s("{package}/{package}-{package}"))],
                [("strip_prefix", s("a/a-a"))],
            ),
            (
                "//a/b:t",
                [("include", list(&["{package}/*.{so,a}", "{{package},x}/y"]))],
                [("include", list(&["a/b/*.{so,a}", "{a/b,x}/y"]))],
            ),
            (
                "//a:t",
                [("exclude", list(&["**/{package}"]))],
                [("exclude", list(&["**/a"]))],
            ),
            (
                "//a:t",
                [("rename", s("bin/{package}"))],
                [("rename", s("bin/a"))],
            ),
            (
                "//a:t",
                [("rename", dict(&[("{package}/x", s("{package}.d/x"))]))],
                [("rename", dict(&[("a/x", s("a.d/x"))]))],
            ),
            // The root package takes one slash with it.
            (
                "//:t",
                [("prefix", s("etc/{package}/x"))],
                [("prefix", s("etc/x"))],
            ),
            ("//:t", [("prefix", s("{package}/x"))], [("prefix", s("x"))]),
            (
                "//:t",
                [("prefix", s("etc/{package}"))],
                [("prefix", s("etc"))],
            ),
            (
                "//:t",
                [("prefix", s("./{package}//x-{package}/"))],
                [("prefix", s("x-"))],
            ),
            (
                "//:t",
                [("include", list(&["{package}/**/*.so"]))],
                [("include", list(&["**/*.so"]))],
            ),
            (
                "//:t",
                [("rename", dict(&[("{package}/x", s("d/{package}/x"))]))],
                [("rename", dict(&[("x", s("d/x"))]))],
            ),
            // Not the placeholder.
            (
                "//a:t",
                [(
                    "include",
                    list(&["{package,x}/y", "{packages}/y", "package/y"]),
                )],
                [(
                    "include",
                    list(&["{package,x}/y", "{packages}/y", "package/y"]),
                )],
            ),
            (
                "//a:t",
                [("prefix", s("{Package}/{ package }/package"))],
                [("prefix", s("{Package}/{ package }/package"))],
            ),
            // A path is no pattern: nothing in it is escaped.
            (
                "//app/[slug]:t",
                [("prefix", s("{package}"))],
                [("prefix", s("app/[slug]"))],
            ),
        ] {
            let want = want.map(|(k, v)| (k.to_string(), v)).into();
            assert_eq!(expanded(dep, &options), want, "{dep} {options:?}");
        }
    }

    /// Whatever a package is called, a pattern takes it literally.
    #[test]
    fn a_package_in_a_pattern_is_literal() {
        for package in [
            "app/[slug]",
            "a{b,c}",
            "a{package}",
            "w*?",
            "<x:1,2>",
            "(?i)a",
            "$a",
            "[!a-c]",
        ] {
            let pattern = replace_package("{package}/*.txt", &escape_fs_literal(package));
            let glob = wax::Glob::new(&pattern).expect(package);
            let matches = |path: &str| wax::Program::is_match(&glob, path);
            assert!(matches(&format!("{package}/x.txt")), "{pattern}");
            for other in ["app/s/x.txt", "ab/x.txt", "w1/x.txt", "A/x.txt", "d/x.txt"] {
                assert!(!matches(other), "{pattern} matches {other}");
            }
        }
        assert_eq!(
            expanded("//app/[slug]:t", &[("include", s("{package}/*"))])["include"],
            list(&["app/\\[slug\\]/*"])
        );
        // No glob can hold a backslash: refused, never an escape of what
        // follows it.
        for dep in ["//back\\slash:t", "//end\\:t", "//a\\[b:t"] {
            let err = error("pkg", list(&[dep]), &[("include", s("{package}*"))]);
            assert!(err.contains("invalid glob pattern"), "{err}");
        }
    }

    /// Deps that no option is left for are members themselves.
    #[tokio::test]
    async fn deps_with_nothing_to_move_are_members_themselves() {
        for option in ["strip_prefix", "prefix"] {
            let options = [(option, s("{package}"))];
            let members = |deps: &[&str]| grouped("etc", list(deps));
            assert_eq!(
                declared(list(&["//:t|x", "//a:t", "//:u"]), &options)
                    .await
                    .last(),
                Some(&members(&["//:t|x", "//:u", ":etc_relocate_1"])),
                "{option}"
            );
            assert_eq!(
                declared(list(&["//:t", "//:u"]), &options).await,
                [members(&["//:t", "//:u"])],
                "{option}"
            );
        }
        // Another option still applies.
        assert_eq!(
            expanded(
                "//:t",
                &[("strip_prefix", s("{package}")), ("prefix", s("lib"))]
            ),
            [("prefix".to_string(), s("lib"))].into()
        );
    }

    #[test]
    fn a_bad_call_is_refused() {
        let two = || list(&["//a:t", "//b:t"]);
        let prefix = || ("prefix", s("x"));
        for (deps, options, want) in [
            (list(&[]), vec![prefix()], "`deps` is empty"),
            (dict(&[]), vec![prefix()], "`deps` is empty"),
            (
                dict(&[("a", list(&["//a:t"])), ("b", list(&[]))]),
                vec![prefix()],
                "deps[\"b\"] is empty",
            ),
            (
                dict(&[("a|b", list(&["//a:t"]))]),
                vec![prefix()],
                "dep name \"a|b\" cannot be selected",
            ),
            (list(&["t"]), vec![prefix()], "`deps`: parsing \"t\""),
            (two(), vec![], "no option is set"),
            (two(), vec![("include", list(&[]))], "no option is set"),
            (two(), vec![("rename", dict(&[]))], "no option is set"),
            (
                two(),
                vec![("prefix", s("../{package}"))],
                "`prefix` \"../{package}\" is no path in a sandbox: it has a `..`",
            ),
            (two(), vec![("strip_prefix", s("/x"))], "it is absolute"),
            (two(), vec![("prefix", s(""))], "it is empty"),
            (two(), vec![("include", s("{package"))], "invalid glob"),
            (
                list(&["//a:t"]),
                vec![("rename", s("x")), prefix()],
                "cannot be set with it",
            ),
            // A file needs a path, so this is no option left unset.
            (
                list(&["//:t"]),
                vec![("rename", s("{package}"))],
                "for the deps of package \"\": `rename` \"\" is no path",
            ),
            // Nor is a pattern: without it, `include` would keep every file.
            (
                list(&["//a:t", "//:t"]),
                vec![("include", s("{package}")), prefix()],
                "`include` \"{package}\" is empty for the root package",
            ),
            (
                list(&["//:t"]),
                vec![("exclude", list(&["**/*.md", "{package}/"])), prefix()],
                "`exclude` \"{package}/\" is empty for the root package",
            ),
            (
                list(&["//a:t"]),
                vec![("rename", dict(&[("a/x", s("x")), ("{package}/x", s("y"))]))],
                "`rename` has the key \"a/x\" twice",
            ),
            (two(), vec![("name", s("a:b")), prefix()], "`name`"),
            (two(), vec![("resources", s("1")), prefix()], "resources"),
        ] {
            let err = error("pkg", deps, &options);
            assert!(err.contains(want), "{options:?}: {want} is not in {err}");
        }
    }
}
