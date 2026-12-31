//! The `group` driver: one name for other targets' outputs.
//!
//! A group only collects. It is `transparent`: the engine splices its members
//! straight into each consumer's input list, so it never executes and has no
//! artifact of its own. Giving files other paths is the `relocate` driver's
//! ([`pluginrelocate`](crate::pluginrelocate)).

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hasync::Cancellable;
use hcore::htvalue::Value;
use hplugin::driver::TargetAddr;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse,
    targetdef::{Input, InputMode, InputOrigin, TargetDef},
};
use hplugin::htspec::Spec;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "group";

/// What the def hash holds, bumped when that changes.
///
/// Version 2 does not hold the deps' addresses.
const DEF_FORMAT: &[u8] = b"group-def-v2\0";

/// Options of `relocate` that an older BUILD file may set on a group. The
/// driver knows them only to point to `relocate`. They are not in the schema.
const MOVED_OPTIONS: [&str; 5] = ["include", "exclude", "strip_prefix", "prefix", "rename"];

/// `config` without the options that a group refuses, where they are set to
/// nothing (`prefix = None`, `include = []`). A macro that passes every option
/// through sets the ones it does not use to nothing.
fn without_unset(mut config: HashMap<String, Value>) -> HashMap<String, Value> {
    config.retain(|option, value| {
        let empty = match value {
            Value::Null() => true,
            Value::String(s) => s.is_empty(),
            Value::List(l) => l.is_empty(),
            Value::Map(m) => m.is_empty(),
            // A template holds a reference, so it is never empty.
            Value::Bool(_)
            | Value::Int(_)
            | Value::Uint(_)
            | Value::Float(_)
            | Value::Template(_) => false,
        };
        !(empty && (option == "resources" || MOVED_OPTIONS.contains(&option.as_str())))
    });
    config
}

/// Config for a `group` target. `#[derive(Spec)]` provides the parser and the
/// LSP schema.
#[derive(Spec)]
struct GroupSpec {
    /// Target addresses this group aggregates; the group re-exports their outputs.
    /// A list, or a dict naming them (`{"lib": [...], "data": [...]}`) so a
    /// consumer takes one name's deps with `:group|lib`. A name with no deps is
    /// refused.
    deps: HashMap<String, Vec<String>>,
}

/// A group's deps in the order it emits them: by name, then by position. A
/// list is parsed under the empty name, so an unnamed group is the one entry
/// `""` and keeps its list order.
#[derive(Debug)]
pub(crate) struct GroupDeps {
    by_name: std::collections::BTreeMap<String, Vec<String>>,
}

/// What a dep name may not contain: it is written after `|` in a consumer's
/// reference, so it must parse back as that selector alone.
fn unselectable(c: char) -> bool {
    matches!(c, '|' | '[' | ']' | ':' | '/') || c.is_whitespace()
}

impl GroupDeps {
    pub(crate) fn new(deps: HashMap<String, Vec<String>>) -> anyhow::Result<Self> {
        // Sorted here, never in map order: the names reach the def hash and
        // the order inputs are emitted in.
        let by_name: std::collections::BTreeMap<String, Vec<String>> = deps.into_iter().collect();
        if by_name.len() > 1 && by_name.contains_key("") {
            let named: Vec<&str> = by_name
                .keys()
                .filter(|k| !k.is_empty())
                .map(String::as_str)
                .collect();
            anyhow::bail!(
                "`deps` mixes unnamed deps (the \"\" key) with named ones [{}]: name every dep, \
                 or use a list",
                named.join(", ")
            );
        }
        for name in by_name.keys() {
            if name.contains(unselectable) {
                anyhow::bail!(
                    "dep name {name:?} cannot be selected as `|{name}`: a name may not contain \
                     `|`, `[`, `]`, `:`, `/` or whitespace"
                );
            }
        }
        Ok(Self { by_name })
    }

