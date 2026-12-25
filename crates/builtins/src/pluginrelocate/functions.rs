//! `heph.relocate.files(...)`: the files of many deps at other paths, under one
//! name.
//!
//! It declares a `relocate` per dep and a `group` of them, what a BUILD file
//! would write by hand. `{package}` stands for each dep's own package, spelled
//! out in what is declared, so the driver never sees it: where it puts a file
//! stays a function of the paths and the options alone.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use anyhow::{Context as _, bail};
use async_trait::async_trait;
use hcore::htvalue::Value;
use hcore::htvalue::signature::{FnSignature, ParamType};
use hmodel::htaddr::{self, Addr};
use hmodel::htpkg::PkgBuf;
use hplugin::driver::{Resources, TargetAddr};
use hplugin::function::{
    DeclaredTarget, FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef, spec_params,
    spec_params_doc,
};
use hplugin::htspec::Spec;

use super::mapping::Options;
use super::rename::Rename;
use crate::plugingroup::{self, GroupDeps};

/// Stands for the package of each dep.
pub(super) const PLACEHOLDER: &str = "{package}";

/// The arguments of `files`. The function's signature and its hover doc derive
/// from this struct.
#[derive(Spec)]
struct FilesArgs {
    /// The target name; the function returns `//<pkg>:<name>`.
    #[spec(required)]
    name: String,
    /// The targets whose files get new paths: a list, or a dict naming them
    /// (`{"lib": [...]}`) so that `:<name>|lib` takes one name's.
    #[spec(required)]
    deps: HashMap<String, Vec<String>>,
    /// Glob patterns of the files to keep, matched against each path from the
    /// workspace root. Each must match a file of every dep.
    include: Vec<String>,
    /// Glob patterns of the files to leave out, applied after `include`.
    exclude: Vec<String>,
    /// Leading directory removed from each path (`{package}/out`).
    #[spec(ty = ParamType::String)]
    strip_prefix: Option<String>,
    /// Directory the files are put under, after `strip_prefix`
    /// (`etc/{package}`).
    #[spec(ty = ParamType::String)]
    prefix: Option<String>,
    /// With one dep only: the new path of its one file that is left, or a dict
    /// of exact paths to new ones.
    rename: Rename,
    /// What each `relocate` reserves while it runs. Default: nothing.
    resources: Resources,
}

