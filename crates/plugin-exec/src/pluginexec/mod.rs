mod entrypoint_mode;
mod filterenv;
mod not_found;
mod spec;

use anyhow::Context;
use async_trait::async_trait;
use hcore::case_clash::CaseNames;
use hcore::debug_hash::DebugHasher;
use hcore::hasync::Cancellable;
use hdriver_support::driver_managed::{ManagedRunRequest, ManagedRunResponse};
use hdriver_support::redact;
use hexecrunner::RunnerRef;
use hplugin::driver::sandbox::EnvValue;
use hplugin::driver::targetdef::path::{CodegenMode, Content, Path};
use hplugin::driver::targetdef::{
    Input, InputMode, InputOrigin, Output, TargetDef as EngineTargetDef,
};
use hplugin::driver::{
    ApplyTransitiveRequest, ApplyTransitiveResponse, ConfigRequest, ConfigResponse, ParseRequest,
    ParseResponse, TargetAddr, outputartifact,
};
use hproc::proc_exec;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::io::Write;
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io;
use xxhash_rust::xxh3::Xxh3Default;

const SHELL_INIT_SH: &str = include_str!("./init.sh");

/// 2: the def hash holds the names of the dep and tool groups, not their
/// inputs.
const EXEC_DEF_FORMAT_VERSION: u32 = 2;

/// Supplies the builtin-utility shim directory, on demand.
///
/// It is a closure, not a path, so the directory is created only when a target
/// runs. It is not a dependency on the `coreutils` crate, because most of the
/// workspace links this crate: every build and test binary that wants the exec
/// driver would then link about forty utility crates too.
pub type CoreutilsShims = Arc<dyn Fn() -> anyhow::Result<PathBuf> + Send + Sync>;

pub struct Driver {
    name: String,
    /// PATH the driver injects into target processes. Empty falls back to a hardcoded default.
    search_path: Vec<String>,
    /// Workspace-wide default exec runner, from the driver's `runner:` option.
    ///
    /// It moves a whole workspace into an environment without an edit to every
    /// BUILD file. `parse` turns it into the same hashed `Input` as an explicit
    /// `runner =`. A default that reached the child but not the cache key would
    /// keep serving the artifacts cached before it was set.
    default_runner: Option<String>,
    /// Whether this driver puts heph's builtin utilities on its targets' PATH,
    /// from the `coreutils:` option. The option defaults to on, so a recipe
    /// behaves the same on both hosts. A driver built directly, not from
    /// options, starts with it off: only a host that knows the heph home can
    /// supply the shims.
    coreutils_enabled: bool,
    /// The toolbox version to hash, and how to get its shim directory. The host
    /// supplies both, because it knows the heph home. `None` while the toolbox
    /// is off.
    coreutils: Option<(u32, CoreutilsShims)>,
    /// Resolved on first use and reused.
    coreutils_dir: std::sync::OnceLock<PathBuf>,
    /// True when this driver wraps the target's command in a shell, so `argv[0]`
    /// is the driver's and not the target's. Only then may it be resolved on
    /// the ambient PATH: see [`Driver::resolve_shell`].
    wraps_in_shell: bool,
    /// The absolute shell, resolved once on first use.
    shell_path: std::sync::OnceLock<PathBuf>,
    wrap_run: fn(&std::path::Path, &[String]) -> anyhow::Result<Vec<String>>,
    wrap_run_shell: fn(&std::path::Path, &[String]) -> anyhow::Result<Vec<String>>,
    /// Whether this driver's `run`, `env` and `runtime_env` may hold a deferred
    /// reference. See [`spec::TargetSpec::run`].
    run_is_deferrable: bool,
}

#[derive(Clone, Default, serde::Serialize)]
struct TargetDef {
    /// The command, still holding any `${read://…}` an author wrote.
    ///
    /// Not resolved here: a `TargetDef` must be a pure function of the spec, so
    /// that `heph query` and `heph inspect def` never trigger a build. The
    /// value arrives at `run`, through `RunRequest::resolve`.
    pub run: Vec<hplugin::driver::Deferred<String>>,
    /// Deps wired into SRC_*/LIST_* at runtime and in the cache key: the group
    /// names through the def hash, the inputs through the engine's record of
    /// each (its `origin_id` and content, never its address or order). Built
    /// from `deps` and from transitive Deps with `hash=true, runtime=true`.
    pub dep_group_inputs: BTreeMap<String, Vec<Input>>,
    /// Deps wired into SRC_*/LIST_* at runtime but left out of the def hash:
    /// a change to a runtime dep must not invalidate the cache. Built from
    /// `runtime_deps` and from transitive Deps with `hash=false, runtime=true`.
    pub runtime_dep_group_inputs: BTreeMap<String, Vec<Input>>,
    /// Tools, keyed as `dep_group_inputs` are.
    pub tool_group_inputs: BTreeMap<String, Vec<Input>>,
    /// Declared outputs (`out`), normalized and keyed by group. Folded into
    /// the def hash: the paths are wired into `$OUT`/`$OUT_<group>` and decide
    /// what the sandbox captures. A BTreeMap, so the hash does not depend on
    /// the iteration order of the `spec.outputs` HashMap.
    pub outputs: BTreeMap<String, Vec<Path>>,
    /// Declared `support_files`, normalized. Hashed like `outputs`, because
    /// they are packed into the target's artifact set.
    pub support_files: Vec<Path>,
    /// Unresolved like `run`, and for the same reason. `Deferred`'s `Hash` leaves
    /// out which target a `${read://…}` or a `${src://…}` names: the key binds
    /// the content to its place.
    pub env: BTreeMap<String, hplugin::driver::Deferred<String>>,
    /// Host snapshots only: a name the target (or a dependency's hashed
    /// transitive `Pass`) passes, with the host value read at parse. A
    /// dependency's hashed transitive literal goes to `env` instead.
    pub pass_env: BTreeMap<String, String>,
    pub runtime_pass_env: Vec<String>,
    pub runtime_env: HashMap<String, hplugin::driver::Deferred<String>>,
    /// Exec runner for this target, already resolved (per-target field, then
    /// the driver default, then none).
    ///
    /// **Absent from `Hash`**, like `hash_deps`. `parse` emits an `Input` for
    /// it, and the engine folds that input's hashout into `hashin`. Two runner
    /// targets that emit a byte-identical `runner.json` describe the same
    /// environment and must share cache entries. Hashing the address here would
    /// prevent that, and would move the recorded key of every target.
    pub runner: Option<TargetAddr>,
    /// `entrypoint = True`: the target runs in the caller's environment and is
    /// not built (see [`entrypoint_mode`]). `None` for every other target, and
    /// then absent from both the hash and the serialized def, so the recorded
    /// exec and bash defs keep their hashes (pinned by
    /// `exec_def_hash_golden_populated`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entrypoint: Option<entrypoint_mode::EntrypointMode>,
}

impl Hash for TargetDef {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        EXEC_DEF_FORMAT_VERSION.hash(state);
        self.run.hash(state);
        // Names only. `$SRC_<G>` is set for a group whose deps staged nothing,
        // so its name is the def's. What fills it is in the engine's record of
        // each hashed input, and nothing else about an input may be added
        // here: an address, an id or an index would move the key on a rename
        // or a reorder the run cannot see.
        hash_group_names(&self.dep_group_inputs, state);
        // Without runtime_dep_group_inputs: runtime_deps and runtime-only
        // transitives must not affect the cache key.
        hash_group_names(&self.tool_group_inputs, state);
        hash_outputs_sans_codegen(&self.outputs, state);
        self.support_files.hash(state);
        self.env.hash(state);
        self.pass_env.hash(state);
        // Without runtime_pass_env and runtime_env, which must not affect the
        // cache key either.
        //
        // `entrypoint` only when set, so the recorded keys of targets without
        // the flag stay valid.
        if let Some(mode) = &self.entrypoint {
            "entrypoint".hash(state);
            mode.hash(state);
        }
    }
}

/// The names of `groups`, in order.
fn hash_group_names<H: std::hash::Hasher>(groups: &BTreeMap<String, Vec<Input>>, state: &mut H) {
    state.write_usize(groups.len());
    for name in groups.keys() {
        name.as_str().hash(state);
    }
}

/// `outputs` as the def hash sees them: every path's `codegen_tree` read as
/// [`CodegenMode::None`].
///
/// No codegen mode reaches the def hash. The mode decides whether a run's
/// outputs are copied back, written over the sources, or neither. It never
/// changes what the run produces, so hashing it would miss the cache for
/// identical outputs. `materialize_codegen_tree` takes the mode from the
/// current def, not from the cache entry, so an entry stored under one mode is
/// written back under the def's current mode. That is sound because an
/// `in_place` transform must be idempotent (the `codegen` field's contract).
///
/// The def itself keeps the real mode, and `Path`'s derived `Hash` still
/// hashes it.
///
/// Streamed, with no intermediate collection: this runs on every exec/bash def
/// hash, warm runs included. It feeds the hasher the same sequence as std's
/// `Hash for BTreeMap<String, Vec<Path>>`: the map's length, then per entry in
/// key order the key as a `str`, the Vec's length, and each path. std writes
/// both lengths through `Hasher::write_length_prefix`. A stable `Hasher` can
/// only have its default, which is `write_usize`. So a def with no codegen has
/// the same hash as if `outputs` were hashed directly (pinned by
/// `exec_def_hash_golden_populated`).
fn hash_outputs_sans_codegen<H: std::hash::Hasher>(
    outputs: &BTreeMap<String, Vec<Path>>,
    state: &mut H,
) {
    state.write_usize(outputs.len());
    for (group, paths) in outputs {
        group.as_str().hash(state);
        state.write_usize(paths.len());
        for path in paths {
            PathSansCodegen(path).hash(state);
        }
    }
}

/// A [`Path`] hashed field for field as its derived `Hash`, with
/// `codegen_tree` read as [`CodegenMode::None`]. See [`hash_outputs_sans_codegen`].
struct PathSansCodegen<'a>(&'a Path);

impl Hash for PathSansCodegen<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        let Path {
            content,
            codegen_tree: _,
            collect,
        } = self.0;
        content.hash(state);
        CodegenMode::None.hash(state);
        collect.hash(state);
    }
}

fn bash_args(so: Vec<String>, lo: Vec<String>) -> Vec<String> {
    // Bash also interprets a number of multi-character options. These options must appear on the command line
    // before the single-character options to be recognized.
    let mut args = vec!["bash".to_string(), "--noprofile".to_string()];

    args.extend(lo);
    args.push("-o".to_string());
    args.push("pipefail".to_string());
    args.extend(so);

    args
}

#[derive(serde::Serialize)]
struct InitLine {
    /// 1-based line number.
    n: usize,
    /// Line number padded to the width of the largest number, for `show`.
    label: String,
    /// The command text.
    text: String,
    /// The command text wrapped as a single bash single-quoted token, safe to
    /// drop into the `__heph_cmds` array even when `text` spans multiple lines
    /// or contains single quotes.
    quoted: String,
}

/// Wrap `s` in single quotes for bash, escaping embedded single quotes via the
/// `'\''` idiom. Newlines inside `s` are preserved literally.
fn bash_squote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Convert a dep-map group name into a valid environment-variable name
/// segment. POSIX env var names allow only `[A-Za-z0-9_]`; group names may
/// contain other characters (`.`, `-`, `/`, etc.). So the name is uppercased,
/// and every char outside `[A-Z0-9_]` becomes `_`. The result is always
/// used with a leading `SRC_`/`OUT_`/`TOOL_` prefix, so the first-char
/// (no leading digit) rule is already satisfied by the caller.
fn env_key_segment(group: &str) -> String {
    group
        .chars()
        .map(|c| {
            let u = c.to_ascii_uppercase();
            if u.is_ascii_alphanumeric() || u == '_' {
                u
            } else {
                '_'
            }
        })
        .collect()
}

/// A `{group: [addr]}` spec attribute as a list ordered by group name.
///
/// Every such attribute arrives as a `HashMap`, whose iteration order is
/// randomized per instance. In map order, the order of `def.inputs`, and
/// anything derived from an input's position in it, would differ between
/// processes. A def hash that depends on that order never hits the cache.
fn sorted_by_group(m: HashMap<String, Vec<String>>) -> Vec<(String, Vec<String>)> {
    let mut v: Vec<(String, Vec<String>)> = m.into_iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    v
}

// ---- Parse helpers ----
//
// Their output is pinned by `exec_def_hash_golden_populated`.

// What an input's `origin_id` starts with: `<prefix>|<group>`. The run reads
// a group's inputs as one set, so they share an id and nothing in it says
// where the target lists each. No prefix holds a `|`, so an id reads one way
// whatever the group's name holds. A hash-only kind leaves the group out
// ([`origin_id`]).
//
// This driver gives each prefix to one kind of input, hashed or not: staging
// learns from the id which inputs the key holds. There is one exception, made
// after `parse`: an introspect dep under `runtime_deps` expands to hashed
// inputs of the same id. It only affects the order in which read-only inputs
// are linked. An input merged from a dep's `transitive` joins the same
// variables as the target's own, under a prefix of its own.
const DEP: &str = "dep";
const HASH_DEP: &str = "hash_dep";
const RUNTIME_DEP: &str = "runtime_dep";
const TOOL: &str = "tool";
const TRANSITIVE_DEP: &str = "transitive_dep";
const TRANSITIVE_HASH_DEP: &str = "transitive_hash_dep";
const TRANSITIVE_RUNTIME_DEP: &str = "transitive_runtime_dep";
/// Neither staged nor in the key.
const TRANSITIVE_UNUSED_DEP: &str = "transitive_unused_dep";
const TRANSITIVE_TOOL: &str = "transitive_tool";
const TRANSITIVE_RUNTIME_TOOL: &str = "transitive_runtime_tool";

/// The `origin_id` of the inputs of `group` that `prefix` is the kind of.
///
/// Without the group's name for the hash-only kinds: a run is shown neither
/// their files nor the name, so all of them are one set and renaming a group
/// moves no key. `Input::dep_name` still has the name.
fn origin_id(prefix: &str, group: &str) -> String {
    let group = match prefix {
        HASH_DEP | TRANSITIVE_HASH_DEP => "",
        _ => group,
    };
    format!("{prefix}|{group}")
}

/// The inputs a `{group: [addr]}` dep attribute declares, ordered by group.
///
/// Sorted, not `HashMap` order: this is the order of `def.inputs`, which is
/// the order they are staged in, so in map order it would differ between
/// processes.
pub(crate) fn build_dep_inputs(
    pkg: &hmodel::htpkg::PkgBuf,
    deps: HashMap<String, Vec<String>>,
    origin_prefix: &str,
    origin: InputOrigin,
    hashed: bool,
    runtime: bool,
    read_only_groups: &std::collections::HashSet<String>,
) -> anyhow::Result<Vec<(String, Input)>> {
    let mut out = Vec::new();
    for (k, v) in sorted_by_group(deps) {
        let read_only = read_only_groups.contains(&k);
        for v in v {
            let annotations = if read_only {
                BTreeMap::from([(
                    hdriver_support::stage::READ_ONLY_ANNOTATION.to_string(),
                    "true".to_string(),
                )])
            } else {
                BTreeMap::new()
            };
            out.push((
                k.clone(),
                Input {
                    dep_name: k.clone(),
                    r#ref: TargetAddr::parse(&v, pkg)?,
                    mode: InputMode::Standard,
                    origin_id: origin_id(origin_prefix, &k),
                    annotations,
                    hashed,
                    runtime,
                    origin,
                },
            ));
        }
    }
    Ok(out)
}

/// The inputs a `tools` attribute declares, ordered by group.
pub(crate) fn build_tool_inputs(
    pkg: &hmodel::htpkg::PkgBuf,
    tools: HashMap<String, Vec<String>>,
) -> anyhow::Result<Vec<(String, Input)>> {
    let mut out = Vec::new();
    for (k, v) in sorted_by_group(tools) {
        for v in v {
            out.push((
                k.clone(),
                Input {
                    dep_name: k.clone(),
                    r#ref: TargetAddr::parse(&v, pkg)?,
                    mode: InputMode::Tool,
                    origin_id: origin_id(TOOL, &k),
                    annotations: tool_annotations(),
                    hashed: true,
                    runtime: true,
                    origin: InputOrigin::Tools,
                },
            ));
        }
    }
    Ok(out)
}

/// The annotations of every tool input, declared by the target or reached
/// through a dependency's transitive closure alike.
///
/// A target runs its tools and never changes them. So the OS sandbox runner
/// stages each tool once into the shared stage dir and links it in, instead of
/// copying every tool into every sandbox. `stage_per_file` forces one link per
/// file. The code that consumes tools reads each input's file list and puts
/// every tool file into a flat `bin/` dir by basename. The default staging
/// lists only one symlink, to the root of the subtree.
///
/// In the key, through each tool's record: a staged file has its write bits
/// stripped, which a run can observe (and copy into an output).
fn tool_annotations() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("unpack_root".to_string(), TOOLS_UNPACK_ROOT.to_string()),
        (
            hdriver_support::stage::READ_ONLY_ANNOTATION.to_string(),
            "true".to_string(),
        ),
        (
            hdriver_support::stage::STAGE_PER_FILE_ANNOTATION.to_string(),
            "true".to_string(),
        ),
    ])
}

/// `(group, input)` pairs, grouped in order.
pub(crate) fn grouped(inputs: &[(String, Input)]) -> BTreeMap<String, Vec<Input>> {
    let mut out: BTreeMap<String, Vec<Input>> = BTreeMap::new();
    for (group, input) in inputs {
        out.entry(group.clone()).or_default().push(input.clone());
    }
    out
}

/// Fold a transitive closure's tools and deps into a def: every one joins
/// `inputs`, and the runtime ones are wired into their groups. Env is the
/// caller's to fold, because the two drivers place it differently.
pub(crate) fn fold_transitive_inputs(
    sandbox: &hplugin::driver::sandbox::Sandbox,
    inputs: &mut Vec<Input>,
    tool_groups: &mut BTreeMap<String, Vec<Input>>,
    dep_groups: &mut BTreeMap<String, Vec<Input>>,
    runtime_dep_groups: &mut BTreeMap<String, Vec<Input>>,
) {
    for tool in &sandbox.tools {
        let input = Input {
            dep_name: tool.group.clone(),
            r#ref: tool.r#ref.clone(),
            mode: InputMode::Tool,
            origin_id: origin_id(
                if tool.hash {
                    TRANSITIVE_TOOL
                } else {
                    TRANSITIVE_RUNTIME_TOOL
                },
                &tool.group,
            ),
            annotations: tool_annotations(),
            hashed: tool.hash,
            runtime: true,
            // Merged from a dep's `transitive`: the engine's merge record
            // names where it was declared, not the consumer's options.
            origin: InputOrigin::Unspecified,
        };
        tool_groups
            .entry(tool.group.clone())
            .or_default()
            .push(input.clone());
        inputs.push(input);
    }
    for dep in &sandbox.deps {
        let input = Input {
            dep_name: dep.group.clone(),
            r#ref: dep.r#ref.clone(),
            mode: InputMode::Standard,
            // Never the target that declared it: two deps handing down the
            // same file hand down the same input.
            origin_id: origin_id(
                match (dep.hash, dep.runtime) {
                    (true, true) => TRANSITIVE_DEP,
                    (true, false) => TRANSITIVE_HASH_DEP,
                    (false, true) => TRANSITIVE_RUNTIME_DEP,
                    (false, false) => TRANSITIVE_UNUSED_DEP,
                },
                &dep.group,
            ),
            annotations: BTreeMap::new(),
            hashed: dep.hash,
            runtime: dep.runtime,
            origin: InputOrigin::Unspecified,
        };
        // Route into runtime wiring only when the dep is meant to be available
        // at runtime. Hash-only transitive deps still need to appear in
        // `inputs` so the engine resolves them (and folds their hashout into a
        // hashin), but they must not be wired into SRC_*/LIST_*.
        if dep.runtime {
            let target_map = if dep.hash {
                &mut *dep_groups
            } else {
                &mut *runtime_dep_groups
            };
            target_map
                .entry(dep.group.clone())
                .or_default()
                .push(input.clone());
        }
        inputs.push(input);
    }
}

/// `SRC`/`SRC_<GROUP>` for a dep group.
pub(crate) fn src_key(group: &str) -> String {
    if group.is_empty() {
        "SRC".to_string()
    } else {
        format!("SRC_{}", env_key_segment(group))
    }
}

/// `TOOL`/`TOOL_<GROUP>` for a tool group.
pub(crate) fn tool_key(group: &str) -> String {
    if group.is_empty() {
        "TOOL".to_string()
    } else {
        format!("TOOL_{}", env_key_segment(group))
    }
}

/// `TOOL_ROOT`/`TOOL_<GROUP>_ROOT`: where a tool group's packages were staged.
pub(crate) fn tool_root_key(group: &str) -> String {
    format!("{}_ROOT", tool_key(group))
}

/// How a tool group is named in an error: the unnamed group has no name to quote.
fn describe_tool_group(group: &str) -> String {
    if group.is_empty() {
        "the unnamed group (`\"\"`)".to_string()
    } else {
        format!("group {group:?}")
    }
}

/// `HEPH_TOOLS_DIR`: the directory every tool of a target is staged under. A
/// tool target's outputs sit at `<its package>/<its path>` below it whatever
/// group a consumer lists it in, so a launcher script can name the files
/// shipped beside it.
pub(crate) const TOOLS_DIR_KEY: &str = "HEPH_TOOLS_DIR";

/// The `unpack_root` of every tool input, own or transitive: one tree per
/// sandbox, which is what lets [`TOOLS_DIR_KEY`] have a single value.
const TOOLS_UNPACK_ROOT: &str = "tools";

/// The host environment a `"*"` passthrough carries: all of it except
/// [`TOOLS_DIR_KEY`]. When the host sets that one, heph itself runs inside a
/// target, and the variable names that target's tools. If it were passed, a
/// nested heph would refuse every target with tools under `pass_env = ["*"]`,
/// and would give a target without tools another sandbox's tool tree.
fn host_env_for_wildcard() -> impl Iterator<Item = (String, String)> {
    std::env::vars().filter(|(k, _)| k != TOOLS_DIR_KEY)
}

/// Refuse a target whose `$TOOL_<G>_ROOT` would be ambiguous, at parse rather
/// than at run, so `heph query`/`inspect` report it too. Two rules:
///
/// - a group's root variable is another group's `TOOL_<G>` (`tools = {"": …,
///   "root": …}` both claim `TOOL_ROOT`): either value would replace the other;
/// - a name the target sets (`declared`: `(what sets it, name)`) is a group's
///   root variable or [`TOOLS_DIR_KEY`]: heph's value would silently win over
///   it.
///
/// `"*"` in `declared` is a passthrough wildcard, not a name, and is ignored.
/// Free for a target with no tool group: `declared` is only built when there is
/// a group to check it against. Of several violations, the first by name is
/// reported, so the error does not follow a map's iteration order.
fn check_tool_root_keys<'a, D>(
    addr: &hmodel::htaddr::Addr,
    groups: &BTreeMap<String, Vec<Input>>,
    declared: impl FnOnce() -> D,
) -> anyhow::Result<()>
where
    D: IntoIterator<Item = (&'a str, &'a str)>,
{
    const SPELLING: &str = "Group names are uppercased and every character outside [A-Z0-9_] \
                            becomes `_`, so different spellings can reach the same name";
    if groups.is_empty() {
        return Ok(());
    }
    let by_tool_key: HashMap<String, &str> =
        groups.keys().map(|g| (tool_key(g), g.as_str())).collect();
    let mut by_root_key: HashMap<String, &str> = HashMap::with_capacity(groups.len());
    for group in groups.keys() {
        let root_key = tool_root_key(group);
        if let Some(other) = by_tool_key.get(&root_key) {
            anyhow::bail!(
                "{}: tool {} and tool {} both set `{root_key}`: it is the staged root of the \
                 first and the tool list of the second (`tools = {{{group:?}: …, {other:?}: \
                 …}}`). {SPELLING}; either group may also come from a dependency's \
                 `transitive` tools. Rename one of the groups",
                addr.format(),
                describe_tool_group(group),
                describe_tool_group(other),
            );
        }
        by_root_key.insert(root_key, group.as_str());
    }
    let first = declared()
        .into_iter()
        .filter(|(_, name)| *name != "*")
        .filter_map(|(source, name)| {
            if name == TOOLS_DIR_KEY {
                return Some((name, source, None));
            }
            by_root_key
                .get(name)
                .map(|group| (name, source, Some(*group)))
        })
        .min();
    if let Some((name, source, group)) = first {
        let Some(group) = group else {
            anyhow::bail!(
                "{}: `{name}` is set by {source}, but heph sets it itself for a target with \
                 tools, to the directory those tools are staged under, so that value would be \
                 replaced. Drop the `{name}` entry or stop passing it; a tool or command that \
                 needs the directory reads `${name}`",
                addr.format(),
            );
        };
        anyhow::bail!(
            "{}: `{name}` is set by {source}, but it is the staged root heph sets for tool {} \
             (`tools = {{{group:?}: …}}`), so that value would be replaced. {SPELLING}; the \
             group may come from a dependency's `transitive` tools. Drop the `{name}` entry, \
             stop passing it, or rename the tool group",
            addr.format(),
            describe_tool_group(group),
        );
    }
    Ok(())
}

/// What sets a name, as [`check_tool_root_keys`] reports it.
const SET_BY_ENV: &str = "the target's `env`";
const SET_BY_RUNTIME_ENV: &str = "the target's `runtime_env`";
const SET_BY_RUNTIME_PASS_ENV: &str = "the target's `runtime_pass_env`";
const SET_BY_PASS_ENV: &str = "the host through `pass_env` (named there, or exported by the \
                               host under `pass_env = [\"*\"]`)";
const SET_BY_TRANSITIVE: &str = "a dependency's `transitive` env";

/// Hashed and runtime-only dep groups merged so each group ends up with a
/// single `SRC_*` covering both: `deps` first, `runtime_deps` after.
pub(crate) fn merged_dep_groups<'d>(
    dep_groups: &'d BTreeMap<String, Vec<Input>>,
    runtime_dep_groups: &'d BTreeMap<String, Vec<Input>>,
) -> BTreeMap<&'d str, Vec<&'d Input>> {
    let mut merged: BTreeMap<&str, Vec<&Input>> = BTreeMap::new();
    for (group, inputs) in dep_groups.iter().chain(runtime_dep_groups) {
        merged
            .entry(group.as_str())
            .or_default()
            .extend(inputs.iter());
    }
    merged
}

/// `inputs` by `origin_id`, in the order each id is first seen: the inputs of
/// one id share one list file, which holds the files of all of them.
fn by_origin<'i>(inputs: impl IntoIterator<Item = &'i Input>) -> Vec<(&'i str, Vec<&'i Input>)> {
    // A group's inputs have a handful of ids at most, one per prefix.
    let mut out: Vec<(&str, Vec<&Input>)> = Vec::new();
    for input in inputs {
        match out.iter_mut().find(|(id, _)| *id == input.origin_id) {
            Some((_, same)) => same.push(input),
            None => out.push((&input.origin_id, vec![input])),
        }
    }
    out
}

/// The tools of `group` by `origin_id`, the ones that win a file name first:
/// the target's own, then those merged from a dep's `transitive`, the hashed
/// before the runtime-only. By kind and not by where the group lists them,
/// which for merged tools is the order of the deps, no part of the cache key.
fn tools_by_precedence<'i>(group: &str, tools: &'i [Input]) -> Vec<(&'i str, Vec<&'i Input>)> {
    let kinds =
        [TOOL, TRANSITIVE_TOOL, TRANSITIVE_RUNTIME_TOOL].map(|prefix| origin_id(prefix, group));
    let mut by_id = by_origin(tools);
    by_id.sort_by_key(|(id, _)| kinds.iter().position(|kind| kind == id));
    by_id
}

/// The references of `inputs` for a message about all of them, the first few
/// spelled out: a group can hold hundreds.
fn refs_label(inputs: &[&Input]) -> String {
    const SHOWN: usize = 3;
    let mut label = inputs
        .iter()
        .take(SHOWN)
        .map(|i| i.r#ref.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if let Some(more) = inputs.len().checked_sub(SHOWN).filter(|n| *n > 0) {
        label.push_str(&format!(" and {more} more"));
    }
    label
}

/// ` of <target>`, for the input that brought the staged `file`, or nothing.
/// It lists the inputs, so it is for an error only.
fn tool_of(inputs: &[hdriver_support::driver_managed::ManagedRunInput], file: &str) -> String {
    let brought = inputs.iter().find(|m| {
        let rel = std::path::Path::new(file).strip_prefix(&m.unpack_root);
        let listed = m.input.artifact.content.entry_paths().unwrap_or_default();
        rel.is_ok_and(|rel| listed.iter().any(|path| path == rel))
    });
    brought.map_or_else(String::new, |m| format!(" of {}", m.input.source_addr))
}

fn render_shell_init(run: &[String]) -> anyhow::Result<String> {
    let cmds = (!run.is_empty()).then(|| run.join("\n"));

    // Width of the largest line number so the `|` column in `show` stays aligned.
    let width = run.len().to_string().len();
    let lines: Vec<InitLine> = run
        .iter()
        .enumerate()
        .map(|(i, text)| {
            let n = i + 1;
            InitLine {
                n,
                label: format!("{n:>width$}"),
                quoted: bash_squote(text),
                text: text.clone(),
            }
        })
        .collect();

    let mut env = minijinja::Environment::new();
    env.add_template("init.sh", SHELL_INIT_SH)
        .context("compile init.sh template")?;
    env.get_template("init.sh")
        .context("load init.sh template")?
        .render(minijinja::context! {
            args_mode => false,
            cmds,
            lines => minijinja::value::Serde(lines),
        })
        .context("render init.sh template")
}

/// `init.sh` in args mode, for the `--shell` of a run that accepts args
/// (`RunOptions.args.is_some()`, even when empty).
///
/// It holds one command line: exec's resolved argv, or bash's invocation of the
/// script, each word quoted. The args follow it: a helper's own when it is
/// given any, otherwise the caller's (bash's positional parameters, kept in
/// `__heph_args`). With one line there are `run`, `xrun`, `show` and `showl`,
/// and no `runN`. It has its own branch of the template that
/// [`render_shell_init`] uses, so it cannot change the render without args.
pub(crate) fn render_args_shell_init(argv: &[String]) -> anyhow::Result<String> {
    let cmds = argv
        .iter()
        .map(|w| bash_squote(w))
        .collect::<Vec<_>>()
        .join(" ");
    let display = bash_squote(&cmds);
    let mut env = minijinja::Environment::new();
    env.add_template("init.sh", SHELL_INIT_SH)
        .context("compile init.sh template")?;
    env.get_template("init.sh")
        .context("load init.sh template")?
        .render(minijinja::context! { args_mode => true, cmds, display })
        .context("render init.sh template")
}

/// `program` on the `PATH` heph itself was launched with, for a shell heph
/// starts on the target's behalf. See [`Driver::resolve_shell`].
pub(crate) fn resolve_on_host_path(program: &str, driver: &str) -> anyhow::Result<PathBuf> {
    which::which(program).with_context(|| {
        format!(
            "the {driver} driver needs `{program}` and could not find it on the PATH heph was \
             launched with"
        )
    })
}

fn bash_args_shell(sandbox_dir: &std::path::Path, run: &[String]) -> anyhow::Result<Vec<String>> {
    let rendered = render_shell_init(run)?;
    let init_path = sandbox_dir.join("init.sh");
    std::fs::write(&init_path, rendered).context("write init.sh")?;

    Ok(bash_args(
        vec!["-i".to_string()],
        vec!["--norc".to_string()],
    ))
}

/// The caller's `PROMPT_COMMAND`, while heph's own holds that name. `init.sh`
/// puts it back and unsets this.
const CALLER_PROMPT_COMMAND_ENV: &str = "__HEPH_PROMPT_COMMAND";