    /// The first name, in name order, whose list is empty. A group's names
    /// are its inputs' names, so one with no deps would name nothing `|x`
    /// could select. The list form (`""`) may be empty.
    pub(crate) fn empty_name(&self) -> Option<&str> {
        self.by_name
            .iter()
            .find(|(name, deps)| !name.is_empty() && deps.is_empty())
            .map(|(name, _)| name.as_str())
    }

    /// `(name, dep)` in emitted order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.by_name
            .iter()
            .flat_map(|(name, deps)| deps.iter().map(move |d| (name.as_str(), d.as_str())))
    }

    /// Folds the names into the def hash, each with how many deps it holds,
    /// so `{"a":[x,y],"b":[z]}` and `{"a":[x],"b":[y,z]}` differ. A list is
    /// the one name `""`.
    ///
    /// It does not hold which deps they are. A group has no key of its own: its
    /// members are its consumers' inputs.
    fn hash_shape(&self, h: &mut Xxh3) {
        let len = |n: usize| (n as u64).to_le_bytes();
        h.update(&len(self.by_name.len()));
        for (name, deps) in &self.by_name {
            h.update(&len(name.len()));
            h.update(name.as_bytes());
            h.update(&len(deps.len()));
        }
    }
}

#[derive(serde::Serialize)]
struct GroupDef {}

pub struct Driver;

