//! `test = {"gen": {...}}`: the files a package's tests write, and so its
//! `test_gen` target.
//!
//! Everything here is worked out from `provider_state` alone. No rule asks
//! which files exist: `list` answers before any `go list`, and the definition
//! of `test_gen` stays the same whether or not a declared file is there yet.

use crate::plugingo::factors::{Factors, VariantRef, current_goarch, current_goos};
use crate::plugingo::pkg_analysis::path_in_prefix;
use crate::plugingo::provider::{applicable_states, pick_test_skip};
use crate::plugingo::variant;
use anyhow::{Context as _, bail, ensure};
use futures::future::try_join_all;
use hbuiltins::pluginfs;
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::Deferred;
use hplugin::htspec::{FromSpecValue, KeyedType, SpecStruct, ordered_map};
use hplugin::provider::{ProviderExecutor, State};
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const TEST_GEN: &str = "test_gen";

/// The hidden `relocate` target that gives the external test binary a name of
/// its own, since both binaries are linked as `test_binary` and one sandbox
/// holds one file per path.
pub(crate) const XTEST_BINARY_TARGET: &str = "_test_gen_xtest_binary";

/// The file name [`XTEST_BINARY_TARGET`] gives the external test binary.
pub(crate) const XTEST_BINARY_FILE: &str = "xtest_binary";

const TEST_BINARY_FILE: &str = "test_binary";

/// `test.gen` as one state writes it.
#[derive(SpecStruct)]
pub(crate) struct GenState {
    out: Option<Vec<String>>,
    env: BTreeMap<String, Deferred<String>>,
    #[spec(parse = parse_variants, ty = ParamType::map(GenVariant::keyed_param_type()))]
    variants: Option<BTreeMap<String, GenVariant>>,
}

/// One entry of `test.gen.variants`.
#[derive(SpecStruct)]
struct GenVariant {
    out: Option<Vec<String>>,
    env: BTreeMap<String, Deferred<String>>,
}

/// `env` as written: the driver that runs the tests is the one whose
/// references heph substitutes.
pub(crate) fn as_written(
    env: BTreeMap<String, Deferred<String>>,
) -> impl Iterator<Item = (String, String)> {
    env.into_iter().map(|(k, v)| (k, v.raw().to_string()))
}

fn parse_variants(v: &Value) -> anyhow::Result<Option<BTreeMap<String, GenVariant>>> {
    ordered_map(v, "{variant: {out, env}}", GenVariant::from_spec_value).map(Some)
}

/// What one `test_gen` target writes, and the environment it adds to `test`'s.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct GenRun {
    pub(crate) env: BTreeMap<String, String>,
    /// Sorted, without duplicates, never empty.
    pub(crate) out: Vec<OutPattern>,
}

impl GenRun {
    /// The directories the patterns name before their first wildcard: a first
    /// file needs them to exist, and nothing else creates them.
    pub(crate) fn dirs(&self) -> BTreeSet<String> {
        let mut dirs: BTreeSet<String> = self.out.iter().map(OutPattern::literal_dir).collect();
        dirs.remove("");
        dirs
    }

    /// What the target writes and which variables it sets: how someone who
    /// forgot `env` finds out.
    pub(crate) fn description(&self) -> String {
        let out: Vec<&str> = self.out.iter().map(|p| p.text.as_str()).collect();
        let env: Vec<&str> = self.env.keys().map(String::as_str).collect();
        let env = if env.is_empty() {
            "none".to_string()
        } else {
            env.join(", ")
        };
        format!("writes {}; gen.env: {env}", out.join(", "))
    }
}

/// A package's `gen`, merged and checked.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Gen {
    /// `gen.out`: every variant writes the same files, so one bare target.
    Shared(GenRun),
    /// `gen.variants`: one target per variant.
    PerVariant(BTreeMap<String, GenRun>),
}

impl Gen {
    fn patterns(&self) -> impl Iterator<Item = &OutPattern> {
        let runs: Vec<&GenRun> = match self {
            Self::Shared(run) => vec![run],
            Self::PerVariant(runs) => runs.values().collect(),
        };
        runs.into_iter().flat_map(|run| &run.out)
    }
}

