//! The `group` driver: re-export other targets' outputs, optionally filtered
//! and relocated.
//!
//! A group has two modes, and which one it is in follows from its config alone:
//!
//! * **Aggregate** (no transform configured) — the group is `transparent`, and
//!   the engine splices its members straight into each consumer's input list.
//!   It never executes and never produces an artifact of its own. This is the
//!   original behaviour and stays byte-for-byte what it was.
//!
//! * **Filter/relocate** (any of `include`/`exclude`/`strip_prefix`/`prefix`/
//!   `rename` set) — the group becomes a real target that produces
//!   [`ContentView`] artifacts: zero-copy windows onto its deps' artifacts with
//!   rewritten paths. It is marked uncacheable, so no revision, no blob, and no
//!   remote push is ever created for it; the deps stay cached exactly as
//!   before, and the group is re-derived from a path list on each build.
//!
//! The alternative — an exec target running `cp` — costs a sandbox, a
//! subprocess, and a second full copy of every byte in both the local and the
//! remote cache. This costs a few string operations.
//!
//! It cannot stay `transparent` in the second mode. A transparent target is
//! expanded away *before* `hashin` is computed, so its config never reaches a
//! consumer's cache key — membership changes are caught only because they
//! change which dep hashouts get folded in. A path transform changes no dep's
//! hashout, so a transparent one would be invisible to the cache and a consumer
//! would happily reuse an entry built against the pre-relocation layout. Being
//! a real target is what puts the paths the transform gives in the consumer's
//! key, through the hashouts of the group's views.

use crate::pluginfs::is_fs_addr;
use anyhow::Context as _;
use async_trait::async_trait;
use hcore::hartifactcontent::{
    Content as _, PathFilter, PathTransform, Rename, RenamePlan, SourcePaths, ViewContent,
};
use hcore::hasync::Cancellable;
use hmodel::htaddr::Addr;
use hplugin::driver::TargetAddr;
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, RunRequest, RunResponse, outputartifact,
    targetdef::{
        Input, InputMode, InputOrigin, InputSlot, Output, TargetDef,
        path::{CodegenMode, Content as PathContent, Path},
    },
};
use hplugin::htspec::Spec;
use std::collections::HashMap;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3;

pub const DRIVER_NAME: &str = "group";

/// What the def hash holds, bumped when that changes.
///
/// 2: the deps' addresses are no longer in it.
const DEF_FORMAT: &[u8] = b"group-def-v2\0";

/// Config for a `group` target. `#[derive(Spec)]` provides the parser and the
/// LSP schema.
#[derive(Spec)]
struct GroupSpec {
    /// Target addresses this group aggregates; the group re-exports their outputs.
    /// A list, or a dict naming them (`{"lib": [...], "data": [...]}`) so a
    /// consumer takes one name's deps with `:group|lib`. A name with no deps is
    /// declared and selects nothing. Named deps need a group that sets none of
    /// `include`/`exclude`/`strip_prefix`/`prefix`/`rename`.
    deps: std::collections::HashMap<String, Vec<String>>,
    /// Glob patterns an output path must match to be re-exported, written the way
    /// the producing package declares them (`**/*.so`). Empty re-exports everything.
    include: Vec<String>,
    /// Glob patterns that drop an output path. Applied after `include`.
    exclude: Vec<String>,
    /// Leading directory stripped from re-exported paths, written the way the
    /// producing package declares it (`build/out`).
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    strip_prefix: Option<String>,
    /// Leading directory prepended to re-exported paths (e.g. `lib`).
    #[spec(ty = hcore::htvalue::signature::ParamType::String)]
    prefix: Option<String>,
    /// Where selected outputs are placed. A string (`"bin/myserver"`) renames the
    /// single output surviving `include`/`exclude`, so you never name a source
    /// path; it cannot be combined with `strip_prefix`/`prefix`. A dict maps exact
    /// emitted paths to destinations.
    rename: Rename,
    /// What the target reserves from the resource pools while it runs, e.g.
    /// `{"cpu": 2}`. Defaults to 0 cpu: it reserves nothing. Never hashed. Only a group that
    /// executes (a relocating one) reserves it: an aggregate group is spliced
    /// into its consumers and never reaches admission.
    resources: hplugin::driver::Resources,
}

impl GroupSpec {
    fn transform(&self) -> anyhow::Result<PathTransform> {
        let t = PathTransform {
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            strip_prefix: self.strip_prefix.clone(),
            prefix: self.prefix.clone(),
            rename: self.rename.clone(),
        }
        .with_checked_destinations()?;
        // A string `rename` fixes the destination outright, so a
        // `strip_prefix`/`prefix` alongside it would be computed and thrown
        // away. Rejecting the combination is clearer than silently ignoring
        // half the config. (The dict form is fine with them: it places the
        // paths it names, and the prefixes place the rest.)
        if t.prefixes_are_dead_config() {
            anyhow::bail!(
                "a string `rename` sets the destination outright and cannot be combined \
                 with `strip_prefix`/`prefix` — drop those, or use the dict form of \
                 `rename` so the prefixes still place everything else"
            );
        }
        Ok(t)
    }
}

/// A group's deps in the order it emits them: by name, then by position. A
/// list is parsed under the empty name, so an unnamed group is the one entry
/// `""` and keeps its list order.
#[derive(Debug)]
struct GroupDeps {
    by_name: std::collections::BTreeMap<String, Vec<String>>,
}

/// What a dep name may not contain: it is written after `|` in a consumer's
/// reference, so it must parse back as that selector alone.
fn unselectable(c: char) -> bool {
    matches!(c, '|' | '[' | ']' | ':' | '/') || c.is_whitespace()
}

impl GroupDeps {
    fn new(deps: std::collections::HashMap<String, Vec<String>>) -> anyhow::Result<Self> {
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

    /// Whether the deps carry names: anything but a list (`""` alone, or none).
    fn named(&self) -> bool {
        !self.by_name.is_empty() && !self.by_name.contains_key("")
    }

    /// The first name, in name order, whose list is empty. A group's names
    /// are its inputs' names, so one with no deps would name nothing `|x`
    /// could select. The list form (`""`) may be empty.
    fn empty_name(&self) -> Option<&str> {
        self.by_name
            .iter()
            .find(|(name, deps)| !name.is_empty() && deps.is_empty())
            .map(|(name, _)| name.as_str())
    }

    /// `(name, dep)` in emitted order.
    fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.by_name
            .iter()
            .flat_map(|(name, deps)| deps.iter().map(move |d| (name.as_str(), d.as_str())))
    }