#[async_trait]
impl hplugin::driver::Driver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: DRIVER_NAME.to_string(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        GroupSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = &req.target_spec.addr;
        let config = without_unset(req.target_spec.config.clone());
        if config.contains_key("resources") {
            anyhow::bail!(
                "{addr}: `group` has no `resources`: a group never runs, so it reserves \
                 nothing. Drop it."
            );
        }
        if let Some(option) = MOVED_OPTIONS.iter().find(|o| config.contains_key(**o)) {
            anyhow::bail!(
                "{addr}: `group` only collects deps; it has no `{option}`. Use \
                 driver = \"relocate\" for one dep, or heph.relocate.files(...) for several, and \
                 write paths from the workspace root: see \"Upgrading\" in docs/GROUP.md."
            );
        }
        let spec = GroupSpec::from(&config).context("parse group config")?;
        let deps = GroupDeps::new(spec.deps).context("group config: `deps`")?;
        if let Some(name) = deps.empty_name() {
            anyhow::bail!(
                "{addr}: deps[{name:?}] is empty; a named dep list needs at least one dep (drop \
                 the name)"
            );
        }

        let inputs = deps
            .iter()
            .map(|(name, addr_str)| -> anyhow::Result<Input> {
                let r#ref = TargetAddr::parse(addr_str, &addr.package)
                    .with_context(|| format!("parsing group dep '{addr_str}'"))?;
                Ok(Input {
                    r#ref,
                    mode: InputMode::Standard,
                    // Reaches no key: a group never runs, and its members take
                    // the consumer's id.
                    origin_id: format!("dep|{name}"),
                    annotations: BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                    origin: InputOrigin::Deps,
                    dep_name: name.to_owned(),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let mut h = Xxh3::new();
        h.update(DEF_FORMAT);
        deps.hash_shape(&mut h);
        let hash = format!("{:016x}", h.digest()).into_bytes();

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(GroupDef {}),
                inputs,
                hash,
                transparent: true,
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

    /// A consumer of a group is a consumer of its members.
    fn forwards_transitive(&self) -> bool {
        true
    }

    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!(
            "{}: a group never runs; its members are inlined into its consumers",
            req.target.addr
        )
    }

    async fn run_shell<'a, 'io>(
        &self,
        _req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        anyhow::bail!("run_shell not implemented for group driver")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::Driver as EDriver;
    use hplugin::provider::TargetSpec;

    fn deps_value(addrs: &[&str]) -> Value {
        Value::List(
            addrs
                .iter()
                .map(|a| Value::String((*a).to_string()))
                .collect(),
        )
    }

    /// `{name: [addr]}` as a config value.
    fn named_deps(entries: &[(&str, &[&str])]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(name, addrs)| ((*name).to_string(), deps_value(addrs)))
                .collect(),
        )
    }

    async fn try_parse(config: &[(&str, Value)]) -> anyhow::Result<TargetDef> {
        let req = ParseRequest {
            request_id: "test".to_string(),
            target_spec: Arc::new(TargetSpec {
                addr: parse_addr("//pkg:g").expect("addr"),
                driver: DRIVER_NAME.to_string(),
                config: config
                    .iter()
                    .map(|(k, v)| ((*k).to_string(), v.clone()))
                    .collect(),
                labels: vec!["my_label".to_string()],
                ..Default::default()
            }),
        };
        Ok(Driver
            .parse(req, &StdCancellationToken::new())
            .await?
            .target_def)
    }

    async fn parse_deps(deps: Value) -> anyhow::Result<TargetDef> {
        try_parse(&[("deps", deps)]).await
    }

    /// `(addr, origin_id, dep_name)` of each input, in emitted order.
    fn shape(def: &TargetDef) -> Vec<(String, String, String)> {
        def.inputs
            .iter()
            .map(|i| (i.r#ref.to_string(), i.origin_id.clone(), i.dep_name.clone()))
            .collect()
    }

    /// The def hash of `//pkg:g` with a list of two deps, pinned as a literal.
    const UNNAMED_AB_HASH: &str = "fe372af2d74bd59f";

    /// The one option is `deps`, a list or a dict naming the deps. The options
    /// that belong to `relocate` are not completed.
    #[test]
    fn the_schema_is_deps() {
        use hcore::htvalue::signature::ParamType;
        let schema = Driver.schema();
        let fields: Vec<_> = schema.fields.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(fields, ["deps"]);
        let str_or_list =
            ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)]);
        assert_eq!(
            schema.fields[0].ty,
            ParamType::union(vec![
                ParamType::String,
                ParamType::list(ParamType::String),
                ParamType::map(str_or_list),
            ])
        );
    }

    #[tokio::test]
    async fn a_group_is_transparent_and_declares_nothing_of_its_own() {
        for config in [vec![], vec![("deps", deps_value(&["//pkg:a", "//pkg:b"]))]] {
            let def = try_parse(&config).await.expect("parse");
            assert_eq!(def.inputs.len(), if config.is_empty() { 0 } else { 2 });
            assert!(def.transparent);
            assert!(def.outputs.is_empty());
            assert!(def.resources.is_empty());
            assert!(!def.cache.enabled);
            assert_eq!(def.labels, ["my_label"]);
            assert!(
                def.inputs.iter().all(|i| i.origin == InputOrigin::Deps),
                "a failure names `deps`"
            );
        }
    }

    #[tokio::test]
    async fn an_unknown_option_is_refused() {
        let err = try_parse(&[("foo", Value::String("bar".into()))])
            .await
            .err()
            .expect("refused");
        assert!(format!("{err:#}").contains("foo"), "{err:#}");
    }

    /// Each option that belongs to `relocate` is refused, and the error names
    /// `relocate`.
    #[tokio::test]
    async fn a_removed_option_points_to_relocate() {
        for (option, value) in [
            ("include", deps_value(&["*.so"])),
            ("exclude", deps_value(&["*.md"])),
            ("strip_prefix", Value::String("build".into())),
            ("prefix", Value::String("lib".into())),
            ("rename", Value::String("bin/x".into())),
        ] {
            let err = try_parse(&[("deps", deps_value(&["//pkg:a"])), (option, value)])
                .await
                .err()
                .expect(option);
            assert_eq!(
                format!("{err}"),
                format!(
                    "//pkg:g: `group` only collects deps; it has no `{option}`. Use driver = \
                     \"relocate\" for one dep, or heph.relocate.files(...) for several, and write \
                     paths from the workspace root: see \"Upgrading\" in docs/GROUP.md."
                )
            );
        }
    }

    /// A macro that passes every option through sets the unused ones to nothing.
    #[tokio::test]
    async fn a_removed_option_set_to_nothing_is_not_set() {
        let plain = parse_deps(deps_value(&["//pkg:a", "//pkg:b"]))
            .await
            .expect("parse");
        for (option, value) in [
            ("include", deps_value(&[])),
            ("exclude", Value::Null()),
            ("strip_prefix", Value::String(String::new())),
            ("prefix", Value::Null()),
            ("rename", Value::Map(HashMap::new())),
            ("resources", Value::Map(HashMap::new())),
            ("resources", Value::Null()),
        ] {
            let deps = deps_value(&["//pkg:a", "//pkg:b"]);
            let def = try_parse(&[("deps", deps), (option, value)])
                .await
                .expect(option);
            assert_eq!(def.hash, plain.hash, "{option}");
            assert_eq!(shape(&def), shape(&plain), "{option}");
        }
        let err = try_parse(&[("foo", Value::Null())]).await.err();
        assert!(err.is_some(), "an unknown option is still refused");
    }

    /// `relocate` would be no answer to `resources`: nothing runs here.
    #[tokio::test]
    async fn resources_on_a_group_say_it_never_runs() {
        let resources = Value::Map([("cpu".to_string(), Value::Int(0))].into());
        let err = try_parse(&[("deps", deps_value(&["//pkg:a"])), ("resources", resources)])
            .await
            .err()
            .expect("refused");
        assert_eq!(
            format!("{err}"),
            "//pkg:g: `group` has no `resources`: a group never runs, so it reserves nothing. \
             Drop it."
        );
    }

    /// Renaming a dep, or moving it to another package, keeps the def hash.
    #[tokio::test]
    async fn the_deps_stay_out_of_the_def_hash() {
        let plain = parse_deps(deps_value(&["//pkg:a", "//pkg:b"]))
            .await
            .expect("parse");
        for deps in [
            ["//pkg:renamed", "//pkg:b"],
            ["//other:a", "//pkg:b"],
            ["//pkg:a|x", "//pkg:b[y]"],
            ["//pkg:b", "//pkg:a"],
        ] {
            let def = parse_deps(deps_value(&deps)).await.expect("parse");
            assert_eq!(def.hash, plain.hash, "{deps:?}");
        }
        let one = parse_deps(deps_value(&["//pkg:a"])).await.expect("parse");
        assert_ne!(one.hash, plain.hash, "the count");
        for input in &plain.inputs {
            assert_eq!(input.origin_id, "dep|");
        }
    }

    /// A dict that names deps beside the empty name (the list form) is refused,
    /// and the error lists the names. A named group's inputs carry their names,
    /// in name order.
    #[tokio::test]
    async fn group_mixed_named_unnamed_refused() {
        let err = parse_deps(named_deps(&[("", &["//pkg:a"]), ("lib", &["//pkg:b"])]))
            .await
            .err()
            .expect("mixing the list form with names is refused");
        let msg = format!("{err:#}");
        assert!(msg.contains("mixes unnamed deps"), "{msg}");
        assert!(msg.contains("[lib]"), "{msg}");

        let def = parse_deps(named_deps(&[
            ("lib", &["//pkg:b", "//pkg:a|y"]),
            ("data", &["//pkg:c"]),
        ]))
        .await
        .expect("named");
        assert!(def.transparent);
        assert_eq!(
            shape(&def),
            [
                ("//pkg:c".into(), "dep|data".into(), "data".into()),
                ("//pkg:b".into(), "dep|lib".into(), "lib".into()),
                ("//pkg:a|y".into(), "dep|lib".into(), "lib".into()),
            ],
            "sorted by name, then as listed; the deps of one name share an id"
        );
    }

    /// A name with no deps is refused at parse. The error names the target and
    /// the first such name, in name order. A group's names are its inputs'
    /// names, so this one would name nothing. The list form may be empty, also
    /// when it is written `{"": []}`.
    #[tokio::test]
    async fn group_empty_named_dep_list_refused() {
        let err = parse_deps(named_deps(&[("lib", &["//pkg:a"]), ("y", &[]), ("x", &[])]))
            .await
            .err()
            .expect("an empty name is refused");
        assert_eq!(
            format!("{err}"),
            r#"//pkg:g: deps["x"] is empty; a named dep list needs at least one dep (drop the name)"#
        );
        for empty in [deps_value(&[]), named_deps(&[("", &[])])] {
            let def = parse_deps(empty).await.expect("an empty list");
            assert!(def.inputs.is_empty());
        }
    }

    /// `{"": [...]}` alone *is* the list form: same def hash, same inputs,
    /// origin ids included, and no names declared.
    #[tokio::test]
    async fn group_single_empty_name_equals_list() {
        let list = parse_deps(deps_value(&["//pkg:a", "//pkg:b"]))
            .await
            .expect("list");
        let dict = parse_deps(named_deps(&[("", &["//pkg:a", "//pkg:b"])]))
            .await
            .expect("{\"\": [...]}");
        assert_eq!(dict.hash, list.hash);
        assert_eq!(String::from_utf8_lossy(&list.hash), UNNAMED_AB_HASH);
        assert_eq!(shape(&dict), shape(&list));
        assert_eq!(
            shape(&list),
            [
                ("//pkg:a".into(), "dep|".into(), String::new()),
                ("//pkg:b".into(), "dep|".into(), String::new()),
            ]
        );
        let empty = parse_deps(named_deps(&[])).await.expect("{}");
        assert!(empty.inputs.is_empty());
    }

    /// A name is written after `|` in a consumer's reference, so one that
    /// could not parse back as that selector is refused at parse.
    #[tokio::test]
    async fn group_names_unselectable_refused() {
        for bad in ["a|b", "a[b", "a]", "p:x", "a/b", "a b", "a\tb", "\n"] {
            let err = parse_deps(named_deps(&[(bad, &["//pkg:a"])]))
                .await
                .err()
                .expect(bad);
            let msg = format!("{err:#}");
            assert!(msg.contains("cannot be selected"), "{bad:?}: {msg}");
        }
        for good in ["lib", "x-y_z.1", "été"] {
            parse_deps(named_deps(&[(good, &["//pkg:a"])]))
                .await
                .unwrap_or_else(|e| panic!("{good:?}: {e:#}"));
        }
    }

    /// The names reach the def hash in sorted order whatever the map order,
    /// each with its number of deps.
    #[tokio::test]
    async fn group_def_hash_names_sorted_and_stable() {
        let hash = async |entries: &[(&str, &[&str])]| {
            parse_deps(named_deps(entries)).await.expect("named").hash
        };
        let entries: &[(&str, &[&str])] = &[
            ("a", &["//pkg:x"]),
            ("b", &["//pkg:y"]),
            ("c", &["//pkg:w"]),
            ("d", &["//pkg:z"]),
        ];
        let first = hash(entries).await;
        // Every `HashMap` (the config's and the spec's) is seeded afresh, so
        // each parse iterates the names in its own order.
        for _ in 0..32 {
            assert_eq!(hash(entries).await, first, "the hash follows map order");
        }
        // Same names, same deps in the same order: only the split differs,
        // which the lengths keep apart.
        assert_ne!(
            hash(&[("a", &["//pkg:x", "//pkg:y"]), ("b", &["//pkg:z"])]).await,
            hash(&[("a", &["//pkg:x"]), ("b", &["//pkg:y", "//pkg:z"])]).await,
            "which name a dep is under is in the hash"
        );
        let named = hash(&[("a", &["//pkg:x"]), ("b", &["//pkg:y"])]).await;
        assert_ne!(
            hash(&[("a", &["//pkg:x"]), ("c", &["//pkg:y"])]).await,
            named,
            "a name is in the hash"
        );
        let unnamed = parse_deps(deps_value(&["//pkg:x", "//pkg:y"]))
            .await
            .expect("list")
            .hash;
        assert_ne!(unnamed, named, "names move the hash off the list's");
    }
}