/// The merged `gen` of `pkg`, checked as far as it can be without its variants
/// ([`pick_variant`]) and the packages below ([`refuse_overlap_below`]).
/// `heph_prefixes` start the names of heph's own directories, which heph tells
/// a plugin.
///
/// `None` when the package has no `test_gen`: no `gen`, `test = False`, or only
/// `recursive` states that set `env` for the packages that do declare files. In
/// those, a variant without `out` is such a default too, and is left out.
pub(crate) fn gen_of(
    states: &[State],
    pkg: &str,
    heph_prefixes: &[String],
) -> anyhow::Result<Option<Gen>> {
    if pick_test_skip(states, pkg) {
        return Ok(None);
    }
    let mut declared = false;
    let mut only_defaults = true;
    let mut env = BTreeMap::new();
    let mut out: Option<Patterns> = None;
    let mut variants: Option<BTreeMap<String, Declared>> = None;
    for state in applicable_states(states, pkg, "test") {
        let Some(Value::Map(test)) = state.state.get("test") else {
            continue;
        };
        let Some(value) = test.get("gen") else {
            continue;
        };
        declared = true;
        only_defaults &= matches!(state.state.get("recursive"), Some(Value::Bool(true)));
        let mut merge = || -> anyhow::Result<()> {
            let written = GenState::from_spec_value(value)?;
            env.extend(as_written(written.env));
            if let Some(raw) = written.out {
                extend_out(out.get_or_insert_default(), &raw, "gen.out", heph_prefixes)?;
            }
            if let Some(entries) = written.variants {
                let variants = variants.get_or_insert_default();
                for (name, written) in entries {
                    let at = format!("gen.variants.{name}.out");
                    let (env, out) = variants.entry(name).or_default();
                    env.extend(as_written(written.env));
                    if let Some(raw) = written.out {
                        extend_out(out, &raw, &at, heph_prefixes)?;
                    }
                }
            }
            Ok(())
        };
        merge().with_context(|| {
            format!(
                "`test.gen` in the go provider_state of //{}",
                state.package.as_str()
            )
        })?;
    }
    if !declared {
        return Ok(None);
    }
    settle(env, out, variants, only_defaults)
        .with_context(|| format!("`test.gen` in the go provider_state of //{pkg}"))
}

/// Patterns by their normalized text, so one written twice is one.
type Patterns = BTreeMap<String, OutPattern>;

/// The `env` and `out` one variant has so far.
type Declared = (BTreeMap<String, String>, Patterns);

fn settle(
    env: BTreeMap<String, String>,
    out: Option<Patterns>,
    variants: Option<BTreeMap<String, Declared>>,
    only_defaults: bool,
) -> anyhow::Result<Option<Gen>> {
    let run = |env, out: Patterns| GenRun {
        env,
        out: out.into_values().collect(),
    };
    match (out, variants) {
        (Some(_), Some(_)) => bail!(
            "`gen.out` and `gen.variants` are both set, so it is unclear which variant writes \
             the files in `gen.out`. Move them into the variants that write them"
        ),
        (Some(out), None) => Ok(Some(Gen::Shared(run(env, out)))),
        (None, None) if only_defaults => Ok(None),
        (None, None) => bail!(
            "nothing says which files to write. Set `gen.out`, or `gen.variants.<name>.out` if \
             the files differ per variant"
        ),
        (None, Some(mut variants)) => {
            ensure!(
                !variants.is_empty(),
                "`gen.variants` names no variant. Add one, or set `gen.out`"
            );
            if only_defaults {
                variants.retain(|_, (_, out)| !out.is_empty());
                if variants.is_empty() {
                    return Ok(None);
                }
            }
            let mut runs = BTreeMap::new();
            for (name, (own, out)) in variants {
                ensure!(
                    !out.is_empty(),
                    "`gen.variants.{name}` has no `out`, so nothing says which files it writes. \
                     Set `gen.variants.{name}.out`"
                );
                let mut env = env.clone();
                env.extend(own);
                runs.insert(name, run(env, out));
            }
            refuse_shared_dirs(&runs)?;
            Ok(Some(Gen::PerVariant(runs)))
        }
    }
}