/// What bash runs just before a `--shell`'s first prompt: `init.sh`, in the
/// interactive shell itself, so its `"$@"` is the shell's.
///
/// If `init.sh` fails, the session goes on without its helpers, so this prints a
/// message. `init.sh` clears this variable on its first lines. If bash could not
/// read `init.sh`, the failure path here clears it instead. Otherwise the command
/// would run before every prompt and reach every child. Built from bytes because
/// a sandbox path need not be UTF-8.
fn shell_prompt_command(init: &std::path::Path) -> OsString {
    let mut out = b". '".to_vec();
    for &b in init.as_os_str().as_bytes() {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.extend_from_slice(
        format!(
            "' || {{ echo \"heph: the shell's setup failed to load (status $?), so its helpers \
             may be missing\" >&2; [ -z \"${{{CALLER_PROMPT_COMMAND_ENV}+x}}\" ] || {{ \
             PROMPT_COMMAND=${CALLER_PROMPT_COMMAND_ENV}; unset {CALLER_PROMPT_COMMAND_ENV}; \
             [ -n \"$PROMPT_COMMAND\" ] || unset PROMPT_COMMAND; }}; }}"
        )
        .as_bytes(),
    );
    OsString::from_vec(out)
}

/// The environment only a `--shell`'s bash needs, on top of the finished one.
///
/// Call it after the size filter, which must not drop the variable that starts
/// the session, and after the base env, whose `PROMPT_COMMAND` is the caller's.
/// Nothing here is on the def, so none of it reaches a hash.
fn add_shell_env(env: &mut Vec<(OsString, OsString)>, init: &std::path::Path) {
    let caller = env
        .iter()
        .find(|(k, _)| k == "PROMPT_COMMAND")
        .map_or_else(OsString::new, |(_, v)| v.clone());
    // Apple's bash checks this before the first prompt, so `init.sh` is too late.
    let silence = "BASH_SILENCE_DEPRECATION_WARNING";
    env.retain(|(k, _)| k != "PROMPT_COMMAND" && k != CALLER_PROMPT_COMMAND_ENV && k != silence);
    env.push((CALLER_PROMPT_COMMAND_ENV.into(), caller));
    env.push(("PROMPT_COMMAND".into(), shell_prompt_command(init)));
    env.push((silence.into(), "1".into()));
}

/// Threshold above which the bash command body is spilled to a script file
/// in the sandbox instead of being passed inline via `-c`. Keeps argv small
/// for tall generated scripts.
const BASH_C_INLINE_MAX: usize = 500;

/// The shell a wrapped command runs in, and the name it answers to on a
/// target's `PATH` (see [`Driver::shell_bin_dir`]).
const SHELL_PROGRAM: &str = "bash";

pub fn bash_args_public(
    sandbox_dir: &std::path::Path,
    cmd: &str,
    termargs: Vec<String>,
) -> anyhow::Result<Vec<String>> {
    let mut args = if cmd.len() > BASH_C_INLINE_MAX {
        let script_path = sandbox_dir.join("cmd.sh");
        std::fs::write(&script_path, cmd).context("write cmd.sh")?;
        bash_args(
            vec![
                "-u".to_string(),
                "-e".to_string(),
                script_path.to_string_lossy().into_owned(),
            ],
            vec!["--norc".to_string()],
        )
    } else {
        bash_args(
            vec![
                "-u".to_string(),
                "-e".to_string(),
                "-c".to_string(),
                cmd.to_string(),
            ],
            vec!["--norc".to_string()],
        )
    };

    if !termargs.is_empty() {
        // https://unix.stackexchange.com/a/144519
        // `-c` takes "bash" as a placeholder for $0 before the termargs; a
        // script file is its own $0, so they follow it directly.
        if bash_takes_dollar0(cmd) {
            args.push("bash".to_string());
        }
        args.extend(termargs);
    }
    Ok(args)
}

/// Whether [`bash_args_public`] runs `cmd` inline with `-c`, where positional
/// args need a `$0` placeholder ahead of them, rather than from a spilled
/// script file, which is its own `$0`.
fn bash_takes_dollar0(cmd: &str) -> bool {
    cmd.len() <= BASH_C_INLINE_MAX
}

impl Driver {
    pub fn new_exec() -> Self {
        Self {
            default_runner: None,
            name: "exec".to_string(),
            wraps_in_shell: false,
            shell_path: std::sync::OnceLock::new(),
            coreutils_enabled: false,
            coreutils: None,
            coreutils_dir: std::sync::OnceLock::new(),
            search_path: vec![],
            wrap_run: |_, run| Ok(run.to_vec()),
            wrap_run_shell: |sandbox_dir, run| {
                let joined: Vec<String> = if run.is_empty() {
                    Vec::new()
                } else {
                    vec![run.join(" ")]
                };
                bash_args_shell(sandbox_dir, &joined)
            },
            // An exec argv has no shell, so a computed value has no other way
            // in, and there is no `${src:0:3}` it could be confused with.
            run_is_deferrable: true,
        }
    }

    /// The default shell fallback managed drivers swap in when the inner driver
    /// doesn't support shell mode: an `exec` driver with `run = []` (an
    /// interactive bash session via `init.sh`). Built here because the fallback
    /// is this plugin's own exec driver.
    pub fn default_exec_shell_fallback()
    -> std::sync::Arc<hdriver_support::driver_managed::ShellFallback> {
        let mut config: std::collections::HashMap<String, hcore::htvalue::Value> =
            std::collections::HashMap::new();
        config.insert("run".to_string(), hcore::htvalue::Value::List(vec![]));
        std::sync::Arc::new(hdriver_support::driver_managed::ShellFallback {
            // Unlike a build target, this gets the host's directories. It is
            // the interactive shell of `--shell` on a driver that has no shell
            // mode of its own, and a person needs `ls` and the like on `PATH`
            // there. It builds nothing and reaches no cache key, so the host's
            // tools can do no harm.
            driver: std::sync::Arc::new(Driver::new_exec().with_host_path()),
            spec_template: std::sync::Arc::new(hplugin::provider::TargetSpec {
                addr: Default::default(),
                driver: "exec".to_string(),
                config,
                ..Default::default()
            }),
        })
    }

    pub fn new_bash() -> Self {
        Self {
            default_runner: None,
            name: "bash".to_string(),
            wraps_in_shell: true,
            shell_path: std::sync::OnceLock::new(),
            coreutils_enabled: false,
            coreutils: None,
            coreutils_dir: std::sync::OnceLock::new(),
            search_path: vec![],
            wrap_run: |sandbox_dir, run| {
                bash_args_public(sandbox_dir, run.join("\n").as_str(), vec![])
            },
            wrap_run_shell: bash_args_shell,
            // `${read://a:b}` is no useful bash: it is an arithmetic error when
            // `read` is set, and the empty string when it is not. The forms
            // that bash scripts do use (`${src:0:3}`, `${src::3}`,
            // `${FOO:-d}`) fail `template::claims` and stay byte for byte.
            run_is_deferrable: true,
        }
    }

    pub fn from_options_exec(opts: &hplugin::config::Options) -> anyhow::Result<Self> {
        Ok(Self {
            search_path: decode_path(opts)?,
            default_runner: decode_runner(opts)?,
            coreutils_enabled: decode_coreutils(opts)?,
            ..Self::new_exec()
        })
    }

    pub fn from_options_bash(opts: &hplugin::config::Options) -> anyhow::Result<Self> {
        Ok(Self {
            search_path: decode_path(opts)?,
            default_runner: decode_runner(opts)?,
            coreutils_enabled: decode_coreutils(opts)?,
            ..Self::new_bash()
        })
    }

    /// Turn the toolbox on for a driver built directly, not from options.
    #[cfg(test)]
    #[must_use]
    fn with_coreutils_enabled_for_test(mut self) -> Self {
        self.coreutils_enabled = true;
        self
    }

    /// Hand the driver the toolbox: the version that reaches the cache key, and
    /// a way to get the shim directory when a target runs.
    ///
    /// Does nothing unless `coreutils:` turned the toolbox on, so a host can
    /// always call it.
    #[must_use]
    pub fn with_coreutils(mut self, version: u32, shims: CoreutilsShims) -> Self {
        if self.coreutils_enabled {
            self.coreutils = Some((version, shims));
        }
        self
    }

    /// The shim directory to put on a target's PATH, materialized on first use,
    /// or `None` when the toolbox is off for this driver.
    ///
    /// A failure must not become `None`: the target would run without heph's
    /// utilities while its cache key holds their version.
    fn coreutils_dir(&self) -> anyhow::Result<Option<&std::path::Path>> {
        let Some((_, shims)) = self.coreutils.as_ref() else {
            // On in the config but never supplied is a bug in the host. Without
            // this check the target would run without heph's utilities on its
            // PATH, and nothing would say so.
            anyhow::ensure!(
                !self.coreutils_enabled,
                "`coreutils: true` is set but no shim directory was supplied to the \
                 {} driver — the host must call `with_coreutils`",
                self.name,
            );
            return Ok(None);
        };
        if let Some(dir) = self.coreutils_dir.get() {
            return Ok(Some(dir.as_path()));
        }
        let dir = shims().context("materialize the builtin-utility shim directory")?;
        Ok(Some(self.coreutils_dir.get_or_init(|| dir).as_path()))
    }

    /// Name the directories a target's `PATH` should end with.
    ///
    /// The equivalent of the driver's `path:` option, for code that builds the
    /// driver directly and not from config. A driver with none gives its
    /// targets only their declared tools and heph's builtins. See
    /// `docs/COREUTILS.md`.
    #[must_use]
    pub fn with_search_path(mut self, dirs: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.search_path = dirs.into_iter().map(Into::into).collect();
        self
    }

    /// The host's directories on the target's `PATH`.
    ///
    /// For the fallback shell, and for a test harness that needs a real
    /// `cat`/`sleep`/`printf` because it tests the engine or processes and not
    /// `PATH`. It is never the default, so whatever depends on the host says
    /// so.
    #[must_use]
    pub fn with_host_path(self) -> Self {
        self.with_search_path(["/usr/local/bin", "/usr/bin", "/bin"])
    }

    /// The absolute path of the shell this driver wraps commands in.
    ///
    /// Resolved on the **ambient** `PATH`, the one heph itself was launched
    /// with, and spawned by absolute path. So the shell starts although the
    /// target's own `PATH` has no host directories on it. The shell belongs to
    /// the driver. Everything the recipe runs inside it must come from a
    /// declared tool or a builtin.
    ///
    /// Two cases must never get here:
    ///
    /// - The `exec` driver's `argv[0]`. It is the target's own command, and
    ///   resolving it on heph's `PATH` would let a target run any host tool it
    ///   did not declare.
    /// - A target under a runner. Its command may run on another filesystem,
    ///   such as a container's, where a path from heph's `PATH` does not exist.
    fn resolve_shell(&self, run: Vec<String>) -> anyhow::Result<Vec<String>> {
        let Some((program, rest)) = run.split_first() else {
            return Ok(run);
        };
        if program.contains('/') {
            return Ok(run);
        }
        if let Some(found) = self.shell_path.get() {
            let mut out = vec![found.to_string_lossy().into_owned()];
            out.extend_from_slice(rest);
            return Ok(out);
        }
        let found = resolve_on_host_path(program, &self.name).context(
            "a target's own PATH deliberately has no host directories on it, so the shell is \
             resolved on heph's instead",
        )?;
        let found = self.shell_path.get_or_init(|| found);
        let mut out = vec![found.to_string_lossy().into_owned()];
        out.extend_from_slice(rest);
        Ok(out)
    }

    /// A sandbox directory holding only the shell this driver spawned the
    /// target with, for the target's `PATH`. `None` unless this is the `bash`
    /// driver spawning locally. `exec` gets none, even under `--shell`, where
    /// heph does wrap it in bash: its recipe is the target's own argv, which
    /// never runs in a shell in a build. A runner's environment supplies its
    /// own shell.
    ///
    /// With it, a nested `bash` (a `bash -c`, a `#!/usr/bin/env bash` script)
    /// reaches the binary that already runs the recipe, and nothing else of the
    /// host is on `PATH`. It goes in the suffix, behind the target's tools and
    /// the environment and ahead of the builtins, which have no `bash`. So a
    /// target that declares its own `bash` gets that one.
    fn shell_bin_dir(
        &self,
        sandbox_dir: &std::path::Path,
        resolved_here: bool,
    ) -> anyhow::Result<Option<PathBuf>> {
        if !resolved_here {
            return Ok(None);
        }
        let Some(shell) = self.shell_path.get() else {
            return Ok(None);
        };
        let dir = sandbox_dir.join("shell-bin");
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("create the shell bin dir {}", dir.display()))?;
        let link = dir.join(SHELL_PROGRAM);
        match std::os::unix::fs::symlink(shell, &link) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("link {} to {}", link.display(), shell.display()));
            }
        }
        Ok(Some(dir))
    }

    /// The toolbox identity that reaches a target's cache key. `None` when the
    /// toolbox is off, and then nothing is hashed for it.
    fn coreutils_version(&self) -> Option<u32> {
        self.coreutils.as_ref().map(|(version, _)| *version)
    }

    /// The def hash of `def` under this driver: the one computation both
    /// `parse` and `apply_transitive` use, so what the driver folds in beyond
    /// the `TargetDef` itself cannot reach one path and miss the other.
    /// `package` is the target's own, and `label` names the hash in debug traces.
    fn def_hash(
        &self,
        package: &hmodel::htpkg::PkgBuf,
        def: &TargetDef,
        label: impl Fn() -> String,
    ) -> Vec<u8> {
        let mut h = DebugHasher::new(Xxh3Default::new(), label);
        def.hash(&mut h);
        // The builtin utilities are on this target's PATH without being
        // declared, and heph cannot tell which of them a shell command runs. So
        // the version of the whole toolbox goes in. Without it, a heph upgrade
        // that changes `cp` would keep serving artifacts the old one built.
        // Hashed only when the toolbox is on, so it moves no key of a
        // workspace that leaves it off. An entrypoint gets the toolbox too,
        // behind the caller's PATH, so its def hash holds it although that def
        // is never cached.
        if let Some(version) = self.coreutils_version() {
            "coreutils".hash(&mut h);
            version.hash(&mut h);
            // `tmpl` is one of those utilities, and its output also depends on
            // the template renderer. The `template` driver's def hash holds
            // the same version.
            "tmpl".hash(&mut h);
            htemplate::TEMPLATE_FORMAT_VERSION.hash(&mut h);
        }
        // An older heph gave the command another `$OUT` for these outputs, so
        // what it built must not be served here. Every other target keeps its key.
        for way in ways_out_of(package.as_str(), &def.outputs) {
            "way_to_output".hash(&mut h);
            way.hash(&mut h);
        }
        format!("{:x}", h.finish()).into_bytes()
    }
}

/// The texts `$OUT` has for the `outputs` that are outside `package` or are its
/// directory itself, in the order of the def. Empty for the root package:
/// nothing is outside of it, and an output that is its directory always fails.
fn ways_out_of<'o>(
    package: &'o str,
    outputs: &'o BTreeMap<String, Vec<Path>>,
) -> impl Iterator<Item = String> + 'o {
    let groups = outputs.values().filter(move |_| !package.is_empty());
    groups
        .flatten()
        .filter_map(move |path| match &path.content {
            Content::Glob(_) => None,
            Content::FilePath(p) | Content::DirPath(p) => match from_package(package, p) {
                Cow::Borrowed(_inside) => None,
                Cow::Owned(way) => Some(way),
            },
        })
}

/// One declared `out` entry as a workspace-root-relative output path; see
/// [`spec::path_content`] for how it is classified and joined.
fn spec_path_to_target_path(
    raw: &str,
    pkg: &hmodel::htpkg::PkgBuf,
    codegen: &CodegenMode,
) -> anyhow::Result<Path> {
    // The join would turn `/tmp/o` into `<pkg>/tmp/o`, which the run never
    // writes. The target would then fail only after its run, on an `lstat`.
    if raw.starts_with('/') {
        anyhow::bail!(
            "{} is absolute; outputs are relative to the package",
            hcore::htvalue::quote_str(raw)
        );
    }
    let content = spec::path_content(raw, pkg.as_str())
        .with_context(|| format!("resolving output path {raw:?} in package {pkg}"))?;
    Ok(Path {
        content,
        codegen_tree: codegen.clone(),
        collect: true,
    })
}

/// The way from the directory of `package` to `path`, an output. Both are
/// relative to the workspace and normalized. A `/` at the end of `path` stays.
///
/// `Borrowed` exactly when `path` is inside the package: [`ways_out_of`] and so
/// the def hash depend on it.
fn from_package<'p>(package: &str, path: &'p str) -> Cow<'p, str> {
    let inside = if package.is_empty() {
        Some(path)
    } else {
        path.strip_prefix(package)
            .and_then(|rest| rest.strip_prefix('/'))
    };
    if let Some(inside) = inside.filter(|inside| !inside.is_empty()) {
        return Cow::Borrowed(inside);
    }
    let parts = |path| str::split(path, '/').filter(|part| !part.is_empty());
    let mut package = parts(package).peekable();
    let mut to = parts(path).peekable();
    while package.peek().is_some() && package.peek() == to.peek() {
        package.next();
        to.next();
    }
    let way: Vec<&str> = package.map(|_| "..").chain(to).collect();
    let mut way = match way.as_slice() {
        [] => ".".to_owned(),
        way => way.join("/"),
    };
    if path.ends_with('/') {
        way.push('/');
    }
    Cow::Owned(way)
}

/// What tells two declared paths apart, to sort them by.
fn kind_and_text(content: &Content) -> (u8, &str) {
    match content {
        Content::FilePath(p) => (0, p),
        Content::DirPath(p) => (1, p),
        Content::Glob(p) => (2, p),
    }
}

fn decode_path(opts: &hplugin::config::Options) -> anyhow::Result<Vec<String>> {
    hplugin::config::deny_unknown(
        "exec/bash/sh driver",
        opts,
        &["path", "runner", "coreutils"],
    )?;
    Ok(hplugin::config::decode_opt(opts, "exec/bash/sh driver", "path")?.unwrap_or_default())
}

/// `coreutils:` puts heph's builtin utilities on every target's PATH.
///
/// **On by default**, so a recipe behaves the same on Linux and macOS.
/// `coreutils: false` is for a workspace that wants the host's tools. The def
/// hash holds the toolbox only when it is on, so turning it off moves the key.
fn decode_coreutils(opts: &hplugin::config::Options) -> anyhow::Result<bool> {
    Ok(hplugin::config::decode_opt(opts, "exec/bash/sh driver", "coreutils")?.unwrap_or(true))
}

/// The workspace-wide default runner, from `options.runner`.
///
/// After `parse` it must look the same as an explicit per-target `runner =`,
/// and so reach the cache key: see `Driver::default_runner`. The `path` option
/// does not: it reaches the child's `PATH` but no def hash.
fn decode_runner(opts: &hplugin::config::Options) -> anyhow::Result<Option<String>> {
    let runner: Option<String> =
        hplugin::config::decode_opt(opts, "exec/bash/sh driver", "runner")?;
    Ok(runner.filter(|r| !r.is_empty()))
}

/// The output half of a build target's `--shell`: copies the PTY to the
/// terminal with no log and no redaction, and applies each live window
/// size to the master, where the kernel signals the tool.
async fn pty_session_output(
    mut source: impl tokio::io::AsyncRead + Unpin,
    mut sink: Option<&mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    addr: &str,
    bytes_read: &std::sync::atomic::AtomicUsize,
    mut resize: Option<(hplugin::driver::WinSizeReceiver, std::os::fd::OwnedFd)>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = vec![0u8; 8192];
    let mut dropped_bytes = 0usize;
    let mut first_loss: Option<std::io::Error> = None;
    loop {
        let read = tokio::select! {
            changed = async { resize.as_mut()?.0.changed().await.ok() }, if resize.is_some() => {
                match (changed, &mut resize) {
                    (Some(()), Some((winsize, master))) => {
                        let size = *winsize.borrow_and_update();
                        if let Err(error) = hproc::pty::set_winsize(master, size) {
                            tracing::debug!(addr, %error, "pluginexec: could not resize the pty");
                        }
                    }
                    // The wrapper is gone: the size is final.
                    _ => resize = None,
                }
                continue;
            }
            read = source.read(&mut buf) => read,
        };
        match read {
            Ok(0) => break,
            Err(error) => {
                tracing::warn!(
                    addr,
                    %error,
                    bytes_read = bytes_read.load(std::sync::atomic::Ordering::Relaxed),
                    "pluginexec: the session's output stopped early"
                );
                break;
            }
            Ok(n) => {
                bytes_read.fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                if let Some(out) = sink.as_mut() {
                    #[expect(
                        clippy::indexing_slicing,
                        reason = "n guaranteed <= buf.len() by AsyncRead contract"
                    )]
                    let slice = &buf[..n];
                    let wrote = out.write_all(slice).await;
                    // Flush immediately so interactive shells see each byte
                    // appear as it's typed (tokio::io::stdout is line-buffered
                    // when wired to a tty).
                    let flushed = out.flush().await;
                    // `tokio::io::stdout` buffers, so a rejected write usually
                    // fails at the flush and not at `write_all`. Take whichever
                    // failed.
                    if let Err(error) = wrote.and(flushed) {
                        dropped_bytes = dropped_bytes.saturating_add(n);
                        first_loss.get_or_insert(error);
                    }
                }
            }
        }
    }
    // Not `SinkLoss`, whose message names the log.txt: a session has none.
    // `SinkLoss` says why the loss must be reported.
    if let Some(error) = first_loss {
        tracing::warn!(
            addr,
            dropped_bytes,
            %error,
            "heph could not write some of this session's output to the terminal, so at \
             least this many bytes of it were not shown"
        );
    }
}

/// Write a redactor's held-back tail to the log and the sink.
///
/// A tee loop must call it when its stream ends. Otherwise the last bytes of the
/// target's output are lost, and nothing says so.
async fn flush_redacted(
    redactor: &mut Option<redact::Redactor>,
    log: Option<&Arc<std::sync::Mutex<std::fs::File>>>,
    sink: &mut Option<&mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    lost: &mut SinkLoss,
) {
    use std::io::Write as _;
    use tokio::io::AsyncWriteExt as _;
    let Some(r) = redactor.as_mut() else { return };
    let tail = r.finish();
    if tail.is_empty() {
        return;
    }
    if let Some(Ok(mut g)) = log.map(|l| l.lock()) {
        drop(g.write_all(&tail));
    }
    if let Some(out) = sink {
        let wrote = out.write_all(&tail).await;
        let flushed = out.flush().await;
        if let Err(e) = wrote.and(flushed) {
            lost.record(tail.len(), e);
        }
    }
}

/// Output the sink refused, and why.
///
/// A sink write that fails must be reported. Otherwise output is missing from the
/// user's terminal while `log.txt` holds every byte, and nothing says why. One
/// cause is a non-blocking stdout (see `tui::tty`): a write to a full terminal
/// queue fails with `EAGAIN`, and only when the output is large enough to fill
/// the queue.
///
/// Counting is per chunk, not per byte: `write_all` does not report how far it
/// got before it failed, so the whole chunk counts. The warning calls the number
/// a minimum.
#[derive(Default)]
struct SinkLoss {
    dropped_bytes: usize,
    first: Option<std::io::Error>,
}

impl SinkLoss {
    fn record(&mut self, chunk_len: usize, error: std::io::Error) {
        self.dropped_bytes = self.dropped_bytes.saturating_add(chunk_len);
        if self.first.is_none() {
            self.first = Some(error);
        }
    }

    /// Report once, at the end. The same error almost always repeats for every
    /// later chunk, and a warning per 8 KiB would hide the run's real output.
    fn finish(self, addr: &str, stream: &str) {
        if let Some(error) = self.first {
            tracing::warn!(
                addr,
                stream,
                dropped_bytes = self.dropped_bytes,
                %error,
                "heph could not write some of this target's output to the terminal, so at \
                 least this many bytes of it were not shown. The full output is in the \
                 target's log.txt"
            );
        }
    }
}

/// Tee chunks from a [`proc_exec::OutputReader`] into the log file and the
/// per-stream TUI sinks. Used in non-PTY mode, where the child's stdout and
/// stderr pipes are drained on dedicated `std::thread`s (inside `proc_exec`
/// on macOS) and reach this task over one `std::sync::mpsc`.
///
/// **One loop reads both streams.** One tee per stream under `tokio::join!`
/// does not work on macOS: `OutputReader::recv` parks the worker in
/// `block_in_place`, so the tee that is polled first keeps the task until the
/// child exits, and the other stream is not read. For a compile, which writes
/// little on stdout and much on stderr, nothing would reach `log.txt` or the
/// TUI until the target finished.
///
/// `log.txt` holds the chunks in the order this loop receives them. That is
/// **not** always the order the child wrote them in. Two threads drain the two
/// pipes, so each stream keeps its own order, but two chunks written close
/// together on different streams race. A compiler's `error:` line on stderr
/// can land after the summary it printed on stdout. heph does not merge the
/// streams to prevent this; `docs/EXEC_RUNNERS.md` documents the interleaving.
///
/// **The writes are timed.** The child is paused whenever this loop is slower
/// than the child writes: on macOS by the bounded drain channel, on Linux by
/// the 64 KiB kernel pipe. That is by design, but a paused target looks the
/// same as a slow one. So the time is added up per stream and reported with
/// the target's address. It is measured here and not in the drain, because
/// here the address is known and both platforms share the code.
///
/// `stdout_bytes`/`stderr_bytes` count what was read, so that a drain timeout
/// after the child's exit can report how much of each stream arrived.
///
/// `log` is `None` under `log_capture`: the sinks are the log then, and the
/// host scrubs them, so `needles` is `None` too.
#[expect(
    clippy::too_many_arguments,
    reason = "one tee over both streams: two sinks, two counters, and redaction"
)]
async fn tee_output<'io>(
    reader: Option<proc_exec::OutputReader>,
    log: Option<Arc<std::sync::Mutex<std::fs::File>>>,
    // One lifetime for both: the loop reborrows whichever sink the current
    // chunk belongs to, so the two must be interchangeable.
    mut stdout: Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    mut stderr: Option<&'io mut (dyn tokio::io::AsyncWrite + Send + Sync + Unpin)>,
    addr: &str,
    stdout_bytes: &std::sync::atomic::AtomicUsize,
    stderr_bytes: &std::sync::atomic::AtomicUsize,
    needles: Option<Arc<redact::Needles>>,
) {
    use tokio::io::AsyncWriteExt;
    let Some(mut reader) = reader else { return };
    let mut absorbed = SinkCost::default();
    let (mut lost_stdout, mut lost_stderr) = (SinkLoss::default(), SinkLoss::default());
    // One redactor per stream: it holds back the tail of one byte sequence, so
    // a shared one would join the two streams together.
    let (mut red_out, mut red_err) = (
        needles.clone().map(redact::Redactor::new),
        needles.map(redact::Redactor::new),
    );
    loop {
        let (stream, chunk) = match reader.recv().await {
            Ok(Some(c)) => c,
            Ok(None) => {
                // Without this, the last bytes of a target's output are lost.
                flush_redacted(&mut red_out, log.as_ref(), &mut stdout, &mut lost_stdout).await;
                flush_redacted(&mut red_err, log.as_ref(), &mut stderr, &mut lost_stderr).await;
                break;
            }
            // A read error is not EOF, because the reader carries both streams.
            // To stop here would truncate the other stream in `log.txt` without
            // a note, and dropping the reader would SIGPIPE the child, which
            // fails the target for an unrelated reason. The failed stream is
            // already closed (its drain dropped its sender, or `close(id)`
            // ran), so the loop goes on with the other one.
            Err(e) => {
                tracing::warn!(
                    addr,
                    error = %e,
                    "stopped reading one of this target's output streams"
                );
                continue;
            }
        };
        let started = std::time::Instant::now();
        let bytes_counter = match stream {
            proc_exec::StreamId::Stdout => stdout_bytes,
            proc_exec::StreamId::Stderr => stderr_bytes,
        };
        bytes_counter.fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
        // Scrubbed before the log write: the log can reach the cache and the
        // reports, so a secret must not get into it.
        let redactor = match stream {
            proc_exec::StreamId::Stdout => red_out.as_mut(),
            proc_exec::StreamId::Stderr => red_err.as_mut(),
        };
        let scrubbed = redactor.map(|r| r.push(&chunk));
        let chunk: &[u8] = scrubbed.as_deref().unwrap_or(&chunk);
        if chunk.is_empty() {
            continue;
        }
        if let Some(Ok(mut g)) = log.as_ref().map(|l| l.lock()) {
            drop(g.write_all(chunk));
        }
        let sink = match stream {
            proc_exec::StreamId::Stdout => stdout.as_mut(),
            proc_exec::StreamId::Stderr => stderr.as_mut(),
        };
        if let Some(out) = sink {
            let wrote = out.write_all(chunk).await;
            // Flush immediately so an interactive consumer sees each chunk
            // as it appears rather than at process exit.
            let flushed = out.flush().await;
            // A failed write must be reported: see [`SinkLoss`].
            if let Err(e) = wrote.and(flushed) {
                match stream {
                    proc_exec::StreamId::Stdout => &mut lost_stdout,
                    proc_exec::StreamId::Stderr => &mut lost_stderr,
                }
                .record(chunk.len(), e);
            }
        }
        if absorbed.record(stream, started.elapsed()) {
            tracing::warn!(
                addr,
                %stream,
                "heph is writing this target's output more slowly than the target \
                 produces it, so the target is being paused. Reduce how much it \
                 prints, or run without a live terminal so the output is not rendered"
            );
        }
    }
    absorbed.finish(addr);
    lost_stdout.finish(addr, "stdout");
    lost_stderr.finish(addr, "stderr");
}

/// Cumulative time a target spent blocked while heph wrote the target's own
/// output, per stream.
#[derive(Default)]
struct SinkCost {
    stdout: std::time::Duration,
    stderr: std::time::Duration,
    warned: bool,
}

/// How much accumulated blocked time shows that heph slows a target down, and
/// not the target's own work. High enough that a compile with much output,
/// written to a file, never reaches it. Low enough to report a stuck sink while
/// the run is still going.
const SINK_STALL_WARN: std::time::Duration = std::time::Duration::from_secs(2);

impl SinkCost {
    /// Add this chunk's cost. Returns `true` exactly once, on the chunk that
    /// takes the combined cost of both streams to [`SINK_STALL_WARN`]. The
    /// caller logs the warning, so a test needs no subscriber.
    #[must_use]
    fn record(&mut self, stream: proc_exec::StreamId, elapsed: std::time::Duration) -> bool {
        let slot = match stream {
            proc_exec::StreamId::Stdout => &mut self.stdout,
            proc_exec::StreamId::Stderr => &mut self.stderr,
        };
        *slot = slot.saturating_add(elapsed);
        if self.warned || self.stdout.saturating_add(self.stderr) < SINK_STALL_WARN {
            return false;
        }
        self.warned = true;
        true
    }

    /// Always reported, also below the threshold: the number can explain why a
    /// target took so long, and it only exists here.
    fn finish(&self, addr: &str) {
        let total = self.stdout.saturating_add(self.stderr);
        if self.warned {
            tracing::warn!(
                addr,
                stalled_ms = total.as_millis(),
                stdout_ms = self.stdout.as_millis(),
                stderr_ms = self.stderr.as_millis(),
                "target finished; this much of its wall time was spent waiting for \
                 heph to write its output"
            );
        } else {
            tracing::debug!(
                addr,
                stalled_ms = total.as_millis(),
                stdout_ms = self.stdout.as_millis(),
                stderr_ms = self.stderr.as_millis(),
                "target output absorbed"
            );
        }
    }
}

/// PTY-mode stdin pump: copies bytes from the parent's stdin (TtyReader or
/// similar) into the PTY master via `AsyncPty`. Uses tokio `io::copy`, because
/// `AsyncPty` is a normal tokio AsyncWrite over an `AsyncFd`, and
/// `EVFILT_READ`/`EVFILT_WRITE` wakes are reliable for it on macOS.
async fn pump_stdin_pty(
    mut src: &mut (dyn tokio::io::AsyncRead + Send + Sync + Unpin),
    mut sink: hproc::pty::AsyncPty,
    cancel: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::io::AsyncWriteExt;
    tokio::select! {
        _ = cancel => {}
        _ = io::copy(&mut src, &mut sink) => {}
    }
    drop(sink.shutdown().await);
}

/// Await `io` for up to [`proc_exec::DRAIN_DEADLINE`], reporting how long it
/// actually took and whether the deadline elapsed.
///
/// The child has already exited when this runs, so all it wrote is already read
/// or in the pipe. If `io` is late, something else still holds the write end
/// open, typically a surviving descendant with the same stdout/stderr fd. The
/// caller then logs a warning, so a truncated `log.txt` tail has an
/// explanation.
///
/// **The deadline is `proc_exec`'s own, and must not be a shorter local one.** A
/// short deadline, such as 50 ms, measures how soon this task is polled after
/// the EOF wake, not whether a descendant holds the pipe. With hundreds of
/// short targets at once it expires for targets that have no descendant. Each
/// false timeout abandons the tee, and may lose the only stderr the target
/// wrote. The longer deadline costs time only when the pipe really is held.
///
/// Returns `(waited, timed_out)`. `timeout` polls the inner future before the
/// delay, so a drain that lands exactly on the deadline still counts as
/// finished.
async fn drain_bounded(io: impl std::future::Future<Output = ()>) -> (std::time::Duration, bool) {
    let started = std::time::Instant::now();
    let timed_out = tokio::time::timeout(proc_exec::DRAIN_DEADLINE, io)
        .await
        .is_err();
    (started.elapsed(), timed_out)
}

/// Pump bytes from an async source into a [`proc_exec::StdinPump`].
///
/// **The write must run on its own task.** On macOS `StdinPump::write_all` is a
/// synchronous `write` under `block_in_place`. Once the child's 64 KiB stdin
/// pipe is full and the child does not read, it blocks the task instead of
/// returning `Pending`. On the task of [`tee_output`] that is a deadlock: the
/// tee stops draining, the bounded drain channel fills, and the child blocks in
/// `write(2)` on its output. So the child never reads the input that this write
/// waits for.
///
/// `src` is borrowed from the request, so it cannot move to a spawned task. It
/// stays on this task and sends its bytes over a channel to the spawned writer.
/// Linux has a true `AsyncWrite` pump and no such deadlock, but both platforms
/// run the same code.
///
/// `tests::test_run_slow_sink_does_not_deadlock_with_concurrent_stdin` covers
/// this. The deadlock needs a sink slow enough to keep the drain channel full.
/// A real terminal or a loaded TUI can be that slow; an in-memory `Vec` never
/// is.
async fn pump_stdin(
    src: &mut (dyn tokio::io::AsyncRead + Send + Sync + Unpin),
    mut sink: proc_exec::StdinPump,
    cancel: tokio::sync::oneshot::Receiver<()>,
) {
    use tokio::io::AsyncReadExt;
    // Small: this carries keystrokes, and a long queue would only delay the
    // EOF that `shutdown` below sends to the child.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<Vec<u8>>(4);
    // Do not join this task. If the child never reads its stdin, the task stays
    // blocked in `write` until the child exits and the pipe returns `EPIPE`. A
    // join here would block the tee's task for as long.
    tokio::spawn(async move {
        while let Some(chunk) = rx.recv().await {
            if sink.write_all(&chunk).await.is_err() {
                break;
            }
        }
        // Dropping the pump closes the write end, so the child sees EOF.
        drop(sink.shutdown().await);
    });

    let copy = async {
        let mut buf = vec![0u8; 8192];
        loop {
            let n = match src.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(n) => n,
            };
            #[expect(
                clippy::indexing_slicing,
                reason = "n <= buf.len() by AsyncRead::read contract"
            )]
            let chunk = buf[..n].to_vec();
            if tx.send(chunk).await.is_err() {
                return;
            }
        }
    };
    tokio::select! {
        _ = cancel => {}
        _ = copy => {}
    }
    // Closes the channel, which ends the writer's loop and triggers the
    // shutdown that gives the child its EOF.
    drop(tx);
}