    /// Folds the names into the def hash, each with how many deps it holds,
    /// so `{"a":[x,y],"b":[z]}` and `{"a":[x],"b":[y,z]}` differ. A list is
    /// the one name `""`.
    ///
    /// Not which deps: a relocating group's key binds each one's content
    /// through its input, and an aggregate group has no key, its members being
    /// its consumers' inputs.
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
struct GroupDef {
    transform: PathTransform,
}

/// The package of the target that produced this input's artifact.
///
/// Handed to every [`ViewContent`] so transform patterns can be written the way
/// the *producing* BUILD file writes them (`build/out/server`) rather than the
/// way heph emits them (`app/build/out/server`) — see [`SourcePaths`]. An
/// author writing a group has no reason to know a dep's emitted layout, and
/// that layout changes if the dep ever moves package.
fn dep_package(input: &hplugin::driver::RunInput) -> Option<String> {
    let pkg = input.source_addr.package.as_str();
    (!pkg.is_empty()).then(|| pkg.to_string())
}

/// Refuse two files that `views`, each with the dep it is of, put on one path.
///
/// A consumer stages every view of a group as that group's own output, so its
/// own collision check cannot see two deps here: the later of the two files
/// would win, by the order of a list that no key holds.
///
/// The rule is the one a sandbox has for two producers (`OutputClaims::claim`
/// in `driver-support`): one file that is reached twice is fine. That is one
/// source path of one target, or of two fs targets, which only expose the
/// workspace. A support file keeps its path, and an output can still be moved
/// onto it.
///
/// No bytes are read, and the outputs are listed already. The support files
/// are listed only where one can collide, and a consumer that stages the view
/// uses that listing.
fn refuse_collisions(
    transform: &PathTransform,
    views: &[(&Addr, Arc<ViewContent>)],
) -> anyhow::Result<()> {
    let one_dep = views
        .windows(2)
        .all(|w| matches!(w, [(a, _), (b, _)] if a == b));
    if one_dep && (views.len() < 2 || !transform.moves_paths()) {
        return Ok(());
    }

    let mut placed: HashMap<&std::path::Path, (&Addr, &std::path::Path)> = HashMap::new();
    for (dep, view) in views {
        let mapping = view
            .mapping()
            .with_context(|| format!("listing paths of dep '{dep}'"))?;
        for (src, dst) in mapping.pairs() {
            let Some((other, other_src)) = placed.insert(dst, (dep, src)) else {
                continue;
            };
            let same_target = other == *dep || (is_fs_addr(other) && is_fs_addr(dep));
            if other_src == src && same_target {
                continue;
            }
            anyhow::bail!(
                "path collision: '{}' of {other} and '{}' of {dep} both land on '{}' — \
                 put the two deps in groups of their own, each with another `prefix`, or \
                 leave one of the files out",
                other_src.display(),
                src.display(),
                dst.display(),
            );
        }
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
        GroupSpec::schema()
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let spec = GroupSpec::from(&req.target_spec.config).context("parse group config")?;
        let transform = spec
            .transform()
            .with_context(|| format!("group {} config", req.target_spec.addr.format()))?;
        let deps = GroupDeps::new(spec.deps).context("group config: `deps`")?;
        let relocating = !transform.is_identity();
        let named = deps.named();
        if let Some(name) = deps.empty_name() {
            anyhow::bail!(
                "{}: deps[{name:?}] is empty; a named dep list needs at least one dep (drop the \
                 name)",
                req.target_spec.addr.format()
            );
        }
        if named && relocating {
            // A relocating group is a real target with one output group; one
            // output group per name is a separate change.
            anyhow::bail!(
                "{}: named deps are not supported on a group that sets \
                 include/exclude/strip_prefix/prefix/rename. Use an unnamed list, or split it \
                 into two groups.",
                req.target_spec.addr.format()
            );
        }

        let pkg = req.target_spec.addr.package.clone();
        let inputs = deps
            .iter()
            .enumerate()
            .map(|(i, (name, addr_str))| -> anyhow::Result<Input> {
                let r#ref = TargetAddr::parse(addr_str, &pkg)
                    .with_context(|| format!("parsing group dep '{addr_str}'"))?;
                Ok(Input {
                    r#ref,
                    mode: InputMode::Standard,
                    origin_id: format!("group:{i}"),
                    annotations: std::collections::BTreeMap::new(),
                    hashed: true,
                    runtime: true,
                    origin: InputOrigin::Deps,
                    dep_name: name.to_owned(),
                    // An aggregate group's slot reaches no key: its members
                    // fill the consumer's. A relocating one's reaches its own
                    // `hashin`, which can leave out what else decides its
                    // paths: the package each dep's patterns match relative
                    // to. The def hash (below) holds how many deps there are,
                    // not their addresses. No revision is stored under that
                    // `hashin` (the group is never cached), and its consumers
                    // key on its views' hashouts, which hold the paths. Only
                    // the memo of `${read://…}` values is under it:
                    // `Engine::read_key` says what that leaves, and why the
                    // group's own address must stay in the def hash.
                    slot: Some(InputSlot::new("deps", name)),
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;

        let def = GroupDef { transform };
        // Every field by name, so a new one is hashed or says why not.
        let GroupDef { transform } = &def;
        let mut h = Xxh3::new();
        h.update(DEF_FORMAT);
        h.update(req.target_spec.addr.format().as_bytes());
        h.update(b"\0");
        deps.hash_shape(&mut h);
        // A transform changes no dep's hashout, so the group's own key moves
        // with it only through here. (Its consumers' keys move through the
        // views' hashouts, when it gives another path.)
        if relocating {
            use std::hash::Hash as _;
            h.update(b"\0group-transform-v1\0");
            // `Xxh3` is a `Hasher` whose `write` is `update`.
            transform.hash(&mut h);
        }
        let hash = format!("{:016x}", h.digest()).into_bytes();

        // A relocating group is a real target (see the module docs for why it
        // cannot stay transparent), so it must declare an output group for
        // consumers to select. The declared paths are descriptive only — what
        // it actually emits is decided at run time from its deps' artifacts —
        // so they mirror the `include` patterns, or `**` when everything is
        // re-exported.
        let outputs = if relocating {
            let patterns = if transform.include.is_empty() {
                vec!["**".to_string()]
            } else {
                transform.include.clone()
            };
            vec![Output {
                group: String::new(),
                paths: patterns
                    .into_iter()
                    .map(|p| Path {
                        content: PathContent::Glob(p),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    })
                    .collect(),
            }]
        } else {
            vec![]
        };

        Ok(ParseResponse {
            target_def: TargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs,
                outputs,
                hash,
                // Not in `hash` above: a declaration moves no key. Only a
                // relocating group executes, so only it advertises a cost; an
                // aggregate one keeps its (usually empty) declaration as is.
                resources: if relocating {
                    spec.resources
                        .advertise(
                            hplugin::provider::PoolName::cpu(),
                            hplugin::driver::Resources::VIEW_CPU,
                        )
                        .context("group resources")?
                } else {
                    spec.resources
                },
                transparent: !relocating,
                // `cache` stays at the default, off, in both modes, for different
                // reasons: an aggregate group has nothing of its own to cache,
                // and a relocating one owns no bytes — its artifacts borrow its
                // deps'. See `is_passthrough` in the engine.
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

    /// Build one zero-copy [`ViewContent`] per input artifact.
    ///
    /// No sandbox is created and no bytes are read: the transform is resolved
    /// against each artifact's path list (a header-only scan for a tar-backed
    /// cache artifact), and the resulting `Content` forwards file data by
    /// handle when a consumer eventually materializes it.
    async fn run<'a, 'io>(
        &self,
        req: RunRequest<'a, 'io>,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<RunResponse> {
        // `def` (in-process downcast), not `def_de`: `group` is a built-in
        // driver and its def never crosses the plugin ABI — a view could not
        // survive the trip anyway.
        let transform = &req.target.def::<GroupDef>().transform;
        if transform.is_identity() {
            anyhow::bail!(
                "group driver run() must never be called for an aggregate group — \
                 groups with no include/exclude/strip_prefix/prefix/rename are \
                 inlined before execution"
            );
        }

        // Typo/ambiguity check over the union of every dep's paths, not per
        // artifact: a `strip_prefix` that applies to one dep and not another is
        // legitimate (only one matching *nothing at all* is a mistake), and a
        // `rename` key is ambiguous only relative to every path in play.
        let mut sources = Vec::with_capacity(req.inputs.len());
        for input in &req.inputs {
            if matches!(
                input.artifact.r#type,
                hplugin::driver::inputartifact::Type::Dep
            ) {
                let mut paths = input
                    .artifact
                    .content
                    .entry_paths()
                    .with_context(|| format!("listing paths of dep '{}'", input.source_addr))?;
                // `:dep[filter]`: what the filter leaves out is not the
                // group's to relocate, so it is in no view.
                let filters = PathFilter::new(&input.filters);
                paths.retain(|path| filters.matches(path));
                sources.push(SourcePaths::new(dep_package(input), paths));
            }
        }
        let plan = transform
            .plan(&sources)
            .with_context(|| format!("group {}", req.target.addr.format()))?;
        // Each dep's listing seeds its view below, in the same order, so no
        // source is listed (for a tar, header-scanned) a second time.
        let mut sources = sources.into_iter();

        let mut artifacts = Vec::with_capacity(req.inputs.len());
        let mut views = Vec::with_capacity(req.inputs.len());
        for (i, input) in req.inputs.iter().enumerate() {
            match input.artifact.r#type {
                // Support files are an all-or-nothing per-dep set that
                // materializes *alongside* an output group rather than as part
                // of it, so the transform does not apply to them; they are
                // re-exported as they are.
                hplugin::driver::inputartifact::Type::Support => {
                    // Wrapped in an identity view rather than passed through
                    // raw: `Content::View` is what marks an artifact as
                    // borrowing bytes it does not own, which is what keeps it
                    // out of the cache. The transform is empty, so every path
                    // is preserved.
                    let view = Arc::new(ViewContent::new(
                        Arc::clone(&input.artifact.content),
                        PathTransform::default(),
                        dep_package(input),
                        RenamePlan::default(),
                    ));
                    // Read off the view, not the source: the engine swaps this
                    // artifact's content for the `ViewContent` itself on the
                    // passthrough path, so the recorded hashout must be the one
                    // that content answers with, or the parent's `hashin` would
                    // be keyed on a value nothing else agrees with.
                    let hashout = view.hashout().with_context(|| {
                        format!("hashout of support artifact from '{}'", input.source_addr)
                    })?;
                    views.push((&input.source_addr, Arc::clone(&view)));
                    artifacts.push(outputartifact::OutputArtifact {
                        group: String::new(),
                        name: format!("support_{i}"),
                        r#type: outputartifact::Type::SupportFile,
                        hashout,
                        content: outputartifact::Content::View(outputartifact::ContentView {
                            view,
                        }),
                    });
                }
                hplugin::driver::inputartifact::Type::Dep => {
                    let src = sources
                        .next()
                        .context("fewer dep listings than dep inputs")?;
                    // Resolving here surfaces a collision as a failure of *this*
                    // target, naming the group, rather than as a confusing
                    // staging error inside whichever consumer happened to
                    // materialize it first.
                    let view = Arc::new(
                        ViewContent::with_source_paths(
                            Arc::clone(&input.artifact.content),
                            transform.clone(),
                            plan.clone(),
                            src,
                        )
                        .with_context(|| {
                            format!(
                                "applying group {} transform to outputs of '{}'",
                                req.target.addr.format(),
                                input.source_addr
                            )
                        })?,
                    );
                    let hashout = view
                        .hashout()
                        .with_context(|| format!("hashout of view over '{}'", input.source_addr))?;
                    views.push((&input.source_addr, Arc::clone(&view)));
                    artifacts.push(outputartifact::OutputArtifact {
                        group: String::new(),
                        name: format!("view_{i}"),
                        r#type: outputartifact::Type::Output,
                        hashout,
                        content: outputartifact::Content::View(outputartifact::ContentView {
                            view,
                        }),
                    });
                }
            }
        }

        refuse_collisions(transform, &views)
            .with_context(|| format!("group {}", req.target.addr.format()))?;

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
        anyhow::bail!("run_shell not implemented for group driver")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::hasync::StdCancellationToken;
    use hcore::htvalue::Value;
    use hmodel::htaddr::parse_addr;
    use hplugin::driver::Driver as EDriver;
    use hplugin::driver::inputartifact::Type as InputType;
    use hplugin::provider::TargetSpec;
    use std::collections::HashMap;

    fn ctoken() -> StdCancellationToken {
        StdCancellationToken::new()
    }

    fn make_parse_req(addr_str: &str, config: HashMap<String, Value>) -> ParseRequest {
        ParseRequest {
            request_id: "test".to_string(),
            target_spec: std::sync::Arc::new(TargetSpec {
                addr: parse_addr(addr_str).unwrap(),
                driver: DRIVER_NAME.to_string(),
                config,
                ..Default::default()
            }),
        }
    }

    /// Every config key `GroupSpec::from` understands must appear in the LSP
    /// schema, so the parser and the completion list are caught drifting apart.
    #[test]
    fn test_schema_lists_every_config_key() {
        use hcore::htvalue::signature::ParamType;
        use hplugin::driver::Driver as _;
        let schema = Driver.schema();
        let by_name: HashMap<&str, &hplugin::driver::DriverField> =
            schema.fields.iter().map(|f| (f.name.as_str(), f)).collect();
        for key in [
            "deps",
            "include",
            "exclude",
            "strip_prefix",
            "prefix",
            "rename",
        ] {
            assert!(by_name.contains_key(key), "schema missing field `{key}`");
            assert!(!by_name[key].doc.is_empty(), "field `{key}` has no doc");
        }
        let str_or_list =
            ParamType::union(vec![ParamType::String, ParamType::list(ParamType::String)]);
        // A list (or one string), or a dict naming the deps (D13).
        assert_eq!(
            by_name["deps"].ty,
            ParamType::union(vec![
                ParamType::String,
                ParamType::list(ParamType::String),
                ParamType::map(str_or_list.clone()),
            ])
        );
        assert_eq!(by_name["include"].ty, str_or_list);
        assert_eq!(by_name["strip_prefix"].ty, ParamType::String);
    }

    #[tokio::test]
    async fn test_parse_no_deps_ok() {
        let driver = Driver;
        let res = driver
            .parse(make_parse_req("//pkg:g", HashMap::new()), &ctoken())
            .await
            .unwrap();
        assert!(res.target_def.inputs.is_empty());
        assert!(res.target_def.transparent);
        assert!(!res.target_def.cache.enabled);
    }

    #[tokio::test]
    async fn test_parse_deps_become_inputs() {
        let driver = Driver;
        let config = HashMap::from([(
            "deps".to_string(),
            Value::List(vec![
                Value::String("//pkg:a".to_string()),
                Value::String("//pkg:b".to_string()),
            ]),
        )]);
        let res = driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
            .await
            .unwrap();
        assert_eq!(res.target_def.inputs.len(), 2);
        assert_eq!(res.target_def.inputs[0].r#ref.r#ref.format(), "//pkg:a");
        assert_eq!(res.target_def.inputs[1].r#ref.r#ref.format(), "//pkg:b");
        assert!(
            res.target_def
                .inputs
                .iter()
                .all(|i| i.origin == InputOrigin::Deps),
            "a failure names `deps`"
        );
        assert!(res.target_def.transparent);
    }

    #[tokio::test]
    async fn test_parse_unknown_key_errors() {
        let driver = Driver;
        let config = HashMap::from([("foo".to_string(), Value::String("bar".to_string()))]);
        let result = driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
            .await;
        let Err(err) = result else {
            panic!("expected error, got Ok");
        };
        assert!(
            format!("{err:#}").contains("foo"),
            "error should mention unknown key: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_parse_labels_preserved() {
        let driver = Driver;
        let mut req = make_parse_req("//pkg:g", HashMap::new());
        std::sync::Arc::get_mut(&mut req.target_spec)
            .expect("spec uniquely owned in test")
            .labels = vec!["my_label".to_string()];
        let res = driver.parse(req, &ctoken()).await.unwrap();
        assert_eq!(res.target_def.labels, vec!["my_label"]);
    }

    #[tokio::test]
    async fn test_parse_hash_changes_with_deps() {
        let driver = Driver;
        let empty = driver
            .parse(make_parse_req("//pkg:g", HashMap::new()), &ctoken())
            .await
            .unwrap()
            .target_def
            .hash;

        let with_dep = driver
            .parse(
                make_parse_req(
                    "//pkg:g",
                    HashMap::from([(
                        "deps".to_string(),
                        Value::List(vec![Value::String("//pkg:a".to_string())]),
                    )]),
                ),
                &ctoken(),
            )
            .await
            .unwrap()
            .target_def
            .hash;

        assert_ne!(empty, with_dep);
    }

    // ---- filter / relocate mode ----

    fn deps_value(addrs: &[&str]) -> Value {
        Value::List(
            addrs
                .iter()
                .map(|a| Value::String((*a).to_string()))
                .collect(),
        )
    }

    async fn parse_group(extra: &[(&str, Value)]) -> TargetDef {
        let mut config = HashMap::from([("deps".to_string(), deps_value(&["//pkg:a"]))]);
        for (k, v) in extra {
            config.insert((*k).to_string(), v.clone());
        }
        Driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
            .await
            .expect("parse")
            .target_def
    }

    /// The no-regression guard: a group without a transform must stay exactly
    /// what it was — transparent, no declared outputs, never executed.
    #[tokio::test]
    async fn aggregate_group_stays_transparent() {
        let def = parse_group(&[]).await;
        assert!(def.transparent, "aggregate group must stay transparent");
        assert!(def.outputs.is_empty());
        assert!(!def.cache.enabled);
    }

    /// Renaming a dep, or moving it to another package, keeps the def hash of
    /// an aggregate and of a relocating group alike. The paths a relocating
    /// group's run gives, which depend on each dep's package, reach its
    /// consumers' keys through its views' hashouts.
    #[tokio::test]
    async fn the_deps_stay_out_of_the_def_hash() {
        for extra in [&[][..], &[("prefix", Value::String("lib".into()))]] {
            let def = |deps: Vec<&'static str>| async move {
                let mut config = extra.to_vec();
                config.push(("deps", deps_value(&deps)));
                try_parse(&config).await.expect("parse")
            };
            let plain = def(vec!["//pkg:a", "//pkg:b"]).await;
            for deps in [
                vec!["//pkg:renamed", "//pkg:b"],
                vec!["//other:a", "//pkg:b"],
                vec!["//pkg:a|x", "//pkg:b[y]"],
                vec!["//pkg:b", "//pkg:a"],
            ] {
                assert_eq!(def(deps.clone()).await.hash, plain.hash, "{deps:?}");
            }
            assert_ne!(def(vec!["//pkg:a"]).await.hash, plain.hash, "the count");
            for input in &plain.inputs {
                assert_eq!(input.slot, Some(InputSlot::new("deps", "")));
            }
        }
    }

    /// The group's own address is in its def hash: `Engine::read_key` memoizes
    /// a `${read://…}` value under its producer's `hashin` alone, and two
    /// relocating groups of one content must not share it.
    #[tokio::test]
    async fn the_groups_own_address_is_in_the_def_hash() {
        let hash = |addr: &'static str| async move {
            let config = HashMap::from([
                ("prefix".to_string(), Value::String("lib".into())),
                ("deps".to_string(), deps_value(&["//pkg:a"])),
            ]);
            Driver
                .parse(make_parse_req(addr, config), &ctoken())
                .await
                .expect("parse")
                .target_def
                .hash
        };
        assert_ne!(hash("//pkg:g").await, hash("//pkg:h").await);
        assert_ne!(hash("//pkg:g").await, hash("//other:g").await);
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
        let config = config
            .iter()
            .map(|(k, v)| ((*k).to_string(), v.clone()))
            .collect();
        Ok(Driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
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
    const UNNAMED_AB_HASH: &str = "2910c4921f63bcf4";

    /// D13: a dict naming deps alongside the empty name (the list form) is
    /// refused, naming the names; a named group's inputs carry their names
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
                ("//pkg:c".into(), "group:0".into(), "data".into()),
                ("//pkg:b".into(), "group:1".into(), "lib".into()),
                ("//pkg:a|y".into(), "group:2".into(), "lib".into()),
            ],
            "sorted by name, then position; ids over the emitted order"
        );
    }

    /// A name with no deps is refused at parse, with the pinned text naming
    /// the target and the name (the first, in name order): a group's names
    /// are its inputs' names, so it would name nothing. The list form may
    /// be empty, as `{"": []}` too.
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
                ("//pkg:a".into(), "group:0".into(), String::new()),
                ("//pkg:b".into(), "group:1".into(), String::new()),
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

    /// Named deps on a group that relocates are refused at parse, with the
    /// pinned text; the same deps as a list are fine.
    #[tokio::test]
    async fn relocating_group_named_deps_refused() {
        let named = named_deps(&[("lib", &["//pkg:a"])]);
        for (key, value) in [
            ("include", deps_value(&["*.so"])),
            ("exclude", deps_value(&["*.a"])),
            ("strip_prefix", Value::String("build".into())),
            ("prefix", Value::String("lib".into())),
            ("rename", Value::String("bin/x".into())),
        ] {
            let err = try_parse(&[("deps", named.clone()), (key, value.clone())])
                .await
                .err()
                .expect(key);
            assert_eq!(
                format!("{err}"),
                "//pkg:g: named deps are not supported on a group that sets \
                 include/exclude/strip_prefix/prefix/rename. Use an unnamed list, or split it \
                 into two groups.",
                "{key}"
            );
            try_parse(&[("deps", deps_value(&["//pkg:a"])), (key, value)])
                .await
                .unwrap_or_else(|e| panic!("{key} with a list: {e:#}"));
        }
    }

    /// The names reach the def hash in sorted order whatever the map order,
    /// each with its number of deps.
    #[tokio::test]
    async fn group_def_hash_names_sorted_and_stable() {
        let entries: &[(&str, &[&str])] = &[
            ("a", &["//pkg:x"]),
            ("b", &["//pkg:y"]),
            ("c", &["//pkg:w"]),
            ("d", &["//pkg:z"]),
        ];
        let first = parse_deps(named_deps(entries)).await.expect("named").hash;
        // Every `HashMap` (the config's and the spec's) is seeded afresh, so
        // each parse iterates the names in its own order.
        for _ in 0..32 {
            let again = parse_deps(named_deps(entries)).await.expect("named").hash;
            assert_eq!(again, first, "the hash follows map order");
        }
        let first = parse_deps(named_deps(&[("a", &["//pkg:x"]), ("b", &["//pkg:y"])]))
            .await
            .expect("named")
            .hash;
        // Same names, same deps in the same order: only the split differs,
        // which the lengths keep apart.
        let split = |a: &[&str], b: &[&str]| named_deps(&[("a", a), ("b", b)]);
        let left = parse_deps(split(&["//pkg:x", "//pkg:y"], &["//pkg:z"]))
            .await
            .expect("named")
            .hash;
        let right = parse_deps(split(&["//pkg:x"], &["//pkg:y", "//pkg:z"]))
            .await
            .expect("named")
            .hash;
        assert_ne!(left, right, "which name a dep is under is in the hash");
        let renamed = parse_deps(named_deps(&[("a", &["//pkg:x"]), ("c", &["//pkg:y"])]))
            .await
            .expect("named")
            .hash;
        assert_ne!(renamed, first, "a name is in the hash");
        let unnamed = parse_deps(deps_value(&["//pkg:x", "//pkg:y"]))
            .await
            .expect("list")
            .hash;
        assert_ne!(unnamed, first, "names move the hash off the list's");

        let unnamed_ab = parse_deps(deps_value(&["//pkg:a", "//pkg:b"]))
            .await
            .expect("list")
            .hash;
        assert_eq!(String::from_utf8_lossy(&unnamed_ab), UNNAMED_AB_HASH);
    }

    /// A relocating group that declares no `cpu` advertises 0 CPU (D3);
    /// a declared `cpu` replaces it, and neither moves the def hash (U5). An
    /// aggregate group never executes, so it advertises nothing.
    #[tokio::test]
    async fn resources_default_light_and_declared_unhashed() {
        let prefix = ("prefix", Value::String("lib".into()));
        let plain = parse_group(std::slice::from_ref(&prefix)).await;
        assert_eq!(
            plain.resources.declared("cpu"),
            Some(hplugin::driver::Resources::VIEW_CPU)
        );
        assert!(
            parse_group(&[]).await.resources.is_empty(),
            "an aggregate group advertises nothing"
        );
        let declared = parse_group(&[
            prefix,
            (
                "resources",
                Value::Map([("cpu".to_string(), Value::Int(0))].into()),
            ),
        ])
        .await;
        assert_eq!(declared.resources.declared("cpu"), Some("0"));
        assert_eq!(declared.hash, plain.hash);
    }

    /// A transform makes the group a real target: it can no longer be inlined,
    /// because inlining would drop the transform out of consumers' cache keys.
    #[tokio::test]
    async fn transform_makes_the_group_non_transparent_and_uncacheable() {
        for (key, value) in [
            (
                "include",
                Value::List(vec![Value::String("**/*.so".into())]),
            ),
            ("exclude", Value::List(vec![Value::String("**/x".into())])),
            ("strip_prefix", Value::String("build/out".into())),
            ("prefix", Value::String("lib".into())),
            (
                "rename",
                Value::Map(HashMap::from([(
                    "a".to_string(),
                    Value::String("b".into()),
                )])),
            ),
        ] {
            let def = parse_group(&[(key, value)]).await;
            assert!(!def.transparent, "`{key}` must make the group concrete");
            assert!(
                !def.cache.enabled,
                "`{key}` group owns no bytes and must stay uncacheable"
            );
            assert_eq!(def.outputs.len(), 1, "`{key}` must declare an output group");
            assert_eq!(def.outputs[0].group, "");
        }
    }

    /// The cache-key property this whole design rests on: change a transform,
    /// and the group's def hash moves — which is what propagates into every
    /// consumer's `hashin`.
    #[tokio::test]
    async fn transform_is_folded_into_the_def_hash() {
        let base = parse_group(&[]).await.hash;
        let lib = parse_group(&[("prefix", Value::String("lib".into()))])
            .await
            .hash;
        let bin = parse_group(&[("prefix", Value::String("bin".into()))])
            .await
            .hash;
        let lib_again = parse_group(&[("prefix", Value::String("lib".into()))])
            .await
            .hash;

        assert_ne!(base, lib, "adding a transform must change the def hash");
        assert_ne!(lib, bin, "changing a transform must change the def hash");
        assert_eq!(lib, lib_again, "the same transform must hash stably");
    }

    /// A relocating group's def hash as a literal: it reaches every consumer's
    /// `hashin`, so how the transform is fed to the hasher must never move it.
    #[tokio::test]
    async fn relocating_group_hash_is_pinned() {
        let def = parse_group(&[
            (
                "include",
                Value::List(vec![Value::String("**/*.so".into())]),
            ),
            ("exclude", Value::List(vec![Value::String("**/x".into())])),
            ("strip_prefix", Value::String("build/out".into())),
            ("prefix", Value::String("lib".into())),
            (
                "rename",
                Value::Map(HashMap::from([(
                    "a".to_string(),
                    Value::String("b".into()),
                )])),
            ),
        ])
        .await;
        assert_eq!(String::from_utf8(def.hash).unwrap(), "9149852b0d10f17b");
    }

    /// `rename` is a dict, so its iteration order is not stable; the def hash
    /// must not depend on it or a target would spuriously miss cache.
    #[tokio::test]
    async fn rename_hash_is_independent_of_map_order() {
        let a = parse_group(&[(
            "rename",
            Value::Map(HashMap::from([
                ("x".to_string(), Value::String("1".into())),
                ("y".to_string(), Value::String("2".into())),
            ])),
        )])
        .await
        .hash;
        let b = parse_group(&[(
            "rename",
            Value::Map(HashMap::from([
                ("y".to_string(), Value::String("2".into())),
                ("x".to_string(), Value::String("1".into())),
            ])),
        )])
        .await
        .hash;
        assert_eq!(a, b);
    }

    #[tokio::test]
    async fn include_patterns_are_reflected_in_declared_outputs() {
        let def =
            parse_group(&[("include", Value::List(vec![Value::String("bin/**".into())]))]).await;
        let PathContent::Glob(ref g) = def.outputs[0].paths[0].content else {
            panic!("expected a glob path, got {:?}", def.outputs[0].paths[0]);
        };
        assert_eq!(g, "bin/**");
    }

    #[tokio::test]
    async fn aggregate_group_run_is_still_a_hard_error() {
        let def = parse_group(&[]).await;
        let err = run_group_err(&def, &[]).await;
        assert!(
            format!("{err:#}").contains("inlined before execution"),
            "{err:#}"
        );
    }

    // A minimal in-memory `Content` standing in for a dep's cached artifact.
    struct FakeArtifact {
        paths: Vec<String>,
        /// How many times `entry_paths` was asked — for a tar-backed artifact,
        /// each one is a header scan of the whole archive.
        listed: std::sync::atomic::AtomicUsize,
    }

    impl FakeArtifact {
        fn new(paths: &[&str]) -> Self {
            Self {
                paths: paths.iter().map(|s| (*s).to_string()).collect(),
                listed: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl hcore::hartifactcontent::Content for FakeArtifact {
        fn reader(&self) -> anyhow::Result<Box<dyn std::io::Read>> {
            anyhow::bail!("not used")
        }
        fn walk(
            &self,
        ) -> anyhow::Result<
            Box<dyn Iterator<Item = anyhow::Result<hcore::hartifactcontent::WalkEntry>> + '_>,
        > {
            Ok(Box::new(self.paths.iter().map(|p| {
                Ok(hcore::hartifactcontent::WalkEntry {
                    path: std::path::PathBuf::from(p),
                    kind: hcore::hartifactcontent::WalkEntryKind::File {
                        data: Box::new(std::io::Cursor::new(Vec::new())),
                        x: false,
                        size: 0,
                    },
                })
            })))
        }
        fn hashout(&self) -> anyhow::Result<String> {
            Ok("dephash".to_string())
        }
        fn entry_paths(&self) -> anyhow::Result<Vec<std::path::PathBuf>> {
            self.listed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Ok(self.paths.iter().map(std::path::PathBuf::from).collect())
        }
    }

    async fn run_group(def: &TargetDef, dep_paths: &[&[&str]]) -> anyhow::Result<RunResponse> {
        let deps: Vec<Arc<FakeArtifact>> = dep_paths
            .iter()
            .map(|paths| Arc::new(FakeArtifact::new(paths)))
            .collect();
        run_group_over(def, &deps).await
    }

    async fn run_group_over(
        def: &TargetDef,
        deps: &[Arc<FakeArtifact>],
    ) -> anyhow::Result<RunResponse> {
        let inputs = deps
            .iter()
            .map(|dep| input("//pkg:a", InputType::Dep, dep))
            .collect();
        run_group_inputs(def, inputs).await
    }

    fn input(
        addr: &str,
        r#type: InputType,
        content: &Arc<FakeArtifact>,
    ) -> hplugin::driver::RunInput {
        hplugin::driver::RunInput {
            artifact: hplugin::driver::inputartifact::InputArtifact {
                r#type,
                origin_id: addr.to_owned(),
                content: Arc::clone(content) as Arc<dyn hcore::hartifactcontent::Content>,
            },
            origin_id: addr.to_owned(),
            source_addr: parse_addr(addr).expect("addr"),
            filters: vec![],
            annotations: Default::default(),
        }
    }

    async fn run_group_inputs(
        def: &TargetDef,
        inputs: Vec<hplugin::driver::RunInput>,
    ) -> anyhow::Result<RunResponse> {
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, def, std::path::PathBuf::new());
        req.inputs = inputs;
        req.hashin = "hashin";
        Driver.run(req, &ctoken()).await
    }

    /// `RunResponse` has no `Debug`, so `expect_err` is unavailable.
    async fn run_group_err(def: &TargetDef, dep_paths: &[&[&str]]) -> anyhow::Error {
        match run_group(def, dep_paths).await {
            Ok(_) => panic!("expected an error, got Ok"),
            Err(e) => e,
        }
    }

    #[tokio::test]
    async fn run_produces_a_view_artifact_with_rewritten_paths() {
        let def = parse_group(&[
            ("strip_prefix", Value::String("build/out".into())),
            ("prefix", Value::String("lib".into())),
        ])
        .await;
        let resp = run_group(&def, &[&["build/out/server", "build/out/a/b.so"]])
            .await
            .expect("run");

        assert_eq!(resp.artifacts.len(), 1);
        let art = &resp.artifacts[0];
        assert!(
            matches!(art.content, outputartifact::Content::View(_)),
            "must produce a zero-copy view, not a packed artifact"
        );
        let mut paths: Vec<String> = hcore::hartifactcontent::Content::entry_paths(art)
            .expect("entry paths")
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        paths.sort();
        assert_eq!(paths, vec!["lib/a/b.so", "lib/server"]);
    }

    /// A group lists each dep once per run: the listing that builds the plan
    /// also seeds that dep's view, so neither the run nor a consumer asking the
    /// view for its paths or entries lists the dep again.
    #[tokio::test]
    async fn run_lists_each_dep_once() {
        let def = parse_group(&[("prefix", Value::String("lib".into()))]).await;
        let deps = [
            Arc::new(FakeArtifact::new(&["a", "b/c"])),
            Arc::new(FakeArtifact::new(&["d"])),
        ];
        let resp = run_group_over(&def, &deps).await.expect("run");

        let mut paths: Vec<String> = Vec::new();
        for art in &resp.artifacts {
            let content = hcore::hartifactcontent::Content::entry_paths(art).expect("paths");
            paths.extend(content.iter().map(|p| p.to_string_lossy().into_owned()));
        }
        paths.sort();
        assert_eq!(paths, vec!["lib/a", "lib/b/c", "lib/d"]);

        for (i, dep) in deps.iter().enumerate() {
            assert_eq!(
                dep.listed.load(std::sync::atomic::Ordering::Relaxed),
                1,
                "dep {i} listed more than once"
            );
        }
    }

    /// The artifact hashout must reflect the transform, since that is what
    /// carries the relocation into a consumer's input hash.
    #[tokio::test]
    async fn run_artifact_hashout_tracks_the_transform() {
        let lib = parse_group(&[("prefix", Value::String("lib".into()))]).await;
        let bin = parse_group(&[("prefix", Value::String("bin".into()))]).await;

        let a = run_group(&lib, &[&["x"]]).await.expect("run").artifacts[0]
            .hashout
            .clone();
        let b = run_group(&bin, &[&["x"]]).await.expect("run").artifacts[0]
            .hashout
            .clone();

        assert_ne!(a, b);
        assert_ne!(a, "dephash", "must not inherit the dep's hashout");
    }

    /// The string form is a transform like any other: it makes the group
    /// concrete so it reaches consumers' cache keys.
    #[tokio::test]
    async fn string_rename_makes_the_group_concrete() {
        let def = parse_group(&[("rename", Value::String("bin/myserver".into()))]).await;
        assert!(!def.transparent);
        assert!(!def.cache.enabled);
    }

    /// `rename` as a string fixes the destination, so a prefix alongside it
    /// would be computed and discarded — rejected rather than silently dropped.
    #[tokio::test]
    async fn string_rename_with_a_prefix_is_rejected() {
        let config = HashMap::from([
            ("deps".to_string(), deps_value(&["//pkg:a"])),
            ("rename".to_string(), Value::String("bin/s".into())),
            ("prefix".to_string(), Value::String("lib".into())),
        ]);
        // `ParseResponse` has no `Debug`, so `expect_err` is unavailable.
        let err = match Driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
            .await
        {
            Ok(_) => panic!("must reject dead prefix config"),
            Err(e) => e,
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("strip_prefix"), "{msg}");
    }

    /// The dict form coexists with prefixes: it places what it names and the
    /// prefixes place everything else.
    #[tokio::test]
    async fn dict_rename_with_a_prefix_is_allowed() {
        let config = HashMap::from([
            ("deps".to_string(), deps_value(&["//pkg:a"])),
            (
                "rename".to_string(),
                Value::Map(HashMap::from([(
                    "a/x".to_string(),
                    Value::String("out/x".into()),
                )])),
            ),
            ("prefix".to_string(), Value::String("lib".into())),
        ]);
        let def = Driver
            .parse(make_parse_req("//pkg:g", config), &ctoken())
            .await
            .expect("dict rename must coexist with a prefix")
            .target_def;
        assert!(!def.transparent);
    }

    /// The point of the string form: the author writes only a destination, and
    /// it applies to the dep's single output wherever that output lives.
    #[tokio::test]
    async fn string_rename_places_the_sole_output_without_naming_it() {
        let def = parse_group(&[("rename", Value::String("bin/myserver".into()))]).await;
        let resp = run_group(&def, &[&["build/out/server"]])
            .await
            .expect("run");
        let paths: Vec<String> = hcore::hartifactcontent::Content::entry_paths(&resp.artifacts[0])
            .expect("entry paths")
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        assert_eq!(paths, vec!["bin/myserver"]);
    }

    /// Two candidate outputs and one destination is a hard error naming both.
    #[tokio::test]
    async fn string_rename_with_two_outputs_is_rejected() {
        let def = parse_group(&[("rename", Value::String("bin/s".into()))]).await;
        let err = run_group_err(&def, &[&["a/server", "b/server"]]).await;
        let msg = format!("{err:#}");
        assert!(msg.contains("a/server"), "{msg}");
        assert!(msg.contains("b/server"), "{msg}");
        assert!(
            msg.contains("//pkg:g"),
            "error should name the group: {msg}"
        );
    }

    /// Every produced artifact's recorded `hashout` must equal what its own
    /// content answers with. The engine hands the `ViewContent` itself to
    /// consumers on the passthrough path while the *parent's* `hashin` is
    /// computed from the recorded field, so the two disagreeing would key a
    /// cache entry on a value nothing else uses.
    #[tokio::test]
    async fn recorded_hashout_matches_the_artifacts_own_content() {
        let def = parse_group(&[("prefix", Value::String("lib".into()))]).await;
        let resp = run_group(&def, &[&["a/x", "b/y"]]).await.expect("run");
        assert!(!resp.artifacts.is_empty());
        for art in &resp.artifacts {
            let outputartifact::Content::View(v) = &art.content else {
                panic!("expected a view artifact");
            };
            assert_eq!(
                art.hashout,
                v.view.hashout().expect("view hashout"),
                "recorded hashout must match the content's own"
            );
        }
    }

    /// A `strip_prefix` covering one dep but not another is legitimate — the
    /// typo check runs over the union, not per dep.
    #[tokio::test]
    async fn strip_prefix_covering_only_one_dep_is_accepted() {
        let def = parse_group(&[("strip_prefix", Value::String("build/out".into()))]).await;
        let resp = run_group(&def, &[&["build/out/server"], &["assets/logo.png"]])
            .await
            .expect("must accept a prefix that only covers one dep");
        assert_eq!(resp.artifacts.len(), 2);
    }

    #[tokio::test]
    async fn strip_prefix_matching_no_dep_is_rejected() {
        let def = parse_group(&[("strip_prefix", Value::String("nope".into()))]).await;
        let err = run_group_err(&def, &[&["build/out/server"]]).await;
        let msg = format!("{err:#}");
        assert!(msg.contains("nope"), "{msg}");
        assert!(
            msg.contains("build/out/server"),
            "should list what is available: {msg}"
        );
    }

    #[tokio::test]
    async fn rename_typo_is_rejected_naming_the_group() {
        let def = parse_group(&[(
            "rename",
            Value::Map(HashMap::from([(
                "sever".to_string(),
                Value::String("bin/s".into()),
            )])),
        )])
        .await;
        let err = run_group_err(&def, &[&["server"]]).await;
        let msg = format!("{err:#}");
        assert!(msg.contains("sever"), "{msg}");
        assert!(
            msg.contains("//pkg:g"),
            "error should name the group: {msg}"
        );
    }

    /// Two files colliding must fail here, naming the group, rather than
    /// surfacing later as a staging error inside an unrelated consumer.
    #[tokio::test]
    async fn collision_fails_in_the_group_not_the_consumer() {
        let def = parse_group(&[("strip_prefix", Value::String("a".into()))]).await;
        let err = run_group_err(&def, &[&["a/x", "x"]]).await;
        let msg = format!("{err:#}");
        assert!(msg.contains("collision"), "{msg}");
        assert!(
            msg.contains("//pkg:g"),
            "error should name the group: {msg}"
        );
    }

    /// Run a group that strips `out` over one-file deps `(addr, type, path)`:
    /// the error, or `None` where the run is accepted.
    async fn strip_out(deps: &[(&str, InputType, &str)]) -> Option<String> {
        let def = parse_group(&[("strip_prefix", Value::String("out".into()))]).await;
        let inputs = deps
            .iter()
            .map(|(addr, r#type, path)| input(addr, *r#type, &Arc::new(FakeArtifact::new(&[path]))))
            .collect();
        run_group_inputs(&def, inputs)
            .await
            .err()
            .map(|e| format!("{e:#}"))
    }

    /// Two deps on one path fail in both orders, whichever would have won.
    #[tokio::test]
    async fn deps_landing_on_one_path_are_refused() {
        let a = ("//a:cfg", InputType::Dep, "a/out/cfg");
        let b = ("//b:cfg", InputType::Dep, "b/out/cfg");
        for deps in [[a, b], [b, a]] {
            let msg = strip_out(&deps).await.expect("a collision");
            for part in [
                "group //pkg:g",
                "'a/out/cfg' of //a:cfg",
                "'b/out/cfg' of //b:cfg",
                "land on 'cfg'",
                "`prefix`",
            ] {
                assert!(msg.contains(part), "{part} is not in: {msg}");
            }
        }
    }

    fn rename_dict(entries: &[(&str, &str)]) -> Value {
        Value::Map(
            entries
                .iter()
                .map(|(src, dst)| ((*src).to_owned(), Value::String((*dst).into())))
                .collect(),
        )
    }

    /// A destination that leaves the sandbox, or that names nothing, is refused
    /// where the group is parsed.
    #[tokio::test]
    async fn a_destination_outside_the_sandbox_is_refused_at_parse() {
        for (value, why) in [
            ("/", "absolute"),
            ("/opt/app", "absolute"),
            ("..", "`..`"),
            ("../../x", "`..`"),
            ("a/../b", "`..`"),
            ("a/..", "`..`"),
            ("", "empty"),
            (".", "empty"),
            ("./", "empty"),
        ] {
            for (option, config) in [
                ("prefix", Value::String(value.into())),
                ("rename", Value::String(value.into())),
                ("rename", rename_dict(&[("a/x", value)])),
            ] {
                let err = try_parse(&[(option, config)])
                    .await
                    .err()
                    .unwrap_or_else(|| panic!("{option} {value:?} is accepted"));
                let msg = format!("{err:#}");
                for part in ["//pkg:g", option, &format!("{value:?}"), why] {
                    assert!(msg.contains(part), "{option} {value:?}: {part} in {msg}");
                }
            }
        }
    }

    /// Two spellings of one destination are one path, for the check within a
    /// dep, the check across deps, and what a consumer stages.
    #[tokio::test]
    async fn spellings_of_one_destination_are_one_path() {
        let twice = rename_dict(&[("a/cfg", "etc/cfg"), ("b/cfg", "./etc//cfg/")]);
        let def = parse_group(&[("rename", twice)]).await;
        for deps in [&[&["a/cfg", "b/cfg"][..]][..], &[&["a/cfg"], &["b/cfg"]]] {
            let msg = format!("{:#}", run_group_err(&def, deps).await);
            assert!(msg.contains("collision"), "{msg}");
        }

        let mut seen = Vec::new();
        for prefix in ["lib/x", "./lib//x/"] {
            let def = parse_group(&[("prefix", Value::String(prefix.into()))]).await;
            let resp = run_group(&def, &[&["f"]]).await.expect("run");
            let artifact = resp.artifacts.first().expect("a view");
            let paths = hcore::hartifactcontent::Content::entry_paths(artifact).expect("paths");
            let paths: Vec<_> = paths.into_iter().map(|p| p.into_os_string()).collect();
            seen.push((artifact.hashout.clone(), paths));
        }
        assert_eq!(seen[0], seen[1], "one hashout and one spelling");
    }

    /// `//a:t[a/out/x]` gives the group `x` and nothing else, so the file it
    /// left out neither lands nor collides.
    #[tokio::test]
    async fn a_filter_on_a_dep_narrows_what_is_relocated() {
        let def = parse_group(&[("strip_prefix", Value::String("out".into()))]).await;
        let filtered = |addr: &str, paths: &[&str], filter: &str| {
            let mut dep = input(addr, InputType::Dep, &Arc::new(FakeArtifact::new(paths)));
            dep.filters = vec![filter.to_owned()];
            dep
        };
        let inputs = vec![
            filtered("//a:t", &["a/out/x", "a/out/y"], "a/out/x"),
            filtered("//b:t", &["b/out/x", "b/out/y"], "**/y"),
        ];
        let resp = run_group_inputs(&def, inputs).await.expect("run");
        let paths: Vec<_> = resp
            .artifacts
            .iter()
            .flat_map(|a| hcore::hartifactcontent::Content::entry_paths(a).expect("paths"))
            .collect();
        assert_eq!(paths, ["x", "y"].map(std::path::PathBuf::from));
    }

    /// Two targets that emit the same path are two files, moved or not.
    #[tokio::test]
    async fn one_path_of_two_targets_is_refused() {
        let msg = strip_out(&[
            ("//a:x", InputType::Dep, "a/out/cfg"),
            ("//a:y", InputType::Dep, "a/out/cfg"),
        ])
        .await
        .expect("a collision");
        assert!(msg.contains("//a:x") && msg.contains("//a:y"), "{msg}");
    }

    /// One dep listed twice, or two views of the same workspace file, is one
    /// file on its one path.
    #[tokio::test]
    async fn one_file_reached_twice_is_accepted() {
        for [first, second] in [
            ["//a:cfg", "//a:cfg"],
            ["//@heph/fs:file@f=out/cfg", "//@heph/fs:glob@p=out"],
        ] {
            let refused = strip_out(&[
                (first, InputType::Dep, "out/cfg"),
                (second, InputType::Dep, "out/cfg"),
            ])
            .await;
            assert_eq!(refused, None, "{first} and {second}");
        }
    }

    /// Two workspace files are two files, though one provider exposes both.
    #[tokio::test]
    async fn two_workspace_files_on_one_path_are_refused() {
        let msg = strip_out(&[
            ("//@heph/fs:file@f=out/cfg", InputType::Dep, "out/cfg"),
            ("//@heph/fs:file@f=cfg", InputType::Dep, "cfg"),
        ])
        .await
        .expect("a collision");
        assert!(msg.contains("'cfg' of //@heph/fs:file@f=cfg"), "{msg}");
    }

    /// A support file keeps its path, and an output of the same dep can be
    /// moved onto it.
    #[tokio::test]
    async fn an_output_moved_onto_a_support_file_is_refused() {
        let output = ("//a:t", InputType::Dep, "a/out/cfg");
        let msg = strip_out(&[output, ("//a:t", InputType::Support, "cfg")])
            .await
            .expect("a collision");
        assert!(msg.contains("'a/out/cfg' of //a:t"), "{msg}");

        let refused = strip_out(&[output, ("//a:t", InputType::Support, "a/out/cfg")]).await;
        assert_eq!(refused, None, "the support file is where the output was");
    }

    /// Support files can be many. A group that only drops files of one dep
    /// cannot make two meet, so it does not list them.
    #[tokio::test]
    async fn support_files_are_listed_only_where_they_can_collide() {
        let listed = async |key: &str, value: &str| {
            let def = parse_group(&[(key, Value::String(value.into()))]).await;
            let support = Arc::new(FakeArtifact::new(&["lib"]));
            let output = Arc::new(FakeArtifact::new(&["bin"]));
            let inputs = vec![
                input("//a:t", InputType::Dep, &output),
                input("//a:t", InputType::Support, &support),
            ];
            run_group_inputs(&def, inputs).await.expect("run");
            support.listed.load(std::sync::atomic::Ordering::Relaxed)
        };
        assert_eq!(listed("include", "bin").await, 0);
        assert_eq!(listed("prefix", "x").await, 1);
    }
}