/// Two variants whose directories are the same or nested could write the same
/// file. Case is ignored: `OSS` and `oss` are one directory on a Mac.
fn refuse_shared_dirs(runs: &BTreeMap<String, GenRun>) -> anyhow::Result<()> {
    let dirs: Vec<(&String, String)> = runs
        .iter()
        .flat_map(|(name, run)| {
            let dirs: BTreeSet<String> = run.out.iter().map(OutPattern::literal_dir).collect();
            dirs.into_iter().map(move |dir| (name, dir))
        })
        .collect();
    for (i, (a, a_dir)) in dirs.iter().enumerate() {
        for (b, b_dir) in dirs.iter().skip(i + 1).filter(|(b, _)| b != a) {
            let (x, y) = (a_dir.to_lowercase(), b_dir.to_lowercase());
            if is_below(&x, &y) || is_below(&y, &x) {
                let show = |dir: &str| match dir {
                    "" => "the package directory".to_string(),
                    dir => format!("`{dir}`"),
                };
                bail!(
                    "variant `{a}` writes to {} and variant `{b}` to {}, so both could write the \
                     same file. Give each variant its own directory, such as `testdata/{a}` and \
                     `testdata/{b}`",
                    show(a_dir),
                    show(b_dir),
                );
            }
        }
    }
    Ok(())
}

/// Whether `path` is `dir` or below it; everything is below `""`.
fn is_below(path: &str, dir: &str) -> bool {
    dir.is_empty() || path_in_prefix(path, dir)
}

fn extend_out(
    out: &mut Patterns,
    raw: &[String],
    at: &str,
    heph_prefixes: &[String],
) -> anyhow::Result<()> {
    ensure!(!raw.is_empty(), "`{at}` is empty: list the files to write");
    for raw in raw {
        let pattern =
            OutPattern::parse(raw, heph_prefixes).with_context(|| format!("`{at}`: {raw:?}"))?;
        out.insert(pattern.text.clone(), pattern);
    }
    Ok(())
}

// ---- variants ----

/// The address args `list` emits `test_gen` with, from the states alone.
///
/// A broken `gen` is listed under the bare name, and a variant the package does
/// not have under the name as written: selecting the target then reports the
/// mistake instead of leaving it out. A variant for another platform is left
/// out, as `test` is.
pub(crate) fn listed_args(
    states: &[State],
    pkg: &str,
    module_root: &str,
    heph_prefixes: &[String],
    any_variant_runs_here: bool,
) -> Vec<BTreeMap<String, String>> {
    let bare = || vec![BTreeMap::new()];
    match gen_of(states, pkg, heph_prefixes) {
        Err(_) => bare(),
        Ok(None) => Vec::new(),
        Ok(Some(Gen::Shared(_))) if any_variant_runs_here => bare(),
        Ok(Some(Gen::Shared(_))) => Vec::new(),
        Ok(Some(Gen::PerVariant(runs))) => runs
            .into_keys()
            .filter(
                |name| match variant::resolve_ancestry(name, states, module_root) {
                    Ok((f, _)) => f.is_host(),
                    Err(_) => true,
                },
            )
            .map(|name| BTreeMap::from([("v".to_string(), name)]))
            .collect(),
    }
}