#[async_trait]
impl hdriver_support::driver_managed::ManagedDriver for Driver {
    fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse {
            name: self.name.clone(),
        })
    }

    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema {
            // Per driver, not per spec: `exec` and `bash` share one spec type,
            // for which `#[derive(Spec)]` reports `true` because `run` is a
            // `Deferred`. When this is `false`, the host refuses a reference
            // before the driver's own parse.
            accepts_deferred: self.run_is_deferrable,
            ..spec::TargetSpec::schema()
        }
    }

    async fn parse(
        &self,
        req: ParseRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        // `entrypoint = True`, read off the raw config before the spec parse,
        // because what is refused depends on it.
        let wants_entrypoint = match req.target_spec.config.get("entrypoint") {
            None | Some(hcore::htvalue::Value::Bool(false)) => false,
            Some(hcore::htvalue::Value::Bool(true)) => true,
            Some(other) => anyhow::bail!(
                "`entrypoint` on {}, a `{}` target, must be `True` or `False`, got {other:?}",
                req.target_spec.addr.format(),
                self.name,
            ),
        };
        let spec = if wants_entrypoint {
            let addr = req.target_spec.addr.format();
            entrypoint_mode::refuse_fields(&req.target_spec.config, &addr, &self.name)?;
            let spec = spec::TargetSpec::from(&req.target_spec.config)
                .with_context(|| format!("the entrypoint `{}` target {addr}", self.name))?;
            // exec has no shell to expand `$SRC_x` in its argv; bash expands
            // it itself.
            if !self.wraps_in_shell {
                entrypoint_mode::refuse_literal_closure_vars(&spec.run, &addr)?;
            }
            spec
        } else {
            // `args` and `workdir` shape an invocation; without the flag there
            // is none. Refused by name, saying where they belong.
            for field in entrypoint_mode::entrypoint_only_fields() {
                if req.target_spec.config.contains_key(field) {
                    anyhow::bail!(
                        "`{field}` is only accepted with `entrypoint = True`; {} is a `{}` \
                         target built in a sandbox, not invoked in the caller's world. Add \
                         `entrypoint = True` to invoke it with `heph run`, or drop `{field}`",
                        req.target_spec.addr.format(),
                        self.name,
                    );
                }
            }
            spec::TargetSpec::from(&req.target_spec.config)?
        };
        let is_entrypoint = spec.entrypoint;
        // The host already refuses a reference for a driver whose schema does not
        // accept one. This check covers a driver that is used without the host.
        // The error names the element, which is hard to find in a long `run`.
        if !self.run_is_deferrable {
            for (i, r) in spec.run.iter().enumerate() {
                hplugin::htspec::reject_deferred_reference(r.raw())
                    .with_context(|| format!("`run[{i}]` of a `{}` target", self.name))?;
            }
            for (field, map) in [("env", &spec.env), ("runtime_env", &spec.runtime_env)] {
                for (k, v) in map {
                    hplugin::htspec::reject_deferred_reference(v.raw())
                        .with_context(|| format!("`{field}.{k}` of a `{}` target", self.name))?;
                }
            }
        }

        // A build can read each of these and no `hashin` holds them, so its
        // output is not a function of its `hashin`.
        if spec.cache.dependents_key == hplugin::driver::targetdef::DependentsKey::Hashin {
            for (field, set) in [
                ("runtime_deps", !spec.runtime_deps.is_empty()),
                ("runtime_env", !spec.runtime_env.is_empty()),
                ("runtime_pass_env", !spec.runtime_pass_env.is_empty()),
            ] {
                anyhow::ensure!(
                    !set,
                    "`cache.key_on = \"inputs\"` cannot go with `{field}`: the run can read it, no \
                     cache key holds it, and dependents would keep results built from an old \
                     value. Drop one"
                );
            }
        }

        let pkg = req.target_spec.addr.package.clone();

        // Dep groups opted into read-only staging (stage once, hardlink in)
        // rather than copied into every sandbox.
        let read_only_groups: std::collections::HashSet<String> =
            spec.read_only_deps.iter().cloned().collect();

        // Each call names its option, so the error for a bad address points at
        // that option of the declaring call.
        use hplugin::htspec::OptionContext;
        let dep_inputs = build_dep_inputs(
            &pkg,
            spec.deps,
            DEP,
            InputOrigin::Deps,
            true,
            true,
            &read_only_groups,
        )
        .context(OptionContext { key: "deps" })?;
        let hash_dep_inputs = build_dep_inputs(
            &pkg,
            spec.hash_deps,
            HASH_DEP,
            InputOrigin::HashDeps,
            true,
            false,
            // Nothing of these is staged, so nothing is linked read-only.
            &Default::default(),
        )
        .context(OptionContext { key: "hash_deps" })?;
        let runtime_dep_inputs = build_dep_inputs(
            &pkg,
            spec.runtime_deps,
            RUNTIME_DEP,
            InputOrigin::RuntimeDeps,
            false,
            true,
            &read_only_groups,
        )
        .context(OptionContext {
            key: "runtime_deps",
        })?;

        let dep_group_inputs = grouped(&dep_inputs);
        let runtime_dep_group_inputs = grouped(&runtime_dep_inputs);

        // Scratch references: unhashed graph edges, in declared order, a
        // repeated one refused; see `scratch::inputs`.
        let scratch_inputs = hdriver_support::scratch::inputs(&spec.scratch, &pkg)?;

        // Credential references: the same `hashed: false, runtime: false` edge a
        // scratch uses, told apart by its annotation. See `credential::inputs`
        // for why nothing about them may be hashed.
        let credential_inputs = hdriver_support::credential::inputs(&spec.credentials, &pkg)?;

        let tool_inputs = build_tool_inputs(&pkg, spec.tools)?;
        let tool_group_inputs = grouped(&tool_inputs);
        // `"*"` is a wildcard: pass through every host env var. Snapshotted at
        // parse and hashed like any other pass_env, so the key holds the whole
        // environment. It is only useful on uncached targets.
        // A name listed beside `"*"` is passed as named, so the one name the
        // wildcard leaves out (`HEPH_TOOLS_DIR`) is still checked when written.
        let named = spec
            .pass_env
            .iter()
            .filter(|n| *n != "*")
            .filter_map(|name| std::env::var(name).ok().map(|val| (name.clone(), val)));
        let pass_env: BTreeMap<String, String> = if spec.pass_env.iter().any(|n| n == "*") {
            host_env_for_wildcard().chain(named).collect()
        } else {
            named.collect()
        };

        // Checks the hashed `pass_env` snapshot, `"*"` included, because heph
        // would replace the values the host passes. When the host starts to
        // export a name, the def hash moves and this check runs again.
        // `apply_transitive` repeats it once a dependency's tools and env have
        // joined.
        check_tool_root_keys(&req.target_spec.addr, &tool_group_inputs, || {
            spec.env
                .keys()
                .map(|k| (SET_BY_ENV, k.as_str()))
                .chain(
                    spec.runtime_env
                        .keys()
                        .map(|k| (SET_BY_RUNTIME_ENV, k.as_str())),
                )
                .chain(pass_env.keys().map(|k| (SET_BY_PASS_ENV, k.as_str())))
                .chain(
                    spec.runtime_pass_env
                        .iter()
                        .map(|k| (SET_BY_RUNTIME_PASS_ENV, k.as_str())),
                )
        })?;

        let output_groups = spec
            .outputs
            .iter()
            .map(|(k, v)| {
                Ok((
                    k.clone(),
                    v.iter()
                        .map(|p| spec_path_to_target_path(p, &pkg, &spec.codegen.mode()))
                        .collect::<anyhow::Result<Vec<_>>>()?,
                ))
            })
            .collect::<anyhow::Result<BTreeMap<String, Vec<Path>>>>()?;

        let mut support_files = spec
            .support_files
            .iter()
            .map(|p| spec_path_to_target_path(p, &pkg, &CodegenMode::None))
            .collect::<anyhow::Result<Vec<_>>>()?;
        // Sorted, because no run is shown their order, so it must not move a
        // key. The order of `out` does move it: `$OUT` lists a group's paths as
        // declared.
        support_files.sort_by(|a, b| kind_and_text(&a.content).cmp(&kind_and_text(&b.content)));

        // Only the engine's def carries it, never exec's own. So it reaches no
        // hash, no env, argv or LIST file, and no directory is created for it
        // in the sandbox.
        let failure_outputs = spec::failure_outputs(&spec.failure_out, pkg.as_str())?;

        // Per-target field wins, then the driver's workspace-wide default.
        // `"local"` opts a target out of that default. It is the one value that
        // is not an address. An entrypoint takes neither: `runner` was refused
        // above, and the default is for sandboxed targets.
        let (runner_spec, from_default) = if is_entrypoint {
            (None, true)
        } else if spec.runner.is_empty() {
            (self.default_runner.as_deref(), true)
        } else {
            (Some(spec.runner.as_str()), false)
        };
        let runner_spec = runner_spec.filter(|r| *r != "local");

        let runner = match runner_spec {
            None => None,
            Some(raw) => {
                let target = TargetAddr::parse(raw, &pkg).with_context(|| {
                    format!(
                        "`runner` must be a target address producing a runner.json, or the \
                         literal \"local\"; got {raw:?}"
                    )
                })?;
                // Without this, a default runner target written with the
                // `exec`/`bash` driver would be its own runner, and the first
                // build would fail on the cycle. Only the default is skipped.
                // An explicit `runner = <self>` is the author's mistake, and
                // must fail as a dependency cycle instead of running locally.
                //
                // `parse` can see no further than this. If the dependencies of
                // a runner target are exec targets, they still need an explicit
                // `runner = "local"`. Without it they get a CycleError and not
                // a hang: the runner is a hashed Input, which the engine's
                // synchronous cycle check covers.
                if from_default && target.r#ref == req.target_spec.addr {
                    None
                } else {
                    Some(target)
                }
            }
        };

        // Hashed but not runtime: the runner config is in the cache key but never
        // in the sandbox. `runtime: false` also keeps `collect_transitive_deps` from
        // merging the runner target's own tools/deps/env into every consumer.
        let runner_input = runner.as_ref().map(|target| Input {
            dep_name: String::new(),
            r#ref: target.clone(),
            mode: InputMode::Standard,
            origin_id: "runner".to_string(),
            annotations: BTreeMap::new(),
            hashed: true,
            runtime: false,
            origin: InputOrigin::Runner,
        });

        let def = TargetDef {
            run: spec.run,
            dep_group_inputs,
            runtime_dep_group_inputs,
            tool_group_inputs,
            outputs: output_groups,
            support_files: support_files.clone(),
            env: spec.env.into_iter().collect(),
            pass_env,
            runtime_pass_env: spec.runtime_pass_env,
            runtime_env: spec.runtime_env,
            runner: runner.clone(),
            entrypoint: is_entrypoint.then_some(entrypoint_mode::EntrypointMode {
                args: spec.args,
                workdir: spec.workdir,
            }),
        };

        let hash = self.def_hash(&pkg, &def, || {
            format!("exec_def_{}", req.target_spec.addr.format())
        });
        let engine_entrypoint = def
            .entrypoint
            .as_ref()
            .map(entrypoint_mode::EntrypointMode::engine_attribute);
        // Never cached. The engine forces this too, from the def's `entrypoint`.
        // It is set here so that `inspect def` shows it.
        let cache = if is_entrypoint {
            hplugin::driver::targetdef::CacheConfig::off()
        } else {
            spec.cache.into()
        };

        let outputs = def
            .outputs
            .iter()
            .map(|(group, paths)| Output {
                group: group.clone(),
                paths: paths.clone(),
            })
            .collect::<Vec<_>>();

        Ok(ParseResponse {
            target_def: EngineTargetDef {
                addr: req.target_spec.addr.clone(),
                labels: req.target_spec.labels.clone(),
                raw_def: Arc::new(def),
                inputs: dep_inputs
                    .into_iter()
                    .map(|(_, v)| v)
                    .chain(hash_dep_inputs.into_iter().map(|(_, v)| v))
                    .chain(runtime_dep_inputs.into_iter().map(|(_, v)| v))
                    .chain(tool_inputs.into_iter().map(|(_, v)| v))
                    .chain(runner_input)
                    .chain(scratch_inputs)
                    .chain(credential_inputs)
                    .collect(),
                outputs,
                failure_outputs,
                support_files,
                cache,
                entrypoint: engine_entrypoint,
                pty: true,
                hash,
                // On the engine's def only, never on exec's `TargetDef`, so
                // `Hash for TargetDef` cannot reach it.
                resources: spec.resources,
                // Not hashed either. The engine enforces it.
                timeout: spec.timeout,
                // Not hashed either. To bash, `${raed://a:b}` is the substring
                // of `raed` at the offset `//a:b`, an arithmetic error whenever
                // `raed` is set, so it can only be a typo. To an `exec` program
                // the same text can have a meaning.
                strict_references: self.wraps_in_shell,
                ..Default::default()
            },
        })
    }

    async fn apply_transitive(
        &self,
        req: ApplyTransitiveRequest,
        _ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        let mut def = req.target_def;
        let mut xdef = def.def::<TargetDef>().clone();
        let is_entrypoint = xdef.entrypoint.is_some();
        fold_transitive_inputs(
            &req.sandbox,
            &mut def.inputs,
            &mut xdef.tool_group_inputs,
            &mut xdef.dep_group_inputs,
            &mut xdef.runtime_dep_group_inputs,
        );
        // A dependency's `transitive` may add tool groups and env names. A
        // transitive `Pass` counts even when the host does not set the name.
        // The target's own names, the `pass_env` snapshot included, are checked
        // again against all the groups.
        check_tool_root_keys(&def.addr, &xdef.tool_group_inputs, || {
            req.sandbox
                .env
                .keys()
                .map(|k| (SET_BY_TRANSITIVE, k.as_str()))
                .chain(xdef.env.keys().map(|k| (SET_BY_ENV, k.as_str())))
                .chain(
                    xdef.runtime_env
                        .keys()
                        .map(|k| (SET_BY_RUNTIME_ENV, k.as_str())),
                )
                .chain(xdef.pass_env.keys().map(|k| (SET_BY_PASS_ENV, k.as_str())))
                .chain(
                    xdef.runtime_pass_env
                        .iter()
                        .map(|k| (SET_BY_RUNTIME_PASS_ENV, k.as_str())),
                )
        })?;
        // The target's own `env` names, before any transitive literal joins
        // `env`: those win over a dependency's, which only fill the rest.
        let own_env: std::collections::HashSet<String> = xdef.env.keys().cloned().collect();
        for (name, env) in req.sandbox.env {
            match env.value {
                // An entrypoint runs with the caller's whole environment as
                // its base: a passed variable is there, or the caller did not
                // set it.
                EnvValue::Pass if is_entrypoint => {}
                EnvValue::Pass => {
                    if env.hash {
                        if let Ok(value) = std::env::var(&name) {
                            xdef.pass_env.insert(name, value);
                        }
                    } else {
                        xdef.runtime_pass_env.push(name);
                    }
                }
                EnvValue::Literal(v) => {
                    // The host resolves references in the target's own config,
                    // not in what a dep hands down. So a reference here has no
                    // edge, and `${resource:…}` no allotment check. It would
                    // reach the process as text, or `resolve` would report a
                    // heph bug. Refuse it as the author's mistake instead.
                    hplugin::htspec::reject_deferred_reference(&v)
                        .with_context(|| format!("transitive `env.{name}`"))?;
                    if env.hash {
                        // A literal is the def's own content, so it joins `env`;
                        // the target's own value for the name wins.
                        if !own_env.contains(&name) {
                            xdef.env.insert(name, hplugin::driver::Deferred::new(v));
                        }
                    } else {
                        xdef.runtime_env
                            .insert(name, hplugin::driver::Deferred::new(v));
                    }
                }
            }
        }

        def.hash = self.def_hash(&def.addr.package, &xdef, || {
            format!("exec_def_tr_{}", def.addr.format())
        });

        def.set_def(xdef);

        Ok(ApplyTransitiveResponse { target_def: def })
    }

    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.run_inner(req, ctoken, false).await
    }

    fn supports_shell(&self) -> bool {
        true
    }

    async fn run_shell<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.run_inner(req, ctoken, true).await
    }

    /// The clock runs from the spawn to the exit of the target's process, so
    /// staging, the runner's preparation and collecting the outputs are not
    /// timed (`docs/TIMEOUTS.md`).
    fn arms_run_clock(&self) -> bool {
        true
    }
}

impl Driver {
    /// What `def`'s PATH holds besides its tools, as the not-found hint says
    /// it. `caller_path`: the run sits on a caller's environment.
    fn path_env(&self, def: &TargetDef, caller_path: bool) -> not_found::PathEnv {
        not_found::PathEnv {
            // Materialized before the spawn already; an error there failed
            // the run before it got here.
            coreutils: matches!(self.coreutils_dir(), Ok(Some(_))),
            search_path: self.search_path.join(":"),
            runner: def.runner.as_ref().map(|t| t.r#ref.format()),
            caller_path,
        }
    }

    /// The `--shell` argv of a run that accepts args: an interactive
    /// bash reading no config, with `init.sh` in args mode written for
    /// [`add_shell_env`] to start, and whose positional parameters are the
    /// caller's args (appended by the caller after `--`).
    /// `init.sh`'s one command line is what the run itself would execute:
    /// exec's argv, or bash's invocation of the script with its `$0`.
    fn args_mode_shell(
        &self,
        sandbox_dir: &std::path::Path,
        run: &[String],
        local: bool,
    ) -> anyhow::Result<Vec<String>> {
        let mut words = (self.wrap_run)(sandbox_dir, run)?;
        if words.is_empty() {
            anyhow::bail!("`run` is empty")
        }
        if local && self.wraps_in_shell {
            words = self.resolve_shell(words)?;
        }
        if self.wraps_in_shell && bash_takes_dollar0(&run.join("\n")) {
            words.push("bash".to_string());
        }
        let init = sandbox_dir.join("init.sh");
        std::fs::write(&init, render_args_shell_init(&words)?)
            .with_context(|| format!("write the shell init file {}", init.display()))?;
        Ok(vec![
            "bash".to_string(),
            "--noprofile".to_string(),
            "--norc".to_string(),
            "-i".to_string(),
            "-s".to_string(),
            "--".to_string(),
        ])
    }

    async fn run_inner<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
        shell: bool,
    ) -> anyhow::Result<ManagedRunResponse> {
        hcore::hmemoizer::set_phase("pluginexec:sandbox_setup");
        let mut rreq = req.request;
        // The caller's side of the run (cwd, base env, args, stdio). Default
        // for every build. The code below must look at each field, and never at
        // what kind of target this is.
        let options = std::mem::take(&mut rreq.options);
        // The target's `timeout` runs from the spawn below to the process's
        // exit: everything before and after is heph's work, not the target's.
        let clock = std::mem::take(&mut rreq.clock);
        let def = rreq.target.def::<TargetDef>();

        // Resolved only here, with the host's values. Without it the command
        // would get the text of the reference as an argument. A `Deferred` is
        // not a `String`, so leaving this out does not compile.
        let resolved_run: Vec<String> = def
            .run
            .iter()
            .map(|d| rreq.resolve(d).map(std::borrow::Cow::into_owned))
            .collect::<anyhow::Result<_>>()?;
        // A run that accepts args gets them appended to the command; bash's
        // inline `-c` form needs a `$0` first so they land in `"$@"`. In
        // `--shell` they are the shell's positional parameters instead, and
        // its `run` appends them.
        let caller_args: Vec<OsString> = match &options.args {
            None => Vec::new(),
            Some(args)
                if !shell
                    && self.wraps_in_shell
                    && bash_takes_dollar0(&resolved_run.join("\n")) =>
            {
                std::iter::once(OsString::from("bash"))
                    .chain(args.iter().cloned())
                    .collect()
            }
            Some(args) => args.clone(),
        };
        let run = {
            let wrapped = if shell && options.args.is_some() {
                self.args_mode_shell(&rreq.sandbox_dir, &resolved_run, def.runner.is_none())?
            } else if shell {
                (self.wrap_run_shell)(&rreq.sandbox_dir, &resolved_run)?
            } else {
                (self.wrap_run)(&rreq.sandbox_dir, &resolved_run)?
            };
            // `argv[0]` is the driver's whenever the command is wrapped in a
            // shell: by the bash driver, or by shell mode for an exec target.
            //
            // Only a local spawn resolves it on heph's PATH. Under a runner,
            // the shell must come from the runner's environment. An absolute
            // path from heph's PATH, such as `/nix/store/…/bash`, may not exist
            // there: a container has its own filesystem.
            if def.runner.is_none() && (self.wraps_in_shell || shell) {
                self.resolve_shell(wrapped)?
            } else {
                wrapped
            }
        };

        if run.is_empty() {
            anyhow::bail!("`run` is empty")
        }

        let mut env = HashMap::<String, String>::new();
        if shell && let Ok(term) = std::env::var("TERM") {
            env.insert("TERM".to_string(), term);
        }
        // No host directories by default: a target sees its own tools and heph's
        // builtins. An undeclared host binary is in no cache key, so a recipe
        // that uses one must fail instead of working on one machine only. The
        // `path:` option adds directories for a workspace that needs them.
        //
        // A run with a base env (the caller's) takes its `PATH` from there
        // instead. `hexecrunner` puts the target's tools before it and the
        // builtins after it.
        if def.runner.is_none() && !self.search_path.is_empty() && options.base_env.is_none() {
            env.insert("PATH".to_string(), self.search_path.join(":"));
        }
        env.insert(
            "WORKSPACE_ROOT".to_string(),
            req.sandbox_ws_dir.to_string_lossy().to_string(),
        );

        for (k, v) in &def.env {
            env.insert(k.clone(), rreq.resolve(v)?.to_string());
        }

        let package = rreq.target.addr.package.as_str();
        for output in rreq.target.outputs() {
            let key = if output.group().is_empty() {
                "OUT".to_string()
            } else {
                format!("OUT_{}", env_key_segment(output.group()))
            };
            let entry = env.entry(key).or_default();
            for path in output.paths() {
                match path.content {
                    Content::Glob(_) => {}
                    Content::FilePath(p) | Content::DirPath(p) => {
                        if !entry.is_empty() {
                            entry.push(' ');
                        }
                        entry.push_str(&from_package(package, p));

                        let abs = req.sandbox_ws_dir.join(p);
                        let dir_to_create = match path.content {
                            Content::FilePath(_) => abs.parent(),
                            Content::DirPath(_) => Some(abs.as_path()),
                            Content::Glob(_) => None,
                        };
                        if let Some(d) = dir_to_create {
                            std::fs::create_dir_all(d)
                                .with_context(|| format!("create output dir {}", d.display()))?;
                        }
                    }
                }
            }
        }

        // Merge hashed and runtime-only dep groups so each group ends up
        // with a single SRC_*/LIST_* env entry covering both sources.
        // The files are listed by staged path, compared bytewise: no order a
        // target or a group lists its deps in reaches the run, which is what
        // lets the cache key leave it out.
        let merged_dep_groups =
            merged_dep_groups(&def.dep_group_inputs, &def.runtime_dep_group_inputs);

        // The Dep-type ManagedRunInputs by origin_id, in `req.inputs` order. A
        // target may have both Dep outputs and Support files sharing the same
        // origin_id; the support input has no list file and must not leak
        // into SRC_/LIST_ env routing or be symlinked into bin/.
        let mut dep_members: HashMap<&str, Vec<&hdriver_support::driver_managed::ManagedRunInput>> =
            HashMap::new();
        for m in req.inputs.iter().filter(|m| {
            matches!(
                m.input.artifact.r#type,
                hplugin::driver::inputartifact::Type::Dep
            )
        }) {
            dep_members
                .entry(m.input.origin_id.as_str())
                .or_default()
                .push(m);
        }
        let dep_members_of = |origin_id: &str| {
            dep_members
                .get(origin_id)
                .map_or(&[][..], Vec::as_slice)
                .iter()
                .copied()
        };

        for (group, inputs) in &merged_dep_groups {
            let src_key = src_key(group);

            let mut list_f = {
                let path = req
                    .sandbox_dir
                    .join("list")
                    .join(format!("dep_{}.list", group));
                env.entry(format!("LIST_{src_key}")).or_default().push_str(
                    path.as_path()
                        .to_str()
                        .expect("sandbox dir path must be valid UTF-8"),
                );
                let f = std::fs::File::create(&path)
                    .with_context(|| format!("create dep list file {:?}", path))?;
                std::io::BufWriter::new(f)
            };
            let mut files: Vec<String> = Vec::new();
            for (origin_id, inputs) in by_origin(inputs.iter().copied()) {
                if let Some(m) = dep_members_of(origin_id).next() {
                    let listed = m.require_list_path()?.texts();
                    files.extend(listed.with_context(|| {
                        format!("read the dep list of {}", refs_label(&inputs))
                    })?);
                }
            }
            files.sort_unstable();

            let entry = env.entry(src_key).or_default();
            for file in &files {
                if !entry.is_empty() {
                    entry.push(' ');
                }
                entry.push_str(file);
                writeln!(list_f, "{file}")
                    .with_context(|| format!("write to dep list (group={group})"))?;
            }
            // Explicit, because the drop of a `BufWriter` ignores a failed write.
            list_f
                .flush()
                .with_context(|| format!("flush dep list (group={group})"))?;
        }

        // `$TOOL_<G>_ROOT` per group, set into `env` once passthrough is applied.
        let mut tool_roots: BTreeMap<String, std::collections::BTreeSet<PathBuf>> = BTreeMap::new();
        // `$HEPH_TOOLS_DIR`: the tree every tool is staged into. Every tool
        // input carries `TOOLS_UNPACK_ROOT`, so all of them have the same tree.
        // One that has another is refused below.
        let mut tools_dir: Option<PathBuf> = None;
        let tool_bin_dir = if !def.tool_group_inputs.is_empty() {
            let bin_dir = req.sandbox_dir.join("bin");
            std::fs::create_dir_all(&bin_dir)
                .with_context(|| format!("create tool bin dir {:?}", bin_dir))?;

            // Symlink each unique `bin/<filename>` exactly once. Two tool
            // inputs can produce the same filename: the same source target
            // referenced through multiple groups, distinct fs:* wrappers
            // around the same on-disk binary, or two different tools. The
            // first group by name wins, then in it the target's own tool over
            // an inherited one (`tools_by_precedence`), then the smallest
            // staged path: never the order the tools are listed in, which the
            // cache key leaves out.
            //
            // The tools of a group, and the outputs of each, are RunInputs that
            // share one origin_id. The file path of every one is in the same
            // list file. The engine makes sure that each output is one file: at
            // link (engine/link.rs) when its declaration says how many it has,
            // else at run from its artifacts (`Engine::inputs_result_exec`).
            let mut linked: HashMap<OsString, String> = HashMap::new();
            // `Fmt` and `fmt` are two tools on Linux, but a Mac can hold only one
            // of the two names.
            let mut names = hcore::case_clash::refused_here().then(CaseNames::default);
            for (group, inputs) in &def.tool_group_inputs {
                let tool_key = tool_key(group);
                // `$TOOL_<G>_ROOT`: each tool's package directory in the tree
                // it was staged into, so a consumer can name a file the tool
                // ships (`$TOOL_ROOT/sdk/include`) without knowing where heph
                // stages tools. Its outputs and `support_files` share that
                // tree. A set, so the value depends on which packages the
                // group holds and never on their order, which is not in the
                // cache key.
                let roots = tool_roots.entry(tool_root_key(group)).or_default();
                // `linked` covers all groups, so that no symlink is created
                // twice. `group_seen` covers one group: its $TOOL_<G> lists each
                // filename once, even when several of its inputs have it.
                let mut group_seen: std::collections::HashSet<std::ffi::OsString> =
                    std::collections::HashSet::new();
                let mut files: Vec<String> = Vec::new();
                for (origin_id, inputs) in tools_by_precedence(group, inputs) {
                    // Dep-type inputs only: the tool's Support inputs share its
                    // origin_id but must not be symlinked into bin/.
                    //
                    // Every member, not the first: each tool of the id has its
                    // own `source_addr`, and all append to the one list file.
                    let mut members = dep_members_of(origin_id);
                    let Some(m) = members.next() else {
                        continue;
                    };
                    let dir = tools_dir.get_or_insert_with(|| m.unpack_root.clone());
                    // Each member's package directory, kept (below) only when a
                    // staged file is under it. A workspace source file
                    // (`@heph/fs`), a host binary (`__heph/hostbin/`) or a
                    // driver writing outside its package has none there. The
                    // root package's directory is the whole tree, spelled
                    // without the trailing slash `join("")` would add.
                    let mut candidates: Vec<(PathBuf, bool)> = Vec::new();
                    for member in std::iter::once(m).chain(members) {
                        anyhow::ensure!(
                            member.unpack_root == *dir,
                            "tool {} (group {group:?}) is staged under {:?}, not {:?} like the \
                             target's other tools, so `${TOOLS_DIR_KEY}` has no single value",
                            member.input.source_addr.format(),
                            member.unpack_root,
                            dir,
                        );
                        let pkg = member.input.source_addr.package.as_str();
                        let root = if pkg.is_empty() {
                            member.unpack_root.clone()
                        } else {
                            member.unpack_root.join(pkg)
                        };
                        if !candidates.iter().any(|(r, _)| *r == root) {
                            candidates.push((root, false));
                        }
                    }
                    let listed = m.require_list_path()?.texts();
                    let mut id_files = listed.with_context(|| {
                        format!(
                            "read the tool list of {} (group={group})",
                            refs_label(&inputs)
                        )
                    })?;
                    for file_path in &id_files {
                        // Component-wise: `exec_tools/sdk` is not a prefix of
                        // `exec_tools/sdkx/…`. List lines are absolute paths
                        // under the unpack root, in OS and FUSE staging alike.
                        for (root, holds_files) in &mut candidates {
                            if !*holds_files && std::path::Path::new(file_path).starts_with(root) {
                                *holds_files = true;
                            }
                        }
                    }
                    if id_files.is_empty() {
                        anyhow::bail!("tool {} produced no files", refs_label(&inputs));
                    }
                    id_files.sort_unstable();
                    files.append(&mut id_files);
                    roots.extend(
                        candidates
                            .into_iter()
                            .filter_map(|(root, holds_files)| holds_files.then_some(root)),
                    );
                }

                for file_path in files {
                    let filename = std::path::Path::new(&file_path)
                        .file_name()
                        .ok_or_else(|| {
                            anyhow::anyhow!("tool file path has no filename: {}", file_path)
                        })?
                        .to_os_string();
                    let bin_path = bin_dir.join(&filename);

                    if group_seen.insert(filename.clone()) {
                        let bin_path_str = bin_path.to_str().ok_or_else(|| {
                            anyhow::anyhow!("bin path is not valid UTF-8: {:?}", bin_path)
                        })?;
                        let entry = env.entry(tool_key.clone()).or_default();
                        if !entry.is_empty() {
                            entry.push(' ');
                        }
                        entry.push_str(bin_path_str);
                    }

                    if linked.contains_key(&filename) {
                        continue;
                    }
                    let added = names.as_mut().map(|n| n.add(filename.as_bytes().to_vec()));
                    if let Some(Err(clash)) = added {
                        let first = linked
                            .iter()
                            .find(|(name, _)| name.to_string_lossy() == clash.first)
                            .map(|(_, file)| tool_of(&req.inputs, file));
                        let places = [first.unwrap_or_default(), tool_of(&req.inputs, &file_path)];
                        anyhow::bail!(
                            "the folder of the target's tools {}",
                            clash.held_in(
                                [&places[0], &places[1]],
                                "do not take both as tools of one target"
                            )
                        );
                    }
                    linked.insert(filename, file_path.clone());
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(&file_path, &bin_path)
                        .with_context(|| format!("symlink tool {file_path:?} -> {bin_path:?}"))?;
                    #[cfg(not(unix))]
                    std::fs::copy(&file_path, &bin_path)
                        .with_context(|| format!("copy tool {file_path:?} -> {bin_path:?}"))?;
                }
            }

            Some(bin_dir)
        } else {
            None
        };

        env.extend(def.pass_env.iter().map(|(k, v)| (k.clone(), v.clone())));

        // `"*"` passes through every host env var at run time (not hashed); a
        // name listed beside it is passed as named, as for `pass_env`.
        if def.runtime_pass_env.iter().any(|n| n == "*") {
            env.extend(host_env_for_wildcard());
        }
        for name in def.runtime_pass_env.iter().filter(|n| *n != "*") {
            if let Ok(value) = std::env::var(name) {
                env.insert(name.clone(), value);
            }
        }

        for (k, v) in &def.runtime_env {
            env.insert(k.clone(), rreq.resolve(v)?.to_string());
        }

        // After every passthrough, because heph owns these names. A declared or
        // hashed passed name is refused at parse (`check_tool_root_keys`), but
        // `runtime_pass_env = ["*"]` can still bring in a `TOOL_ROOT` of the
        // host. It must not replace heph's value, nor stay for a group with no
        // root. The name of such a group is also removed from an entrypoint's
        // base env below, which `layer_env` would otherwise keep.
        let mut unset_tool_roots: Vec<String> = Vec::new();
        for (key, roots) in tool_roots {
            if roots.is_empty() {
                env.remove(&key);
                unset_tool_roots.push(key);
                continue;
            }
            let mut value = String::new();
            for root in &roots {
                let root = root
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("tool root is not valid UTF-8: {root:?}"))?;
                if !value.is_empty() {
                    value.push(' ');
                }
                value.push_str(root);
            }
            env.insert(key, value);
        }
        // heph owns this name only for a target with tools. A target without
        // tools is not checked at parse and keeps its own value.
        match tools_dir {
            Some(dir) => {
                let dir = dir.into_os_string().into_string().map_err(|dir| {
                    anyhow::anyhow!("tools directory is not valid UTF-8: {dir:?}")
                })?;
                env.insert(TOOLS_DIR_KEY.to_string(), dir);
            }
            None if !def.tool_group_inputs.is_empty() => {
                env.remove(TOOLS_DIR_KEY);
                unset_tool_roots.push(TOOLS_DIR_KEY.to_string());
            }
            None => {}
        }

        // Scratch caches: each declaration names the variable its tool reads the
        // directory from (`env = "GOCACHE"`), so `scratch = [...]` is all a
        // consumer writes.
        //
        // The value is the canonical slot path the host resolved, not the
        // in-sandbox symlink. Tools write absolute paths into their cache
        // entries, so with a path that changes, the cache is restored but never
        // used. Never hashed: the path contains the engine home, so every cache
        // key would depend on the machine.
        //
        // A collision with the target's own env is an error. If either value
        // won, the other setting would have no effect and nothing would say so.
        for m in &rreq.scratch {
            let dir = m.dir.to_str().ok_or_else(|| {
                anyhow::anyhow!("scratch dir for {} is not valid UTF-8: {:?}", m.addr, m.dir)
            })?;
            if let Some(existing) = env.get(&m.env)
                && existing != dir
            {
                anyhow::bail!(
                    "scratch {} sets `{}`, but this target already sets it to {:?}. One would \
                     shadow the other — rename the variable on the scratch declaration, or drop \
                     it from this target's env",
                    m.addr,
                    m.env,
                    existing
                );
            }
            env.insert(m.env.clone(), dir.to_string());
        }

        // Credentials. The host has already walked the chain, acquired the
        // material and written every presented file into this run's sandbox at
        // 0600. The driver sets the environment, and puts a directory on PATH
        // for the one protocol (Docker's) that finds a helper by executable
        // name.
        //
        // Set last, so that the check sees every name the target sets. A
        // collision with the target's own `env` is an error, as for scratch: if
        // either value won, the other would have no effect and nothing would
        // say so.
        //
        // The host checks a presenter's output against its declaration. A name
        // the host reserves (`PATH`, `HOME`, a loader hook, a name it sets for
        // the run) is refused here too, because this is the last place where a
        // presented name can reach the run's environment.
        let mut credential_env_names: std::collections::BTreeSet<String> =
            std::collections::BTreeSet::new();
        let mut credential_path_prefix: Vec<OsString> = Vec::new();
        for m in &rreq.credentials {
            for (k, v) in &m.env {
                if hplugin::credential::is_reserved_env_name(k) {
                    anyhow::bail!(
                        "credential {} presents `{k}`, which the host reserves: a presentation \
                         carries material and handles, never the run's own environment",
                        m.addr
                    );
                }
                if let Some(existing) = env.get(k)
                    && existing != v
                {
                    anyhow::bail!(
                        "credential {} presents `{k}`, but this target already sets it. One would \
                         shadow the other — drop it from this target's `env`, or change the \
                         variable on the credential's presentation",
                        m.addr
                    );
                }
                env.insert(k.clone(), v.clone());
                credential_env_names.insert(k.clone());
            }
            credential_path_prefix
                .extend(m.path_prefix.iter().map(|p| p.as_os_str().to_os_string()));
        }

        // Values to scrub from this target's output before any byte of it
        // reaches `log.txt`, which goes into the cache as an artifact and into
        // the failure event. `None` for a target that declares no credentials.
        //
        // Under `log_capture` the host's writers are the log: it scrubs them
        // itself, so nothing is scrubbed (or written) here.
        let log_capture = rreq.log_capture;
        let needles = if log_capture {
            None
        } else {
            redact::Needles::new(rreq.credentials.iter().flat_map(|m| m.redact.iter()))
        };

        // The target's own tools come first on `PATH`, wherever it runs.
        // `hexecrunner` composes the string, because under a runner the rest of
        // `PATH` is known only once the runner (or its agent) has provided it.
        //
        // A credential helper shim comes right after the target's tools. A
        // declared tool of the same name wins, because the target asked for it.
        // The shims go before the environment's own `PATH`, so a helper that is
        // installed on the host never shadows the presentation.
        //
        // The builtins go in the suffix, behind all that the environment
        // provides. A workspace that names a devenv or nix runner pins that
        // environment's `sed`. If heph's came first, the run would use another
        // `sed` than the one its cache key stands for.
        //
        // The suffix also does not reach a runner that carries the environment
        // out of band. That is intended: the shim directory is a host path with
        // symlinks to a host binary, and a container has another filesystem.
        let coreutils_dir = self.coreutils_dir()?;
        let shell_dir = self.shell_bin_dir(
            &req.sandbox_dir,
            def.runner.is_none() && self.wraps_in_shell,
        )?;
        let path_policy = hexecrunner::PathPolicy {
            prefix: tool_bin_dir
                .as_ref()
                .map(|d| d.as_os_str().to_os_string())
                .into_iter()
                .chain(credential_path_prefix)
                .collect(),
            // A fallback would put the host's directories on a local target's
            // `PATH`.
            fallback: None,
            // The shell the target already runs in, then the builtins: the
            // builtins stay last, and neither names a program the other has.
            suffix: shell_dir
                .map(PathBuf::into_os_string)
                .into_iter()
                .chain(coreutils_dir.map(|d| d.as_os_str().to_os_string()))
                .collect(),
        };

        // Created for a captured run only. A run on the caller's terminal,
        // inherited or on a PTY, and a `--shell` are interactive: no log, no
        // redaction, and so no artifact. Under `log_capture` the host keeps the
        // log from the writers, so the driver writes and returns none of its
        // own.
        let captured = !shell && matches!(options.stdio, hplugin::driver::RunStdio::Captured);
        let writes_log = captured && !log_capture;
        let output_log_path = req.sandbox_dir.join("log.txt");
        let output_log = writes_log
            .then(|| std::fs::File::create(&output_log_path).with_context(|| "create log file"))
            .transpose()?;