/// The functions of the `relocate` plugin.
pub fn functions() -> Vec<PluginFnDef> {
    let mut named = spec_params::<FilesArgs>();
    named.sort_by_key(|p| p.name);
    vec![PluginFnDef {
        name: "files".to_string(),
        signature: FnSignature {
            positional: vec![],
            named,
            variadic: None,
            returns: ParamType::String,
        },
        doc: format!(
            "Give the files of many targets new paths, without copying them: declares a \
             `relocate` per dep and a `group` called `name` of them; returns its address. \
             `{PLACEHOLDER}` in a path option is the package of each dep.\n\n{}",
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
    let members = deps
        .iter()
        .map(|(key, dep)| {
            let addr = TargetAddr::parse(dep, &base)
                .with_context(|| format!("`deps`: parsing {dep:?}"))?;
            Ok((key, dep, addr))
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let Some((first_key, first_dep, first)) = members.first() else {
        bail!("`deps` is empty: it needs at least one dep");
    };
    let named = !first_key.is_empty();
    let distinct = members
        .iter()
        .map(|(_, _, addr)| addr)
        .collect::<HashSet<_>>()
        .len();
    if distinct > 1 && options.rename != Rename::None {
        bail!(
            "`rename` places the files of one dep, and `deps` has {distinct}: give the one it is \
             for a target of its own (driver = \"relocate\"), and put that in a `group` with this \
             one"
        );
    }

    let mut outcome = FnOutcome::from(Value::String(format!("//{pkg}:{name}")));
    if distinct == 1
        && !named
        && let Some(options) = for_dep(&options, first_dep, first)?
    {
        outcome.declare_target(relocate(name, first_dep, options, resources));
        return Ok(outcome);
    }

    // One `relocate` per dep, however often it is listed: two would put each
    // of its files on one path twice, from two producers.
    let mut declared: HashMap<&TargetAddr, String> = HashMap::new();
    let mut grouped: BTreeMap<&str, Vec<Value>> = BTreeMap::new();
    for (key, dep, addr) in &members {
        let member = match declared.get(addr) {
            Some(member) => member.clone(),
            None => {
                let member = match for_dep(&options, dep, addr)? {
                    Some(options) => {
                        let target = member_name(&name, declared.len(), &addr.r#ref);
                        let member = format!(":{target}");
                        outcome.declare_target(relocate(target, dep, options, resources));
                        member
                    }
                    None => (*dep).to_owned(),
                };
                declared.insert(addr, member.clone());
                member
            }
        };
        grouped.entry(key).or_default().push(Value::String(member));
    }
    let deps = if named {
        Value::Map(
            grouped
                .into_iter()
                .map(|(key, members)| (key.to_owned(), Value::List(members)))
                .collect(),
        )
    } else {
        Value::List(grouped.into_values().flatten().collect())
    };
    outcome.declare_target(DeclaredTarget {
        name,
        driver: plugingroup::DRIVER_NAME.to_string(),
        config: [("deps".to_string(), deps)].into(),
        ..Default::default()
    });
    Ok(outcome)
}

/// The name of the `relocate` of the `n`th distinct dep, `dep`:
/// `etc_relocate_0_app_conf` for `//app:conf`. The number alone keeps two of
/// them apart; the rest is for the reader, with what a name or a reference to
/// it could not hold (`/`, `[`) replaced.
fn member_name(name: &str, n: usize, dep: &Addr) -> String {
    let mut member = format!("{name}_relocate_{n}");
    for part in dep
        .package
        .as_str()
        .split('/')
        .chain([dep.name.as_str()])
        .filter(|part| !part.is_empty())
    {
        member.push('_');
        member.extend(part.chars().map(|c| match c {
            '-' | '.' | '_' => c,
            c if c.is_alphanumeric() => c,
            _ => '_',
        }));
    }
    member
}

fn relocate(
    name: String,
    dep: &str,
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
    let patterns = |patterns: Vec<String>| {
        (!patterns.is_empty())
            .then(|| Value::List(patterns.into_iter().map(Value::String).collect()))
    };
    let config = [
        ("dep", Some(Value::String(dep.to_owned()))),
        ("include", patterns(include)),
        ("exclude", patterns(exclude)),
        ("strip_prefix", strip_prefix.map(Value::String)),
        ("prefix", prefix.map(Value::String)),
        (
            "rename",
            match rename {
                Rename::None => None,
                Rename::Sole(dst) => Some(Value::String(dst)),
                Rename::Exact(map) => Some(Value::Map(
                    map.into_iter()
                        .map(|(src, dst)| (src, Value::String(dst)))
                        .collect(),
                )),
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

/// `options` with `{package}` replaced by the package of `dep`, at `addr`.
/// `None` when that leaves none set: the dep's files stay where they are.
fn for_dep(options: &Options, dep: &str, addr: &TargetAddr) -> anyhow::Result<Option<Options>> {
    let package = addr.r#ref.package.as_str();
    let in_glob = escape_glob(package);
    let patterns = |patterns: &[String]| -> Vec<String> {
        patterns
            .iter()
            .filter(|p| !(package.is_empty() && *p == PLACEHOLDER))
            .map(|p| replace_package(p, &in_glob))
            .collect()
    };
    let path = |path: &str| replace_package(path, package);
    let dir = |dir: &Option<String>| dir.as_deref().map(path).filter(|dir| !dir.is_empty());
    let replaced = || {
        let rename = match &options.rename {
            Rename::None => Rename::None,
            Rename::Sole(dst) => Rename::Sole(path(dst)),
            Rename::Exact(map) => {
                let mut replaced = BTreeMap::new();
                for (src, dst) in map {
                    let src = path(src);
                    if replaced.contains_key(&src) {
                        bail!("`rename` has the key {src:?} twice");
                    }
                    replaced.insert(src, path(dst));
                }
                Rename::Exact(replaced)
            }
        };
        let replaced = Options {
            include: patterns(&options.include),
            exclude: patterns(&options.exclude),
            strip_prefix: dir(&options.strip_prefix),
            prefix: dir(&options.prefix),
            rename,
        };
        if replaced == Options::default() {
            return Ok(None);
        }
        replaced.checked().map(Some)
    };
    replaced().with_context(|| format!("for {dep:?}, whose `{PLACEHOLDER}` is {package:?}"))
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

/// `literal` as a glob that matches it alone: a package may be `app/[slug]`.
///
/// `wax::escape`, but for a backslash: a glob cannot hold one, and left alone
/// it would escape what follows. Doubled, it makes the pattern an invalid one.
fn escape_glob(literal: &str) -> String {
    let mut escaped = String::with_capacity(literal.len());
    for c in literal.chars() {
        if c == '\\' || wax::is_meta_character(c) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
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
        Value::List(items.iter().map(|v| s(v)).collect())
    }

    fn dict(entries: &[(&str, Value)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
        )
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

    /// What `call` in `//pkg` declares: each target's name, driver and config.
    /// The host's own drivers must take every one of them.
    async fn declared(
        deps: Value,
        options: &[(&str, Value)],
    ) -> Vec<(String, String, HashMap<String, Value>)> {
        let outcome = call("pkg", deps, options).expect("declared");
        assert_eq!(outcome.value(), &s("//pkg:etc"));
        let mut targets = Vec::new();
        for t in outcome.targets() {
            let req = ParseRequest {
                request_id: "test".to_string(),
                target_spec: Arc::new(TargetSpec {
                    addr: htaddr::parse_addr(&format!("//pkg:{}", t.name)).expect("addr"),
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

    #[tokio::test]
    async fn a_relocate_per_dep_and_a_group_of_them() {
        let resources = dict(&[("cpu", Value::Int(1))]);
        assert_eq!(
            declared(
                list(&["//a:cfg", "//b/c:cfg|x[*.yml]", ":own"]),
                &[
                    ("strip_prefix", s("{package}/out")),
                    ("prefix", s("etc/{package}")),
                    ("exclude", s("**/*.md")),
                    ("resources", resources.clone()),
                ],
            )
            .await,
            [
                ("//a:cfg", "etc_relocate_0_a_cfg", "a"),
                ("//b/c:cfg|x[*.yml]", "etc_relocate_1_b_c_cfg", "b/c"),
                (":own", "etc_relocate_2_pkg_own", "pkg"),
            ]
            .map(|(dep, name, package)| target(
                name,
                "relocate",
                &[
                    ("dep", s(dep)),
                    ("exclude", list(&["**/*.md"])),
                    ("strip_prefix", s(&format!("{package}/out"))),
                    ("prefix", s(&format!("etc/{package}"))),
                    ("resources", resources.clone()),
                ]
            ))
            .into_iter()
            .chain([target(
                "etc",
                "group",
                &[(
                    "deps",
                    list(&[
                        ":etc_relocate_0_a_cfg",
                        ":etc_relocate_1_b_c_cfg",
                        ":etc_relocate_2_pkg_own",
                    ])
                )]
            )])
            .collect::<Vec<_>>()
        );
    }

    /// One dep needs no group, however often and however it is written; under a
    /// name it does, for `:etc|lib` to work.
    #[tokio::test]
    async fn one_dep_is_one_relocate() {
        let prefix = [("prefix", s("lib"))];
        for deps in [
            list(&["//pkg:t"]),
            s("//pkg:t"),
            list(&["//pkg:t", ":t"]),
            dict(&[("", list(&["//pkg:t"]))]),
        ] {
            assert_eq!(
                declared(deps, &prefix).await,
                [target(
                    "etc",
                    "relocate",
                    &[("dep", s("//pkg:t")), ("prefix", s("lib"))]
                )]
            );
        }
        assert_eq!(
            declared(dict(&[("lib", list(&[":t"]))]), &prefix).await,
            [
                target(
                    "etc_relocate_0_pkg_t",
                    "relocate",
                    &[("dep", s(":t")), ("prefix", s("lib"))]
                ),
                target(
                    "etc",
                    "group",
                    &[("deps", dict(&[("lib", list(&[":etc_relocate_0_pkg_t"]))]))]
                ),
            ]
        );
    }

    /// By name, whatever the map's order; a dep under two names is one
    /// `relocate`, and names that look alike do not clash.
    #[tokio::test]
    async fn named_deps_keep_their_names() {
        let targets = declared(
            dict(&[
                ("z", list(&["//a:t", "//a:t|x"])),
                ("lib", list(&["//b:t", "//a:t"])),
            ]),
            &[("prefix", s("lib"))],
        )
        .await;
        let names: Vec<&str> = targets.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "etc_relocate_0_b_t",
                "etc_relocate_1_a_t",
                "etc_relocate_2_a_t",
                "etc"
            ]
        );
        assert_eq!(
            targets.last().expect("the group").2["deps"],
            dict(&[
                ("lib", list(&[":etc_relocate_0_b_t", ":etc_relocate_1_a_t"])),
                ("z", list(&[":etc_relocate_1_a_t", ":etc_relocate_2_a_t"])),
            ])
        );
    }

    /// A dep's name may hold what a reference to the declared target could not.
    #[tokio::test]
    async fn a_generated_name_is_one_a_reference_can_hold() {
        let targets = declared(
            list(&["//a:b[x][y]", "//a:é-1.so", "//@heph/fs:file@f=a/b.txt"]),
            &[("prefix", s("lib"))],
        )
        .await;
        let names: Vec<&str> = targets.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(
            names,
            [
                "etc_relocate_0_a_b_x_",
                "etc_relocate_1_a_é-1.so",
                "etc_relocate_2__heph_fs_file",
                "etc"
            ]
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
            let pattern = replace_package("{package}/*.txt", &escape_glob(package));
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

    /// A dep that no option is left for is a member itself.
    #[tokio::test]
    async fn a_dep_with_nothing_to_move_is_a_member_itself() {
        for option in ["strip_prefix", "prefix", "include", "exclude"] {
            let options = [(option, s("{package}"))];
            assert_eq!(
                declared(list(&["//:t|x", "//a:t"]), &options).await.last(),
                Some(&target(
                    "etc",
                    "group",
                    &[("deps", list(&["//:t|x", ":etc_relocate_1_a_t"]))]
                )),
                "{option}"
            );
            assert_eq!(
                declared(list(&["//:t"]), &options).await,
                [target("etc", "group", &[("deps", list(&["//:t"]))])],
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
                vec![("rename", s("bin/x"))],
                "`rename` places the files of one dep, and `deps` has 2",
            ),
            (
                two(),
                vec![("rename", dict(&[("a/x", s("x"))]))],
                "a target of its own (driver = \"relocate\")",
            ),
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
                "for \"//:t\", whose `{package}` is \"\": `rename` \"\" is no path",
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