/// The variant `addr` (`test_gen`, bare or `@v=NAME`) runs, and what it writes.
pub(crate) fn pick_variant(
    addr: &Addr,
    generated: &Gen,
    states: &[State],
    module_root: &str,
) -> anyhow::Result<(VariantRef, GenRun)> {
    let asked = addr.args.get("v");
    let resolve = |name: &str| {
        variant::resolve_ancestry(name, states, module_root)
            .with_context(|| format!("resolving {}", addr.format()))
    };
    let (vref, factors, run) = match generated {
        Gen::Shared(run) => match asked {
            Some(name) => {
                let (f, vref) = resolve(name)?;
                (vref, f, run)
            }
            None => {
                let all = variant::ancestry_variants_with_factors(states, module_root);
                ensure!(
                    !all.is_empty(),
                    "{} needs a go variant, and this package has none: declare one with \
                     provider_state(provider=\"go\", variants={{...}})",
                    addr.format()
                );
                let Some((vref, f)) = all.iter().find(|(_, f)| f.is_host()) else {
                    return Err(wrong_platform(addr, all.iter().map(|(_, f)| f)));
                };
                (vref.clone(), f.clone(), run)
            }
        },
        Gen::PerVariant(runs) => {
            // Every declared name first, so a mistyped one is reported whichever
            // target is asked for.
            let mut resolved = BTreeMap::new();
            for (name, run) in runs {
                let (f, vref) =
                    variant::resolve_ancestry(name, states, module_root).with_context(|| {
                        format!(
                            "`gen.variants` of //{} names the variant `{name}`",
                            addr.package.as_str()
                        )
                    })?;
                resolved.insert(name.as_str(), (vref, f, run));
            }
            match asked.and_then(|name| resolved.remove(name.as_str())) {
                Some(found) => found,
                None => {
                    if !resolved.values().any(|(_, f, _)| f.is_host()) {
                        return Err(wrong_platform(addr, resolved.values().map(|(_, f, _)| f)));
                    }
                    let why = match asked {
                        None => "`gen` is declared per variant here".to_string(),
                        Some(name) => format!("`gen.variants` does not declare `{name}`"),
                    };
                    let choices: Vec<String> = resolved
                        .iter()
                        .map(|(name, (_, f, _))| {
                            let mut one = test_gen_addr(&addr.package, name).format();
                            if !f.is_host() {
                                one.push_str(&format!(" (only on {}/{})", f.goos, f.goarch));
                            }
                            one
                        })
                        .collect();
                    bail!("{}: {why}.\nRun {}.", addr.format(), choices.join(" or "));
                }
            }
        }
    };
    if !factors.is_host() {
        return Err(wrong_platform(addr, std::iter::once(&factors)));
    }
    Ok((vref, run.clone()))
}

fn test_gen_addr(package: &PkgBuf, variant: &str) -> Addr {
    Addr::new(
        package.clone(),
        TEST_GEN.to_string(),
        BTreeMap::from([("v".to_string(), variant.to_string())]),
    )
}

fn wrong_platform<'f>(addr: &Addr, needs: impl Iterator<Item = &'f Factors>) -> anyhow::Error {
    let needs: BTreeSet<String> = needs.map(|f| format!("{}/{}", f.goos, f.goarch)).collect();
    let needs = needs.into_iter().collect::<Vec<_>>().join(" or ");
    anyhow::anyhow!(
        "{} runs {needs} binaries, and this machine is {}/{}.\nRun it on {needs}.",
        addr.format(),
        current_goos(),
        current_goarch(),
    )
}

// ---- packages below ----

/// Refuse a pattern of `run` that could write to a directory which the `gen` of
/// a package below writes to: two targets could then write one file. Only the
/// directories count, not the file names.
///
/// Reads the states of the directories the patterns can reach and of no other:
/// one directory at a time while the pattern is literal, the subtree from its
/// first wildcard on.
pub(crate) async fn refuse_overlap_below(
    addr: &Addr,
    run: &GenRun,
    states: &[State],
    executor: &dyn ProviderExecutor,
) -> anyhow::Result<()> {
    let pkg = addr.package.as_str();
    let mut single = BTreeSet::new();
    let mut subtrees = BTreeSet::new();
    for pattern in &run.out {
        let mut dir = pkg.to_string();
        for name in pattern.dirs() {
            if is_wild(name) {
                subtrees.insert(dir);
                break;
            }
            dir = join(&dir, name);
            single.insert(dir.clone());
        }
    }
    // Read each package once.
    let roots: Vec<PkgBuf> = subtrees
        .iter()
        .filter(|s| !subtrees.iter().any(|r| r != *s && is_below(s, r)))
        .map(|s| PkgBuf::from(s.as_str()))
        .collect();
    let single: Vec<PkgBuf> = single
        .iter()
        .filter(|s| !roots.iter().any(|r| is_below(s, r.as_str())))
        .map(|s| PkgBuf::from(s.as_str()))
        .collect();
    let under = try_join_all(roots.iter().map(|p| executor.states_under(p)));
    let at = try_join_all(single.iter().map(|p| executor.states_at(p)));
    let (under, at) = futures::future::try_join(under, at)
        .await
        .with_context(|| {
            format!(
                "{}: reading what the packages below declare in `gen`",
                addr.format()
            )
        })?;
    let below: Vec<State> = under
        .into_iter()
        .chain(at)
        .flatten()
        .filter(|s| s.provider == variant::GO_PROVIDER && s.package.as_str() != pkg)
        .collect();

    let declaring: BTreeSet<&str> = below
        .iter()
        .filter(|s| matches!(s.state.get("test"), Some(Value::Map(t)) if t.contains_key("gen")))
        .map(|s| s.package.as_str())
        .collect();
    for other in declaring {
        let chain: Vec<State> = states
            .iter()
            .chain(&below)
            .filter(|s| is_below(other, s.package.as_str()))
            .cloned()
            .collect();
        // One that does not parse is that package's own error to report.
        let Ok(Some(theirs)) = gen_of(&chain, other, &[]) else {
            continue;
        };
        for theirs in theirs.patterns() {
            let mut mine = run.out.iter();
            if let Some(mine) = mine.find(|mine| mine.shares_a_dir(pkg, theirs, other)) {
                bail!(
                    "{}: `{}` could write the same files as `{}`, which `gen` in //{other} \
                     declares. Use a narrower pattern in //{pkg}, for a directory that //{other} \
                     does not write to",
                    addr.format(),
                    mine.text,
                    theirs.text,
                );
            }
        }
    }
    Ok(())
}