        // run is guaranteed non-empty by the bail! above, so [0] and [1..] are safe
        let (program, args) = {
            #[expect(
                clippy::indexing_slicing,
                reason = "run non-empty guaranteed by bail! check above"
            )]
            (run[0].clone(), run[1..].to_vec())
        };

        let args_os: Vec<OsString> = args.iter().map(OsString::from).chain(caller_args).collect();

        // execve caps total argv+envp at ARG_MAX and each entry at MAX_ARG_STRLEN.
        // Drop overlong entries and evict longest until under the limit.
        let env_vec: Vec<(String, String)> = env.into_iter().collect();
        let argv_len = program.len() + args_os.iter().map(|a| a.len()).sum::<usize>();
        // Credential names are protected from this filter. It drops the longest
        // entries first, and a session token is long. `ARG_MAX` differs by
        // operating system, so the same BUILD file could keep the credential on
        // Linux and lose it on macOS. The target would then run unauthenticated,
        // or with whatever identity the host has.
        let env_vec = filterenv::filter_long_env(env_vec, argv_len, &credential_env_names)?;
        // The run's own variables go on top of the caller's base env, which is
        // neither filtered nor converted: it reaches the process byte for byte.
        // The exception is a `TOOL_<G>_ROOT` (or `HEPH_TOOLS_DIR`) that heph
        // leaves unset for this run's tools. heph owns those names, so the
        // caller's value must not take their place.
        let has_base_env = options.base_env.is_some();
        let mut base_env = options.base_env.unwrap_or_default();
        if !unset_tool_roots.is_empty() {
            base_env.retain(|(k, _)| {
                !unset_tool_roots
                    .iter()
                    .any(|u| k.as_os_str() == std::ffi::OsStr::new(u))
            });
        }
        let mut env_pairs = layer_env(base_env, env_vec);
        if shell {
            add_shell_env(&mut env_pairs, &rreq.sandbox_dir.join("init.sh"));
        }
        let spawn_size = SpawnSize::of(&program, &args_os, &env_pairs);

        let cwd = match options.cwd {
            Some(cwd) => {
                // Checked here so that the error names the directory. A failed
                // `chdir` in the child is a bare ENOENT, which looks like a
                // missing program.
                anyhow::ensure!(
                    cwd.is_dir(),
                    "the run's working directory {cwd:?} does not exist or is not a directory \
                     (was it deleted, or is it on an unmounted volume?); run from an existing \
                     directory"
                );
                cwd
            }
            None => req.sandbox_pkg_dir.clone(),
        };

        // The runner was resolved at parse and is already a hashed input, so
        // the host's lookup here is a memoizer hit.
        let runner_ref = match &def.runner {
            // Pass the whole reference: the host refuses one with a `|group`.
            Some(target) => RunnerRef::target(rreq.run_id, target),
            None => RunnerRef::local(),
        };
        // Formatted only on the error path. The spawn error stays a typed
        // `io::Error`, so the NotFound and E2BIG arms can recognize it.
        // `spawned_as` holds the program that was executed, which under a runner
        // is the wrapper and not the target's own command.
        let spawn_error = |e: std::io::Error, spawned_as: &hexecrunner::SpawnedAs| {
            let program = run.first().map_or("", String::as_str);
            // Under a runner the program that failed to exec is the wrapper. The
            // message must say so, or the reader looks for the wrong binary.
            let via = match &def.runner {
                Some(target) => format!(
                    " (via exec runner {}, which spawned {:?})",
                    target.r#ref.format(),
                    spawned_as.program,
                ),
                None => String::new(),
            };
            if e.raw_os_error() == Some(libc::E2BIG) {
                anyhow::anyhow!(
                    "spawn child process {program:?}{via}: its arguments and environment are \
                     larger than this system accepts (E2BIG: {spawn_size}). Pass fewer or \
                     shorter arguments, or unset large environment variables{caller}",
                    caller = if has_base_env {
                        "; the caller's own environment is passed through unfiltered"
                    } else {
                        ""
                    },
                )
            } else if e.kind() == std::io::ErrorKind::NotFound {
                // A program that is a word looked up on PATH, and not a runner's
                // wrapper, gets the `declare_tool` hint. The cwd is named only
                // when it is missing.
                let (message, hint) = not_found::spawn_not_found(
                    &not_found::SpawnFailed {
                        program,
                        via: &via,
                        error: &e,
                        cwd: &spawned_as.cwd,
                    },
                    &self.path_env(def, has_base_env),
                );
                hplugin::error::RunHints::error(message, hint.into_iter().collect())
            } else {
                anyhow::Error::new(e).context(format!("spawn child process {program:?}{via}"))
            }
        };

        // The caller's own terminal, on heph's fds or on the PTY the host owns
        // and pumps. Either way nothing is teed and the driver only spawns and
        // waits.
        let (foreground, on_pty) = match options.stdio {
            hplugin::driver::RunStdio::Captured => (None, None),
            hplugin::driver::RunStdio::Inherit(fg) => (Some(fg), None),
            hplugin::driver::RunStdio::Pty(p) => {
                (Some(p.foreground), Some((p.slave, p.stops, p.continues)))
            }
            other => anyhow::bail!("the exec driver cannot run stdio {other:?}"),
        };
        if let Some(mut fg) = foreground {
            drop(output_log);
            hcore::hmemoizer::set_phase("pluginexec:spawn");
            // Taken before the command captures it. This driver fires it itself,
            // after its own cancel check below, so a late signal cannot make
            // the run look cancelled.
            let on_exit = fg.on_exit.take();
            let cmd = hexecrunner::foreground::ForegroundCommand::new(
                PathBuf::from(program),
                args_os,
                env_pairs,
                cwd,
            )
            .with_foreground(&fg);
            let (cmd, pty_channels) = match on_pty {
                Some((slave, stops, continues)) => {
                    (cmd.with_slave(slave), Some((stops, continues)))
                }
                None => (cmd, None),
            };
            let (spawned, spawned_as) =
                hexecrunner::foreground::spawn_foreground(runner_ref, cmd, &path_policy, ctoken)
                    .await?;
            let child = spawned.map_err(|e| spawn_error(e, &spawned_as))?;
            clock.start();
            hcore::hmemoizer::set_phase("pluginexec:wait_subprocess");
            let waited = match pty_channels {
                Some((stops, continues)) => {
                    child.wait_pty(fg.signals, stops, continues, ctoken).await
                }
                None => child.wait(fg.signals, ctoken).await,
            };
            clock.stop();
            let exit = waited.context("wait for child process")?;
            if ctoken.is_cancelled() {
                anyhow::bail!("cancelled");
            }
            // The child is reaped and the outcome of this run is settled. A
            // signal that heph gets from here on must not change it.
            if let Some(on_exit) = on_exit {
                on_exit.fire();
            }
            if exit != hplugin::error::Exit::Code(0) {
                // Nothing was captured, so there is no log artifact. A handle to
                // one would point into a sandbox that is about to be removed.
                return Err(
                    hplugin::error::ProcessFailed::new(exit.to_string(), Some(exit)).into(),
                );
            }
            return if writes_log {
                log_response(&output_log_path)
            } else {
                Ok(ManagedRunResponse::default())
            };
        }
        // A build target's `--shell` has no log: `output_log` is `None` there,
        // and the PTY arm below reads nothing but the terminal.
        let output_log_file = output_log.map(|f| Arc::new(std::sync::Mutex::new(f)));

        // Shell mode runs the child attached to a freshly-allocated PTY so bash
        // sees a real terminal and runs interactively. The parent forwards
        // stdin/stdout via the PTY master, with no log and no redaction: the
        // shell is the user's own session. Otherwise stdio is piped, and
        // `tee_output` reads the merged OutputReader.
        let pty_pair = if shell {
            Some(hproc::pty::open_pty().context("openpty")?)
        } else {
            None
        };

        let spec = if let Some((master, slave)) = &pty_pair {
            // Inherit the parent's terminal size so bash can wrap and place the
            // prompt correctly. Falls back to 80x24 if the parent has no tty.
            let size = hproc::pty::caller_winsize().unwrap_or((24, 80));
            hproc::pty::set_winsize(master, size).context("set pty winsize")?;

            // Copy the parent's line discipline (ICRNL/ONLCR/etc.) onto the
            // slave so bash sees a standard cooked terminal. This must run before
            // the parent goes into raw mode below. With no terminal to copy
            // from, the PTY's own defaults are good enough.
            if let Err(error) = hproc::pty::inherit_termios(slave) {
                tracing::debug!(%error, "no terminal to copy termios from");
            }

            let stdin_fd = slave.try_clone().context("dup pty slave for stdin")?;
            let stdout_fd = slave.try_clone().context("dup pty slave for stdout")?;
            let stderr_fd = slave.try_clone().context("dup pty slave for stderr")?;
            // setsid+ctty: child becomes session leader and the inherited fd 0
            // becomes its controlling terminal. The supervisor's `killpg`
            // reaps the whole tree on hard-shutdown.
            proc_exec::Spec {
                program: PathBuf::from(program),
                args: args_os,
                env: env_pairs,
                cwd: cwd.clone(),
                stdin: proc_exec::StdioSpec::Fd(stdin_fd),
                stdout: proc_exec::StdioSpec::Fd(stdout_fd),
                stderr: proc_exec::StdioSpec::Fd(stderr_fd),
                setsid: true,
                ctty: true,
            }
        } else {
            // setsid: true makes the child its own process-group leader
            // (pid == pgid). A descendant that double-forks (e.g. a helper
            // daemon of a Go test) outlives the child and keeps the write ends
            // of the stdout/stderr pipes open, so the drain never sees EOF.
            // With a pgid, one `killpg(pid, SIGKILL)` ends the whole tree: from
            // the supervisor sidecar when the run is cancelled or heph dies,
            // and from the bounded drain-join in `Handle::wait`. ctty: false,
            // because these children are not interactive.
            let stdin = if rreq.stdin.is_some() {
                proc_exec::StdioSpec::Piped
            } else {
                proc_exec::StdioSpec::Null
            };
            proc_exec::Spec {
                program: PathBuf::from(program),
                args: args_os,
                env: env_pairs,
                cwd: cwd.clone(),
                stdin,
                stdout: proc_exec::StdioSpec::Piped,
                stderr: proc_exec::StdioSpec::Piped,
                setsid: true,
                ctty: false,
            }
        };

        hcore::hmemoizer::set_phase("pluginexec:spawn");
        let (spawned, spawned_as) =
            hexecrunner::spawn_io_with_path(runner_ref, spec, &path_policy, ctoken).await?;
        let mut handle = spawned.map_err(|e| spawn_error(e, &spawned_as))?;
        clock.start();

        // Drop the parent's copy of the slave so the master sees EOF when the
        // child exits.
        let pty_master = pty_pair.map(|(master, _slave)| master);

        // Put the parent terminal into raw mode so keystrokes are forwarded
        // byte-by-byte to the child PTY without local echo or line buffering.
        // The child's PTY slave owns line discipline and echo. Only from the
        // foreground, where the guard's restore can undo it.
        let _raw_guard = if shell && hproc::pty::is_foreground(libc::STDIN_FILENO) {
            hproc::pty::RawTerminal::capture(libc::STDIN_FILENO)
                .ok()
                .filter(|raw| raw.enter().is_ok())
        } else {
            None
        };

        // Cancels the stdin pump once the child has exited. Without it, shell
        // mode would wait forever for the user to type something.
        let (stdin_cancel_tx, stdin_cancel_rx) = tokio::sync::oneshot::channel::<()>();

        // Build futures for the stdin pump and the output tee. A PTY uses
        // AsyncPty over the master fd (tokio IO driver, EVFILT_READ, reliable
        // on macOS). Pipe mode uses the OutputReader / StdinPump of proc_exec,
        // which do not depend on tokio's IO driver.
        //
        // Both futures share one task under `join!` below, so neither may block
        // it. In pipe mode the write to the child's stdin can block, so
        // [`pump_stdin`] spawns it on a task of its own. A new stdin source
        // must do the same.
        //
        // `heph run` never uses pipe-mode stdin. A `--shell` is on a PTY, and a
        // plain build gets no stdin, because the cache key does not hold it.
        // The pump is there for callers of the driver's API, such as in-process
        // tests that pass a `Cursor`.
        enum IoFutures<'r> {
            Pty {
                stdin: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'r>>,
                stdout: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'r>>,
            },
            Pipes {
                stdin: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'r>>,
                /// One tee over both streams: see [`tee_output`].
                output: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'r>>,
            },
        }

        // Target addr for the drain diagnostics below, and per-stream byte
        // counters so a post-wait drain timeout can report how much of the
        // tail it actually got before giving up.
        let addr_str = rreq.target.addr.format();
        let stdout_bytes = std::sync::atomic::AtomicUsize::new(0);
        let stderr_bytes = std::sync::atomic::AtomicUsize::new(0);

        let io_futures: IoFutures<'_> = if let Some(master) = pty_master {
            let read_fd = master.try_clone().context("dup pty master for read")?;
            // A third handle on the master, for resizes alone: the writer below
            // moves into a pump that may finish early.
            let resize = rreq
                .winsize
                .map(|winsize| {
                    let fd = master.try_clone().context("dup pty master for resize")?;
                    anyhow::Ok((winsize, fd))
                })
                .transpose()?;
            let reader = hproc::pty::AsyncPty::new(read_fd).context("async pty reader")?;
            let writer = hproc::pty::AsyncPty::new(master).context("async pty writer")?;

            let stdout_fut = Box::pin(pty_session_output(
                reader,
                rreq.stdout,
                &addr_str,
                &stdout_bytes,
                resize,
            ));

            let stdin_fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> =
                if let Some(src) = rreq.stdin {
                    Box::pin(pump_stdin_pty(src, writer, stdin_cancel_rx))
                } else {
                    drop(writer);
                    Box::pin(async {})
                };
            IoFutures::Pty {
                stdin: stdin_fut,
                stdout: stdout_fut,
            }
        } else {
            let stdin_pump = handle.take_stdin();
            let output_reader = handle.take_output();
            let log_for_out = output_log_file.clone();
            anyhow::ensure!(
                log_for_out.is_some() || log_capture,
                "a captured run has a log file"
            );
            let output_fut = Box::pin(tee_output(
                output_reader,
                log_for_out,
                rreq.stdout,
                rreq.stderr,
                &addr_str,
                &stdout_bytes,
                &stderr_bytes,
                needles.clone(),
            ));
            let stdin_fut: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> =
                match (rreq.stdin, stdin_pump) {
                    (Some(src), Some(pump)) => Box::pin(pump_stdin(src, pump, stdin_cancel_rx)),
                    _ => Box::pin(async {}),
                };
            IoFutures::Pipes {
                stdin: stdin_fut,
                output: output_fut,
            }
        };

        hcore::hmemoizer::set_phase("pluginexec:wait_subprocess");
        // `spawn_wait` puts the wait on its own task. The wait parks its worker
        // in `block_in_place` until the child exits. On the task of the IO
        // pumps it would stop them, and the child would hang on a full pipe.
        //
        // The task also handles cancellation, with `wait_or_cancel`. It goes
        // from SIGINT to SIGKILL after a grace period without a `tokio::time`
        // timer. A timer that is polled while the runtime shuts down panics
        // ("context found, but it is being shutdown"), and Ctrl-C can cause
        // that. The task needs an owned `clone_arc`, because `ctoken` is
        // borrowed.
        //
        // The clock stops when the wait returns, before the post-wait drain:
        // the process has exited, and the rest of the time is heph's.
        let wait_task = handle.spawn_wait(ctoken.clone_arc());
        let wait_handle = async {
            let waited = wait_task.await;
            clock.stop();
            waited
        };
        tokio::pin!(wait_handle);

        // Drive the IO pumps alongside the wait. When the child exits, drain the
        // remaining IO for a short time before the status check. On
        // cancellation, `wait_or_cancel` has already reaped the child. The
        // drain is then skipped, because the runtime may be shutting down.
        let wait_res = match io_futures {
            IoFutures::Pty { stdin, stdout } => {
                let io = async {
                    tokio::join!(stdin, stdout);
                };
                tokio::pin!(io);
                tokio::select! {
                    wait_res = &mut wait_handle => {
                        // The child is gone, so nothing will read its stdin
                        // again; release the pump's borrow of the request.
                        _ = stdin_cancel_tx.send(());
                        if !ctoken.is_cancelled() {
                            hcore::hmemoizer::set_phase("pluginexec:post_wait_io_drain");
                            let (waited, timed_out) = drain_bounded(&mut io).await;
                            let pty_bytes = stdout_bytes.load(std::sync::atomic::Ordering::Relaxed);
                            if timed_out {
                                tracing::warn!(
                                    addr = addr_str.as_str(),
                                    pty_bytes,
                                    waited_ms = waited.as_millis(),
                                    "pluginexec: post-wait output drain timed out; the session's last output may be missing"
                                );
                            } else {
                                tracing::debug!(
                                    addr = addr_str.as_str(),
                                    pty_bytes,
                                    waited_ms = waited.as_millis(),
                                    "pluginexec: post-wait output drain finished"
                                );
                            }
                        }
                        wait_res
                    }
                    _ = &mut io => {
                        hcore::hmemoizer::set_phase("pluginexec:post_io_wait");
                        (&mut wait_handle).await
                    }
                }
            }
            IoFutures::Pipes { stdin, output } => {
                let io = async {
                    tokio::join!(stdin, output);
                };
                tokio::pin!(io);
                tokio::select! {
                    wait_res = &mut wait_handle => {
                        // The child is gone, so nothing will read its stdin
                        // again; release the pump's borrow of the request.
                        _ = stdin_cancel_tx.send(());
                        if !ctoken.is_cancelled() {
                            hcore::hmemoizer::set_phase("pluginexec:post_wait_io_drain");
                            let (waited, timed_out) = drain_bounded(&mut io).await;
                            let out_bytes = stdout_bytes.load(std::sync::atomic::Ordering::Relaxed);
                            let err_bytes = stderr_bytes.load(std::sync::atomic::Ordering::Relaxed);
                            if timed_out {
                                tracing::warn!(
                                    addr = addr_str.as_str(),
                                    stdout_bytes = out_bytes,
                                    stderr_bytes = err_bytes,
                                    waited_ms = waited.as_millis(),
                                    "pluginexec: post-wait output drain timed out; log tail may be truncated"
                                );
                            } else {
                                tracing::debug!(
                                    addr = addr_str.as_str(),
                                    stdout_bytes = out_bytes,
                                    stderr_bytes = err_bytes,
                                    waited_ms = waited.as_millis(),
                                    "pluginexec: post-wait output drain finished"
                                );
                            }
                        }
                        wait_res
                    }
                    _ = &mut io => {
                        hcore::hmemoizer::set_phase("pluginexec:post_io_wait");
                        (&mut wait_handle).await
                    }
                }
            }
        };

        hcore::hmemoizer::set_phase("pluginexec:post_wait_status_check");
        // Cancellation takes precedence over what the wait task returned:
        // `wait_or_cancel` returns an io error on cancel, but callers rely on
        // `Err("cancelled")`.
        //
        // The error carries the log. A run cancelled at its `timeout` is a
        // failure to the engine, whose failure box shows what it printed. A
        // real cancellation skips the failure slot, so the log costs nothing
        // there. An error while attaching the log must not replace the
        // cancellation.
        if ctoken.is_cancelled() {
            let log = if writes_log {
                log_response(&output_log_path)
                    .map(|r| r.artifacts)
                    .unwrap_or_default()
            } else {
                vec![]
            };
            return Err(hplugin::error::with_failure_artifacts(
                anyhow::anyhow!("cancelled"),
                log,
            ));
        }
        let status = wait_res
            .context("wait task panicked")?
            .context("wait for child process")?;
        if !status.success() {
            // Attach the log file as a `Log` artifact, not its bytes: the
            // diagnostic reads only the last N lines (the request's
            // `--log-lines`), and does so later. The file still exists then,
            // because a failed target's sandbox is removed only at its next
            // run. A `--shell` session has no log: its output went to the
            // terminal.
            let failed = anyhow::Error::new(hplugin::error::ProcessFailed::from_status(status));
            let log = if writes_log {
                log_response(&output_log_path)?.artifacts
            } else {
                vec![]
            };
            return Err(hplugin::error::with_failure_artifacts(failed, log));
        }
        hcore::hmemoizer::set_phase("pluginexec:post_wait_done");

        if writes_log {
            log_response(&output_log_path)
        } else {
            Ok(ManagedRunResponse::default())
        }
    }
}

/// A run's response: its one `log.txt` artifact.
fn log_response(output_log_path: &std::path::Path) -> anyhow::Result<ManagedRunResponse> {
    Ok(ManagedRunResponse {
        artifacts: vec![outputartifact::OutputArtifact {
            group: "".to_string(),
            name: "log.txt".to_string(),
            r#type: outputartifact::Type::Log,
            content: outputartifact::Content::File(outputartifact::ContentFile {
                source_path: output_log_path
                    .to_str()
                    .ok_or_else(|| anyhow::anyhow!("log path is not valid UTF-8"))?
                    .parse()?,
                out_path: "log.txt".to_string(),
                x: false,
                // The log is in the sandbox, which is removed after caching,
                // so it must be packed into the cache.
                passthrough: false,
            }),
            hashout: "".to_string(),
        }],
        ..Default::default()
    })
}

/// The run's environment: the caller's `base` at the bottom, the run's own
/// `layers` on top (they win on a duplicate key). In `base`, a later duplicate
/// wins, as `execve` consumers resolve one; its order and bytes are kept.
fn layer_env(
    base: Vec<(OsString, OsString)>,
    layers: Vec<(String, String)>,
) -> Vec<(OsString, OsString)> {
    let mut out: Vec<(OsString, OsString)> = Vec::with_capacity(base.len() + layers.len());
    let mut index: HashMap<OsString, usize> = HashMap::with_capacity(base.len() + layers.len());
    let entries = base.into_iter().chain(
        layers
            .into_iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v))),
    );
    for (k, v) in entries {
        match index.get(&k) {
            Some(&i) => {
                if let Some(slot) = out.get_mut(i) {
                    slot.1 = v;
                }
            }
            None => {
                index.insert(k.clone(), out.len());
                out.push((k, v));
            }
        }
    }
    out
}

/// How many of the largest environment variables an E2BIG message names.
const SPAWN_SIZE_NAMED_VARS: usize = 3;

/// What a spawn hands `execve`, for an E2BIG message.
#[derive(Debug)]
struct SpawnSize {
    argv_bytes: usize,
    env_bytes: usize,
    env_vars: usize,
    /// The largest variables, largest first, with their `KEY=VALUE` size: the
    /// limit is per string as well as in total, so these are what to look at.
    largest: Vec<(String, usize)>,
}

impl SpawnSize {
    fn of(program: &str, args: &[OsString], env: &[(OsString, OsString)]) -> Self {
        let entry = |(k, v): &(OsString, OsString)| k.len() + v.len() + 2;
        // The largest entries, found in the one pass that sums them, so only
        // the few named ever allocate.
        let mut top: [Option<(usize, &OsString)>; SPAWN_SIZE_NAMED_VARS] =
            [None; SPAWN_SIZE_NAMED_VARS];
        let mut env_bytes = 0;
        for kv in env {
            let size = entry(kv);
            env_bytes += size;
            let slot = top.iter().position(|t| t.is_none_or(|(s, _)| size > s));
            if let Some(rest) = slot.and_then(|slot| top.get_mut(slot..)) {
                rest.rotate_right(1);
                if let Some(first) = rest.first_mut() {
                    *first = Some((size, &kv.0));
                }
            }
        }
        Self {
            argv_bytes: program.len() + 1 + args.iter().map(|a| a.len() + 1).sum::<usize>(),
            env_bytes,
            env_vars: env.len(),
            largest: top
                .into_iter()
                .flatten()
                .map(|(size, name)| (name.to_string_lossy().into_owned(), size))
                .collect(),
        }
    }
}

impl std::fmt::Display for SpawnSize {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} bytes of arguments and {} bytes of environment in {} variable{}",
            self.argv_bytes,
            self.env_bytes,
            self.env_vars,
            if self.env_vars == 1 { "" } else { "s" },
        )?;
        for (i, (name, size)) in self.largest.iter().enumerate() {
            let sep = if i == 0 { "; the largest: " } else { ", " };
            write!(f, "{sep}{name} ({size} bytes)")?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use enclose::enclose;
    use hcore::hasync::StdCancellationToken;
    use hdriver_support::driver_managed::{InputList, ManagedDriver};
    use hmodel::htaddr::{Addr, parse_addr};
    /// A `run` element. Aliased because the fixtures build a lot of them.
    use hplugin::driver::Deferred as D;
    use hplugin::driver::RunRequest;
    use hplugin::driver::targetdef::CacheConfig;

    /// `RunOptions` (cwd, base env, args, inherited stdio) and `--shell`'s args
    /// mode.
    mod run_options;

    /// Captures `tracing` events emitted on the calling OS thread while the
    /// returned guard is alive. `#[tokio::test]` defaults to the
    /// `current_thread` flavor, which keeps every task on this one thread. So
    /// the thread-local subscriber also covers tasks that the code under test
    /// spawns.
    #[derive(Clone, Default)]
    struct CapturedLog(Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLog {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            let mut guard = self
                .0
                .lock()
                .map_err(|_e| std::io::Error::other("captured log mutex poisoned"))?;
            guard.extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLog {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().expect("captured log mutex").clone())
                .expect("captured log is utf8")
        }
    }

    fn capture_tracing() -> (hcore::blocking::ScopedDefault, CapturedLog) {
        let captured = CapturedLog::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .with_ansi(false)
            .finish();
        (hcore::blocking::set_default(&subscriber.into()), captured)
    }

    /// `AsyncRead` double that always fails, to reach the read error path of
    /// `pty_session_output`. A real pipe or PTY almost never gives a read error
    /// in a test.
    struct FailingReader;

    impl tokio::io::AsyncRead for FailingReader {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            _buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::other("synthetic read failure")))
        }
    }

    /// `AsyncWrite` double that accepts writes and then refuses to flush with
    /// `WouldBlock`, as a non-blocking stdout does once the terminal's output
    /// queue is full. It fails at the flush and not at the write, because
    /// `tokio::io::stdout` buffers and returns the real `EAGAIN` there.
    struct WouldBlockSink;

    impl tokio::io::AsyncWrite for WouldBlockSink {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "synthetic EAGAIN",
            )))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Output that the terminal refuses must be reported. Without this, a
    /// non-blocking stdout (see `tui::tty`) loses part of a session's output,
    /// and the user only sees that it stops.
    #[tokio::test]
    async fn pty_session_reports_output_the_sink_refused() {
        let (guard, log) = capture_tracing();
        let bytes_read = std::sync::atomic::AtomicUsize::new(0);
        let payload = vec![b'x'; 4096];
        let mut sink = WouldBlockSink;

        pty_session_output(
            &payload[..],
            Some(&mut sink),
            "//pkg:target",
            &bytes_read,
            None,
        )
        .await;
        drop(guard);

        let text = log.text();
        assert!(
            text.contains("could not write some of this session's output"),
            "the refused output was not reported: {text}"
        );
        assert!(text.contains("//pkg:target"), "missing addr field: {text}");
        // One 8 KiB read covers the whole payload, so the count is exact here.
        assert!(
            text.contains("dropped_bytes=4096"),
            "missing or wrong dropped byte count: {text}"
        );
        assert!(
            text.contains("synthetic EAGAIN"),
            "missing underlying error: {text}"
        );
    }

    #[tokio::test]
    async fn pty_session_logs_real_io_errors() {
        let (guard, log) = capture_tracing();
        let bytes_read = std::sync::atomic::AtomicUsize::new(0);

        pty_session_output(FailingReader, None, "//pkg:target", &bytes_read, None).await;
        drop(guard);

        let text = log.text();
        assert!(
            text.contains("the session's output stopped early"),
            "missing diagnostic: {text}"
        );
        assert!(text.contains("//pkg:target"), "missing addr field: {text}");
        assert!(
            text.contains("synthetic read failure"),
            "missing underlying error: {text}"
        );
    }

    // The read error path of `tee_output` has no test here:
    // `proc_exec::OutputReader` wraps a real drain channel and has no public
    // constructor that could inject an IO error. The tests of proc_exec cover
    // that a read error does not stop the other stream.

    /// `drain_bounded` must report that its deadline passed. `run_inner` logs a
    /// warning from it, for a PTY and for pipes. Without this, a truncated log
    /// tail has no explanation. The pending future stands for a descendant that
    /// holds the pipe open.
    ///
    /// The time is compared with `proc_exec::DRAIN_DEADLINE` and not with a
    /// literal, so that a separate, shorter deadline fails here.
    #[tokio::test]
    async fn drain_bounded_reports_the_deadline_elapsing() {
        let (waited, timed_out) = drain_bounded(std::future::pending::<()>()).await;
        assert!(timed_out, "a drain that never finishes must be reported");
        assert!(
            waited >= proc_exec::DRAIN_DEADLINE,
            "waited {waited:?}, shorter than the shared deadline \
             {:?} — the window is not proc_exec's",
            proc_exec::DRAIN_DEADLINE
        );
    }

    #[tokio::test]
    async fn drain_bounded_stays_quiet_when_io_finishes_in_time() {
        let (waited, timed_out) = drain_bounded(async {}).await;
        assert!(!timed_out);
        assert!(waited < proc_exec::DRAIN_DEADLINE, "waited {waited:?}");
    }

    /// A drain that is abandoned must not lose the end of a failed target's
    /// log. When a descendant holds the write end of the pipe open, EOF never
    /// comes and the drain is abandoned. All that the child itself wrote was
    /// already in the pipe when it exited, and `log.txt` is the only record of
    /// why the target failed.
    ///
    /// `sleep` inherits stdout/stderr and outlives the deadline, so the drain is
    /// always abandoned here. The outer timeout is not under test: it makes a
    /// regression fail instead of hang.
    #[tokio::test]
    async fn stray_descendant_does_not_truncate_a_failed_targets_log() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![
                    D::new("sh".to_string()),
                    D::new("-c".to_string()),
                    D::new("sleep 5 & echo boom >&2; exit 3".to_string()),
                ],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let req = RunRequest::new(&request_id, &target_def, tmp.path());

        let res = tokio::time::timeout(
            proc_exec::DRAIN_DEADLINE * 20,
            driver.run(make_req(req), &ctoken),
        )
        .await
        .expect("the run must end on the drain bound, not wait out the descendant");
        assert!(res.is_err(), "exit 3 must fail the target");

        let log = std::fs::read_to_string(tmp.path().join("log.txt"))?;
        assert!(
            log.contains("boom"),
            "the child's own stderr must survive the abandoned drain, got {log:?}"
        );

        Ok(())
    }

    #[test]
    fn tool_root_key_collisions_are_refused() {
        let addr = parse_addr("//p:t").expect("addr");
        let check = |groups: &[&str], declared: &[(&'static str, &'static str)]| {
            let groups: BTreeMap<String, Vec<Input>> = groups
                .iter()
                .map(|g| ((*g).to_string(), Vec::new()))
                .collect();
            check_tool_root_keys(&addr, &groups, || declared.iter().copied())
        };
        assert_eq!(tool_root_key(""), "TOOL_ROOT");
        assert_eq!(tool_root_key("my-sdk"), "TOOL_MY_SDK_ROOT");
        // The unnamed group's root is group `root`'s binary.
        let err = check(&["", "root"], &[])
            .expect_err("TOOL_ROOT claimed twice")
            .to_string();
        assert!(err.contains("`TOOL_ROOT`"), "{err}");
        assert!(err.contains("//p:t"), "{err}");
        assert!(err.contains("the unnamed group"), "{err}");
        assert!(err.contains("group \"root\""), "{err}");
        // Sanitizing reaches the same name from a different spelling.
        let err = check(&["x", "x.root"], &[]).expect_err("TOOL_X_ROOT claimed twice");
        assert!(err.to_string().contains("`TOOL_X_ROOT`"), "{err}");
        let err = check(&["x", "x_root"], &[]).expect_err("TOOL_X_ROOT claimed twice");
        assert!(err.to_string().contains("`TOOL_X_ROOT`"), "{err}");
        // Near misses are distinct names.
        check(&["", "x", "roots", "x_roo", "root_x"], &[]).expect("no collision");

        // A declared name that is a group's root.
        let err = check(&["sdk"], &[(SET_BY_RUNTIME_ENV, "TOOL_SDK_ROOT")])
            .expect_err("declared root")
            .to_string();
        assert!(
            err.contains("`TOOL_SDK_ROOT` is set by the target's `runtime_env`"),
            "{err}"
        );
        // A wildcard is not a name; a group's own `TOOL_<G>` is not its root,
        // and a root of a group the target does not have is just a name.
        check(
            &["", "sdk"],
            &[
                (SET_BY_RUNTIME_PASS_ENV, "*"),
                (SET_BY_ENV, "TOOL_SDK"),
                (SET_BY_ENV, "TOOL_X_ROOT"),
            ],
        )
        .expect("no root claimed");
        // `HEPH_TOOLS_DIR` is heph's for any target with tools, named group or
        // not, whatever sets it.
        for groups in [&[""][..], &["greeter"]] {
            for source in [
                SET_BY_ENV,
                SET_BY_RUNTIME_ENV,
                SET_BY_PASS_ENV,
                SET_BY_RUNTIME_PASS_ENV,
                SET_BY_TRANSITIVE,
            ] {
                let err = check(groups, &[(source, "HEPH_TOOLS_DIR")])
                    .expect_err("declared tools dir")
                    .to_string();
                assert!(
                    err.contains(&format!("`HEPH_TOOLS_DIR` is set by {source}")),
                    "{err}"
                );
                assert!(err.contains("//p:t"), "{err}");
            }
        }
        check(&["sdk"], &[(SET_BY_ENV, "HEPH_TOOLS_DIRS")]).expect("near miss is a name");
        // Several violations: the first by name, whatever order they came in.
        for declared in [
            [(SET_BY_ENV, "TOOL_B_ROOT"), (SET_BY_ENV, "TOOL_A_ROOT")],
            [(SET_BY_ENV, "TOOL_A_ROOT"), (SET_BY_ENV, "TOOL_B_ROOT")],
        ] {
            let err = check(&["a", "b"], &declared)
                .expect_err("two declared roots")
                .to_string();
            assert!(err.contains("`TOOL_A_ROOT` is set by"), "{err}");
        }
    }

    /// Without a tool group the declared names are never built, so a target
    /// without `tools` pays nothing for the check.
    #[test]
    fn tool_root_key_check_is_free_without_tool_groups() {
        let addr = parse_addr("//p:t").expect("addr");
        let built = std::cell::Cell::new(false);
        check_tool_root_keys(&addr, &BTreeMap::new(), || {
            built.set(true);
            [(SET_BY_ENV, "TOOL_ROOT")]
        })
        .expect("no group, nothing to refuse");
        assert!(
            !built.get(),
            "declared names built for a target with no tools"
        );
    }

    /// A tool group for [`tool_root_pass_env_snapshot_is_refused`].
    fn transitive_tool_sandbox(group: &str) -> hplugin::driver::sandbox::Sandbox {
        use hplugin::driver::sandbox::{Sandbox, Tool};
        let mut sb = Sandbox::default();
        sb.push_tool(Tool {
            r#ref: TargetAddr::parse("//tools:t", &hmodel::htpkg::PkgBuf::from(""))
                .expect("tool addr"),
            group: group.to_string(),
            hash: true,
            id: "_transitive_x_0_tool_t0".to_string(),
        });
        sb
    }

    /// `"inputs"` is refused beside each field that a build can read and no
    /// `hashin` holds. It never reaches the target's own def hash.
    #[tokio::test]
    async fn hashin_mode_refusals() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        use hplugin::driver::targetdef::DependentsKey;
        let s = |v: &str| Value::String(v.to_string());
        let cache = |key_on: &str| {
            (
                "cache".to_string(),
                Value::Map(HashMap::from([("key_on".to_string(), s(key_on))])),
            )
        };
        let hashin = parse_with(HashMap::from([cache("inputs")])).await?;
        assert_eq!(hashin.dependents_key(), DependentsKey::Hashin);
        assert!(hashin.cache.remote_enabled, "its files are still shared");
        hashin.check_dependents_key()?;
        let off = parse_with(HashMap::from([cache("output")])).await?;
        assert_eq!(hashin.hash, off.hash, "the knob is not hashed");

        for (field, value) in [
            ("runtime_deps", Value::List(vec![s("//a:b")])),
            (
                "runtime_env",
                Value::Map(HashMap::from([("K".to_string(), s("v"))])),
            ),
            ("runtime_pass_env", Value::List(vec![s("HOME")])),
        ] {
            let row = (field.to_string(), value);
            parse_with(HashMap::from([cache("output"), row.clone()])).await?;
            let err = parse_with(HashMap::from([cache("inputs"), row]))
                .await
                .err()
                .with_context(|| format!("{field} must be refused"))?;
            assert!(
                format!("{err:#}").contains(&format!("`{field}`")),
                "{err:#}"
            );
        }

        let mut codegen = hashin;
        codegen.outputs = vec![Output {
            group: String::new(),
            paths: vec![Path {
                content: Content::FilePath("gen.txt".to_string()),
                codegen_tree: CodegenMode::Copy,
                collect: true,
            }],
        }];
        let err = codegen.check_dependents_key().expect_err("codegen");
        assert!(err.to_string().contains("codegen"), "{err}");
        Ok(())
    }

    /// `pass_env` is checked by its hashed snapshot. A name that the host passes
    /// (named, or exported under `"*"`) is refused at parse. When the group
    /// arrives only from a dependency, it is refused after `apply_transitive`.
    /// The variable names are unique because `set_var` is process-global.
    #[tokio::test]
    async fn tool_root_pass_env_snapshot_is_refused() -> anyhow::Result<()> {
        for name in [
            "TOOL_HEPH_UT_PASS_ROOT",
            "TOOL_HEPH_UT_STAR_ROOT",
            "TOOL_HEPH_UT_TRANS_ROOT",
        ] {
            unsafe {
                std::env::set_var(name, "/host");
            }
        }
        let list = |items: &[&str]| {
            hcore::htvalue::Value::List(
                items
                    .iter()
                    .map(|s| hcore::htvalue::Value::String((*s).to_string()))
                    .collect(),
            )
        };
        let tools = |group: &str| {
            hcore::htvalue::Value::Map(HashMap::from([(group.to_string(), list(&["//tools:t"]))]))
        };
        let refused = |res: anyhow::Result<hplugin::driver::targetdef::TargetDef>| {
            res.err()
                .map(|e| format!("{e:#}"))
                .ok_or_else(|| anyhow::anyhow!("parsed although the root is passed"))
        };

        // Named in `pass_env`, the host has it.
        let err = refused(
            parse_with(HashMap::from([
                ("pass_env".to_string(), list(&["TOOL_HEPH_UT_PASS_ROOT"])),
                ("tools".to_string(), tools("heph_ut_pass")),
            ]))
            .await,
        )?;
        assert!(
            err.contains("`TOOL_HEPH_UT_PASS_ROOT` is set by the host"),
            "{err}"
        );

        // `"*"`: the host exports it.
        let err = refused(
            parse_with(HashMap::from([
                ("pass_env".to_string(), list(&["*"])),
                ("tools".to_string(), tools("heph_ut_star")),
            ]))
            .await,
        )?;
        assert!(
            err.contains("`TOOL_HEPH_UT_STAR_ROOT` is set by the host"),
            "{err}"
        );

        // The group arrives only transitively: parse cannot see it.
        let driver = Driver::new_exec();
        let parsed = parse_with_driver(
            &driver,
            HashMap::from([("pass_env".to_string(), list(&["TOOL_HEPH_UT_TRANS_ROOT"]))]),
        )
        .await?;
        let err = driver
            .apply_transitive(
                ApplyTransitiveRequest {
                    request_id: "test".to_string(),
                    target_def: parsed,
                    sandbox: transitive_tool_sandbox("heph_ut_trans"),
                },
                &StdCancellationToken::new(),
            )
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("transitive group's root refused"))?;
        let err = format!("{err:#}");
        assert!(
            err.contains("`TOOL_HEPH_UT_TRANS_ROOT` is set by the host"),
            "{err}"
        );

        // `runtime_pass_env = ["*"]` is unhashed and allowed: heph's value wins
        // at run.
        parse_with(HashMap::from([
            ("runtime_pass_env".to_string(), list(&["*"])),
            ("tools".to_string(), tools("heph_ut_star")),
        ]))
        .await?;
        Ok(())
    }

    /// A heph that runs inside a target with tools inherits that target's
    /// `HEPH_TOOLS_DIR`. `pass_env = ["*"]` leaves the variable out. Otherwise a
    /// target with tools would be refused for a name it never wrote, and the
    /// hashed snapshot would hold the outer sandbox's path. A target that names
    /// the variable is still refused.
    #[tokio::test]
    async fn tools_dir_is_never_carried_by_a_wildcard() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var(TOOLS_DIR_KEY, "/outer/exec_tools");
        }
        let list = |items: &[&str]| {
            hcore::htvalue::Value::List(
                items
                    .iter()
                    .map(|s| hcore::htvalue::Value::String((*s).to_string()))
                    .collect(),
            )
        };
        let tools = hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
            "//tools:t".to_string(),
        )]);

        for wildcard in [&["*"][..], &["*", "PATH"]] {
            let parsed = parse_with(HashMap::from([
                ("pass_env".to_string(), list(wildcard)),
                ("tools".to_string(), tools.clone()),
            ]))
            .await?;
            let def = parsed.def::<TargetDef>();
            assert!(
                !def.pass_env.contains_key(TOOLS_DIR_KEY),
                "{wildcard:?}: snapshot carries the host's {TOOLS_DIR_KEY}"
            );
        }
        // The wildcard leaves it out for a target without tools too.
        let parsed = parse_with(HashMap::from([("pass_env".to_string(), list(&["*"]))])).await?;
        assert!(
            !parsed
                .def::<TargetDef>()
                .pass_env
                .contains_key(TOOLS_DIR_KEY)
        );

        let err = parse_with(HashMap::from([
            ("pass_env".to_string(), list(&["*", TOOLS_DIR_KEY])),
            ("tools".to_string(), tools),
        ]))
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("parsed although HEPH_TOOLS_DIR is named"))?;
        let err = format!("{err:#}");
        assert!(err.contains("`HEPH_TOOLS_DIR` is set by the host"), "{err}");
        Ok(())
    }

    #[test]
    fn env_key_segment_sanitizes_invalid_chars() {
        assert_eq!(env_key_segment("group"), "GROUP");
        assert_eq!(env_key_segment("G1_a"), "G1_A");
        // `.`, `-`, `/` (and other punctuation) become `_`, so the full
        // `SRC_`/`OUT_`/`TOOL_` env var name stays POSIX-valid.
        assert_eq!(env_key_segment("my-group"), "MY_GROUP");
        assert_eq!(env_key_segment("my.group"), "MY_GROUP");
        assert_eq!(env_key_segment("a/b:c"), "A_B_C");
        // A non-ASCII character becomes `_` too.
        assert_eq!(env_key_segment("café"), "CAF_");
    }

    /// An E2BIG message names the largest variables, largest first, so the
    /// reader knows which one to shrink. Ties keep the earlier variable first.
    #[test]
    fn spawn_size_names_the_largest_variables() {
        let kv = |k: &str, n: usize| (OsString::from(k), OsString::from("x".repeat(n)));
        let env = [
            kv("SMALL", 1),
            kv("MID", 50),
            kv("HUGE", 500),
            kv("TIE_A", 100),
            kv("TIE_B", 100),
        ];
        let size = SpawnSize::of("bash", &[OsString::from("-c")], &env);
        assert_eq!(
            size.to_string(),
            "8 bytes of arguments and 783 bytes of environment in 5 variables; the largest: \
             HUGE (506 bytes), TIE_A (107 bytes), TIE_B (107 bytes)"
        );

        let one = SpawnSize::of("true", &[], &[kv("A", 1)]);
        assert_eq!(
            one.to_string(),
            "5 bytes of arguments and 4 bytes of environment in 1 variable; the largest: A (4 \
             bytes)"
        );
        let none = SpawnSize::of("true", &[], &[]);
        assert_eq!(
            none.to_string(),
            "5 bytes of arguments and 0 bytes of environment in 0 variables"
        );
    }

    #[test]
    fn from_package_leads_from_the_package_to_the_output() {
        for (package, path, way) in [
            ("a", "a/x", "x"),
            ("a", "a/d/x", "d/x"),
            ("a", "a/d/", "d/"),
            ("a", "a", "."),
            ("a", "a/", "./"),
            ("a", "shared/x", "../shared/x"),
            ("a", "shared/", "../shared/"),
            ("a", "ab/x", "../ab/x"),
            ("ab", "a/x", "../a/x"),
            ("a", "x", "../x"),
            ("a/b", "a/b/x", "x"),
            ("a/b", "a/x", "../x"),
            ("a/b", "a/bc/x", "../bc/x"),
            ("a/b", "a/", "../"),
            ("a/b", "a", ".."),
            ("a/b", "x", "../../x"),
            ("a/b", "c/b/x", "../../c/b/x"),
            ("a/b", "", "../.."),
            ("", "x", "x"),
            ("", "shared/d/", "shared/d/"),
            ("", "", "."),
        ] {
            assert_eq!(from_package(package, path), way, "{path} from //{package}");
        }
    }

    #[test]
    fn spec_path_to_target_path_normalizes_and_classifies() {
        use hmodel::htpkg::PkgBuf;

        let pkg = PkgBuf::from("a/b/rest");

        // A leading `./` is dropped, so the path is not `pkg/./sub`.
        let file = spec_path_to_target_path("./openapi/X.yaml", &pkg, &CodegenMode::Copy).unwrap();
        assert!(
            matches!(&file.content, Content::FilePath(p) if p == "a/b/rest/openapi/X.yaml"),
            "got {}",
            file.content
        );
        assert_eq!(file.codegen_tree, CodegenMode::Copy);

        // A trailing slash means a directory output.
        let dir = spec_path_to_target_path("./gen/", &pkg, &CodegenMode::None).unwrap();
        assert!(
            matches!(&dir.content, Content::DirPath(p) if p == "a/b/rest/gen/"),
            "got {}",
            dir.content
        );

        // Glob metacharacters survive normalization.
        let glob = spec_path_to_target_path("./gen/**/*.go", &pkg, &CodegenMode::None).unwrap();
        assert!(
            matches!(&glob.content, Content::Glob(p) if p == "a/b/rest/gen/**/*.go"),
            "got {}",
            glob.content
        );

        // A path with enough `..` to leave the workspace root is an error.
        let err = spec_path_to_target_path("../../../../etc/passwd", &pkg, &CodegenMode::None)
            .unwrap_err();
        assert!(
            err.to_string().contains("resolving output path"),
            "got {err}"
        );

        // An absolute path is refused, and not read as relative to the package.
        // The error suggests no relative form, even when the path starts with
        // the package's path.
        for abs in ["/tmp/o", "/tmp/", "/tmp/*.o", "/a/b/rest/gen/x.txt"] {
            let err = spec_path_to_target_path(abs, &pkg, &CodegenMode::None).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("\"{abs}\" is absolute; outputs are relative to the package"),
            );
        }
    }

    /// The path of a package can hold `[ ] * ?`, such as `app/[slug]` in
    /// Next.js. Only the user's `out` decides whether an output is a file, a
    /// directory or a glob. In a glob, the package's part is escaped, so only
    /// the user's part is a pattern.
    #[test]
    fn spec_path_to_target_path_escapes_a_metachar_package() {
        use hmodel::htpkg::PkgBuf;

        let content = |out: &str, pkg: &str| {
            spec_path_to_target_path(out, &PkgBuf::from(pkg), &CodegenMode::None)
                .unwrap()
                .content
        };
        let assert_file = |c: Content, want: &str| {
            assert!(matches!(&c, Content::FilePath(p) if p == want), "got {c}");
        };
        let assert_dir = |c: Content, want: &str| {
            assert!(matches!(&c, Content::DirPath(p) if p == want), "got {c}");
        };
        let assert_glob = |c: Content, want: &str| {
            assert!(matches!(&c, Content::Glob(p) if p == want), "got {c}");
        };

        // A plain file and a dir stay literal paths, unescaped.
        assert_file(content("a.txt", "app/[slug]"), "app/[slug]/a.txt");
        assert_dir(content("gen/", "app/[slug]"), "app/[slug]/gen/");
        assert_file(content("a.txt", "x/*/y?"), "x/*/y?/a.txt");

        // A glob gets the package escaped and the user's pattern verbatim.
        assert_glob(content("*.txt", "app/[slug]"), "app/[[]slug[]]/*.txt");
        assert_glob(content("gen/**/*.go", "x/*/y?"), "x/[*]/y[?]/gen/**/*.go");
        assert_glob(content("[ab].txt", "a]b"), "a[]]b/[ab].txt");
        // `..` removes the whole escaped component.
        assert_glob(content("../*.txt", "app/[slug]"), "app/*.txt");

        // The escaped pattern matches the files of the literal package. Without
        // the escape, `[slug]` is a character class and matches a sibling `s`.
        let pattern = glob::Pattern::new("app/[[]slug[]]/*.txt").unwrap();
        assert!(pattern.matches("app/[slug]/a.txt"));
        assert!(!pattern.matches("app/s/a.txt"));

        // Escaping leaves the pattern of an ordinary package as it is. Any
        // other result would move the def hash of its targets.
        assert_glob(
            content("gen/**/*.go", "a/b-c/d_e.f"),
            "a/b-c/d_e.f/gen/**/*.go",
        );
        assert_glob(content("*", ""), "*");
    }

    fn make_req<'a, 'io>(request: RunRequest<'a, 'io>) -> ManagedRunRequest<'a, 'io> {
        let path = request.sandbox_dir.clone();
        ManagedRunRequest {
            request,
            sandbox_dir: path.clone(),
            sandbox_ws_dir: path.clone(),
            sandbox_pkg_dir: path,
            inputs: vec![],
        }
    }

    #[test]
    fn bash_args_public_spills_long_cmd_to_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let short = "echo hi";
        let short_args = bash_args_public(dir.path(), short, vec![]).expect("short");
        assert!(short_args.iter().any(|a| a == "-c"));
        assert!(short_args.iter().any(|a| a == short));
        assert!(!dir.path().join("cmd.sh").exists());

        let long = "x".repeat(BASH_C_INLINE_MAX + 1);
        let long_args = bash_args_public(dir.path(), &long, vec![]).expect("long");
        assert!(!long_args.iter().any(|a| a == "-c"));
        let script = dir.path().join("cmd.sh");
        assert!(script.exists());
        assert_eq!(std::fs::read_to_string(&script).expect("read"), long);
        assert!(
            long_args
                .iter()
                .any(|a| a == script.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn from_options_exec_no_path() {
        let opts = hplugin::config::Options::new();
        let d = Driver::from_options_exec(&opts).expect("from_options");
        assert_eq!(d.name, "exec");
        assert!(d.search_path.is_empty());
    }

    #[test]
    fn from_options_exec_reads_path() {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "path".to_string(),
            serde_yaml::from_str("[/usr/bin, /bin]").expect("yaml"),
        );
        let d = Driver::from_options_exec(&opts).expect("from_options");
        assert_eq!(d.search_path, vec!["/usr/bin", "/bin"]);
    }

    #[test]
    fn from_options_bash_rejects_unknown_key() {
        let mut opts = hplugin::config::Options::new();
        opts.insert("bogus".to_string(), serde_yaml::Value::Bool(true));
        let err = Driver::from_options_bash(&opts).err().expect("must error");
        assert!(err.to_string().contains("bogus"), "{err}");
    }

    #[test]
    fn test_render_shell_init_with_cmds() {
        let run = vec!["echo hi".to_string(), "ls -la".to_string()];
        let out = render_shell_init(&run).expect("render");
        assert!(out.contains("run()"), "missing run() definition: {out}");
        assert!(out.contains("xrun()"), "missing xrun() definition: {out}");
        assert!(out.contains("echo hi\nls -la"), "cmds not joined: {out}");
        assert!(!out.contains("{{"), "template tokens left: {out}");
    }

    #[test]
    fn test_render_shell_init_numbered_runs_and_show() {
        let run = vec![
            "echo one".to_string(),
            "echo two".to_string(),
            "echo three".to_string(),
        ];
        let out = render_shell_init(&run).expect("render");

        // Every line has its run/xrun functions. Each one only calls the shared
        // helper and holds no copy of the commands.
        for n in 1..=3 {
            assert!(
                out.contains(&format!("run{n}() {{ __heph_run_upto {n}; }}")),
                "missing run{n} delegator: {out}"
            );
            assert!(
                out.contains(&format!("xrun{n}() {{ __heph_run_upto {n} x; }}")),
                "missing xrun{n} delegator: {out}"
            );
        }

        assert!(out.contains("__heph_cmds=("), "missing cmds array: {out}");
        assert!(out.contains("'echo one'"), "array missing line 1: {out}");
        assert!(out.contains("'echo three'"), "array missing line 3: {out}");
        // Each command is in the script once. If every `runN` held its own copy
        // of the commands, the script would grow as O(n^2).
        assert_eq!(
            out.matches("'echo two'").count(),
            1,
            "command should appear once as a quoted array element: {out}"
        );

        // `show` prints the raw commands, `showl` prints them with numbers.
        assert!(out.contains("show()"), "missing show: {out}");
        assert!(out.contains("showl()"), "missing showl: {out}");
        assert!(out.contains("1 │ echo one"), "showl line 1: {out}");
        assert!(out.contains("3 │ echo three"), "showl line 3: {out}");
        assert!(
            out.contains("echo one\necho two\necho three"),
            "show raw cmds: {out}"
        );
    }

    #[test]
    fn test_render_shell_init_pads_line_numbers() {
        // The number 10 has two digits, so "1" is padded to " 1".
        let run: Vec<String> = (1..=10).map(|i| format!("echo {i}")).collect();
        let out = render_shell_init(&run).expect("render");
        assert!(out.contains(" 1 │ echo 1"), "line 1 not padded: {out}");
        assert!(out.contains("10 │ echo 10"), "line 10 misaligned: {out}");
    }

    #[test]
    fn test_render_shell_init_does_not_html_escape_cmds() {
        // The template renders a shell script and not HTML. An escaped special
        // character would corrupt the generated bash.
        let run = vec!["a && b < c > d \"e\" 'f'".to_string()];
        let out = render_shell_init(&run).expect("render");
        assert!(
            out.contains("a && b < c > d \"e\" 'f'"),
            "shell chars were escaped: {out}"
        );
    }

    #[test]
    fn test_bash_squote_escapes_single_quotes() {
        // A command such as `awk -F'"' '/Dir/'` holds single quotes. The array
        // element writes each one as `'\''`, so that `eval` parses the original
        // text.
        assert_eq!(bash_squote("echo hi"), "'echo hi'");
        assert_eq!(bash_squote("a'b"), "'a'\\''b'");
        // A multi-line command stays one token: its newlines are in the quotes.
        assert_eq!(bash_squote("if x; then\n  y\nfi"), "'if x; then\n  y\nfi'");
    }

    #[test]
    fn test_render_shell_init_quotes_array_elements() {
        // Without the quoting, a command that holds single quotes makes the
        // generated bash fail to parse.
        let run = vec!["awk -F'\"' '/Dir/'".to_string()];
        let out = render_shell_init(&run).expect("render");
        assert!(
            out.contains("'awk -F'\\''\"'\\'' '\\''/Dir/'\\'''"),
            "array element not safely single-quoted: {out}"
        );
    }

    // Runs the generated bash: it parses, and `runN` replays exactly the first N
    // commands. A command with single quotes and a multi-line compound statement
    // are the cases that an array with `eval` can get wrong.
    #[test]
    fn test_render_shell_init_runn_executes_prefix() {
        let dir = tempfile::tempdir().expect("tempdir");
        let init_path = dir.path().join("init.sh");
        let run = vec![
            "printf 'a\\n' >> out.txt".to_string(),
            "if true; then\n  printf 'b\\n' >> out.txt\nfi".to_string(),
            "printf 'c\\n' >> out.txt".to_string(),
        ];
        std::fs::write(&init_path, render_shell_init(&run).expect("render")).expect("write");

        // Source the rcfile (defines the functions), then run a 2-line prefix.
        let output = std::process::Command::new("bash")
            .arg("--norc")
            .arg("-c")
            .arg(format!(
                "source '{}' >/dev/null 2>&1; run2",
                init_path.display()
            ))
            .current_dir(dir.path())
            .output()
            .expect("spawn bash");
        assert!(
            output.status.success(),
            "bash failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let produced = std::fs::read_to_string(dir.path().join("out.txt")).expect("read out.txt");
        assert_eq!(produced, "a\nb\n", "run2 should replay exactly lines 1-2");
    }

    #[test]
    fn test_render_shell_init_without_cmds() {
        let out = render_shell_init(&[]).expect("render");
        assert!(!out.contains("run()"), "should not have run() block: {out}");
        assert!(
            !out.contains("HEPH_EOF"),
            "should not have show() block: {out}"
        );
        assert!(!out.contains("{{"), "template tokens left: {out}");
    }

    /// The shell of `exec.entrypoint` renders from the same template as the
    /// `init.sh` of exec and bash. A change for it must not move a byte of this
    /// one, so the test pins a digest of the whole render.
    #[test]
    fn exec_shell_init_is_byte_identical() {
        let digest = |run: &[String]| {
            let mut h = Xxh3Default::new();
            std::hash::Hasher::write(&mut h, render_shell_init(run).expect("render").as_bytes());
            format!("{:016x}", std::hash::Hasher::finish(&h))
        };
        let with = digest(&[
            "echo 'it''s' \"$HOME\"".to_string(),
            "ls -la\nmore".to_string(),
        ]);
        let without = digest(&[]);
        assert_eq!(
            (with.as_str(), without.as_str()),
            ("14a552b786b826c4", "d43dffadc812866d")
        );
    }

    #[tokio::test]
    async fn test_run_echo_hello() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("echo".to_string()), D::new("hello".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let mut stdout = Vec::new();
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);

        let _res = driver.run(make_req(req), &ctoken).await?;

        let output = String::from_utf8(stdout)?;
        assert_eq!(output.trim(), "hello");

        Ok(())
    }

    #[tokio::test]
    async fn test_run_missing_program_reports_sandbox_path_not_shell_path() -> anyhow::Result<()> {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "path".to_string(),
            serde_yaml::from_str("[/nonexistent-test-search-dir]").expect("yaml"),
        );
        // The toolbox is on by default and needs a shim directory. This test is
        // about the spawn error, so it turns the toolbox off.
        opts.insert(
            "coreutils".to_string(),
            serde_yaml::from_str("false").expect("yaml"),
        );
        let driver = Driver::from_options_exec(&opts)?;
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("definitely-not-a-real-binary-xyz".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let req = RunRequest::new(&request_id, &target_def, tmp.path());

        let res = driver.run(make_req(req), &ctoken).await;
        let Err(err) = res else {
            panic!("missing binary must fail");
        };
        let msg = err.to_string();
        // The message names the program, the sandbox PATH it was searched in
        // (not the PATH of the user's shell), and the config option that
        // controls it. A bare ENOENT would not tell the user what to do.
        assert!(
            msg.contains("definitely-not-a-real-binary-xyz"),
            "missing program name: {msg}"
        );
        assert!(
            msg.contains("/nonexistent-test-search-dir"),
            "missing sandbox PATH: {msg}"
        );
        assert!(
            msg.contains("`path` option in .hephconfig"),
            "missing config hint: {msg}"
        );

        Ok(())
    }

    #[tokio::test]
    async fn test_run_cat_hang() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("cat".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let mut stdin = std::io::Cursor::new(b"test data");
        let mut stdout = Vec::new();
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdin = Some(&mut stdin);
        req.stdout = Some(&mut stdout);

        let _res = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            driver.run(make_req(req), &ctoken),
        )
        .await?;

        let output = String::from_utf8(stdout)?;
        assert_eq!(output, "test data");

        Ok(())
    }

    #[tokio::test]
    async fn test_run_stdin_to_stdout_timeout() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("cat".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        // A pipe that never gets data or an end, so the child hangs.
        let (mut reader, _writer) = io::duplex(64);

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdin = Some(&mut reader);

        let run_fut = driver.run(make_req(req), &ctoken);

        tokio::spawn(enclose!((ctoken) async move {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            ctoken.cancel();
        }));

        let res = run_fut.await;
        assert!(res.is_err());
        let err = res.err().unwrap();
        assert_eq!(hcore::hmemoizer::chain_message(&err), "cancelled");

        Ok(())
    }

    /// Cancelling a child that ignores SIGINT waits for the grace period, sends
    /// SIGKILL and returns `Err("cancelled")`.
    ///
    /// `proc_exec::Handle::wait_or_cancel` does this without a `tokio::time`
    /// timer. A Ctrl-C can arrive while the runtime shuts down, and polling a
    /// timer then panics with "A Tokio 1.x context was found, but it is being
    /// shutdown". That panic happens on the `multi_thread` flavor.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_grace_escalates_without_panicking_timer() -> anyhow::Result<()> {
        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                // Ignores SIGINT and hangs, so only SIGKILL ends it.
                run: vec![D::new("trap '' INT; sleep 30".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let req = RunRequest::new(&request_id, &target_def, tmp.path());

        let run_fut = driver.run(make_req(req), &ctoken);

        tokio::spawn(enclose!((ctoken) async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ctoken.cancel();
        }));

        let res = run_fut.await;
        let err = res.err().expect("cancelled run must error");
        // The outer error carries the log and displays as nothing. The message
        // comes from its cause.
        assert_eq!(hcore::hmemoizer::chain_message(&err), "cancelled");
        assert!(
            hplugin::error::failure_log(&err).is_some(),
            "a cancelled captured run carries its log, for a timeout's failure box"
        );

        Ok(())
    }

    /// The child's stdout must drain while the spawned wait task parks a
    /// worker. `proc_exec` drains it on its own `std::thread`, and the wait runs
    /// on a separate task. Without that, the pipe fills, the child blocks in
    /// `write` and never exits.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_large_output_does_not_deadlock_multi_thread() -> anyhow::Result<()> {
        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        // More than a macOS pipe buffer holds (16-64 KiB), so the child blocks
        // on `write` forever if nothing drains its stdout.
        let payload_bytes: usize = 256 * 1024;
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new(format!(
                    "head -c {payload_bytes} /dev/urandom | base64"
                ))],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let mut stdout = Vec::new();
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);

        let res = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            driver.run(make_req(req), &ctoken),
        )
        .await
        .context("driver.run deadlocked under multi-thread runtime")?;
        res?;

        assert!(
            stdout.len() >= payload_bytes,
            "expected >= {payload_bytes} bytes, got {}",
            stdout.len()
        );
        Ok(())
    }

    /// The stall report adds up the cost of both streams, and is logged once.
    ///
    /// A target that waits 1.2 s on stdout and 1.2 s on stderr waits 2.4 s in
    /// all, and a threshold per stream would not report it. A warning per chunk
    /// would log hundreds of identical lines.
    #[test]
    fn sink_cost_reports_on_combined_stall_exactly_once() {
        let half = SINK_STALL_WARN / 2;
        let mut cost = SinkCost::default();

        assert!(
            !cost.record(proc_exec::StreamId::Stdout, half),
            "half the budget on one stream is not a stall",
        );
        // The other stream adds the rest. Neither reaches the threshold alone.
        assert!(
            cost.record(proc_exec::StreamId::Stderr, half),
            "the two streams' cost must be counted together",
        );
        assert_eq!(cost.stdout, half);
        assert_eq!(cost.stderr, half);

        assert!(
            !cost.record(proc_exec::StreamId::Stdout, SINK_STALL_WARN),
            "the report is once per target, not once per chunk past the threshold",
        );
        assert_eq!(cost.stdout, half.saturating_add(SINK_STALL_WARN));
    }

    /// An `AsyncWrite` that records when its first byte arrived. With it a test
    /// can tell output that streams while the child runs from output that
    /// arrives all at once after the exit. The final contents are the same in
    /// both cases.
    #[derive(Clone, Default)]
    struct TimedSink(Arc<std::sync::Mutex<TimedSinkState>>);

    #[derive(Default)]
    struct TimedSinkState {
        first_write: Option<std::time::Instant>,
        bytes: Vec<u8>,
    }

    impl TimedSink {
        fn first_write(&self) -> Option<std::time::Instant> {
            self.0.lock().expect("sink mutex").first_write
        }

        fn bytes(&self) -> Vec<u8> {
            self.0.lock().expect("sink mutex").bytes.clone()
        }
    }

    impl tokio::io::AsyncWrite for TimedSink {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let mut state = self.0.lock().expect("sink mutex");
            state
                .first_write
                .get_or_insert_with(std::time::Instant::now);
            state.bytes.extend_from_slice(buf);
            std::task::Poll::Ready(Ok(buf.len()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Both output streams of a target must reach their sinks while it runs, and
    /// not only once it exits.
    ///
    /// One tee per stream under `tokio::join!` fails this. The tee that is
    /// polled first parks the shared task in `block_in_place` until the child
    /// exits, and the other stream does not reach `log.txt` or the TUI until
    /// then. A compile usually writes to stderr and little to stdout, so it
    /// would show nothing while it runs.
    ///
    /// In this test both streams write early and again at the end. Two tees
    /// would starve only one stream, and which one depends on the order in which
    /// `join!` polls. So the test checks both.
    ///
    /// Only macOS can fail this way. The reader on Linux is a real `AsyncRead`,
    /// which yields and does not park the task.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_run_streams_both_pipes_while_the_child_runs() -> anyhow::Result<()> {
        /// How long the child writes nothing between its first and last writes.
        const MIDDLE: std::time::Duration = std::time::Duration::from_secs(1);
        /// How long before the end a stream's first byte must arrive to count as
        /// streamed. Half of `MIDDLE` leaves room for a loaded runner, and a
        /// starved stream, whose difference is about 0, still fails.
        const EARLY_BY: std::time::Duration = std::time::Duration::from_millis(500);

        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new(
                    "echo out-first; echo err-first >&2; sleep 1; echo out-last; echo err-last >&2"
                        .to_string(),
                )],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let out_sink = TimedSink::default();
        let err_sink = TimedSink::default();
        let mut out_handle = out_sink.clone();
        let mut err_handle = err_sink.clone();
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut out_handle);
        req.stderr = Some(&mut err_handle);

        tokio::time::timeout(MIDDLE * 10, driver.run(make_req(req), &ctoken))
            .await
            .context("driver.run did not finish")??;
        let finished = std::time::Instant::now();

        for (name, sink) in [("stdout", &out_sink), ("stderr", &err_sink)] {
            let first = sink
                .first_write()
                .unwrap_or_else(|| panic!("{name} sink never received anything"));
            let lead = finished.saturating_duration_since(first);
            assert!(
                lead >= EARLY_BY,
                "{name} only reached its sink {lead:?} before the target exited — it was \
                 buffered until exit rather than streamed",
            );
        }

        assert_eq!(
            String::from_utf8_lossy(&out_sink.bytes()),
            "out-first\nout-last\n"
        );
        assert_eq!(
            String::from_utf8_lossy(&err_sink.bytes()),
            "err-first\nerr-last\n"
        );
        Ok(())
    }

    /// `log.txt` must record the two streams in arrival order.
    ///
    /// Users see that order: `log.txt` is a returned `Log` artifact, and
    /// `--log-lines` prints it in the failure box. With one tee per stream, the
    /// log on macOS holds all of one stream and then all of the other, an order
    /// that never happened. The sleeps make the true order certain, so this test
    /// does not race.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_run_log_records_both_streams_in_arrival_order() -> anyhow::Result<()> {
        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new(
                    "echo a; sleep 0.3; echo b >&2; sleep 0.3; echo c; sleep 0.3; echo d >&2"
                        .to_string(),
                )],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;
        let req = RunRequest::new(&request_id, &target_def, tmp.path());

        driver.run(make_req(req), &ctoken).await?;

        let log = std::fs::read_to_string(tmp.path().join("log.txt"))?;
        assert_eq!(
            log, "a\nb\nc\nd\n",
            "log.txt must interleave the streams as they arrived",
        );
        Ok(())
    }

    /// Companion to `test_run_large_output_does_not_deadlock_multi_thread`.
    ///
    /// That test writes more than the 64 KiB kernel pipe holds. This one writes
    /// eight times what the macOS drain channel holds (`STREAM_DRAIN_CHUNKS` ×
    /// `CHUNK_SIZE`, 512 KiB), on **both** streams at once.
    ///
    /// A bounded channel can deadlock there. A drain thread that blocks in
    /// `send` stops reading its pipe. If the consumer then stops, for example
    /// because the other stream starves it, the child never exits. Every byte
    /// must still arrive.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn test_run_output_far_beyond_drain_bound_does_not_deadlock() -> anyhow::Result<()> {
        const PER_STREAM: usize = 4 * 1024 * 1024;

        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                // The two writers run at the same time, so that each drain can
                // stall the other. There is no pipeline, because the wrapper
                // runs under `pipefail`: when `head` exits, SIGPIPE would kill
                // the producer and fail the target.
                run: vec![D::new(format!(
                    "head -c {PER_STREAM} /dev/zero & head -c {PER_STREAM} /dev/zero >&2; wait"
                ))],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        req.stderr = Some(&mut stderr);

        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            driver.run(make_req(req), &ctoken),
        )
        .await
        .context("driver.run deadlocked past the bounded drain")??;

        assert_eq!(stdout.len(), PER_STREAM, "stdout truncated");
        assert_eq!(stderr.len(), PER_STREAM, "stderr truncated");
        Ok(())
    }

    /// An `AsyncWrite` that waits for a fixed delay before each write. It stands
    /// for a consumer that is slower than the child, such as a TUI repaint or a
    /// slow terminal.
    ///
    /// The `Sleep` is kept across polls. A new timer in every `poll_write` call
    /// would start its delay again on every wake and never elapse.
    struct PacedSink {
        delay: std::time::Duration,
        sleep: Option<std::pin::Pin<Box<tokio::time::Sleep>>>,
        bytes: Vec<u8>,
    }

    impl PacedSink {
        fn new(delay: std::time::Duration) -> Self {
            Self {
                delay,
                sleep: None,
                bytes: Vec::new(),
            }
        }
    }

    impl tokio::io::AsyncWrite for PacedSink {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            let this = self.get_mut();
            let sleep = this
                .sleep
                .get_or_insert_with(|| Box::pin(tokio::time::sleep(this.delay)));
            match std::future::Future::poll(sleep.as_mut(), cx) {
                std::task::Poll::Pending => std::task::Poll::Pending,
                std::task::Poll::Ready(()) => {
                    this.sleep = None;
                    this.bytes.extend_from_slice(buf);
                    std::task::Poll::Ready(Ok(buf.len()))
                }
            }
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// A child must finish even when it blocks in `write(2)` on its output while
    /// heph blocks on writing its stdin.
    ///
    /// The script writes far more than the drain channel holds before it reads
    /// stdin, and the sink is slower than the child. So the child blocks on
    /// stdout before it reads anything. The test also sends more stdin than the
    /// child's 64 KiB pipe holds, so `StdinPump::write_all` blocks too.
    ///
    /// If that write ran on the task of `tee_output`, this would be a deadlock:
    /// the tee stops draining, the drain channel fills, and the child never gets
    /// to the `wc` that reads its stdin. [`pump_stdin`] gives the write its own
    /// task, so `tee_output` continues to drain and the child finishes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn test_run_slow_sink_does_not_deadlock_with_concurrent_stdin() -> anyhow::Result<()> {
        // More than STREAM_DRAIN_CHUNKS * CHUNK_SIZE (512 KiB) plus the 64 KiB
        // pipe, so the child is still blocked on stdout when stdin fills.
        const OUT_BYTES: usize = 900 * 1024;
        // More than the child's 64 KiB stdin pipe, so the writer of `StdinPump`
        // blocks on the fd and does not finish in one write.
        const STDIN_BYTES: usize = 200 * 1024;
        // The delay per write. It is long enough that the stdin write blocks
        // before the sink has drained OUT_BYTES.
        const SINK_DELAY: std::time::Duration = std::time::Duration::from_millis(5);

        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                // The count of `wc -c` goes to a file and not to stdout. The
                // sink of stdout is slow, so the end of stdout can be lost when
                // the child exits (see below), and the count with it.
                run: vec![D::new(format!(
                    "head -c {OUT_BYTES} /dev/zero; wc -c > stdin_byte_count.txt"
                ))],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let mut stdin = std::io::Cursor::new(vec![b'x'; STDIN_BYTES]);
        let mut stdout = PacedSink::new(SINK_DELAY);
        let request_id = "test-request".to_string();
        let tmp = tempfile::tempdir()?;

        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdin = Some(&mut stdin);
        req.stdout = Some(&mut stdout);

        tokio::time::timeout(
            std::time::Duration::from_secs(60),
            driver.run(make_req(req), &ctoken),
        )
        .await
        .context(
            "driver.run deadlocked: the stdin write and the output drain blocked on each other",
        )??;

        // Proves that the output went through the bounded channel to the slow
        // sink. It is a minimum and not an exact count, because the end of
        // stdout can be lost here. After the child exits, `run_inner` drains the
        // output for at most `proc_exec::DRAIN_DEADLINE` (500 ms). A full
        // channel takes about 320 ms at this delay, and more on a loaded machine.
        let zero_count = stdout.bytes.iter().filter(|&&b| b == 0).count();
        assert!(
            zero_count > OUT_BYTES / 3,
            "only {zero_count} of {OUT_BYTES} output bytes arrived — that's far more loss than \
             the known post-exit grace window accounts for, which points at something else",
        );
        let wc_path = tmp.path().join("stdin_byte_count.txt");
        let wc_str = std::fs::read_to_string(&wc_path)
            .with_context(|| format!("read {}", wc_path.display()))?;
        let wc: usize = wc_str
            .trim()
            .parse()
            .with_context(|| format!("wc -c output not a number: {wc_str:?}"))?;
        assert_eq!(
            wc, STDIN_BYTES,
            "child did not see all of stdin — wc -c reported {wc}, expected {STDIN_BYTES}"
        );

        Ok(())
    }

    async fn run_bash_env(
        run_cmd: &str,
        pass_env: BTreeMap<String, String>,
        runtime_pass_env: Vec<String>,
        runtime_env: HashMap<String, D<String>>,
    ) -> anyhow::Result<String> {
        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new(run_cmd.to_string())],
                pass_env,
                runtime_pass_env,
                runtime_env,
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let tmp = tempfile::tempdir()?;
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver.run(make_req(req), &ctoken).await?;
        Ok(String::from_utf8(stdout)?.trim().to_string())
    }

    #[tokio::test]
    async fn test_run_pass_env_injected() -> anyhow::Result<()> {
        let out = run_bash_env(
            "echo $MY_PASS_VAR",
            BTreeMap::from([("MY_PASS_VAR".to_string(), "pass_value".to_string())]),
            vec![],
            HashMap::new(),
        )
        .await?;
        assert_eq!(out, "pass_value");
        Ok(())
    }

    #[tokio::test]
    async fn test_run_runtime_env_injected() -> anyhow::Result<()> {
        let out = run_bash_env(
            "echo $MY_RUNTIME_ENV",
            BTreeMap::new(),
            vec![],
            HashMap::from([("MY_RUNTIME_ENV".to_string(), D::new("runtime_env_value"))]),
        )
        .await?;
        assert_eq!(out, "runtime_env_value");
        Ok(())
    }

    #[tokio::test]
    async fn test_run_runtime_pass_env_injected() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var("heph_TEST_RUNTIME_PASS", "runtime_pass_value");
        }
        let out = run_bash_env(
            "echo $heph_TEST_RUNTIME_PASS",
            BTreeMap::new(),
            vec!["heph_TEST_RUNTIME_PASS".to_string()],
            HashMap::new(),
        )
        .await?;
        assert_eq!(out, "runtime_pass_value");
        Ok(())
    }

    #[tokio::test]
    async fn test_run_runtime_pass_env_wildcard_passes_all() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var("heph_TEST_WILDCARD_VAR", "wildcard_value");
        }
        // `"*"` passes every host var through without naming it.
        let out = run_bash_env(
            "echo $heph_TEST_WILDCARD_VAR",
            BTreeMap::new(),
            vec!["*".to_string()],
            HashMap::new(),
        )
        .await?;
        assert_eq!(out, "wildcard_value");
        Ok(())
    }

    /// The exec half of plugin-go's `test_gen`, which sets `gen.env` in both
    /// `env` and `runtime_env` (its `test_gen_spec_matches_test` holds that):
    /// the value is in the key, and nothing the host passes under that name
    /// replaces it.
    #[tokio::test]
    async fn gen_env_wins_and_is_hashed() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        // Any variable every host has, so this test sets none.
        const NAME: &str = "HOME";
        let config = |value: &str| {
            let env = Value::Map(HashMap::from([(
                NAME.to_string(),
                Value::String(value.to_string()),
            )]));
            HashMap::from([
                ("env".to_string(), env.clone()),
                ("runtime_env".to_string(), env),
                (
                    "pass_env".to_string(),
                    Value::List(vec![Value::String(NAME.to_string())]),
                ),
                (
                    "runtime_pass_env".to_string(),
                    Value::List(vec![Value::String("*".to_string())]),
                ),
            ])
        };
        let one = parse_with(config("/gen/one")).await?;
        let two = parse_with(config("/gen/two")).await?;
        assert_ne!(one.hash, two.hash, "`env` keys the value");

        let def = one.def::<TargetDef>();
        assert!(def.pass_env.contains_key(NAME), "the host has {NAME}");
        let out = run_bash_env(
            "echo $HOME",
            def.pass_env.clone(),
            def.runtime_pass_env.clone(),
            def.runtime_env.clone(),
        )
        .await?;
        assert_eq!(out, "/gen/one");
        Ok(())
    }

    #[tokio::test]
    async fn test_run_env_not_leaked_from_parent() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var("heph_TEST_PARENT_ONLY", "should_not_see_this");
        }
        let out = run_bash_env(
            "echo ${heph_TEST_PARENT_ONLY:-absent}",
            BTreeMap::new(),
            vec![],
            HashMap::new(),
        )
        .await?;
        assert_eq!(out, "absent");
        Ok(())
    }

    /// Runs the command of `def` under `allotment` and returns its trimmed
    /// stdout.
    async fn run_allotted(
        def: TargetDef,
        allotment: Option<hplugin::driver::Allotment>,
    ) -> anyhow::Result<String> {
        let driver = Driver::new_bash().with_host_path();
        let target_def = EngineTargetDef {
            raw_def: Arc::new(def),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let tmp = tempfile::tempdir()?;
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        req.allotment = allotment;
        driver
            .run(make_req(req), &StdCancellationToken::new())
            .await?;
        Ok(String::from_utf8(stdout)?.trim().to_string())
    }

    /// An allotment of `cpu` CPUs, plus `memory` bytes when granted, as the
    /// engine renders it.
    fn allot(cpu: u32, memory_bytes: Option<u64>) -> Option<hplugin::driver::Allotment> {
        let memory = memory_bytes.map(|m| ("memory".to_string(), m.to_string()));
        Some(hplugin::driver::Allotment::new(
            std::iter::once(("cpu".to_string(), cpu.to_string())).chain(memory),
        ))
    }

    /// heph puts nothing of the allotment in a target's environment: a
    /// target that wants it names `${resource:<pool>}`.
    #[tokio::test]
    async fn the_allotment_is_not_exported_to_the_env() -> anyhow::Result<()> {
        let show = "echo \"${HEPH_CPUS-unset}|${HEPH_MEMORY_BYTES-unset}\"";
        let def = TargetDef {
            run: vec![D::new(show)],
            ..Default::default()
        };
        assert_eq!(run_allotted(def, allot(3, Some(64))).await?, "unset|unset");
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_pass_env_resolves_value() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var("heph_TEST_PARSE_PASS", "resolved_value");
        }
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();
        let config = HashMap::from([
            (
                "run".to_string(),
                hcore::htvalue::Value::String("echo".to_string()),
            ),
            (
                "pass_env".to_string(),
                hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                    "heph_TEST_PARSE_PASS".to_string(),
                )]),
            ),
        ]);
        let res = driver
            .parse(
                hplugin::driver::ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: std::sync::Arc::new(hplugin::provider::TargetSpec {
                        addr: Addr::default(),
                        driver: "exec".to_string(),
                        config,
                        ..Default::default()
                    }),
                },
                &ctoken,
            )
            .await?;
        let def = res.target_def.def::<TargetDef>();
        assert_eq!(
            def.pass_env.get("heph_TEST_PARSE_PASS"),
            Some(&"resolved_value".to_string())
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_pass_env_missing_var_skipped() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();
        let config = HashMap::from([
            (
                "run".to_string(),
                hcore::htvalue::Value::String("echo".to_string()),
            ),
            (
                "pass_env".to_string(),
                hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                    "heph_TEST_DEFINITELY_UNSET_99999".to_string(),
                )]),
            ),
        ]);
        let res = driver
            .parse(
                hplugin::driver::ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: std::sync::Arc::new(hplugin::provider::TargetSpec {
                        addr: Addr::default(),
                        driver: "exec".to_string(),
                        config,
                        ..Default::default()
                    }),
                },
                &ctoken,
            )
            .await?;
        let def = res.target_def.def::<TargetDef>();
        assert!(def.pass_env.is_empty());
        Ok(())
    }

    /// Parses a minimal exec spec (only `run`) with the config keys of `extra`
    /// added.
    async fn parse_with(
        extra: HashMap<String, hcore::htvalue::Value>,
    ) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();
        let mut config = HashMap::from([(
            "run".to_string(),
            hcore::htvalue::Value::String("echo".to_string()),
        )]);
        config.extend(extra);
        let res = driver
            .parse(
                hplugin::driver::ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: std::sync::Arc::new(hplugin::provider::TargetSpec {
                        addr: Addr::default(),
                        driver: "exec".to_string(),
                        config,
                        ..Default::default()
                    }),
                },
                &ctoken,
            )
            .await?;
        Ok(res.target_def)
    }

    #[tokio::test]
    async fn test_parse_hash_deps_routes_inputs_with_flags() -> anyhow::Result<()> {
        let extra = HashMap::from([(
            "hash_deps".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                "//some:dep".to_string(),
            )]),
        )]);
        let td = parse_with(extra).await?;
        let def = td.def::<TargetDef>();

        // `hash_deps` are in neither map that fills SRC_*/LIST_*.
        assert!(def.dep_group_inputs.is_empty());
        assert!(def.runtime_dep_group_inputs.is_empty());

        // They are inputs of the engine, which resolves them and adds their
        // hashout to `hashin`.
        let hash_dep_input = td
            .inputs
            .iter()
            .find(|i| i.origin_id.starts_with("hash_dep|"))
            .expect("hash_dep input present");
        assert!(hash_dep_input.hashed);
        assert!(!hash_dep_input.runtime);
        Ok(())
    }

    /// A scratch reference is the one input with `hashed: false, runtime: false`.
    /// It puts no artifacts in the sandbox, because its declaration has none. It
    /// must not change the consumer's cache key either: a target's outputs must
    /// be the same with a warm scratch, a cold one or none.
    #[tokio::test]
    async fn test_parse_scratch_routes_a_non_hashed_non_runtime_input() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let extra = HashMap::from([(
            "scratch".to_string(),
            Value::List(vec![Value::String("//build:gocache".to_string())]),
        )]);
        let td = parse_with(extra).await?;
        let def = td.def::<TargetDef>();

        // A scratch is not a dep, so it is in none of the maps that fill
        // SRC_*/LIST_*.
        assert!(def.dep_group_inputs.is_empty());
        assert!(def.runtime_dep_group_inputs.is_empty());
        assert!(def.tool_group_inputs.is_empty());

        let input = td
            .inputs
            .iter()
            .find(|i| i.origin_id.starts_with("scratch|"))
            .expect("scratch input present");
        assert!(
            !input.hashed,
            "a scratch must not feed the consumer's hashin"
        );
        assert!(!input.runtime, "a scratch materializes no artifacts");
        assert!(
            hdriver_support::scratch::is_scratch(&input.annotations),
            "the host recognizes a scratch by its annotation"
        );
        assert_eq!(input.r#ref.r#ref.format(), "//build:gocache");
        Ok(())
    }

    /// Adding a scratch reference leaves the def hash as it is, so the scratch
    /// cannot reach the `hashin` of any consumer.
    #[tokio::test]
    async fn test_parse_scratch_excluded_from_def_hash() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let bare = parse_with(HashMap::new()).await?;
        let with = parse_with(HashMap::from([(
            "scratch".to_string(),
            Value::List(vec![Value::String("//build:gocache".to_string())]),
        )]))
        .await?;
        assert_eq!(
            bare.hash, with.hash,
            "a scratch reference must not change the def hash"
        );
        Ok(())
    }

    /// A change of how `run` is hashed invalidates every exec and bash target in
    /// every workspace on upgrade. While laptops and CI run different versions
    /// of heph, a shared remote cache would also store every target twice.
    ///
    /// The digest is a constant, because a comparison of two computed hashes
    /// passes when both change. Update it only together with a deliberate
    /// `EXEC_DEF_FORMAT_VERSION` bump, or a new key format.
    #[test]
    fn the_def_hash_of_a_reference_free_run_is_pinned() {
        use std::hash::{Hash as _, Hasher as _};
        let def = TargetDef {
            run: vec![D::new("sh".to_string()), D::new("-c".to_string())],
            ..Default::default()
        };
        let mut h = Xxh3Default::new();
        def.hash(&mut h);
        assert_eq!(
            format!("{:016x}", h.finish()),
            "36a0157aac6b31af",
            "the def hash of a `run` moved — see the doc comment"
        );
    }

    /// An exec spec at a fixed address, with every hashed field set.
    fn golden_populated_config() -> HashMap<String, hcore::htvalue::Value> {
        use hcore::htvalue::Value;
        let s = |v: &str| Value::String(v.to_string());
        let list = |vs: &[&str]| Value::List(vs.iter().map(|v| s(v)).collect());
        HashMap::from([
            (
                "run".to_string(),
                list(&["$SRC_sdk/bin/go", "build", "./..."]),
            ),
            (
                "deps".to_string(),
                Value::Map(HashMap::from([
                    ("sdk".to_string(), s("//tools/go:sdk")),
                    ("srcs".to_string(), list(&["//app:a", "//app:b"])),
                ])),
            ),
            ("hash_deps".to_string(), list(&["//app:hashed"])),
            ("runtime_deps".to_string(), list(&["//app:rt"])),
            (
                "tools".to_string(),
                Value::Map(HashMap::from([
                    ("cc".to_string(), s("//toolchain:gcc")),
                    ("".to_string(), list(&["//tools:jq", "//tools:yq"])),
                ])),
            ),
            (
                "env".to_string(),
                Value::Map(HashMap::from([
                    ("GOROOT".to_string(), s("$SRC_sdk")),
                    ("CGO_ENABLED".to_string(), s("0")),
                ])),
            ),
            (
                "out".to_string(),
                Value::Map(HashMap::from([
                    ("bin".to_string(), s("bin/app")),
                    ("".to_string(), s("gen/")),
                ])),
            ),
            ("support_files".to_string(), list(&["testdata/*.json"])),
            ("runner".to_string(), s("//tools/devenv:runner")),
            // The variable is unset, so the golden does not depend on the host's
            // environment. The transitive literal below covers a `pass_env` that
            // is set.
            (
                "pass_env".to_string(),
                list(&["HEPH_GOLDEN_SURELY_UNSET_VARIABLE"]),
            ),
        ])
    }

    /// The transitive closure `apply_transitive` folds in: a tool, a hashed
    /// runtime dep, a runtime-only dep, a hash-only dep, and hashed and unhashed
    /// env in both forms.
    fn golden_transitive_sandbox() -> hplugin::driver::sandbox::Sandbox {
        use hplugin::driver::sandbox::{Dep, Env, EnvValue, Mode, Sandbox, Tool};
        let pkg = hmodel::htpkg::PkgBuf::from("");
        let addr = |a: &str| TargetAddr::parse(a, &pkg).expect("golden addr");
        let mut sb = Sandbox::default();
        sb.push_tool(Tool {
            r#ref: addr("//tools/node:node"),
            group: "node".to_string(),
            hash: true,
            id: "_transitive_x_0_tool_t0".to_string(),
        });
        for (i, (a, runtime, hash)) in [
            ("//lib:mods", true, true),
            ("//lib:rt_only", true, false),
            ("//lib:hash_only", false, true),
        ]
        .into_iter()
        .enumerate()
        {
            sb.push_dep(Dep {
                r#ref: addr(a),
                mode: Mode::None,
                group: "lib".to_string(),
                runtime,
                hash,
                id: format!("_transitive_x_0_dep_d{i}"),
            });
        }
        let env = |value: EnvValue, hash: bool| Env {
            value,
            hash,
            append: false,
            append_prefix: String::new(),
        };
        sb.env.insert(
            "NODE_OPTIONS".to_string(),
            env(EnvValue::Literal("--no-deprecation".to_string()), true),
        );
        sb.env.insert(
            "NODE_RT".to_string(),
            env(EnvValue::Literal("rt".to_string()), false),
        );
        sb.env.insert(
            "HEPH_GOLDEN_SURELY_UNSET_PASS".to_string(),
            env(EnvValue::Pass, true),
        );
        sb
    }

    /// Pins the exec def hash of a spec with every hashed field set, before and
    /// after `apply_transitive`, and the shape of the def and its inputs.
    ///
    /// `the_def_hash_of_a_reference_free_run_is_pinned` covers only an empty
    /// def. `parse` and `apply_transitive` share helpers with
    /// `exec.entrypoint`, so a change for that driver can move the hash of an
    /// exec def. Update the pins only together with a deliberate
    /// `EXEC_DEF_FORMAT_VERSION` bump.
    #[tokio::test]
    async fn exec_def_hash_golden_populated() -> anyhow::Result<()> {
        let ctoken = StdCancellationToken::new();
        let addr = parse_addr("//app:golden")?;
        let mut report = String::new();
        for (label, driver) in [
            ("exec", Driver::new_exec()),
            (
                "exec+coreutils",
                Driver::new_exec()
                    .with_coreutils_enabled_for_test()
                    .with_coreutils(7, Arc::new(|| Ok(PathBuf::from("/unused")))),
            ),
            ("bash", Driver::new_bash()),
        ] {
            let parsed = driver
                .parse(
                    hplugin::driver::ParseRequest {
                        request_id: "golden".to_string(),
                        target_spec: Arc::new(hplugin::provider::TargetSpec {
                            addr: addr.clone(),
                            driver: driver.name.clone(),
                            config: golden_populated_config(),
                            ..Default::default()
                        }),
                    },
                    &ctoken,
                )
                .await?
                .target_def;
            // The input list is the same for every driver here, so the golden
            // holds it once.
            let describe = |stage: &str, d: &hplugin::driver::targetdef::TargetDef| {
                let inputs = if label == "exec" {
                    d.inputs
                        .iter()
                        .map(|i| {
                            format!(
                                "  {} {} hashed={} runtime={} {:?}\n",
                                i.origin_id, i.r#ref, i.hashed, i.runtime, i.annotations
                            )
                        })
                        .collect::<String>()
                } else {
                    String::new()
                };
                format!(
                    "{label} {stage}: {}\n{inputs}",
                    String::from_utf8_lossy(&d.hash)
                )
            };
            report.push_str(&describe("parse", &parsed));
            let applied = driver
                .apply_transitive(
                    hplugin::driver::ApplyTransitiveRequest {
                        request_id: "golden".to_string(),
                        target_def: parsed,
                        sandbox: golden_transitive_sandbox(),
                    },
                    &ctoken,
                )
                .await?
                .target_def;
            report.push_str(&describe("apply_transitive", &applied));
        }
        assert_eq!(
            report, EXEC_DEF_GOLDEN_POPULATED,
            "an exec/bash def hash or input list moved:\n{report}"
        );
        Ok(())
    }

    /// Splitting the references out of a config moves no key: the def hash is
    /// the same as when the config holds them as text.
    #[tokio::test]
    async fn a_template_hashes_as_its_text() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let ctoken = StdCancellationToken::new();
        let (run, env) = ("echo $$ ${read://a:b} ${VAR}", "x${runtime_read://c:d}");
        let split = |s: &str| {
            Value::Template(Box::new(
                hcore::references::Template::of(s).expect("holds a reference"),
            ))
        };
        let text = |s: &str| Value::String(s.to_owned());
        let mut defs = Vec::new();
        for value in [&split as &dyn Fn(&str) -> Value, &text] {
            for driver in [Driver::new_exec(), Driver::new_bash()] {
                let mut config = golden_populated_config();
                config.insert("run".to_owned(), Value::List(vec![value(run)]));
                config.insert(
                    "env".to_owned(),
                    Value::Map(HashMap::from([("V".to_owned(), value(env))])),
                );
                let def = driver
                    .parse(
                        hplugin::driver::ParseRequest {
                            request_id: "template".to_string(),
                            target_spec: Arc::new(hplugin::provider::TargetSpec {
                                addr: parse_addr("//app:golden")?,
                                driver: driver.name.clone(),
                                config,
                                ..Default::default()
                            }),
                        },
                        &ctoken,
                    )
                    .await?
                    .target_def;
                defs.push(def.hash.clone());
            }
        }
        let (as_template, as_text) = defs.split_at(2);
        assert_eq!(as_template, as_text);
        Ok(())
    }

    /// `Input::origin` is only for display. The golden def hashes the same
    /// whatever the origin of its inputs. Parse sets the origin from the option
    /// it read, never from the origin id.
    #[tokio::test]
    async fn input_origin_never_reaches_the_def_hash() -> anyhow::Result<()> {
        let ctoken = StdCancellationToken::new();
        let driver = Driver::new_exec();
        let parsed = driver
            .parse(
                hplugin::driver::ParseRequest {
                    request_id: "origin".to_string(),
                    target_spec: Arc::new(hplugin::provider::TargetSpec {
                        addr: parse_addr("//app:golden")?,
                        driver: driver.name.clone(),
                        config: golden_populated_config(),
                        ..Default::default()
                    }),
                },
                &ctoken,
            )
            .await?
            .target_def;
        let origins: HashMap<String, InputOrigin> = parsed
            .inputs
            .iter()
            .map(|i| (i.r#ref.r#ref.format(), i.origin))
            .collect();
        for (addr, want) in [
            ("//tools/go:sdk", InputOrigin::Deps),
            ("//app:a", InputOrigin::Deps),
            ("//app:b", InputOrigin::Deps),
            ("//app:hashed", InputOrigin::HashDeps),
            ("//app:rt", InputOrigin::RuntimeDeps),
            ("//toolchain:gcc", InputOrigin::Tools),
            ("//tools:jq", InputOrigin::Tools),
            ("//tools:yq", InputOrigin::Tools),
        ] {
            assert_eq!(origins.get(addr), Some(&want), "{addr}");
        }

        let def = parsed.def::<TargetDef>();
        let package = &parsed.addr.package;
        assert_eq!(driver.def_hash(package, def, String::new), parsed.hash);
        for origin in [
            InputOrigin::Unspecified,
            InputOrigin::Deps,
            InputOrigin::RuntimeDeps,
            InputOrigin::HashDeps,
            InputOrigin::Tools,
            InputOrigin::Scratch,
            InputOrigin::Credentials,
            InputOrigin::Read,
            InputOrigin::Src,
            InputOrigin::Runner,
            InputOrigin::RuntimeRead,
        ] {
            let mut moved = def.clone();
            for input in moved
                .dep_group_inputs
                .values_mut()
                .chain(moved.tool_group_inputs.values_mut())
                .flatten()
            {
                input.origin = origin;
            }
            assert_eq!(
                driver.def_hash(package, &moved, String::new),
                parsed.hash,
                "{origin:?} moved the def hash"
            );
            assert_eq!(
                serde_json::to_vec(&moved)?,
                serde_json::to_vec(def)?,
                "{origin:?} reached the serialized def"
            );
        }
        Ok(())
    }

    /// A declared `resources` reaches the engine's def. It moves the def hash of
    /// the golden config neither at parse nor after `apply_transitive`.
    #[tokio::test]
    async fn declared_resources_reach_the_def_and_not_the_hash() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let ctoken = StdCancellationToken::new();
        let driver = Driver::new_exec();
        let parse = |config: HashMap<String, Value>| {
            let driver = &driver;
            let ctoken = &ctoken;
            async move {
                let parsed = driver
                    .parse(
                        hplugin::driver::ParseRequest {
                            request_id: "res".to_string(),
                            target_spec: Arc::new(hplugin::provider::TargetSpec {
                                addr: parse_addr("//app:golden")?,
                                driver: driver.name.clone(),
                                config,
                                ..Default::default()
                            }),
                        },
                        ctoken,
                    )
                    .await?
                    .target_def;
                let applied = driver
                    .apply_transitive(
                        hplugin::driver::ApplyTransitiveRequest {
                            request_id: "res".to_string(),
                            target_def: parsed.clone(),
                            sandbox: golden_transitive_sandbox(),
                        },
                        ctoken,
                    )
                    .await?
                    .target_def;
                anyhow::Ok((parsed, applied))
            }
        };
        let (plain, plain_applied) = parse(golden_populated_config()).await?;
        assert!(plain.resources.is_empty(), "undeclared: the engine default");
        let mut config = golden_populated_config();
        config.insert(
            "resources".to_string(),
            Value::Map(HashMap::from([
                ("cpu".to_string(), Value::Float(1.5)),
                ("memory".to_string(), Value::String("4G".to_string())),
            ])),
        );
        let (declared, declared_applied) = parse(config).await?;
        // The def keeps the values as text. The engine parses them at link, in
        // the configured units.
        assert_eq!(declared.resources.declared("cpu"), Some("1.5"));
        assert_eq!(declared.resources.declared("memory"), Some("4G"));
        assert_eq!(declared_applied.resources, declared.resources);
        assert_eq!(declared.hash, plain.hash);
        assert_eq!(declared_applied.hash, plain_applied.hash);
        Ok(())
    }

    /// Each kind and group has its own origin id, whatever the group's name
    /// holds. A hashed and an unhashed input never share an id, nor do a merged
    /// input and one of the target's own. Every input carries the name of its
    /// group. A hash-only kind has one id for all its groups, because a run
    /// cannot see which group such an input is in.
    #[test]
    fn an_origin_id_is_of_one_kind_and_one_group() -> anyhow::Result<()> {
        use hplugin::driver::sandbox::{Dep, Mode, Sandbox, Tool};
        let pkg = hmodel::htpkg::PkgBuf::from("");
        let groups = ["", "a", "a|b", "b", "dep|a", "transitive_dep|a"];
        let declared = || -> HashMap<String, Vec<String>> {
            groups
                .iter()
                .map(|g| {
                    (
                        (*g).to_owned(),
                        vec!["//p:x".to_owned(), "//p:y".to_owned()],
                    )
                })
                .collect()
        };
        let mut inputs: Vec<Input> = Vec::new();
        for (prefix, origin, hashed, runtime) in [
            (DEP, InputOrigin::Deps, true, true),
            (HASH_DEP, InputOrigin::HashDeps, true, false),
            (RUNTIME_DEP, InputOrigin::RuntimeDeps, false, true),
        ] {
            let built = build_dep_inputs(
                &pkg,
                declared(),
                prefix,
                origin,
                hashed,
                runtime,
                &Default::default(),
            )?;
            inputs.extend(built.into_iter().map(|(_, i)| i));
        }
        inputs.extend(
            build_tool_inputs(&pkg, declared())?
                .into_iter()
                .map(|(_, i)| i),
        );

        let mut sandbox = Sandbox::default();
        let mut n = 0_usize;
        for group in groups {
            for hash in [true, false] {
                for runtime in [true, false] {
                    n += 1;
                    sandbox.push_dep(Dep {
                        r#ref: TargetAddr::parse(&format!("//t:d{n}"), &pkg)?,
                        mode: Mode::None,
                        group: group.to_owned(),
                        runtime,
                        hash,
                        // What an own dep's id could look like.
                        id: "dep|a".to_owned(),
                    });
                }
                sandbox.push_tool(Tool {
                    r#ref: TargetAddr::parse(&format!("//t:t{n}"), &pkg)?,
                    group: group.to_owned(),
                    hash,
                    id: "tool|a".to_owned(),
                });
            }
        }
        fold_transitive_inputs(
            &sandbox,
            &mut inputs,
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
            &mut BTreeMap::new(),
        );

        let mut kinds: HashMap<&str, _> = HashMap::new();
        let mut hash_only_names = std::collections::BTreeSet::new();
        for i in &inputs {
            let hash_only = i.hashed && !i.runtime;
            if hash_only {
                hash_only_names.insert(i.dep_name.as_str());
            }
            let kind = (
                i.origin.label(),
                matches!(i.mode, InputMode::Tool),
                i.hashed,
                i.runtime,
                (!hash_only).then_some(i.dep_name.as_str()),
            );
            assert_eq!(
                *kinds.entry(&i.origin_id).or_insert(kind),
                kind,
                "{}",
                i.origin_id
            );
        }
        // Per group, 3 kinds of the target's own (deps, runtime deps, tools), 3
        // of merged deps (each `hash` and `runtime` except hash-only) and 2 of
        // merged tools (each `hash`). The last 2 are the own and the merged
        // hash-only deps, whose names are kept beside the id.
        assert_eq!(kinds.len(), groups.len() * (3 + 3 + 2) + 2);
        assert_eq!(hash_only_names, groups.into_iter().collect());
        Ok(())
    }

    /// A message about a group names its first deps and the number of the others.
    #[test]
    fn refs_label_is_bounded() -> anyhow::Result<()> {
        let inputs = build_tool_inputs(
            &hmodel::htpkg::PkgBuf::from("p"),
            HashMap::from([(
                String::new(),
                [":a", ":b", ":c", ":d", ":e"].map(str::to_owned).to_vec(),
            )]),
        )?;
        let inputs: Vec<&Input> = inputs.iter().map(|(_, i)| i).collect();
        assert_eq!(refs_label(&inputs[..1]), "//p:a");
        assert_eq!(refs_label(&inputs[..3]), "//p:a, //p:b, //p:c");
        assert_eq!(refs_label(&inputs), "//p:a, //p:b, //p:c and 2 more");
        Ok(())
    }

    const EXEC_DEF_GOLDEN_POPULATED: &str = r#"exec parse: 832910459c0c779
  dep|sdk //tools/go:sdk hashed=true runtime=true {}
  dep|srcs //app:a hashed=true runtime=true {}
  dep|srcs //app:b hashed=true runtime=true {}
  hash_dep| //app:hashed hashed=true runtime=false {}
  runtime_dep| //app:rt hashed=false runtime=true {}
  tool| //tools:jq hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  tool| //tools:yq hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  tool|cc //toolchain:gcc hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  runner //tools/devenv:runner hashed=true runtime=false {}
exec apply_transitive: 9f0935cc252e0c96
  dep|sdk //tools/go:sdk hashed=true runtime=true {}
  dep|srcs //app:a hashed=true runtime=true {}
  dep|srcs //app:b hashed=true runtime=true {}
  hash_dep| //app:hashed hashed=true runtime=false {}
  runtime_dep| //app:rt hashed=false runtime=true {}
  tool| //tools:jq hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  tool| //tools:yq hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  tool|cc //toolchain:gcc hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  runner //tools/devenv:runner hashed=true runtime=false {}
  transitive_tool|node //tools/node:node hashed=true runtime=true {"read_only": "true", "stage_per_file": "true", "unpack_root": "tools"}
  transitive_dep|lib //lib:mods hashed=true runtime=true {}
  transitive_runtime_dep|lib //lib:rt_only hashed=false runtime=true {}
  transitive_hash_dep| //lib:hash_only hashed=true runtime=false {}
exec+coreutils parse: c4cc106cbcbf7fbe
exec+coreutils apply_transitive: 469da4292adf9c42
bash parse: 832910459c0c779
bash apply_transitive: 9f0935cc252e0c96
"#;

    /// `entrypoint = False` is the same as no flag: the exec and bash def hashes
    /// are the golden's, and the serialized def has no entrypoint key. With the
    /// flag on, the hash moves with the flag and with each of `run`, `env`,
    /// `workdir` and `args`.
    #[tokio::test]
    async fn exec_def_hash_flag_on_differs() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let ctoken = StdCancellationToken::new();
        let parse = |driver: Driver, config: HashMap<String, Value>| {
            let ctoken = &ctoken;
            async move {
                driver
                    .parse(
                        hplugin::driver::ParseRequest {
                            request_id: "golden".to_string(),
                            target_spec: Arc::new(hplugin::provider::TargetSpec {
                                addr: parse_addr("//app:golden")?,
                                driver: driver.name.clone(),
                                config,
                                ..Default::default()
                            }),
                        },
                        ctoken,
                    )
                    .await
                    .map(|r| r.target_def)
            }
        };

        for driver in [Driver::new_exec, Driver::new_bash] {
            let mut config = golden_populated_config();
            config.insert("entrypoint".to_string(), Value::Bool(false));
            let def = parse(driver(), config).await?;
            assert_eq!(String::from_utf8_lossy(&def.hash), "832910459c0c779");
            assert!(def.entrypoint.is_none());
            let json = serde_json::to_string(&def)?;
            assert!(!json.contains("entrypoint"), "{json}");
            assert!(!json.contains("workdir"), "{json}");
            assert!(!json.contains("\"args\""), "{json}");
        }

        let s = |v: &str| Value::String(v.to_string());
        let base = || {
            HashMap::from([
                ("run".to_string(), Value::List(vec![s("go")])),
                ("entrypoint".to_string(), Value::Bool(true)),
            ])
        };
        for driver in [Driver::new_exec, Driver::new_bash] {
            let on = parse(driver(), base()).await?.hash;
            let mut off_config = base();
            off_config.remove("entrypoint");
            assert_ne!(
                on,
                parse(driver(), off_config).await?.hash,
                "the flag moves the def hash"
            );
            for (field, value) in [
                ("run", Value::List(vec![s("gofmt")])),
                (
                    "env",
                    Value::Map(HashMap::from([("A".to_string(), s("1"))])),
                ),
                ("workdir", s("tree_root")),
                ("workdir", s("tree_package")),
                ("workdir", s("sandbox")),
                ("args", Value::Bool(true)),
            ] {
                let mut config = base();
                config.insert(field.to_string(), value);
                assert_ne!(
                    on,
                    parse(driver(), config).await?.hash,
                    "{field} must move the def hash"
                );
            }
            let mut config = base();
            config.insert("workdir".to_string(), s("caller"));
            assert_eq!(
                on,
                parse(driver(), config).await?.hash,
                "the default workdir is \"caller\""
            );
        }
        Ok(())
    }

    /// A repeated reference would mount one directory twice and set one variable
    /// twice. Dropping the second one silently would hide a mistake in the BUILD
    /// file.
    #[tokio::test]
    async fn test_parse_scratch_rejects_a_duplicate_reference() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let extra = HashMap::from([(
            "scratch".to_string(),
            Value::List(vec![
                Value::String("//build:c".to_string()),
                Value::String("//build:c".to_string()),
            ]),
        )]);
        let err = match parse_with(extra).await {
            Ok(_) => panic!("a duplicate scratch reference must fail"),
            Err(e) => e,
        };
        assert!(format!("{err:#}").contains("twice"));
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_read_only_deps_annotates_only_listed_groups() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let extra = HashMap::from([
            (
                "deps".to_string(),
                Value::Map(HashMap::from([
                    (
                        "gosdk".to_string(),
                        Value::List(vec![Value::String("//sdk:go".to_string())]),
                    ),
                    (
                        "src".to_string(),
                        Value::List(vec![Value::String("//pkg:src".to_string())]),
                    ),
                ])),
            ),
            (
                "read_only_deps".to_string(),
                Value::List(vec![Value::String("gosdk".to_string())]),
            ),
        ]);
        let td = parse_with(extra).await?;

        let sdk = td
            .inputs
            .iter()
            .find(|i| i.origin_id == "dep|gosdk")
            .expect("gosdk dep input present");
        assert_eq!(
            sdk.annotations
                .get(hdriver_support::stage::READ_ONLY_ANNOTATION)
                .map(String::as_str),
            Some("true"),
            "listed group must be marked read-only"
        );

        let src = td
            .inputs
            .iter()
            .find(|i| i.origin_id == "dep|src")
            .expect("src dep input present");
        assert!(
            !src.annotations
                .contains_key(hdriver_support::stage::READ_ONLY_ANNOTATION),
            "unlisted group must not be marked read-only"
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_runtime_deps_routes_inputs_with_flags() -> anyhow::Result<()> {
        let extra = HashMap::from([(
            "runtime_deps".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                "//some:dep".to_string(),
            )]),
        )]);
        let td = parse_with(extra).await?;
        let def = td.def::<TargetDef>();

        // `runtime_deps` are in the runtime-only map that fills SRC_*/LIST_*,
        // which `def.hash` leaves out. They are not in the hashed map.
        assert!(def.dep_group_inputs.is_empty());
        assert_eq!(def.runtime_dep_group_inputs.len(), 1);

        let runtime_dep_input = td
            .inputs
            .iter()
            .find(|i| i.origin_id.starts_with("runtime_dep|"))
            .expect("runtime_dep input present");
        assert!(!runtime_dep_input.hashed);
        assert!(runtime_dep_input.runtime);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_runtime_deps_excluded_from_def_hash() -> anyhow::Result<()> {
        let base = parse_with(HashMap::new()).await?;
        let with_runtime = parse_with(HashMap::from([(
            "runtime_deps".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                "//some:dep".to_string(),
            )]),
        )]))
        .await?;
        // Otherwise the cache key would depend on runtime-only state.
        assert_eq!(base.hash, with_runtime.hash);
        Ok(())
    }

    // ---- exec runner ----

    fn runner_val(v: &str) -> hcore::htvalue::Value {
        hcore::htvalue::Value::String(v.to_string())
    }

    async fn parse_with_driver_at(
        driver: &Driver,
        addr: Addr,
        extra: HashMap<String, hcore::htvalue::Value>,
    ) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
        let ctoken = StdCancellationToken::new();
        let mut config = HashMap::from([(
            "run".to_string(),
            hcore::htvalue::Value::String("echo".to_string()),
        )]);
        config.extend(extra);
        Ok(driver
            .parse(
                hplugin::driver::ParseRequest {
                    request_id: "test".to_string(),
                    target_spec: std::sync::Arc::new(hplugin::provider::TargetSpec {
                        addr,
                        driver: "exec".to_string(),
                        config,
                        ..Default::default()
                    }),
                },
                &ctoken,
            )
            .await?
            .target_def)
    }

    async fn parse_with_driver(
        driver: &Driver,
        extra: HashMap<String, hcore::htvalue::Value>,
    ) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
        parse_with_driver_at(driver, Addr::default(), extra).await
    }

    fn runner_inputs(def: &hplugin::driver::targetdef::TargetDef) -> Vec<&Input> {
        def.inputs
            .iter()
            .filter(|i| i.origin_id == "runner")
            .collect()
    }

    #[tokio::test]
    async fn test_runner_absent_by_default() -> anyhow::Result<()> {
        let def = parse_with(HashMap::new()).await?;
        assert!(def.def::<TargetDef>().runner.is_none());
        assert!(runner_inputs(&def).is_empty());
        Ok(())
    }

    /// The runner reaches the cache key through its hashout, as a `hash_dep`
    /// does, so `def.hash` must not move. Otherwise two runner targets that
    /// write the same `runner.json` could not share cache entries.
    #[tokio::test]
    async fn test_runner_excluded_from_def_hash() -> anyhow::Result<()> {
        let base = parse_with(HashMap::new()).await?;
        let with_runner =
            parse_with(HashMap::from([("runner".to_string(), runner_val("//t:r"))])).await?;
        assert_eq!(
            base.hash, with_runner.hash,
            "runner must not enter def.hash; it keys the cache via the hashout \
             of the Input parse emits for it"
        );
        Ok(())
    }

    /// A runner is hashed, so it is part of `hashin`. It is not a runtime input,
    /// so it never reaches the sandbox, and its transitives never merge into the
    /// consumer's.
    #[tokio::test]
    async fn test_runner_is_a_hash_dep() -> anyhow::Result<()> {
        let def = parse_with(HashMap::from([("runner".to_string(), runner_val("//t:r"))])).await?;
        let inputs = runner_inputs(&def);
        assert_eq!(inputs.len(), 1);
        let input = inputs.first().expect("one runner input");
        assert!(input.hashed, "must fold into hashin");
        assert!(
            !input.runtime,
            "must never be materialized into the sandbox"
        );
        assert_eq!(input.r#ref.r#ref.format(), "//t:r");
        // When the runner fails, the message names the `runner` option from this
        // origin.
        assert_eq!(input.origin, InputOrigin::Runner);

        // It must not appear in SRC_*/LIST_*.
        let xdef = def.def::<TargetDef>();
        assert!(
            xdef.dep_group_inputs
                .values()
                .flatten()
                .all(|i| i.origin_id != "runner")
        );
        assert!(
            xdef.runtime_dep_group_inputs
                .values()
                .flatten()
                .all(|i| i.origin_id != "runner")
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_runner_local_is_the_opt_out() -> anyhow::Result<()> {
        let def = parse_with(HashMap::from([("runner".to_string(), runner_val("local"))])).await?;
        assert!(def.def::<TargetDef>().runner.is_none());
        assert!(runner_inputs(&def).is_empty());
        Ok(())
    }

    /// For a bare word other than the reserved `local`, the error says what the
    /// field takes. Without this check, the target fails later with "target not
    /// found".
    #[tokio::test]
    async fn test_runner_bare_word_is_rejected_with_the_shape() {
        let err =
            match parse_with(HashMap::from([("runner".to_string(), runner_val("locl"))])).await {
                Ok(_) => panic!("bare word must be rejected"),
                Err(e) => e,
            };
        let msg = format!("{err:#}");
        assert!(msg.contains("runner"), "{msg}");
        assert!(msg.contains("target address"), "{msg}");
    }

    /// The driver option sets the runner for the whole workspace. It must produce
    /// the same `Input` as an explicit field. A default that reaches the child
    /// but not the key would serve stale artifacts once a workspace sets it.
    #[tokio::test]
    async fn test_driver_default_runner_hashes_like_an_explicit_field() -> anyhow::Result<()> {
        let mut driver = Driver::new_exec();
        driver.default_runner = Some("//t:r".to_string());
        let defaulted = parse_with_driver(&driver, HashMap::new()).await?;
        let explicit =
            parse_with(HashMap::from([("runner".to_string(), runner_val("//t:r"))])).await?;

        assert_eq!(defaulted.hash, explicit.hash);
        let a = runner_inputs(&defaulted);
        let b = runner_inputs(&explicit);
        assert_eq!(a.len(), 1);
        assert_eq!(a.len(), b.len());
        assert_eq!(a[0].r#ref.r#ref, b[0].r#ref.r#ref);
        assert_eq!(a[0].hashed, b[0].hashed);
        assert_eq!(a[0].runtime, b[0].runtime);
        Ok(())
    }

    #[tokio::test]
    async fn test_target_field_beats_the_driver_default() -> anyhow::Result<()> {
        let mut driver = Driver::new_exec();
        driver.default_runner = Some("//t:default".to_string());
        let def = parse_with_driver(
            &driver,
            HashMap::from([("runner".to_string(), runner_val("//t:explicit"))]),
        )
        .await?;
        let inputs = runner_inputs(&def);
        assert_eq!(inputs[0].r#ref.r#ref.format(), "//t:explicit");
        Ok(())
    }

    #[tokio::test]
    async fn test_target_can_opt_out_of_the_driver_default() -> anyhow::Result<()> {
        let mut driver = Driver::new_exec();
        driver.default_runner = Some("//t:default".to_string());
        let def = parse_with_driver(
            &driver,
            HashMap::from([("runner".to_string(), runner_val("local"))]),
        )
        .await?;
        assert!(def.def::<TargetDef>().runner.is_none());
        Ok(())
    }

    /// A runner is usually an `exec` or `bash` target itself. If it took the
    /// default runner of the workspace, it would be its own runner, and the
    /// first build would fail with a cycle.
    #[tokio::test]
    async fn test_the_default_runner_does_not_become_its_own_runner() -> anyhow::Result<()> {
        let me = parse_addr("//tools/devenv:runner")?;
        let mut driver = Driver::new_exec();
        driver.default_runner = Some(me.format());
        let def = parse_with_driver_at(&driver, me, HashMap::new()).await?;
        assert!(
            def.def::<TargetDef>().runner.is_none(),
            "a target that IS the default runner must not inherit it"
        );
        Ok(())
    }

    #[test]
    fn test_driver_option_runner_is_accepted_and_empty_means_unset() {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "runner".to_string(),
            serde_yaml::from_str("\"//t:r\"").expect("yaml"),
        );
        let d = Driver::from_options_exec(&opts).expect("from_options");
        assert_eq!(d.default_runner.as_deref(), Some("//t:r"));

        let mut empty = hplugin::config::Options::new();
        empty.insert(
            "runner".to_string(),
            serde_yaml::from_str("\"\"").expect("yaml"),
        );
        let d = Driver::from_options_exec(&empty).expect("from_options");
        assert_eq!(d.default_runner, None);
    }

    #[tokio::test]
    async fn test_parse_hash_deps_excluded_from_def_hash() -> anyhow::Result<()> {
        // The engine adds the hashout of a `hash_dep` to `hashin`, and that is
        // what invalidates the target. So a `hash_dep` does not change
        // `def.hash`.
        let base = parse_with(HashMap::new()).await?;
        let with_hash = parse_with(HashMap::from([(
            "hash_deps".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                "//some:dep".to_string(),
            )]),
        )]))
        .await?;
        assert_eq!(base.hash, with_hash.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_input_order_stable_across_group_order() -> anyhow::Result<()> {
        // `deps` and `tools` arrive as `HashMap`s, so two parses of the same spec
        // iterate their groups in different orders. The order of `def.inputs`
        // must not follow. The engine numbers each merged sandbox by the
        // position of its input in this list. That number is part of the merged
        // dep ids, and so of the def hash of a target that depends on this one.
        // One group is always at position 0, so the test needs at least two.
        let groups = |prefix: &str| {
            hcore::htvalue::Value::Map(
                ["a", "b", "c", "d", "e", "f", "g", "h"]
                    .iter()
                    .map(|g| {
                        (
                            format!("{prefix}{g}"),
                            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                                format!("//some:{prefix}{g}"),
                            )]),
                        )
                    })
                    .collect(),
            )
        };
        let parse = || async {
            parse_with(HashMap::from([
                ("deps".to_string(), groups("d")),
                ("tools".to_string(), groups("t")),
            ]))
            .await
        };
        let origin_ids = |def: &hplugin::driver::targetdef::TargetDef| -> Vec<String> {
            def.inputs.iter().map(|i| i.origin_id.clone()).collect()
        };

        let first = parse().await?;
        for _ in 0..8 {
            let again = parse().await?;
            assert_eq!(
                origin_ids(&first),
                origin_ids(&again),
                "input order follows HashMap order"
            );
            assert_eq!(first.hash, again.hash, "def hash moved between parses");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_deps_change_def_hash() -> anyhow::Result<()> {
        // Plain `deps` must change the def hash. `runtime_deps` deliberately do
        // not.
        let base = parse_with(HashMap::new()).await?;
        let with_deps = parse_with(HashMap::from([(
            "deps".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String(
                "//some:dep".to_string(),
            )]),
        )]))
        .await?;
        assert_ne!(base.hash, with_deps.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_env_value_change_def_hash() -> anyhow::Result<()> {
        // The target's process reads a literal `env` value, so the value is an
        // input of the target.
        let with_v1 = parse_with(HashMap::from([(
            "env".to_string(),
            hcore::htvalue::Value::Map(HashMap::from([(
                "FOO".to_string(),
                hcore::htvalue::Value::String("v1".to_string()),
            )])),
        )]))
        .await?;
        let with_v2 = parse_with(HashMap::from([(
            "env".to_string(),
            hcore::htvalue::Value::Map(HashMap::from([(
                "FOO".to_string(),
                hcore::htvalue::Value::String("v2".to_string()),
            )])),
        )]))
        .await?;
        assert_ne!(with_v1.hash, with_v2.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_env_key_change_def_hash() -> anyhow::Result<()> {
        let with_foo = parse_with(HashMap::from([(
            "env".to_string(),
            hcore::htvalue::Value::Map(HashMap::from([(
                "FOO".to_string(),
                hcore::htvalue::Value::String("v".to_string()),
            )])),
        )]))
        .await?;
        let with_bar = parse_with(HashMap::from([(
            "env".to_string(),
            hcore::htvalue::Value::Map(HashMap::from([(
                "BAR".to_string(),
                hcore::htvalue::Value::String("v".to_string()),
            )])),
        )]))
        .await?;
        assert_ne!(with_foo.hash, with_bar.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_env_added_changes_def_hash() -> anyhow::Result<()> {
        let base = parse_with(HashMap::new()).await?;
        let with_env = parse_with(HashMap::from([(
            "env".to_string(),
            hcore::htvalue::Value::Map(HashMap::from([(
                "FOO".to_string(),
                hcore::htvalue::Value::String("v".to_string()),
            )])),
        )]))
        .await?;
        assert_ne!(base.hash, with_env.hash);
        Ok(())
    }

    /// Builds an `out` config value: `{group: [paths...]}`.
    fn out_value(groups: &[(&str, &[&str])]) -> hcore::htvalue::Value {
        hcore::htvalue::Value::Map(
            groups
                .iter()
                .map(|(g, paths)| {
                    (
                        g.to_string(),
                        hcore::htvalue::Value::List(
                            paths
                                .iter()
                                .map(|p| hcore::htvalue::Value::String(p.to_string()))
                                .collect(),
                        ),
                    )
                })
                .collect(),
        )
    }

    #[tokio::test]
    async fn test_parse_out_path_change_def_hash() -> anyhow::Result<()> {
        // Renaming an output inside a group must change the def hash. The group
        // has the same name, so the cache manifest still has a blob for it.
        // Without the outputs in the hash, that blob is a stale hit and the
        // target never runs again.
        let with_a = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("", &["a.txt"])]),
        )]))
        .await?;
        let with_b = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("", &["b.txt"])]),
        )]))
        .await?;
        assert_ne!(with_a.hash, with_b.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_out_added_changes_def_hash() -> anyhow::Result<()> {
        let base = parse_with(HashMap::new()).await?;
        let with_out = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("", &["a.txt"])]),
        )]))
        .await?;
        assert_ne!(base.hash, with_out.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_out_group_rename_changes_def_hash() -> anyhow::Result<()> {
        // `$OUT_*` and the cache manifest use the group name, so it must be
        // hashed even when the paths are the same.
        let g1 = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("g1", &["a.txt"])]),
        )]))
        .await?;
        let g2 = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("g2", &["a.txt"])]),
        )]))
        .await?;
        assert_ne!(g1.hash, g2.hash);
        Ok(())
    }

    /// An older heph gave the command another `$OUT` for an output outside the
    /// package. Under the same key, one heph is served what the other built. A
    /// target without such an output keeps its key, or it is built again for
    /// nothing.
    #[tokio::test]
    async fn only_an_output_outside_the_package_has_its_way_in_the_def_hash() -> anyhow::Result<()>
    {
        type Groups<'a> = &'a [(&'a str, &'a [&'a str])];
        let cases: [(&str, Groups, &[&str]); 11] = [
            ("a", &[("", &["x"])], &[]),
            ("a", &[("", &["d/"])], &[]),
            ("a", &[("", &["../shared/*"])], &[]),
            ("", &[("", &["shared/x"])], &[]),
            ("", &[("", &["./"])], &[]),
            ("a", &[("", &["../shared/x"])], &["../shared/x"]),
            ("a", &[("", &["../shared/"])], &["../shared/"]),
            ("a", &[("", &["./"])], &["./"]),
            ("a", &[("", &["x", "../y"])], &["../y"]),
            (
                "a",
                &[("g", &["../z"]), ("", &["../y", "../b/x"])],
                &["../y", "../b/x", "../z"],
            ),
            ("a/b", &[("", &["../../shared/x"])], &["../../shared/x"]),
        ];
        let hash_of = |def: &TargetDef, ways: &[&str]| {
            let mut h = Xxh3Default::new();
            def.hash(&mut h);
            for way in ways {
                "way_to_output".hash(&mut h);
                way.hash(&mut h);
            }
            format!("{:x}", h.finish())
        };
        let mut sandbox = hplugin::driver::sandbox::Sandbox::default();
        sandbox.env.insert(
            "TR_VAR".to_string(),
            hplugin::driver::sandbox::Env {
                value: EnvValue::Literal("v".to_string()),
                hash: true,
                append: false,
                append_prefix: String::new(),
            },
        );
        let driver = Driver::new_exec();
        for (package, out, ways) in cases {
            let case = format!("{out:?} of //{package}");
            let addr = parse_addr(&format!("//{package}:t"))?;
            let config = HashMap::from([("out".to_string(), out_value(out))]);
            let parsed = parse_with_driver_at(&driver, addr, config).await?;
            let applied = driver
                .apply_transitive(
                    ApplyTransitiveRequest {
                        request_id: "test".to_string(),
                        target_def: parsed.clone(),
                        sandbox: sandbox.clone(),
                    },
                    &StdCancellationToken::new(),
                )
                .await?
                .target_def;
            for (stage, target) in [("parse", &parsed), ("apply_transitive", &applied)] {
                let def = target.def::<TargetDef>();
                let hash = String::from_utf8_lossy(&target.hash);
                assert_eq!(hash, hash_of(def, ways), "{stage}: {case}");
                assert_eq!(
                    hash == hash_of(def, &[]),
                    ways.is_empty(),
                    "{stage}: {case}"
                );
            }
            assert_ne!(parsed.hash, applied.hash, "{case}: the transitive variable");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_out_hash_stable_across_group_order() -> anyhow::Result<()> {
        // `spec.outputs` is a `HashMap`, so two parses of the same spec can
        // iterate its groups in different orders. If the def hash depended on
        // that, the same target would miss the cache from one run to the next.
        let groups: &[(&str, &[&str])] = &[
            ("a", &["a.txt"]),
            ("b", &["b.txt"]),
            ("c", &["c.txt"]),
            ("d", &["d.txt"]),
            ("e", &["e.txt"]),
            ("f", &["f.txt"]),
            ("g", &["g.txt"]),
            ("h", &["h.txt"]),
        ];
        let first = parse_with(HashMap::from([("out".to_string(), out_value(groups))])).await?;
        for _ in 0..8 {
            let again = parse_with(HashMap::from([("out".to_string(), out_value(groups))])).await?;
            assert_eq!(first.hash, again.hash);
        }
        Ok(())
    }

    /// No codegen mode reaches the def hash. The mode decides what happens to
    /// the tree after a run, never what the run produces. So a target with any
    /// mode hashes like a plain target with the same `out`. The def still holds
    /// its mode.
    #[tokio::test]
    async fn codegen_is_off_the_def_hash() -> anyhow::Result<()> {
        let parse_mode = |mode: Option<&'static str>| async move {
            let mut config = HashMap::from([("out".to_string(), out_value(&[("", &["a.txt"])]))]);
            if let Some(mode) = mode {
                config.insert(
                    "codegen".to_string(),
                    hcore::htvalue::Value::String(mode.to_string()),
                );
            }
            parse_with(config).await
        };
        let plain = parse_mode(None).await?;
        for mode in ["copy", "in_place", "in_place_on_success"] {
            let def = parse_mode(Some(mode)).await?;
            assert_eq!(
                def.hash, plain.hash,
                "codegen = {mode:?} moved the def hash"
            );
            assert!(
                def.outputs
                    .iter()
                    .flat_map(|o| &o.paths)
                    .all(|p| p.codegen_tree != CodegenMode::None),
                "codegen = {mode:?}: the def keeps the real mode"
            );
        }
        Ok(())
    }

    /// The streamed hash of the outputs feeds the hasher the same bytes as std's
    /// `Hash` for `BTreeMap<String, Vec<Path>>`. This holds for every shape
    /// without codegen: an empty map, an empty group, several groups and paths.
    #[test]
    fn streamed_outputs_hash_matches_the_map_hash() {
        let path = |content: Content| Path {
            content,
            codegen_tree: CodegenMode::None,
            collect: true,
        };
        let shapes: [BTreeMap<String, Vec<Path>>; 3] = [
            BTreeMap::new(),
            BTreeMap::from([(String::new(), vec![])]),
            BTreeMap::from([
                (
                    String::new(),
                    vec![
                        path(Content::FilePath("a.txt".into())),
                        path(Content::DirPath("d".into())),
                    ],
                ),
                ("gen".into(), vec![path(Content::Glob("**/*.go".into()))]),
            ]),
        ];
        for outputs in shapes {
            let mut want = Xxh3Default::new();
            outputs.hash(&mut want);
            let mut got = Xxh3Default::new();
            hash_outputs_sans_codegen(&outputs, &mut got);
            assert_eq!(got.finish(), want.finish(), "{outputs:?}");
        }
    }

    /// `failure_out`, whatever its shape, reaches no def hash, neither at parse
    /// nor after `apply_transitive`. It never becomes an output. It reaches only
    /// the engine's `failure_outputs`.
    #[tokio::test]
    async fn failure_out_is_off_the_def_hash() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let ctoken = StdCancellationToken::new();
        let s = |v: &str| Value::String(v.to_string());
        for driver in [Driver::new_exec(), Driver::new_bash()] {
            let parse = |config: HashMap<String, Value>| {
                let driver = &driver;
                let ctoken = &ctoken;
                async move {
                    let parsed = driver
                        .parse(
                            hplugin::driver::ParseRequest {
                                request_id: "fo".to_string(),
                                target_spec: Arc::new(hplugin::provider::TargetSpec {
                                    addr: parse_addr("//app:golden")?,
                                    driver: driver.name.clone(),
                                    config,
                                    ..Default::default()
                                }),
                            },
                            ctoken,
                        )
                        .await?
                        .target_def;
                    let applied = driver
                        .apply_transitive(
                            hplugin::driver::ApplyTransitiveRequest {
                                request_id: "fo".to_string(),
                                target_def: parsed.clone(),
                                sandbox: golden_transitive_sandbox(),
                            },
                            ctoken,
                        )
                        .await?
                        .target_def;
                    anyhow::Ok((parsed, applied))
                }
            };
            let (plain, plain_applied) = parse(golden_populated_config()).await?;
            assert!(plain.failure_outputs.is_empty());
            for value in [
                s("test-results/"),
                Value::List(vec![s("junit.xml"), s("**/*.png")]),
                Value::Map(HashMap::from([(
                    "report".to_string(),
                    Value::List(vec![s("playwright-report/")]),
                )])),
            ] {
                let mut config = golden_populated_config();
                config.insert("failure_out".to_string(), value.clone());
                let (declared, declared_applied) = parse(config).await?;
                assert!(!declared.failure_outputs.is_empty(), "{value:?}");
                assert_eq!(
                    declared_applied.failure_outputs.len(),
                    declared.failure_outputs.len(),
                    "apply_transitive keeps them"
                );
                assert_eq!(declared.hash, plain.hash, "{value:?} moved the parse hash");
                assert_eq!(
                    declared_applied.hash, plain_applied.hash,
                    "{value:?} moved the apply_transitive hash"
                );
                let paths = |td: &hplugin::driver::targetdef::TargetDef| {
                    td.outputs
                        .iter()
                        .map(|o| (o.group.clone(), o.paths.len()))
                        .collect::<Vec<_>>()
                };
                assert_eq!(paths(&declared), paths(&plain), "never an output");
                assert_eq!(declared.support_files.len(), plain.support_files.len());
                assert_eq!(
                    serde_json::to_string(declared.def::<TargetDef>())?,
                    serde_json::to_string(plain.def::<TargetDef>())?,
                    "exec's own def is untouched"
                );
            }
        }
        Ok(())
    }

    /// The run does not see `failure_out`. With and without it, the child gets
    /// the same argv and environment, and the sandbox holds the same directories
    /// at the start. heph creates the directory that an `out` path names, but not
    /// one that a `failure_out` path names.
    #[tokio::test]
    async fn failure_out_reaches_no_env_or_mkdir() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let driver = Driver::new_bash().with_host_path();
        let ctoken = StdCancellationToken::new();
        let s = |v: &str| Value::String(v.to_string());
        // Prints argv, the sorted environment without the variables that the
        // shell changes, and the sorted directories of the sandbox.
        let script = "printf 'argv:%s\\n' \"$0\" \"$@\"; \
                      env | grep -v -E '^(_|SHLVL|PWD|OLDPWD)=' | sort; \
                      echo dirs:; find \"$WORKSPACE_ROOT\" -type d | sort";
        let tmp = tempfile::tempdir()?;
        let mut seen = Vec::new();
        for failure_out in [
            None,
            Some(s("reports/")),
            Some(Value::Map(HashMap::from([(
                "trace".to_string(),
                Value::List(vec![s("traces/deep/"), s("shot.png"), s("**/*.webm")]),
            )]))),
        ] {
            let mut config = HashMap::from([
                ("run".to_string(), s(script)),
                ("out".to_string(), s("bin/x")),
            ]);
            if let Some(v) = failure_out.clone() {
                config.insert("failure_out".to_string(), v);
            }
            let def = parse_with_driver_at(&driver, parse_addr("//app:t")?, config).await?;
            assert_eq!(def.failure_outputs.is_empty(), failure_out.is_none());
            // The sandbox path is the same every time, because the environment
            // holds it and the runs are compared.
            let sandbox = tmp.path().join("sandbox");
            if sandbox.exists() {
                std::fs::remove_dir_all(&sandbox)?;
            }
            std::fs::create_dir_all(&sandbox)?;
            let mut stdout = Vec::new();
            let request_id = "fo".to_string();
            let mut req = RunRequest::new(&request_id, &def, &sandbox);
            req.stdout = Some(&mut stdout);
            driver.run(make_req(req), &ctoken).await?;
            seen.push((failure_out, String::from_utf8(stdout)?));
        }
        let (_, plain) = &seen[0];
        assert!(plain.contains("argv:"), "{plain}");
        assert!(plain.contains("dirs:"), "{plain}");
        assert!(
            plain.lines().any(|l| l.ends_with("/app/bin")),
            "the `out` dir is pre-created, so the listing is real: {plain}"
        );
        for (failure_out, out) in &seen[1..] {
            assert_eq!(out, plain, "failure_out = {failure_out:?} reached the run");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_support_files_change_def_hash() -> anyhow::Result<()> {
        // `support_files` are part of the target's artifacts, so changing them
        // changes what a cache hit must serve.
        let with_a = parse_with(HashMap::from([(
            "support_files".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String("a.txt".to_string())]),
        )]))
        .await?;
        let with_b = parse_with(HashMap::from([(
            "support_files".to_string(),
            hcore::htvalue::Value::List(vec![hcore::htvalue::Value::String("b.txt".to_string())]),
        )]))
        .await?;
        assert_ne!(with_a.hash, with_b.hash);
        Ok(())
    }

    /// Neither def holds the order in which support files are declared, and nor
    /// does the hash. The order of a group's outputs is kept and hashed, because
    /// `$OUT` lists them in that order.
    #[tokio::test]
    async fn support_files_are_a_set_and_outputs_a_list() -> anyhow::Result<()> {
        use hcore::htvalue::Value;
        let parse = async |key: &str, paths: &[&str]| {
            let paths = paths.iter().map(|p| Value::String((*p).to_owned()));
            parse_with(HashMap::from([(
                key.to_owned(),
                Value::List(paths.collect()),
            )]))
            .await
        };
        let one = parse("support_files", &["b*", "d/", "c", "a"]).await?;
        let two = parse("support_files", &["a", "b*", "c", "d/"]).await?;
        assert_eq!(one.hash, two.hash);
        let texts = |paths: &[Path]| -> Vec<String> {
            paths.iter().map(|p| p.content.to_string()).collect()
        };
        assert_eq!(texts(&one.support_files).len(), 4);
        assert_eq!(texts(&one.support_files), texts(&two.support_files));
        assert_eq!(
            texts(&one.def::<TargetDef>().support_files),
            texts(&one.support_files)
        );

        let one = parse("out", &["b", "a"]).await?;
        let two = parse("out", &["a", "b"]).await?;
        assert_ne!(one.hash, two.hash);
        Ok(())
    }

    #[tokio::test]
    async fn test_parse_outputs_reach_engine_target_def() -> anyhow::Result<()> {
        // The outputs of the engine's def come from the map in the hashed def.
        // Every declared group must reach the engine.
        let td = parse_with(HashMap::from([(
            "out".to_string(),
            out_value(&[("bin", &["a.txt"]), ("lib", &["b.txt", "c.txt"])]),
        )]))
        .await?;
        let groups: Vec<&str> = td.outputs.iter().map(|o| o.group.as_str()).collect();
        assert_eq!(groups, vec!["bin", "lib"]);
        assert_eq!(td.outputs[1].paths.len(), 2);
        Ok(())
    }

    fn make_tool_binary(
        dir: &std::path::Path,
        name: &str,
        body: &str,
    ) -> anyhow::Result<std::path::PathBuf> {
        let path = dir.join(name);
        // Other tests spawn subprocesses at the same time. A fork during the
        // write inherits the writable fd, and the driver's exec of this tool
        // then fails with ETXTBSY. `write_executable` takes the barrier that
        // prevents this.
        hcore::fsutil::write_executable(&path, format!("#!/bin/sh\n{body}").as_bytes())?;
        Ok(path)
    }

    fn make_tool_managed_input(
        origin_id: &str,
        tool_path: &std::path::Path,
        list_dir: &std::path::Path,
    ) -> anyhow::Result<hdriver_support::driver_managed::ManagedRunInput> {
        make_tool_managed_input_full(
            origin_id,
            tool_path,
            list_dir,
            hmodel::htaddr::Addr::default(),
            "",
        )
    }

    fn make_tool_managed_input_with_source(
        origin_id: &str,
        tool_path: &std::path::Path,
        list_dir: &std::path::Path,
        source_addr: hmodel::htaddr::Addr,
    ) -> anyhow::Result<hdriver_support::driver_managed::ManagedRunInput> {
        make_tool_managed_input_full(origin_id, tool_path, list_dir, source_addr, "")
    }

    fn make_tool_managed_input_full(
        origin_id: &str,
        tool_path: &std::path::Path,
        list_dir: &std::path::Path,
        source_addr: hmodel::htaddr::Addr,
        hashout: &str,
    ) -> anyhow::Result<hdriver_support::driver_managed::ManagedRunInput> {
        use hplugin::driver::{RunInput, inputartifact, outputartifact};
        let list_path = list_dir.join(format!("input_{origin_id}.list"));
        std::fs::write(&list_path, format!("{}\n", tool_path.display()))?;
        Ok(hdriver_support::driver_managed::ManagedRunInput {
            input: RunInput {
                artifact: inputartifact::InputArtifact {
                    r#type: inputartifact::Type::Dep,
                    origin_id: origin_id.to_string(),
                    content: Arc::new(outputartifact::OutputArtifact {
                        group: "".to_string(),
                        name: "".to_string(),
                        r#type: outputartifact::Type::Output,
                        content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                            data: vec![],
                            path: "".to_string(),
                            x: false,
                        }),
                        hashout: hashout.to_string(),
                    }),
                },
                hash: Default::default(),
                origin_id: origin_id.to_string(),
                source_addr,
                filters: vec![],
                annotations: BTreeMap::new(),
            },
            list_path: Some(list_path.clone().into()),
            unpack_root: list_dir.to_path_buf(),
            stage: None,
        })
    }

    /// A tool group with no root (its files are not under its package) leaves
    /// `TOOL_<G>_ROOT` unset, even when `runtime_pass_env = ["*"]` would carry
    /// a host value of that name. The variable name is unique because `set_var`
    /// is process-global.
    #[tokio::test]
    async fn rootless_tool_group_unsets_a_passed_host_root() -> anyhow::Result<()> {
        unsafe {
            std::env::set_var("TOOL_HEPH_UT_ROOTLESS_ROOT", "/host");
        }
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        // The tool's file is at `<tmp>/node`, outside `<tmp>/pkg`: no root.
        let tool_path = make_tool_binary(tmp.path(), "node", "echo ok")?;
        let src = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "node_tool".to_string(),
            BTreeMap::new(),
        );
        let origin_id = "tool|heph_ut_rootless|0";
        let mi = make_tool_managed_input_with_source(origin_id, &tool_path, tmp.path(), src)?;

        let out = tmp.path().join("seen.txt");
        let script = format!(
            "printf %s \"${{TOOL_HEPH_UT_ROOTLESS_ROOT-unset}}\" > {}",
            out.display()
        );
        let mut target_def = make_tool_target_def(
            vec!["sh".to_string(), "-c".to_string(), script],
            origin_id,
            "heph_ut_rootless",
        );
        let mut def = target_def.def::<TargetDef>().clone();
        def.runtime_pass_env = vec!["*".to_string()];
        target_def.raw_def = Arc::new(def);

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![mi],
                },
                &ctoken,
            )
            .await?;

        assert_eq!(std::fs::read_to_string(&out)?, "unset");
        Ok(())
    }

    /// `LIST_SRC_<G>` lists a group's files sorted by staged path, whatever the
    /// order in which the def declares its deps. The cache key does not hold that
    /// order, so the run must not see it.
    #[tokio::test]
    async fn dep_list_is_sorted_by_path() -> anyhow::Result<()> {
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir_all(tmp.path().join("list"))?;
        const N: usize = 12;
        let origin = |i: usize| format!("dep|libs|{i}");
        // The files sort in the reverse of the order in which the deps are
        // declared.
        let file = |i: usize| format!("pkg/f{:02}.a", N - 1 - i);
        let addr = || {
            Addr::new(
                hmodel::htpkg::PkgBuf::from("pkg"),
                "lib".to_string(),
                BTreeMap::new(),
            )
        };

        let mut inputs = (0..N)
            .map(|i| {
                make_tool_managed_input_full(
                    &origin(i),
                    std::path::Path::new(&file(i)),
                    tmp.path(),
                    addr(),
                    "",
                )
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        inputs.reverse();

        let out = tmp.path().join("seen.txt");
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![
                    D::new("sh".to_string()),
                    D::new("-c".to_string()),
                    D::new(format!("cat \"$LIST_SRC_LIBS\" > {}", out.display())),
                ],
                dep_group_inputs: BTreeMap::from([(
                    "libs".to_string(),
                    (0..N)
                        .map(|i| Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Standard,
                            origin_id: origin(i),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        })
                        .collect(),
                )]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs,
                },
                &ctoken,
            )
            .await?;

        let want: String = (0..N).rev().map(|i| format!("{}\n", file(i))).collect();
        assert_eq!(std::fs::read_to_string(&out)?, want);
        Ok(())
    }

    /// This driver is part of heph and gets its inputs as a list file. A loaded
    /// plugin gets them file by file, over the plugin protocol. Both hold the
    /// same files, except for a `read_only_deps` group whose directory heph
    /// linked in whole. There `$SRC` is the directory for a list file, and
    /// targets rely on it (`$SRC_sdk/bin/go`). File by file, it is each file. If
    /// this driver moved behind the protocol, its targets would change while
    /// their keys stay the same.
    #[tokio::test]
    async fn both_ways_of_listing_hold_the_same_files() -> anyhow::Result<()> {
        let tmp = tempfile::tempdir()?;
        let stage = tmp.path().join("stage");
        std::fs::create_dir_all(stage.join("bin"))?;
        std::fs::write(stage.join("bin/go"), "")?;
        std::fs::write(stage.join("VERSION"), "")?;
        std::os::unix::fs::symlink(&stage, tmp.path().join("sdk"))?;
        std::fs::write(tmp.path().join("b.txt"), "")?;
        let at = |rel: &str| tmp.path().join(rel).display().to_string();

        let listed = async |lines: &[String], by_file: bool| -> anyhow::Result<Vec<String>> {
            let sandbox = tempfile::tempdir()?;
            let dir = sandbox.path();
            std::fs::create_dir_all(dir.join("list"))?;
            let origin_id = "dep|";
            let mut dep = make_tool_managed_input(origin_id, tmp.path(), dir)?;
            let list = dep.require_list_path()?.clone();
            std::fs::write(list.file().context("a list file")?, lines.join("\n"))?;
            if by_file {
                dep.list_path = Some(list.by_file()?);
            }
            let out = dir.join("seen.txt");
            let script = format!("cat \"$LIST_SRC\" > {}", out.display());
            let target_def = EngineTargetDef {
                raw_def: Arc::new(TargetDef {
                    run: ["sh", "-c", &script]
                        .map(|a| D::new(a.to_string()))
                        .to_vec(),
                    dep_group_inputs: BTreeMap::from([(
                        String::new(),
                        vec![Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Standard,
                            origin_id: origin_id.to_string(),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        }],
                    )]),
                    ..Default::default()
                }),
                cache: CacheConfig::on(true),
                pty: true,
                ..Default::default()
            };
            let request_id = "test".to_string();
            let req = ManagedRunRequest {
                sandbox_dir: dir.to_path_buf(),
                sandbox_ws_dir: dir.to_path_buf(),
                sandbox_pkg_dir: dir.to_path_buf(),
                request: RunRequest::new(&request_id, &target_def, dir),
                inputs: vec![dep],
            };
            Driver::new_exec()
                .with_host_path()
                .run(req, &StdCancellationToken::new())
                .await?;
            let seen = std::fs::read_to_string(&out)?;
            Ok(seen.lines().map(str::to_string).collect())
        };

        let files = [at("b.txt"), at("sdk/VERSION"), at("sdk/bin/go")];
        assert_eq!(listed(&files, false).await?, files);
        assert_eq!(listed(&files, true).await?, files);

        let folder = [at("b.txt"), at("sdk")];
        assert_eq!(listed(&folder, false).await?, folder);
        assert_eq!(listed(&folder, true).await?, files);
        Ok(())
    }

    /// A Support input that has the same `origin_id` as a Dep input stays out of
    /// `SRC` and `LIST`. The group's variables and list file hold exactly the
    /// Dep's list, even though the Support comes first.
    #[tokio::test]
    async fn dep_list_routes_the_dep_not_a_support_sharing_its_origin() -> anyhow::Result<()> {
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;
        std::fs::create_dir_all(tmp.path().join("list"))?;
        let origin_id = "dep|lib|0";
        let src = || {
            Addr::new(
                hmodel::htpkg::PkgBuf::from("pkg"),
                "lib".to_string(),
                BTreeMap::new(),
            )
        };

        let mut support =
            make_tool_managed_input_full(origin_id, tmp.path(), tmp.path(), src(), "")?;
        support.input.artifact.r#type = hplugin::driver::inputartifact::Type::Support;
        support.list_path = None;
        let dep = make_tool_managed_input_full(origin_id, tmp.path(), tmp.path(), src(), "")?;
        let dep_list = dep.list_path.as_ref().and_then(InputList::file);
        std::fs::write(dep_list.expect("dep list"), "pkg/a.txt\n\npkg/b.txt\n")?;

        let out = tmp.path().join("seen.txt");
        let script = format!(
            "{{ printf '%s|' \"$SRC\"; cat \"$LIST_SRC\"; }} > {}",
            out.display()
        );
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![
                    D::new("sh".to_string()),
                    D::new("-c".to_string()),
                    D::new(script),
                ],
                dep_group_inputs: BTreeMap::from([(
                    String::new(),
                    vec![Input {
                        dep_name: String::new(),
                        r#ref: hplugin::driver::TargetAddr::default(),
                        origin: InputOrigin::Unspecified,
                        mode: InputMode::Standard,
                        origin_id: origin_id.to_string(),
                        annotations: BTreeMap::new(),
                        hashed: true,
                        runtime: true,
                    }],
                )]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![support, dep],
                },
                &ctoken,
            )
            .await?;

        assert_eq!(
            std::fs::read_to_string(&out)?,
            "pkg/a.txt pkg/b.txt|pkg/a.txt\npkg/b.txt\n"
        );
        Ok(())
    }

    fn make_tool_target_def(run: Vec<String>, origin_id: &str, group: &str) -> EngineTargetDef {
        make_tool_target_def_of(
            run,
            origin_id,
            group,
            hplugin::driver::TargetAddr::default(),
        )
    }

    /// [`make_tool_target_def`] whose tool input declares `tool`.
    fn make_tool_target_def_of(
        run: Vec<String>,
        origin_id: &str,
        group: &str,
        tool: hplugin::driver::TargetAddr,
    ) -> EngineTargetDef {
        EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: run.into_iter().map(D::new).collect(),
                tool_group_inputs: BTreeMap::from([(
                    group.to_string(),
                    vec![Input {
                        dep_name: String::new(),
                        r#ref: tool,
                        origin: InputOrigin::Unspecified,
                        mode: InputMode::Tool,
                        origin_id: origin_id.to_string(),
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            "tools".to_string(),
                        )]),
                        hashed: true,
                        runtime: true,
                    }],
                )]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn test_tool_binary_symlinked_in_bin() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_path = make_tool_binary(tmp.path(), "mytool", "echo mytool_output")?;
        let origin_id = "tool||0";
        let managed_input = make_tool_managed_input(origin_id, &tool_path, tmp.path())?;
        // "mytool" resolves through the child's PATH, which holds `bin_dir`.
        let target_def = make_tool_target_def(vec!["mytool".to_string()], origin_id, "");

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![managed_input],
                },
                &ctoken,
            )
            .await?;

        let bin_tool = tmp.path().join("bin").join("mytool");
        assert!(bin_tool.exists(), "bin/mytool should exist");
        assert!(
            bin_tool.symlink_metadata()?.file_type().is_symlink(),
            "bin/mytool should be a symlink"
        );
        Ok(())
    }

    /// When a tool staged no files, the error names it by the address that the
    /// target declared, never by its internal origin id.
    #[tokio::test]
    async fn a_tool_with_no_files_is_named_by_its_address() -> anyhow::Result<()> {
        const PLANTED: &str = "tool|o1-origin|0";
        // First an empty list file, then no list file.
        for listed in [true, false] {
            let driver = Driver::new_exec();
            let ctoken = StdCancellationToken::new();
            let tmp = tempfile::tempdir()?;
            let tool_path = make_tool_binary(tmp.path(), "mytool", "true")?;
            let managed_input = make_tool_managed_input(PLANTED, &tool_path, tmp.path())?;
            let list = managed_input.list_path.as_ref();
            let list = list.and_then(InputList::file).context("a list file")?;
            if listed {
                std::fs::write(list, "")?;
            } else {
                std::fs::remove_file(list)?;
            }
            let target_def = make_tool_target_def_of(
                vec!["true".to_string()],
                PLANTED,
                "",
                hplugin::driver::TargetAddr::parse("//tools:cc", &hmodel::htpkg::PkgBuf::from(""))?,
            );

            let request_id = "test".to_string();
            let req = RunRequest::new(&request_id, &target_def, tmp.path());
            let err = driver
                .run(
                    ManagedRunRequest {
                        sandbox_dir: tmp.path().to_path_buf(),
                        sandbox_ws_dir: tmp.path().to_path_buf(),
                        sandbox_pkg_dir: tmp.path().to_path_buf(),
                        request: req,
                        inputs: vec![managed_input],
                    },
                    &ctoken,
                )
                .await
                .err()
                .context("a tool with no files fails the run")?;
            let said = format!("{err:#}");
            assert!(said.contains("//tools:cc"), "{said}");
            assert!(!said.contains("o1-origin"), "{said}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_tool_callable_by_name() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_path = make_tool_binary(tmp.path(), "mytool", "echo tool_was_called")?;
        let origin_id = "tool||0";
        let managed_input = make_tool_managed_input(origin_id, &tool_path, tmp.path())?;
        let target_def = make_tool_target_def(vec!["mytool".to_string()], origin_id, "");

        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![managed_input],
                },
                &ctoken,
            )
            .await?;

        assert_eq!(String::from_utf8(stdout)?.trim(), "tool_was_called");
        Ok(())
    }

    #[tokio::test]
    async fn test_tool_bin_prepended_to_existing_path() -> anyhow::Result<()> {
        let driver = Driver::new_bash();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_path = make_tool_binary(tmp.path(), "mytool", "echo ok")?;
        let origin_id = "tool||0";
        let managed_input = make_tool_managed_input(origin_id, &tool_path, tmp.path())?;

        let existing_path = "/usr/bin:/bin";
        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("echo $PATH".to_string())],
                tool_group_inputs: BTreeMap::from([(
                    "".to_string(),
                    vec![Input {
                        dep_name: String::new(),
                        r#ref: hplugin::driver::TargetAddr::default(),
                        origin: InputOrigin::Unspecified,
                        mode: InputMode::Tool,
                        origin_id: origin_id.to_string(),
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            "tools".to_string(),
                        )]),
                        hashed: true,
                        runtime: true,
                    }],
                )]),
                pass_env: BTreeMap::from([("PATH".to_string(), existing_path.to_string())]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![managed_input],
                },
                &ctoken,
            )
            .await?;

        let path_out = String::from_utf8(stdout)?;
        let path_out = path_out.trim();
        let bin_dir = tmp.path().join("bin").to_string_lossy().into_owned();
        assert!(
            path_out.starts_with(&bin_dir),
            "PATH should start with bin dir; got: {path_out}"
        );
        assert!(
            path_out.contains(existing_path),
            "PATH should retain existing entries; got: {path_out}"
        );
        Ok(())
    }

    /// A tool target with one output group per program must give one symlink per
    /// program in `bin/`.
    ///
    /// Such a target resolves to N `RunInput`s that share one `origin_id`:
    /// `inputs_result_exec` (engine/execute.rs) creates one per output artifact.
    /// The managed bridge unpacks each one and appends its paths to the same
    /// `input_<origin_id>.list`.
    ///
    /// The test runs `ManagedDriverOs::run_inner`, which the bridge uses when
    /// FUSE is off, on N real tar artifacts. So it covers the unpacking as well
    /// as the symlinks.
    #[tokio::test]
    async fn test_multi_output_tool_via_bridge() -> anyhow::Result<()> {
        use hdriver_support::driver_managed_os::ManagedDriverOs;
        use hplugin::driver::{RunInput, inputartifact, outputartifact};

        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        // Four wrapper scripts such as nix writes, one per output group.
        let store_dir = tmp.path().join("store");
        std::fs::create_dir_all(&store_dir)?;
        let names = ["node", "npm", "npx", "yarn"];

        // Each tar holds one file at `pkg/bin/<name>`, like the ones that
        // `ManagedDriverOs::run_inner` packs at the end of a run.
        let tar_dir = tmp.path().join("tars");
        std::fs::create_dir_all(&tar_dir)?;
        let origin_id = "tool||0";
        let mut artifacts: Vec<RunInput> = Vec::new();
        for name in names {
            let src = make_tool_binary(&store_dir, name, "echo ok")?;
            let mut tp = hcore::hartifactcontent::tar::TarPacker::new();
            tp.create_file(
                src.to_string_lossy().into_owned(),
                format!("pkg/bin/{name}"),
            );
            let tar_path = tar_dir.join(format!("{name}.tar"));
            let f = std::fs::File::create(&tar_path)?;
            tp.pack(f)?;

            artifacts.push(RunInput {
                artifact: inputartifact::InputArtifact {
                    r#type: inputartifact::Type::Dep,
                    origin_id: origin_id.to_string(),
                    content: Arc::new(outputartifact::OutputArtifact {
                        group: name.to_string(),
                        name: format!("{name}.tar"),
                        r#type: outputartifact::Type::Output,
                        content: outputartifact::Content::TarPath(
                            outputartifact::ContentPath::borrowed(
                                tar_path.to_string_lossy().into_owned(),
                            ),
                        ),
                        hashout: format!("h_{name}"),
                    }),
                },
                hash: Default::default(),
                origin_id: origin_id.to_string(),
                source_addr: hmodel::htaddr::Addr::default(),
                filters: vec![],
                annotations: BTreeMap::from([("unpack_root".to_string(), "tools".to_string())]),
            });
        }

        // The target declares one tool input, with the shared `origin_id`.
        let target_def = EngineTargetDef {
            addr: Addr::new(
                hmodel::htpkg::PkgBuf::from("pkg"),
                "consumer".to_string(),
                BTreeMap::new(),
            ),
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("true".to_string())],
                tool_group_inputs: BTreeMap::from([(
                    "".to_string(),
                    vec![Input {
                        dep_name: String::new(),
                        r#ref: hplugin::driver::TargetAddr::default(),
                        origin: InputOrigin::Unspecified,
                        mode: InputMode::Tool,
                        origin_id: origin_id.to_string(),
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            "tools".to_string(),
                        )]),
                        hashed: true,
                        runtime: true,
                    }],
                )]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            ..Default::default()
        };

        let sandbox = tmp.path().join("sandbox");
        std::fs::create_dir_all(&sandbox)?;

        let os = ManagedDriverOs::new(
            Box::new(Driver::new_bash()),
            Driver::default_exec_shell_fallback(),
        );

        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, sandbox.clone());
        req.tree_root_path = tmp.path().to_path_buf();
        req.inputs = artifacts;
        req.hashin = Some("h");

        os.run_inner(req, &ctoken, false).await?;

        let bin_dir = sandbox.join("bin");
        let listed: Vec<_> = std::fs::read_dir(&bin_dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        for name in names {
            assert!(
                bin_dir.join(name).exists(),
                "bin/{name} missing; bin/ contents: {:?}",
                listed
            );
        }
        Ok(())
    }

    /// The case of `test_multi_output_tool_via_bridge` without the bridge. The
    /// bridge merges N inputs into one list file. This test starts from such a
    /// file and checks only the loop that makes the symlinks.
    #[tokio::test]
    async fn test_multi_output_tool_symlinks_all_binaries() -> anyhow::Result<()> {
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_dir = tmp.path().join("store");
        std::fs::create_dir_all(&tool_dir)?;
        let names = ["node", "npm", "npx", "yarn"];
        let tool_paths: Vec<std::path::PathBuf> = names
            .iter()
            .map(|n| make_tool_binary(&tool_dir, n, "echo ok").expect("make tool"))
            .collect();

        // One list file with all 4 paths. The bridge writes such a file when N
        // `RunInput`s share an `origin_id`.
        let origin_id = "tool||0";
        let list_dir = tmp.path().join("ws");
        std::fs::create_dir_all(&list_dir)?;
        let list_path = list_dir.join(format!("input_{origin_id}.list"));
        let mut contents = String::new();
        for p in &tool_paths {
            contents.push_str(&format!("{}\n", p.display()));
        }
        std::fs::write(&list_path, contents)?;

        // N `ManagedRunInput`s with the same `origin_id` and `list_path`, as
        // `inputs_result_exec` and the managed bridge produce for a tool with N
        // outputs.
        use hplugin::driver::{RunInput, inputartifact, outputartifact};
        let make_managed = || hdriver_support::driver_managed::ManagedRunInput {
            input: RunInput {
                artifact: inputartifact::InputArtifact {
                    r#type: inputartifact::Type::Dep,
                    origin_id: origin_id.to_string(),
                    content: Arc::new(outputartifact::OutputArtifact {
                        group: "".to_string(),
                        name: "".to_string(),
                        r#type: outputartifact::Type::Output,
                        content: outputartifact::Content::Raw(outputartifact::ContentRaw {
                            data: vec![],
                            path: "".to_string(),
                            x: false,
                        }),
                        hashout: "".to_string(),
                    }),
                },
                hash: Default::default(),
                origin_id: origin_id.to_string(),
                source_addr: hmodel::htaddr::Addr::default(),
                filters: vec![],
                annotations: BTreeMap::from([("unpack_root".to_string(), "tools".to_string())]),
            },
            list_path: Some(list_path.clone().into()),
            unpack_root: list_dir.clone(),
            stage: None,
        };
        let managed_inputs: Vec<_> = (0..names.len()).map(|_| make_managed()).collect();

        let target_def = make_tool_target_def(vec!["true".to_string()], origin_id, "");

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: managed_inputs,
                },
                &ctoken,
            )
            .await?;

        let bin_dir = tmp.path().join("bin");
        for name in names {
            let bin = bin_dir.join(name);
            assert!(
                bin.exists(),
                "bin/{name} must exist (multi-output tool); got dir: {:?}",
                std::fs::read_dir(&bin_dir)
                    .map(|rd| rd.flatten().map(|e| e.file_name()).collect::<Vec<_>>())
                    .unwrap_or_default()
            );
            assert!(
                bin.symlink_metadata()?.file_type().is_symlink(),
                "bin/{name} must be a symlink"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn test_no_bin_dir_without_tools() -> anyhow::Result<()> {
        let driver = Driver::new_bash();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("true".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver.run(make_req(req), &ctoken).await?;

        assert!(
            !tmp.path().join("bin").exists(),
            "bin/ should not be created when no tools"
        );
        Ok(())
    }

    /// When two tool inputs have the same `bin/<filename>`, the first one gets
    /// the symlink and the second is skipped silently. This only avoids EEXIST.
    /// `Sandbox::merge_sandbox` already ensures that no two engine inputs share
    /// `(r#ref, group)`.
    #[tokio::test]
    async fn overlapping_tool_filenames_dedupe_silently() -> anyhow::Result<()> {
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let dir_a = tmp.path().join("a");
        let dir_b = tmp.path().join("b");
        std::fs::create_dir_all(&dir_a)?;
        std::fs::create_dir_all(&dir_b)?;
        let tool_a = make_tool_binary(&dir_a, "node", "echo a")?;
        let tool_b = make_tool_binary(&dir_b, "node", "echo b")?;

        let mi_a = make_tool_managed_input("tool|a|0", &tool_a, tmp.path())?;
        let mi_b = make_tool_managed_input("tool|b|0", &tool_b, tmp.path())?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("true".to_string())],
                tool_group_inputs: BTreeMap::from([(
                    "".to_string(),
                    vec![
                        Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Tool,
                            origin_id: "tool|a|0".to_string(),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        },
                        Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Tool,
                            origin_id: "tool|b|0".to_string(),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        },
                    ],
                )]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![mi_a, mi_b],
                },
                &ctoken,
            )
            .await?;

        assert!(
            tmp.path().join("bin").join("node").exists(),
            "bin/node must exist after dedup"
        );
        Ok(())
    }

    /// A target can name the same tool in two tool groups. That is not an
    /// error: the driver makes the symlink once and continues.
    #[tokio::test]
    async fn same_source_tool_filename_dedupes_silently() -> anyhow::Result<()> {
        let driver = Driver::new_exec().with_host_path();
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_path = make_tool_binary(tmp.path(), "node", "echo ok")?;
        let src = Addr::new(
            hmodel::htpkg::PkgBuf::from("pkg"),
            "node_tool".to_string(),
            BTreeMap::new(),
        );

        // Two inputs from the same target. Each tool group has its `origin_id`.
        let mi_a =
            make_tool_managed_input_with_source("tool|g1|0", &tool_path, tmp.path(), src.clone())?;
        let mi_b = make_tool_managed_input_with_source("tool|g2|0", &tool_path, tmp.path(), src)?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("true".to_string())],
                tool_group_inputs: BTreeMap::from([
                    (
                        "g1".to_string(),
                        vec![Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Tool,
                            origin_id: "tool|g1|0".to_string(),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        }],
                    ),
                    (
                        "g2".to_string(),
                        vec![Input {
                            dep_name: String::new(),
                            r#ref: hplugin::driver::TargetAddr::default(),
                            origin: InputOrigin::Unspecified,
                            mode: InputMode::Tool,
                            origin_id: "tool|g2|0".to_string(),
                            annotations: BTreeMap::new(),
                            hashed: true,
                            runtime: true,
                        }],
                    ),
                ]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let req = RunRequest::new(&request_id, &target_def, tmp.path());
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![mi_a, mi_b],
                },
                &ctoken,
            )
            .await?;

        assert!(
            tmp.path().join("bin").join("node").exists(),
            "bin/node must exist after dedup",
        );
        Ok(())
    }

    #[tokio::test]
    async fn test_run_creates_output_dirs() -> anyhow::Result<()> {
        let driver = Driver::new_exec();
        let ctoken = StdCancellationToken::new();

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("true".to_string())],
                ..Default::default()
            }),
            outputs: vec![
                Output {
                    group: "file".to_string(),
                    paths: vec![Path {
                        content: Content::FilePath("nested/dir/out.txt".to_string()),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                },
                Output {
                    group: "dir".to_string(),
                    paths: vec![Path {
                        content: Content::DirPath("a/b/c".to_string()),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                },
                Output {
                    group: "glob".to_string(),
                    paths: vec![Path {
                        content: Content::Glob("never/created/**/*.txt".to_string()),
                        codegen_tree: CodegenMode::None,
                        collect: false,
                    }],
                },
            ],
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let request_id = "test".to_string();
        let tmp = tempfile::tempdir()?;

        let req = RunRequest::new(&request_id, &target_def, tmp.path());

        driver.run(make_req(req), &ctoken).await?;

        assert!(
            tmp.path().join("nested/dir").is_dir(),
            "FilePath parent must be created",
        );
        assert!(
            !tmp.path().join("nested/dir/out.txt").exists(),
            "FilePath itself must not be created",
        );
        assert!(tmp.path().join("a/b/c").is_dir(), "DirPath must be created",);
        assert!(
            !tmp.path().join("never").exists(),
            "Glob must not trigger dir creation",
        );
        Ok(())
    }

    // ---- builtin coreutils ----

    /// A shim directory that looks like the real one. This crate takes a closure
    /// so that it does not depend on the crate that builds the real directory.
    fn fake_shims(root: &std::path::Path) -> CoreutilsShims {
        let root = root.to_path_buf();
        Arc::new(move || {
            let bin = root.join("bin");
            std::fs::create_dir_all(&bin)?;
            for name in ["cp", "install", "sha256sum"] {
                let link = bin.join(name);
                if !link.exists() {
                    std::fs::write(&link, b"shim")?;
                }
            }
            Ok(bin)
        })
    }

    fn coreutils_opts(on: bool) -> hplugin::config::Options {
        let mut opts = hplugin::config::Options::new();
        opts.insert(
            "coreutils".to_string(),
            serde_yaml::from_str(if on { "true" } else { "false" }).expect("yaml"),
        );
        opts
    }

    #[test]
    fn coreutils_is_on_unless_turned_off() {
        let on = Driver::from_options_exec(&hplugin::config::Options::new()).expect("from_options");
        assert!(on.coreutils_enabled, "the toolbox must be on by default");

        // A workspace that does not want the builtins sets `coreutils: false`.
        let off = Driver::from_options_exec(&coreutils_opts(false)).expect("from_options");
        assert!(!off.coreutils_enabled);
        assert!(off.coreutils_version().is_none());
    }

    #[test]
    fn a_driver_built_without_options_starts_off() {
        // Test harnesses and the shell fallback use `new_exec`. They have no heph
        // home to write shims in, so a toolbox that is on would fail for them.
        let d = Driver::new_exec();
        assert!(!d.coreutils_enabled);
        assert!(d.coreutils_version().is_none());
    }

    #[test]
    fn coreutils_is_ignored_while_the_toolbox_is_off() {
        // The host always supplies the toolbox, and only the option decides
        // whether it is used. So a driver with the option off resolves nothing.
        let tmp = tempfile::tempdir().expect("tempdir");
        let d = Driver::from_options_exec(&coreutils_opts(false))
            .expect("from_options")
            .with_coreutils(7, fake_shims(tmp.path()));
        assert!(d.coreutils.is_none());
        assert!(d.coreutils_dir().expect("no work to do").is_none());
        assert!(
            !tmp.path().join("bin").exists(),
            "nothing may be materialized"
        );
    }

    #[test]
    fn coreutils_on_without_a_supply_is_an_error_not_a_shrug() {
        // Running without the builtins that the config asks for could give a
        // wrong build silently, so it must be an error.
        let d = Driver::from_options_exec(&coreutils_opts(true)).expect("from_options");
        let err = d.coreutils_dir().expect_err("must not degrade quietly");
        assert!(
            err.to_string().contains("no shim directory was supplied"),
            "unhelpful error: {err}"
        );
    }

    #[test]
    fn coreutils_on_materializes_the_shims_once() {
        let home = tempfile::tempdir().expect("tempdir");
        let d = Driver::from_options_exec(&coreutils_opts(true))
            .expect("from_options")
            .with_coreutils(1, fake_shims(home.path()));

        let first = d.coreutils_dir().expect("shim dir").expect("enabled");
        assert!(first.join("cp").exists(), "cp shim is missing");
        assert!(first.join("install").exists(), "install shim is missing");
        // The directory is resolved once and reused, so a target costs a cache
        // read and not a directory walk.
        let second = d.coreutils_dir().expect("shim dir").expect("enabled");
        assert_eq!(first, second);
    }

    #[tokio::test]
    async fn coreutils_moves_the_def_hash_and_only_when_on() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let off = Driver::new_exec();
        let on = Driver::from_options_exec(&coreutils_opts(true))?
            .with_coreutils(1, fake_shims(home.path()));

        let base = parse_with_driver(&off, HashMap::new()).await?;
        let with_toolbox = parse_with_driver(&on, HashMap::new()).await?;

        // The utilities are on the target's PATH without a declaration, so their
        // version must reach the key. Otherwise, after an upgrade that changes
        // `cp`, heph still serves artifacts that the old `cp` built.
        assert_ne!(
            base.hash, with_toolbox.hash,
            "turning the toolbox on must move the def hash"
        );

        // With the toolbox off, the def hash must be the one without a toolbox.
        // Otherwise a workspace that does not use it would lose its cache.
        let off_again = parse_with_driver(
            &Driver::from_options_exec(&coreutils_opts(false))?,
            HashMap::new(),
        )
        .await?;
        assert_eq!(base.hash, off_again.hash);
        Ok(())
    }

    /// Parses, then calls `apply_transitive` with `sandbox`, as the engine does
    /// for a target that has transitive inputs.
    async fn parse_and_apply_transitive(
        driver: &Driver,
        sandbox: hplugin::driver::sandbox::Sandbox,
    ) -> anyhow::Result<hplugin::driver::targetdef::TargetDef> {
        let parsed = parse_with_driver(driver, HashMap::new()).await?;
        let ctoken = StdCancellationToken::new();
        Ok(driver
            .apply_transitive(
                ApplyTransitiveRequest {
                    request_id: "test".to_string(),
                    target_def: parsed,
                    sandbox,
                },
                &ctoken,
            )
            .await?
            .target_def)
    }

    /// `apply_transitive` computes the whole def hash again, and must include the
    /// version of the toolbox. Without it, a target with transitive inputs still
    /// gets artifacts that an older `cp` built after a heph upgrade.
    #[tokio::test]
    async fn coreutils_version_survives_apply_transitive() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let mut sandbox = hplugin::driver::sandbox::Sandbox::default();
        sandbox.env.insert(
            "TR_VAR".to_string(),
            hplugin::driver::sandbox::Env {
                value: hplugin::driver::sandbox::EnvValue::Literal("v".to_string()),
                hash: true,
                append: false,
                append_prefix: String::new(),
            },
        );

        let v1 = Driver::from_options_exec(&coreutils_opts(true))?
            .with_coreutils(1, fake_shims(home.path()));
        let v2 = Driver::from_options_exec(&coreutils_opts(true))?
            .with_coreutils(2, fake_shims(home.path()));
        let tr_v1 = parse_and_apply_transitive(&v1, sandbox.clone()).await?;
        let tr_v2 = parse_and_apply_transitive(&v2, sandbox.clone()).await?;
        assert_ne!(
            String::from_utf8_lossy(&tr_v1.hash),
            String::from_utf8_lossy(&tr_v2.hash),
            "bumping the toolbox version must move the def hash of a target \
             with transitive inputs"
        );

        // The pin holds the keys of a workspace that turns the toolbox off.
        // Update it only together with a deliberate `EXEC_DEF_FORMAT_VERSION`
        // bump.
        let off = parse_and_apply_transitive(&Driver::new_exec(), sandbox).await?;
        assert_eq!(
            String::from_utf8_lossy(&off.hash),
            "f75235aee8afe197",
            "the toolbox-off transitive def hash must not move"
        );
        Ok(())
    }

    /// `exec` and `bash` accept a `${runtime_read://…}` in `run`, `env` and
    /// `runtime_env`. Parse leaves it unresolved, so the def and its hash hold
    /// the text of the reference, never the value.
    #[tokio::test]
    async fn runtime_read_allowed_or_refused_per_driver() -> anyhow::Result<()> {
        let s = |v: &str| hcore::htvalue::Value::String(v.to_string());
        let env = |v: &str| hcore::htvalue::Value::Map(HashMap::from([("V".to_string(), s(v))]));
        for driver in [Driver::new_exec(), Driver::new_bash()] {
            assert!(driver.schema().accepts_deferred, "{}", driver.name);
            let def = parse_with_driver(
                &driver,
                HashMap::from([
                    ("run".to_string(), s("echo ${runtime_read://infra:version}")),
                    ("env".to_string(), env("v=${runtime_read://infra:version}")),
                    (
                        "runtime_env".to_string(),
                        env("${runtime_read://infra:version|txt}"),
                    ),
                ]),
            )
            .await
            .with_context(|| driver.name.clone())?;
            let def = def.def::<TargetDef>();
            assert_eq!(
                def.run.iter().map(|r| r.raw()).collect::<Vec<_>>(),
                ["echo ${runtime_read://infra:version}"],
                "{}",
                driver.name
            );
            assert_eq!(def.env["V"].raw(), "v=${runtime_read://infra:version}");
            assert_eq!(
                def.runtime_env["V"].raw(),
                "${runtime_read://infra:version|txt}"
            );
        }
        Ok(())
    }

    /// heph does not look for references in the transitive `env` of a dep, so a
    /// reference there has no edge and no value. It is refused, hashed or not.
    /// Otherwise it would reach the process as text, or fail at `resolve` as if
    /// heph had a bug.
    #[tokio::test]
    async fn a_reference_in_a_transitive_env_is_refused() -> anyhow::Result<()> {
        for reference in [
            "${read://infra:v}",
            "${runtime_read://infra:v}",
            "${src://infra:v}",
            "-j${resource:cpu}",
        ] {
            for hash in [true, false] {
                let sandbox =
                    tr_sandbox(&[("TR_VAR", EnvValue::Literal(reference.to_string()), hash)]);
                let Err(err) = parse_and_apply_transitive(&Driver::new_exec(), sandbox).await
                else {
                    panic!("{reference} hash={hash}: a transitive reference must be refused");
                };
                let msg = format!("{err:#}");
                assert!(
                    msg.contains("transitive `env.TR_VAR`")
                        && msg.contains("deferred value reference"),
                    "{reference} hash={hash}: {msg}"
                );
            }
        }
        Ok(())
    }

    /// A hashed transitive literal goes to `env`, because `pass_env` holds only
    /// snapshots of the host. The target's own `env` value for the same name
    /// wins. An unhashed literal goes to `runtime_env`.
    #[tokio::test]
    async fn a_hashed_transitive_literal_lands_in_env_under_the_targets_own() -> anyhow::Result<()>
    {
        let mut xdef = TargetDef::default();
        xdef.env.insert("OWN".to_string(), D::new("own"));
        let def = EngineTargetDef {
            raw_def: Arc::new(xdef),
            ..Default::default()
        };
        let lit = |s: &str| EnvValue::Literal(s.to_string());
        let out = Driver::new_exec()
            .apply_transitive(
                ApplyTransitiveRequest {
                    request_id: "test".to_string(),
                    target_def: def,
                    sandbox: tr_sandbox(&[
                        ("OWN", lit("dep"), true),
                        ("DEP", lit("dep"), true),
                        ("RT", lit("rt"), false),
                    ]),
                },
                &StdCancellationToken::new(),
            )
            .await?
            .target_def;
        let mut xdef = out.def::<TargetDef>().clone();
        assert!(xdef.pass_env.is_empty(), "{:?}", xdef.pass_env);
        assert_eq!(xdef.env.get("OWN").map(D::raw), Some("own"));
        assert_eq!(xdef.env.get("DEP").map(D::raw), Some("dep"));
        assert!(!xdef.env.contains_key("RT"));
        assert_eq!(xdef.runtime_env.get("RT").map(D::raw), Some("rt"));
        xdef.run = vec![D::new("echo \"$OWN|$DEP|$RT\"")];
        assert_eq!(run_allotted(xdef, allot(1, None)).await?, "own|dep|rt");
        Ok(())
    }

    fn tr_sandbox(vars: &[(&str, EnvValue, bool)]) -> hplugin::driver::sandbox::Sandbox {
        let mut sandbox = hplugin::driver::sandbox::Sandbox::default();
        for (name, value, hash) in vars {
            sandbox.env.insert(
                name.to_string(),
                hplugin::driver::sandbox::Env {
                    value: value.clone(),
                    hash: *hash,
                    append: false,
                    append_prefix: String::new(),
                },
            );
        }
        sandbox
    }

    #[test]
    fn the_shell_is_not_resolved_for_a_target_under_a_runner() {
        // A runner can have its own filesystem, as a container does. An absolute
        // path that was resolved from heph's PATH does not exist there, so a
        // rewritten `argv[0]` could not run.
        let driver = Driver::new_bash();
        let argv = vec!["bash".to_string(), "-c".to_string(), "true".to_string()];
        let resolved = driver.resolve_shell(argv.clone()).expect("resolve");
        assert_ne!(
            resolved, argv,
            "a local spawn does resolve the shell to an absolute path"
        );
        assert!(
            resolved.first().is_some_and(|p| p.contains('/')),
            "and that path is absolute; got {resolved:?}"
        );
        // `run_inner` decides whether to call this for a target with a runner.
        // `crates/e2e/tests/e2e/oci_runner.rs` covers that: a container target
        // whose `argv[0]` is a host path cannot start.
    }

    #[tokio::test]
    async fn a_target_that_declares_nothing_gets_no_host_directories() -> anyhow::Result<()> {
        // An undeclared binary is not in the cache key. So a recipe that calls
        // one must fail, and not succeed on the machines that have it.
        let home = tempfile::tempdir()?;
        let driver = Driver::new_bash()
            .with_coreutils_enabled_for_test()
            .with_coreutils(1, fake_shims(home.path()));
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("echo $PATH".to_string())],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![],
                },
                &ctoken,
            )
            .await?;

        let path_out = String::from_utf8(stdout)?;
        let path_out = path_out.trim();
        for host in ["/usr/local/bin", "/usr/bin", "/bin"] {
            assert!(
                !path_out.split(':').any(|e| e == host),
                "{host} must not be on a target's PATH; got: {path_out}"
            );
        }
        // Only the builtins and the target's own shell are left. The shell
        // started because heph resolves it on its own PATH and spawns it by
        // absolute path.
        let shims = driver
            .coreutils_dir()?
            .expect("enabled")
            .to_string_lossy()
            .into_owned();
        let shell_dir = tmp.path().join("shell-bin");
        assert_eq!(
            path_out,
            format!("{}:{shims}", shell_dir.display()),
            "a target that declares nothing sees only the builtins and its own shell"
        );
        Ok(())
    }

    /// The recipe runs in bash, so `bash` inside it must resolve to that same
    /// binary, although the host's directories are not on its `PATH`. Otherwise
    /// the recipe fails with `bash: bash: command not found`.
    #[tokio::test]
    async fn a_bash_target_can_call_bash() -> anyhow::Result<()> {
        let home = tempfile::tempdir()?;
        let driver = Driver::new_bash()
            .with_coreutils_enabled_for_test()
            .with_coreutils(1, fake_shims(home.path()));
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new(
                    "bash -c 'echo \"nested:$BASH\"'; command -v bash".to_string(),
                )],
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };
        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![],
                },
                &ctoken,
            )
            .await?;

        let out = String::from_utf8(stdout)?;
        let mut lines = out.lines();
        let nested = lines.next().unwrap_or_default();
        let found = lines.next().unwrap_or_default();
        assert_eq!(
            found,
            tmp.path().join("shell-bin").join("bash").to_string_lossy(),
            "`bash` resolves through the sandbox's shell dir; got: {out}"
        );
        let outer = driver.shell_path.get().expect("resolved for the spawn");
        assert_eq!(
            std::fs::canonicalize(found)?,
            std::fs::canonicalize(outer)?,
            "and it is the shell the target runs in"
        );
        assert!(
            nested.starts_with("nested:/"),
            "the nested bash ran; got: {out}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn coreutils_sits_behind_everything_the_environment_provides() -> anyhow::Result<()> {
        // `prefix` comes first, so a target that declares a tool gets that one.
        // heph supplies the builtins without being asked, so they come last. They
        // only add what the environment does not have, and never hide a binary
        // that it ships.
        let home = tempfile::tempdir()?;
        let driver = Driver::new_bash()
            .with_coreutils_enabled_for_test()
            .with_coreutils(1, fake_shims(home.path()));
        let ctoken = StdCancellationToken::new();
        let tmp = tempfile::tempdir()?;

        let tool_path = make_tool_binary(tmp.path(), "mytool", "echo ok")?;
        let origin_id = "tool||0";
        let managed_input = make_tool_managed_input(origin_id, &tool_path, tmp.path())?;

        let target_def = EngineTargetDef {
            raw_def: Arc::new(TargetDef {
                run: vec![D::new("echo $PATH".to_string())],
                tool_group_inputs: BTreeMap::from([(
                    "".to_string(),
                    vec![Input {
                        dep_name: String::new(),
                        r#ref: hplugin::driver::TargetAddr::default(),
                        origin: InputOrigin::Unspecified,
                        mode: InputMode::Tool,
                        origin_id: origin_id.to_string(),
                        annotations: BTreeMap::from([(
                            "unpack_root".to_string(),
                            "tools".to_string(),
                        )]),
                        hashed: true,
                        runtime: true,
                    }],
                )]),
                pass_env: BTreeMap::from([("PATH".to_string(), "/usr/bin:/bin".to_string())]),
                ..Default::default()
            }),
            cache: CacheConfig::on(true),
            pty: true,
            ..Default::default()
        };

        let mut stdout = Vec::new();
        let request_id = "test".to_string();
        let mut req = RunRequest::new(&request_id, &target_def, tmp.path());
        req.stdout = Some(&mut stdout);
        driver
            .run(
                ManagedRunRequest {
                    sandbox_dir: tmp.path().to_path_buf(),
                    sandbox_ws_dir: tmp.path().to_path_buf(),
                    sandbox_pkg_dir: tmp.path().to_path_buf(),
                    request: req,
                    inputs: vec![managed_input],
                },
                &ctoken,
            )
            .await?;

        let path_out = String::from_utf8(stdout)?;
        let path_out = path_out.trim();
        let entries: Vec<&str> = path_out.split(':').collect();
        let bin_dir = tmp.path().join("bin").to_string_lossy().into_owned();
        let shim_dir = driver
            .coreutils_dir()?
            .expect("enabled")
            .to_string_lossy()
            .into_owned();

        assert_eq!(
            entries.first().copied(),
            Some(bin_dir.as_str()),
            "the target's own tools must lead; got: {path_out}"
        );
        assert_eq!(
            entries.last().copied(),
            Some(shim_dir.as_str()),
            "the builtins must come last, behind everything the environment \
             provides; got: {path_out}"
        );
        let declared = entries
            .iter()
            .position(|e| *e == "/usr/bin")
            .expect("what the target declared must still be on PATH");
        assert!(
            declared < entries.len() - 1,
            "what the target declared must come before the builtins; got: {path_out}"
        );
        Ok(())
    }
}