fn join(dir: &str, name: &str) -> String {
    match (dir, name) {
        ("", path) | (path, "") => path.to_string(),
        _ => format!("{dir}/{name}"),
    }
}

// ---- patterns ----

/// One checked entry of `out`, relative to the package.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OutPattern {
    /// As written, without `./` and doubled slashes.
    text: String,
    /// As the target's `out` has it, see [`output_of`].
    output: String,
}

impl OutPattern {
    fn parse(raw: &str, heph_prefixes: &[String]) -> anyhow::Result<Self> {
        ensure!(!raw.is_empty(), "an empty pattern names no file");
        ensure!(
            !raw.contains(char::is_control),
            "a control character in a file name is not supported"
        );
        ensure!(
            !raw.contains(['{', '}']),
            "output patterns have no `{{a,b}}`, so this would match nothing. List each pattern"
        );
        ensure!(
            !raw.contains('\\'),
            "output patterns have no `\\` escape. Write a special character as `[*]`"
        );
        ensure!(
            !raw.starts_with('/'),
            "an absolute path. Write it relative to the package"
        );
        ensure!(
            !raw.split('/').any(|c| c == ".."),
            "`..` is not allowed: a package writes only its own files. Declare the pattern in the \
             package that owns them"
        );
        let names: Vec<&str> = raw
            .split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .collect();
        let text = names.join("/");
        let whole_dir = |dir: &str| {
            let dir = if dir.is_empty() {
                "testdata".to_string()
            } else {
                dir.to_string()
            };
            format!("Write `{dir}/**/*`")
        };
        ensure!(
            !raw.ends_with('/') && !raw.ends_with("/.") && !names.is_empty(),
            "that declares a whole directory as one output. {}",
            whole_dir(&text)
        );
        if let Some(dir) = text.strip_suffix("**") {
            bail!(
                "an output pattern that ends in `**` collects nothing. {}",
                whole_dir(dir.trim_end_matches('/'))
            );
        }
        let parts = names
            .iter()
            .map(|n| glob::Pattern::new(n))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| anyhow::anyhow!("not a valid pattern: {e}"))?;
        let (file, dirs) = parts.split_last().context("names no file")?;
        // The same pattern is read back as an input, in the fs plugin's dialect.
        let as_input = pluginfs::fs_pattern_of_output_glob(&text)?;
        hwalk::check_glob(&as_input).context("not a pattern heph can read files with")?;
        let output = output_of(&text)?;

        for prefix in heph_prefixes {
            let lower = prefix.to_lowercase();
            ensure!(
                !names.iter().any(|n| n.to_lowercase().starts_with(&lower)),
                "`{prefix}*` names heph's own files, which no target reads or writes"
            );
        }

        // The collector lets a directory part spelled with a leading `.` match
        // `..`, which leads out of the package. As the last part it is skipped
        // there, being a directory.
        for dir in dirs {
            ensure!(
                !dir.as_str().starts_with('.') || !dir.matches(".."),
                "`{dir}` also matches `..`, which leads out of the package. Name the directory"
            );
        }
        // Only `**` also matches no directory at all.
        if dirs.iter().all(|dir| dir.as_str() == "**") {
            for binary in [TEST_BINARY_FILE, XTEST_BINARY_FILE] {
                ensure!(
                    !matches_name(file, binary),
                    "it matches the test binary (`{binary}`), which would be written into the \
                     package. Name a directory or a file extension, such as `testdata/*.golden`"
                );
            }
            ensure!(
                !may_name_a_go_file(file.as_str()),
                "its ending could be that of the package's own Go files, which `format` and \
                 `lint` write too. Write to a directory such as `testdata`, or end it with a file \
                 extension that has no wildcard"
            );
        }
        Ok(Self { text, output })
    }

    /// The pattern as the target's `out`.
    pub(crate) fn output(&self) -> &str {
        &self.output
    }

    /// Every part but the last, which names the files.
    fn dirs(&self) -> impl Iterator<Item = &str> {
        let dirs = self.text.rsplit_once('/').map(|(dirs, _)| dirs);
        dirs.into_iter().flat_map(|dirs| dirs.split('/'))
    }

    /// The directory all matches are below, as far as the pattern spells it
    /// out; `""` for the package's own.
    fn literal_dir(&self) -> String {
        let names: Vec<&str> = self.dirs().take_while(|dir| !is_wild(dir)).collect();
        names.join("/")
    }

    /// Whether this pattern of `pkg` and `other` of `other_pkg` could write to
    /// one directory. A pattern with a wildcard directory is taken to reach
    /// everything below its literal one.
    fn shares_a_dir(&self, pkg: &str, other: &Self, other_pkg: &str) -> bool {
        let mine = join(pkg, &self.literal_dir()).to_lowercase();
        let theirs = join(other_pkg, &other.literal_dir()).to_lowercase();
        mine == theirs
            || (self.dirs().any(is_wild) && is_below(&theirs, &mine))
            || (other.dirs().any(is_wild) && is_below(&mine, &theirs))
    }
}

/// The pattern `text` as the target's `out`. A plain file name becomes a
/// pattern matching only that file: a declared file is read as an input before
/// the tests have had a chance to create it, and a pattern may match nothing.
fn output_of(text: &str) -> anyhow::Result<String> {
    if is_wild(text) {
        return Ok(text.to_string());
    }
    let name_at = text.rfind('/').map_or(0, |i| i + 1);
    // `[!]` and `[^]` are not classes of one, and `[]]` spells an escape.
    let (at, c) = text
        .char_indices()
        .rev()
        .take_while(|(i, _)| *i >= name_at)
        .find(|(_, c)| c.is_alphanumeric())
        .context("a file name without a letter or a digit is not supported")?;
    let (before, rest) = text.split_at(at);
    let after = rest.strip_prefix(c).unwrap_or_default();
    Ok(format!("{before}[{c}]{after}"))
}

const WILDCARDS: [char; 3] = ['*', '?', '['];

fn is_wild(name: &str) -> bool {
    name.contains(WILDCARDS)
}

/// Whether `pattern` matches `name`, also when their case differs: a Mac's
/// filesystem ignores case.
///
/// Both ways of matching are needed. Without case, `glob` also widens what a
/// negated class excludes, so `[!A-Z]` would not match the `t` it does match.
fn matches_name(pattern: &glob::Pattern, name: &str) -> bool {
    let ignore_case = glob::MatchOptions {
        case_sensitive: false,
        ..Default::default()
    };
    pattern.matches(name) || pattern.matches_with(name, ignore_case)
}

/// Whether the file part `name` of a pattern could match a `.go` file, going by
/// the text after its last wildcard. That can refuse a pattern that matches
/// none (`*.[ch]`), and never misses one that does.
fn may_name_a_go_file(name: &str) -> bool {
    let name = name.to_lowercase();
    if !is_wild(&name) {
        return name.ends_with(".go");
    }
    let end = name.rsplit(['*', '?', ']']).next().unwrap_or_default();
    end.ends_with(".go") || ".go".ends_with(end)
}

#[cfg(test)]
mod tests;
