//! Go build *variants*: named bundles of toolchain factors declared via
//! `provider_state(provider="go", variants={...})`.
//!
//! # Scoping: the module, not the repo
//!
//! Variants belong to a Go **module** (the `go.mod` directory). The *universe* of
//! a module is every variant declared anywhere in that module's package subtree.
//! Two resolution modes:
//!
//! - **Binary / entry targets** (`@v=NAME`, no `vp`): resolve by **ancestry**,
//!   walking the target package up to (and including) its module root. The
//!   closest declaration wins. Repo-level declarations *above* the module root do
//!   not apply. See [`resolve_ancestry`].
//! - **Library / dependency targets** (`@v=NAME,vp=PKG`): resolve `(name, vp)`
//!   against the module **universe**. `vp` pins the declaring package, so the same
//!   name declared at different levels stays unambiguous. See [`resolve_in_universe`].
//!
//! A binary puts the `{name, vp}` it resolved (`vp` = the winning declaring
//! package) on every dependency address, so libs re-resolve to the *same*
//! factors whatever subtree they live in. The universe is module-wide, so a
//! variant declared at a sibling package is still found.
//!
//! # Inheritance
//!
//! A variant may carry `inherit = "OTHER"` to start from another variant in the
//! **same `variants` map** and override selected fields (list fields replace, not
//! append). `goos`/`goarch` may be omitted when inherited. Cycles are rejected.

use crate::plugingo::factors::{BuildMode, Factors, VariantRef, debug_from_args, race_from_args};
use crate::plugingo::pkg_analysis::path_in_prefix;
use crate::plugingo::provider::state_option;
use anyhow::{Context, bail};
use hcore::htvalue::Value;
use hcore::htvalue::signature::ParamType;
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::driver::Deferred;
use hplugin::htspec::{FromSpecValue, SpecStruct};
use hplugin::provider::{ProviderExecutor, State};
use std::collections::BTreeMap;

/// The go provider name, used to filter states fetched via the executor (which
/// returns states for all providers).
pub(crate) const GO_PROVIDER: &str = "go";

/// A variant definition before inheritance is applied: every factor is optional
/// (an omitted field inherits from `inherit`, if any), plus the optional parent
/// reference.
#[derive(SpecStruct)]
pub(crate) struct RawVariant {
    #[spec(parse = present::<String>, ty = ParamType::String)]
    goos: Option<String>,
    #[spec(parse = present::<String>, ty = ParamType::String)]
    goarch: Option<String>,
    #[spec(parse = present::<Vec<String>>)]
    tags: Option<Vec<String>>,
    #[spec(parse = present::<Vec<String>>)]
    goexperiment: Option<Vec<String>>,
    #[spec(parse = present::<Vec<String>>)]
    gcflags: Option<Vec<String>>,
    #[spec(parse = present::<Vec<Deferred<String>>>)]
    ldflags: Option<Vec<Deferred<String>>>,
    #[spec(parse = parse_buildmode, ty = BuildMode::param_type())]
    buildmode: Option<BuildMode>,
    #[spec(parse = present::<String>, ty = ParamType::String)]
    inherit: Option<String>,
}

/// A key that is written is set, whatever its value: `tags = None` is an empty
/// list, which replaces the inherited one. A plain `Option` would inherit it.
fn present<T: FromSpecValue>(v: &Value) -> anyhow::Result<Option<T>> {
    T::from_spec_value(v).map(Some)
}

/// A variant refuses the `""` that a `go_compile` spec takes for `exe`.
fn parse_buildmode(v: &Value) -> anyhow::Result<Option<BuildMode>> {
    if String::from_spec_value(v)?.is_empty() {
        bail!(
            "unknown `buildmode` `` (allowed: {})",
            BuildMode::NAMES.join(", ")
        );
    }
    present(v)
}

/// Whether `pkg` lies within the module rooted at `module_root` (i.e. is the root
/// itself or a descendant). `module_root == ""` (a root `go.mod`) contains
/// everything.
fn under_module_root(pkg: &str, module_root: &str) -> bool {
    module_root.is_empty() || path_in_prefix(pkg, module_root)
}

/// Parse a state's `variants` provider_state map into raw (pre-inheritance) defs.
/// Returns an empty map if the state declares no variants.
fn raw_variants(state: &State) -> anyhow::Result<BTreeMap<String, RawVariant>> {
    let Some(variants_val) = state.state.get("variants") else {
        return Ok(BTreeMap::new());
    };
    let Value::Map(variants) = variants_val else {
        bail!("go provider_state `variants` must be a map, got: {variants_val:?}");
    };
    variants
        .iter()
        .map(|(name, v)| {
            let raw =
                RawVariant::from_spec_value(v).with_context(|| format!("go variant `{name}`"))?;
            Ok((name.clone(), raw))
        })
        .collect::<anyhow::Result<_>>()
        .with_context(|| state_option(state, "variants"))
}

/// Resolve `name` within a single raw map, applying inheritance. `inherit`
/// references another variant in the *same* map. `visiting` carries the active
/// chain for cycle detection.
fn resolve_in_map(
    name: &str,
    raw: &BTreeMap<String, RawVariant>,
    visiting: &mut Vec<String>,
) -> anyhow::Result<Factors> {
    if visiting.iter().any(|n| n == name) {
        visiting.push(name.to_string());
        bail!("go variant inheritance cycle: {}", visiting.join(" -> "));
    }
    let def = raw
        .get(name)
        .ok_or_else(|| anyhow::anyhow!("go variant `{name}` is not defined"))?;

    let mut f = match &def.inherit {
        Some(parent) => {
            visiting.push(name.to_string());
            let base = resolve_in_map(parent, raw, visiting).with_context(|| {
                format!("resolving go variant `{name}`'s `inherit = \"{parent}\"`")
            })?;
            visiting.pop();
            base
        }
        None => Factors::default(),
    };

    // Declared fields overlay the (possibly inherited) base. List fields replace.
    if let Some(v) = &def.goos {
        f.goos = v.clone();
    }
    if let Some(v) = &def.goarch {
        f.goarch = v.clone();
    }
    if let Some(v) = &def.tags {
        f.build_tags = v.clone();
        f.build_tags.sort();
    }
    if let Some(v) = &def.goexperiment {
        f.goexperiment = v.clone();
        f.goexperiment.sort();
    }
    if let Some(v) = &def.gcflags {
        f.gcflags = v.clone();
    }
    if let Some(v) = &def.ldflags {
        f.ldflags = v.iter().map(|flag| flag.raw().to_string()).collect();
    }
    if let Some(v) = def.buildmode {
        f.buildmode = v;
    }

    if f.goos.is_empty() || f.goarch.is_empty() {
        bail!(
            "go variant `{name}`: `goos` and `goarch` are required \
             (declare them, or inherit from a variant that does)"
        );
    }
    Ok(f)
}

/// Look up `name` in a single state's variants (with inheritance), or `None` if
/// the state doesn't declare it.
fn variant_in_state(state: &State, name: &str) -> anyhow::Result<Option<Factors>> {
    let raw = raw_variants(state)?;
    if !raw.contains_key(name) {
        return Ok(None);
    }
    Ok(Some(resolve_in_map(name, &raw, &mut Vec::new())?))
}

/// Every variant name declared across `states` (deduped, sorted), for `list`
/// enumeration and "available: [...]" errors.
pub fn defined_variant_names(states: &[State]) -> Vec<String> {
    let mut names = std::collections::BTreeSet::new();
    for s in states {
        if let Ok(raw) = raw_variants(s) {
            names.extend(raw.into_keys());
        }
    }
    names.into_iter().collect()
}

/// The `(VariantRef, Factors)` pairs applicable to a **binary/entry** target: one
/// per variant name declared in the module-bounded ancestry, pinned to its
/// closest declaring package, with its resolved factors. `states` is the target
/// package's ancestry. Callers map away the `Factors` when they only need the
/// refs; those that must inspect factors (e.g. filter `test` targets to the host
/// `goos`/`goarch`) keep them.
///
/// A variant whose resolution fails is left out, as [`resolve_ancestry`] would
/// fail it; an in-module state whose `variants` do not parse fails every name,
/// so the result is then empty.
pub fn ancestry_variants_with_factors(
    states: &[State],
    module_root: &str,
) -> Vec<(VariantRef, Factors)> {
    // Parse each in-module state once, rather than once per variant name.
    let Ok(parsed) = in_module(states, module_root)
        .map(|s| raw_variants(s).map(|raw| (s, raw)))
        .collect::<anyhow::Result<Vec<_>>>()
    else {
        return Vec::new();
    };
    let names: std::collections::BTreeSet<&String> =
        parsed.iter().flat_map(|(_, raw)| raw.keys()).collect();
    names
        .into_iter()
        .filter_map(|name| {
            let declared = parsed.iter().map(|(s, raw)| Ok((*s, raw)));
            let (s, f) = deepest_declaring(name, declared).ok().flatten()?;
            Some((VariantRef::new(name.as_str(), s.package.as_str()), f))
        })
        .collect()
}

/// The states of `states` that lie within the module rooted at `module_root`.
fn in_module<'s>(states: &'s [State], module_root: &str) -> impl Iterator<Item = &'s State> {
    states
        .iter()
        .filter(move |s| under_module_root(s.package.as_str(), module_root))
}

/// The closest (deepest) state declaring `name`, with its resolved factors.
/// `declared` yields each candidate state with its parsed `variants`, in
/// ancestry order. At equal depth the first declaration wins. The first error,
/// in that order, is returned: a parse error, or a declaration of `name` that
/// does not resolve, even one a deeper declaration would have overridden.
fn deepest_declaring<'s, R: std::borrow::Borrow<BTreeMap<String, RawVariant>>>(
    name: &str,
    declared: impl IntoIterator<Item = anyhow::Result<(&'s State, R)>>,
) -> anyhow::Result<Option<(&'s State, Factors)>> {
    let mut best: Option<(&State, Factors)> = None;
    for entry in declared {
        let (s, raw) = entry?;
        let raw = raw.borrow();
        if !raw.contains_key(name) {
            continue;
        }
        let f = resolve_in_map(name, raw, &mut Vec::new())?;
        let deeper = match &best {
            Some((bs, _)) => s.package.as_str().len() > bs.package.as_str().len(),
            None => true,
        };
        if deeper {
            best = Some((s, f));
        }
    }
    Ok(best)
}

/// The full module **universe** as `(VariantRef, Factors)` pairs: every variant
/// declared anywhere in the module, keyed by `(name, declaring-pkg)`. `states`
/// are all provider states in the module subtree ([`ProviderExecutor::states_under`]).
/// A variant that fails to resolve (bad inheritance, missing goos) is a hard
/// error, so that a broken declaration is not silently dropped.
pub fn build_universe(states: &[State]) -> anyhow::Result<Vec<(VariantRef, Factors)>> {
    let mut out = Vec::new();
    for s in states {
        if s.provider != GO_PROVIDER {
            continue;
        }
        let raw = raw_variants(s)?;
        for name in raw.keys() {
            let f = resolve_in_map(name, &raw, &mut Vec::new())
                .with_context(|| format!("in package `{}`", s.package.as_str()))?;
            out.push((VariantRef::new(name.clone(), s.package.as_str()), f));
        }
    }
    Ok(out)
}

/// The `VariantRef`s of a module **universe**: every `(name, declaring-pkg)`
/// declared across `states` (a module subtree, from `states_under`). For `list`
/// of library targets, so a variant declared at a sibling package is enumerated.
pub fn universe_variants(states: &[State]) -> anyhow::Result<Vec<VariantRef>> {
    Ok(build_universe(states)?
        .into_iter()
        .map(|(vref, _)| vref)
        .collect())
}

/// Resolve a **binary/entry** target's variant: the closest (deepest) ancestor
/// package that declares `name`, bounded at `module_root` (declarations above the
/// module root are ignored). `states` is the target package's ancestry.
pub fn resolve_ancestry(
    name: &str,
    states: &[State],
    module_root: &str,
) -> anyhow::Result<(Factors, VariantRef)> {
    let declared = in_module(states, module_root).map(|s| raw_variants(s).map(|raw| (s, raw)));
    match deepest_declaring(name, declared)? {
        Some((s, f)) => Ok((f, VariantRef::new(name, s.package.as_str()))),
        None => bail!(
            "no go variant `{name}` is declared for this package or any ancestor \
             within its module (available: [{}]); declare it with \
             provider_state(provider=\"go\", variants={{\"{name}\": {{...}}}})",
            defined_variant_names(states).join(", ")
        ),
    }
}

/// Resolve a **library** target's variant: the exact `(name, vp)` entry.
/// `universe` comes from [`build_universe`], over the module's states or `vp`'s
/// alone.
pub fn resolve_in_universe(
    vref: &VariantRef,
    universe: &[(VariantRef, Factors)],
) -> anyhow::Result<Factors> {
    universe
        .iter()
        .find(|(v, _)| v.name == vref.name && v.pkg == vref.pkg)
        .map(|(_, f)| f.clone())
        .ok_or_else(|| {
            anyhow::anyhow!(
                "go variant `{}` is not declared at package `{}` (pinned via the `vp` addr arg)",
                vref.name,
                vref.pkg
            )
        })
}

/// Resolve the variant for any variant-parameterized target address.
///
/// - **library / dependency** address (`v` + `vp`): exact `(name, vp)` lookup in
///   what `vp` itself declares (its state in `req_states`, else fetched via
///   `executor.states_at(vp)`). Nothing else in the module is read.
/// - **binary / entry** address (`v` only): closest-ancestor lookup, module-bounded.
/// - no `v`: hard error, because there is no implicit default variant.
///
/// `module_root` is the target's `go.mod` package (workspace-relative).
/// `vp_same_module` says whether the addr's `vp` (if any) names a package in the
/// target's *own* go module. The caller finds out from the nearest `go.mod`: a
/// path-prefix test is not enough, because a `vp` can match the prefix and still
/// be inside a *nested* submodule. Only an in-module `vp` is honored. A foreign
/// one (the pin of a cross-module dependency) is ignored, so that the variant
/// declaration of its module does not apply here.
pub async fn resolve(
    addr: &Addr,
    req_states: &[State],
    module_root: &str,
    executor: &dyn ProviderExecutor,
    vp_same_module: bool,
) -> anyhow::Result<(Factors, VariantRef)> {
    let Some(name) = addr.args.get("v") else {
        bail!(
            "go target `:{}` requires a variant: specify `@v=NAME` (available: [{}])",
            addr.name,
            defined_variant_names(req_states).join(", ")
        );
    };
    // Race is orthogonal to the variant: it comes off the addr, not the
    // `variants` declaration, and overlays whichever factor set resolves below.
    let race = race_from_args(&addr.args)?;
    // So is the debug tree: the same variant, with every compile at `-N -l`
    // and every link keeping DWARF (`Factors::apply_debug_tree`). Folded into
    // `gcflags`/`ldflags` here, once, so no spec builder needs to know about
    // it and the def hash of each archive carries the flags it was built with.
    let debug = debug_from_args(&addr.args)?;
    let apply_coordinate = |(mut f, v): (Factors, VariantRef)| -> (Factors, VariantRef) {
        if debug {
            f.apply_debug_tree();
        }
        let v = v.with_debug(debug);
        f.race = race;
        // Resolve the effective buildmode once, here, rather than at each of the
        // places that consume it: a linux race build cannot be PIE (see
        // `BuildMode::for_race`). The compile's `-shared` and the link's
        // `-buildmode=` then come from one value and cannot differ. The override
        // is also in the def hash, so a race archive is never confused with a
        // `pie` one.
        f.buildmode = f.buildmode.for_race(&f.goos, race);
        (f, v.with_race(race))
    };

    match addr.args.get("vp") {
        // Only honor `vp` when it lies within the target's OWN go module. The
        // variant universe is bounded to the module: a `vp` set by a consumer in
        // a *different* module (a cross-module dependency) must not bring in the
        // variant declaration of that module. Resolve the name by ancestry within
        // this module instead: the dep declares its own variant of that name, or
        // the name is undeclared here.
        Some(vp) if vp_same_module => {
            let vref = VariantRef::new(name.clone(), vp.clone());
            // Fast path: a `vp` already in the target's ancestry (`req_states`)
            // needs no fetch. This is common for a variant declared at the module
            // root.
            if let Some(f) = req_states
                .iter()
                .filter(|s| s.package.as_str() == vp)
                .find_map(|s| variant_in_state(s, name).transpose())
                .transpose()?
            {
                return Ok(apply_coordinate((f, vref)));
            }
            // Otherwise fetch `vp`'s own declaration: a sibling of the target, or
            // any user package for std, is outside `req_states`. `states_at`,
            // not `states_under`: every Go target depends on std, so a subtree
            // walk here would evaluate each BUILD file below `vp` on every run,
            // and fail on a broken one.
            let vp_states = executor
                .states_at(&PkgBuf::from(vp.as_str()))
                .await
                .with_context(|| format!("fetching variant declaration at `{vp}`"))?;
            let universe = build_universe(&vp_states)?;
            let f = resolve_in_universe(&vref, &universe)?;
            Ok(apply_coordinate((f, vref)))
        }
        // No `vp`, or a `vp` outside this module: resolve by module-bounded ancestry.
        _ => resolve_ancestry(name, req_states, module_root).map(apply_coordinate),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;
    use hplugin::htspec::KeyedType as _;
    use std::collections::HashMap;

    fn variant_val(fields: &[(&str, Value)]) -> Value {
        Value::Map(
            fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    fn go_state(pkg: &str, variants: &[(&str, Value)]) -> State {
        let variants_map: HashMap<String, Value> = variants
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        State {
            package: PkgBuf::from(pkg),
            provider: GO_PROVIDER.to_string(),
            state: HashMap::from([("variants".to_string(), Value::Map(variants_map))]),
        }
    }

    fn s(x: &str) -> Value {
        Value::String(x.into())
    }

    fn list(xs: &[&str]) -> Value {
        Value::List(xs.iter().map(|x| Value::String((*x).into())).collect())
    }

    fn linux_amd64() -> Value {
        variant_val(&[("goos", s("linux")), ("goarch", s("amd64"))])
    }

    #[test]
    fn parse_requires_goos_goarch() {
        let raw = go_state("", &[("v", variant_val(&[("goos", s("linux"))]))]);
        let err = variant_in_state(&raw, "v").unwrap_err();
        assert!(err.to_string().contains("required"), "{err}");
    }

    #[test]
    fn parse_rejects_unknown_key() {
        let st = go_state(
            "app",
            &[(
                "v",
                variant_val(&[
                    ("goos", s("linux")),
                    ("goarch", s("amd64")),
                    ("bogus", s("x")),
                ]),
            )],
        );
        let err = variant_in_state(&st, "v").unwrap_err();
        let err = format!("{err:#}");
        let want = "`variants` in the go provider_state of //app: \
                    go variant `v`: unknown option `bogus`";
        assert!(err.contains(want), "{err}");
    }

    /// A null list is an empty one, which replaces the inherited list: reading
    /// it as "not set" would build other flags under another key.
    #[test]
    fn a_null_list_replaces_the_inherited_one() {
        let lists = ["tags", "goexperiment", "gcflags", "ldflags"];
        let mut base = vec![("goos", s("linux")), ("goarch", s("amd64"))];
        base.extend(lists.map(|k| (k, list(&["x"]))));
        let mut child = vec![("inherit", s("base"))];
        child.extend(lists.map(|k| (k, Value::Null())));
        let st = go_state(
            "",
            &[("base", variant_val(&base)), ("child", variant_val(&child))],
        );
        let lists_of = |name| {
            let f = variant_in_state(&st, name).unwrap().unwrap();
            [f.build_tags, f.goexperiment, f.gcflags, f.ldflags]
        };
        assert_eq!(lists_of("base"), [["x"]; 4]);
        assert_eq!(lists_of("child"), [const { Vec::<String>::new() }; 4]);
    }

    /// `go.link` resolves references in its flags, so they reach it as written.
    /// The drivers that read the other lists refuse them, and so does a variant.
    #[test]
    fn only_ldflags_takes_a_reference() {
        let flag = "main.v=${read://pkg:version}";
        let with = |key| {
            let mut fields = vec![("goos", s("linux")), ("goarch", s("amd64"))];
            fields.push((key, list(&["-X", flag])));
            variant_in_state(&go_state("", &[("v", variant_val(&fields))]), "v")
        };
        assert_eq!(with("ldflags").unwrap().unwrap().ldflags, ["-X", flag]);
        for key in ["tags", "goexperiment", "gcflags"] {
            let err = format!("{:#}", with(key).unwrap_err());
            assert!(
                err.contains(&format!("go variant `v`: parse `{key}`")),
                "{err}"
            );
            assert!(err.contains("deferred value reference"), "{err}");
        }
    }

    #[test]
    fn a_null_string_and_an_empty_buildmode_are_refused() {
        for (key, value) in [
            ("goos", Value::Null()),
            ("goarch", Value::Null()),
            ("inherit", Value::Null()),
            ("buildmode", Value::Null()),
            ("buildmode", s("")),
        ] {
            let mut fields = HashMap::from([
                ("goos".to_string(), s("linux")),
                ("goarch".to_string(), s("amd64")),
            ]);
            fields.insert(key.to_string(), value.clone());
            let st = go_state("", &[("v", Value::Map(fields))]);
            let err = format!("{:#}", variant_in_state(&st, "v").unwrap_err());
            assert!(
                err.contains(&format!("go variant `v`: parse `{key}`")),
                "{err}"
            );
            let ty = RawVariant::keyed_param_type();
            let written = variant_val(&[(key, value)]);
            assert!(!ty.matches(&written), "the editor flags `{key}` too");
        }
    }

    #[test]
    fn parse_full_variant() {
        let st = go_state(
            "",
            &[(
                "release",
                variant_val(&[
                    ("goos", s("linux")),
                    ("goarch", s("arm64")),
                    ("tags", list(&["b", "a"])),
                    ("goexperiment", list(&["arenas"])),
                    ("gcflags", list(&["-l", "-N"])),
                    ("ldflags", list(&["-s", "-w"])),
                ]),
            )],
        );
        let f = variant_in_state(&st, "release").unwrap().unwrap();
        assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("linux", "arm64"));
        assert_eq!(f.build_tags, vec!["a", "b"]); // sorted
        assert_eq!(f.goexperiment, vec!["arenas"]);
        assert_eq!(f.gcflags, vec!["-l", "-N"]); // order preserved
        assert_eq!(f.ldflags, vec!["-s", "-w"]);
    }

    #[test]
    fn buildmode_defaults_to_exe() {
        let st = go_state("", &[("v", linux_amd64())]);
        let f = variant_in_state(&st, "v").unwrap().unwrap();
        assert_eq!(
            f.buildmode,
            BuildMode::Exe,
            "an undeclared buildmode must match plain `go build`, not PIE"
        );
    }

    #[test]
    fn buildmode_pie_is_parsed() {
        let st = go_state(
            "",
            &[(
                "v",
                variant_val(&[
                    ("goos", s("linux")),
                    ("goarch", s("amd64")),
                    ("buildmode", s("pie")),
                ]),
            )],
        );
        let f = variant_in_state(&st, "v").unwrap().unwrap();
        assert_eq!(f.buildmode, BuildMode::Pie);
    }

    // If an unrecognized buildmode fell back to the default, the linkage of the
    // shipped binary would change without a message.
    #[test]
    fn buildmode_unknown_value_errors() {
        let st = go_state(
            "",
            &[(
                "v",
                variant_val(&[
                    ("goos", s("linux")),
                    ("goarch", s("amd64")),
                    ("buildmode", s("c-shared")),
                ]),
            )],
        );
        let err = variant_in_state(&st, "v").unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("unknown `buildmode` `c-shared`"), "{msg}");
        assert!(
            msg.contains("exe, pie"),
            "must list the allowed modes: {msg}"
        );
    }

    #[test]
    fn buildmode_is_inherited_and_overridable() {
        let st = go_state(
            "",
            &[
                (
                    "base",
                    variant_val(&[
                        ("goos", s("linux")),
                        ("goarch", s("amd64")),
                        ("buildmode", s("pie")),
                    ]),
                ),
                ("child", variant_val(&[("inherit", s("base"))])),
                (
                    "child_exe",
                    variant_val(&[("inherit", s("base")), ("buildmode", s("exe"))]),
                ),
            ],
        );
        assert_eq!(
            variant_in_state(&st, "child").unwrap().unwrap().buildmode,
            BuildMode::Pie
        );
        assert_eq!(
            variant_in_state(&st, "child_exe")
                .unwrap()
                .unwrap()
                .buildmode,
            BuildMode::Exe
        );
    }

    #[test]
    fn inherit_overlays_declared_fields() {
        let st = go_state(
            "",
            &[
                (
                    "base",
                    variant_val(&[
                        ("goos", s("linux")),
                        ("goarch", s("amd64")),
                        ("tags", list(&["base"])),
                        ("ldflags", list(&["-s"])),
                    ]),
                ),
                (
                    "release",
                    // inherits base's goos/goarch/ldflags, overrides tags (replace).
                    variant_val(&[("inherit", s("base")), ("tags", list(&["prod"]))]),
                ),
            ],
        );
        let f = variant_in_state(&st, "release").unwrap().unwrap();
        assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("linux", "amd64"));
        assert_eq!(f.ldflags, vec!["-s"]); // inherited
        assert_eq!(f.build_tags, vec!["prod"]); // replaced, not appended
    }

    #[test]
    fn inherit_cycle_errors() {
        let st = go_state(
            "",
            &[
                ("a", variant_val(&[("inherit", s("b"))])),
                ("b", variant_val(&[("inherit", s("a"))])),
            ],
        );
        let err = variant_in_state(&st, "a").unwrap_err();
        assert!(format!("{err:#}").contains("inheritance cycle"), "{err:#}");
    }

    #[test]
    fn resolve_ancestry_picks_closest_within_module() {
        // The repo root declares `release` as linux, and the module root `app`
        // declares it as darwin. A binary in `app` must get the module's. The
        // repo-root one (above the module) must be ignored.
        let states = vec![
            go_state("", &[("release", linux_amd64())]),
            go_state(
                "app",
                &[(
                    "release",
                    variant_val(&[("goos", s("darwin")), ("goarch", s("arm64"))]),
                )],
            ),
        ];
        let (f, vref) = resolve_ancestry("release", &states, "app").unwrap();
        assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("darwin", "arm64"));
        assert_eq!(vref.pkg, "app");
    }

    #[test]
    fn resolve_ancestry_ignores_declarations_above_module_root() {
        // release is only at the repo root, which is ABOVE the module root `app`.
        let states = vec![go_state("", &[("release", linux_amd64())])];
        let err = resolve_ancestry("release", &states, "app").unwrap_err();
        assert!(err.to_string().contains("no go variant `release`"), "{err}");
    }

    fn darwin_arm64() -> Value {
        variant_val(&[("goos", s("darwin")), ("goarch", s("arm64"))])
    }

    fn unparseable_state(pkg: &str) -> State {
        State {
            package: PkgBuf::from(pkg),
            provider: GO_PROVIDER.to_string(),
            state: HashMap::from([("variants".to_string(), s("not a map"))]),
        }
    }

    /// `(name, declaring pkg, goos)` of each ancestry variant.
    fn ancestry_summary(states: &[State], module_root: &str) -> Vec<(String, String, String)> {
        ancestry_variants_with_factors(states, module_root)
            .into_iter()
            .map(|(v, f)| (v.name, v.pkg, f.goos))
            .collect()
    }

    #[test]
    fn ancestry_variants_pin_each_name_to_its_deepest_declaration() {
        // `release` overlaps (module root and below); `dev` only at the root;
        // the repo root (above the module) is ignored entirely.
        let states = vec![
            go_state("", &[("above", linux_amd64())]),
            go_state("app", &[("release", linux_amd64()), ("dev", linux_amd64())]),
            go_state("app/cmd", &[("release", darwin_arm64())]),
        ];
        assert_eq!(
            ancestry_summary(&states, "app"),
            vec![
                ("dev".into(), "app".into(), "linux".into()),
                ("release".into(), "app/cmd".into(), "darwin".into()),
            ]
        );
    }

    #[test]
    fn ancestry_tie_at_equal_depth_keeps_the_first_declaration() {
        let states = vec![
            go_state("app", &[("release", linux_amd64())]),
            go_state("app", &[("release", darwin_arm64())]),
        ];
        assert_eq!(
            ancestry_summary(&states, "app"),
            vec![("release".into(), "app".into(), "linux".into())]
        );
        let (f, _) = resolve_ancestry("release", &states, "app").unwrap();
        assert_eq!(f.goos, "linux");
    }

    #[test]
    fn ancestry_drops_only_the_broken_variant() {
        // A shallow `release` missing goarch fails `release` even though a
        // deeper declaration would override it; `dev` still resolves.
        let states = vec![
            go_state(
                "app",
                &[
                    ("release", variant_val(&[("goos", s("linux"))])),
                    ("dev", linux_amd64()),
                ],
            ),
            go_state("app/cmd", &[("release", darwin_arm64())]),
        ];
        assert_eq!(
            ancestry_summary(&states, "app"),
            vec![("dev".into(), "app".into(), "linux".into())]
        );
        let err = resolve_ancestry("release", &states, "app").unwrap_err();
        assert!(err.to_string().contains("required"), "{err}");
    }

    #[test]
    fn ancestry_unparseable_in_module_state_fails_every_name() {
        let states = vec![
            go_state("app", &[("release", linux_amd64())]),
            unparseable_state("app/cmd"),
        ];
        assert!(ancestry_variants_with_factors(&states, "app").is_empty());
        let err = resolve_ancestry("release", &states, "app").unwrap_err();
        assert!(err.to_string().contains("must be a map"), "{err}");

        // Above the module root, the same state is never parsed.
        let states = vec![
            unparseable_state(""),
            go_state("app", &[("release", linux_amd64())]),
        ];
        assert_eq!(
            ancestry_summary(&states, "app"),
            vec![("release".into(), "app".into(), "linux".into())]
        );
    }

    #[test]
    fn resolve_ancestry_reports_the_first_failure_in_ancestry_order() {
        // A broken `release` at `app` comes before the unparseable `app/cmd`:
        // the error is the declaration's, not the parse failure's.
        let states = vec![
            go_state("app", &[("release", variant_val(&[("goos", s("linux"))]))]),
            unparseable_state("app/cmd"),
        ];
        let err = resolve_ancestry("release", &states, "app").unwrap_err();
        assert!(err.to_string().contains("required"), "{err}");

        // Reversed order: the parse failure comes first.
        let states = vec![
            unparseable_state("app"),
            go_state(
                "app/cmd",
                &[("release", variant_val(&[("goos", s("linux"))]))],
            ),
        ];
        let err = resolve_ancestry("release", &states, "app").unwrap_err();
        assert!(err.to_string().contains("must be a map"), "{err}");
    }

    #[test]
    fn universe_disambiguates_same_name_by_vp() {
        // `release` at two packages with different factors: the universe keeps
        // both, keyed by declaring package.
        let module_states = vec![
            go_state("app", &[("release", linux_amd64())]),
            go_state(
                "app/cmd",
                &[(
                    "release",
                    variant_val(&[("goos", s("darwin")), ("goarch", s("arm64"))]),
                )],
            ),
        ];
        let universe = build_universe(&module_states).unwrap();
        let at_app = resolve_in_universe(&VariantRef::new("release", "app"), &universe).unwrap();
        let at_cmd =
            resolve_in_universe(&VariantRef::new("release", "app/cmd"), &universe).unwrap();
        assert_eq!(at_app.goos, "linux");
        assert_eq!(at_cmd.goos, "darwin");
    }

    /// Mock executor exercising `states_under` only; `result`/`query` must never
    /// be reached during variant resolution.
    struct UniverseExec {
        under: HashMap<String, Vec<State>>,
    }

    impl ProviderExecutor for UniverseExec {
        fn result<'a>(
            &'a self,
            _addr: &'a Addr,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<std::sync::Arc<hplugin::eresult::EResult>>>
        {
            unimplemented!("variant resolution must not resolve a result")
        }
        fn query<'a>(
            &'a self,
            _m: &'a hmodel::htmatcher::Matcher,
            _skip: &'a [String],
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            unimplemented!("variant resolution must not query")
        }
        fn states_under<'a>(
            &'a self,
            prefix: &'a PkgBuf,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<State>>> {
            let out = self.under.get(prefix.as_str()).cloned().unwrap_or_default();
            Box::pin(async move { Ok(out) })
        }
    }

    /// An executor over a workspace where a package below `at` is broken, so
    /// every `states_under` fails, and `at` alone declares `states`.
    struct BrokenSubtree {
        at: &'static str,
        states: Vec<State>,
    }

    impl ProviderExecutor for BrokenSubtree {
        fn result<'a>(
            &'a self,
            _addr: &'a Addr,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<std::sync::Arc<hplugin::eresult::EResult>>>
        {
            unimplemented!("variant resolution must not resolve a result")
        }
        fn query<'a>(
            &'a self,
            _m: &'a hmodel::htmatcher::Matcher,
            _skip: &'a [String],
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<Addr>>> {
            unimplemented!("variant resolution must not query")
        }
        fn states_under<'a>(
            &'a self,
            prefix: &'a PkgBuf,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<State>>> {
            Box::pin(async move { bail!("evaluated the subtree of `{prefix}`") })
        }
        fn states_at<'a>(
            &'a self,
            pkg: &'a PkgBuf,
        ) -> futures::future::BoxFuture<'a, anyhow::Result<Vec<State>>> {
            let states = if pkg.as_str() == self.at {
                self.states.clone()
            } else {
                Vec::new()
            };
            Box::pin(async move { Ok(states) })
        }
    }

    /// A `vp` outside the target's ancestry reads that package's declaration
    /// and nothing below it: std, whose ancestry holds no user package, and a
    /// library pinned to a sibling.
    #[tokio::test]
    async fn resolve_reads_the_declaring_package_not_its_subtree() {
        for (pkg, module_root, vp) in [
            ("@heph/go/std/errors", "", "big"),
            ("app/lib", "app", "app/cmd"),
        ] {
            let exec = BrokenSubtree {
                at: vp,
                states: vec![go_state(vp, &[("release", linux_amd64())])],
            };
            let addr = |name: &str| {
                Addr::new(
                    PkgBuf::from(pkg),
                    "build_lib".to_string(),
                    VariantRef::new(name, vp).to_args(),
                )
            };
            let (f, vref) = resolve(&addr("release"), &[], module_root, &exec, true)
                .await
                .unwrap_or_else(|e| panic!("{pkg} with vp={vp}: {e:#}"));
            assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("linux", "amd64"));
            assert_eq!(vref.pkg, vp);

            // Undeclared there is still the error that names the package.
            let err = resolve(&addr("other"), &[], module_root, &exec, true)
                .await
                .expect_err("undeclared");
            assert!(
                err.to_string()
                    .contains(&format!("`other` is not declared at package `{vp}`")),
                "{err:#}"
            );
        }
    }

    // `release` is declared ONLY at the sibling `//app/cmd`, and the dep addr of
    // the library `//app/lib` is pinned `vp=app/cmd`. The library's own ancestry
    // (module root `app`) does NOT contain it, so resolution must fetch the
    // sibling's own declaration. `UniverseExec` answers `states_under` only, so
    // this also covers an executor on `states_at`'s default.
    #[tokio::test]
    async fn resolve_library_finds_sibling_variant_via_universe() {
        let lib_ancestry: Vec<State> = vec![]; // //app/lib sees no variant of its own
        let exec = UniverseExec {
            // `states_under(vp)`, where `vp` is the sibling `app/cmd`.
            under: HashMap::from([(
                "app/cmd".to_string(),
                vec![go_state("app/cmd", &[("release", linux_amd64())])],
            )]),
        };
        let addr = Addr::new(
            PkgBuf::from("app/lib"),
            "build_lib".to_string(),
            VariantRef::new("release", "app/cmd").to_args(),
        );
        let (f, vref) = resolve(&addr, &lib_ancestry, "app", &exec, true)
            .await
            .expect("sibling variant resolves via the module universe");
        assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("linux", "amd64"));
        assert_eq!(vref.pkg, "app/cmd");
    }

    // A `vp` from a consumer in a DIFFERENT go module (a cross-module dependency)
    // must NOT be honored: the universe is bounded to the target's own module.
    // Here `dev/app/graphql`'s dep addr carries `vp=mgmt/go` (a foreign module),
    // so the caller passes `vp_same_module = false`; resolution ignores the `vp`
    // and resolves `release` by ancestry within `dev/app`, rebasing `vp` to the
    // target's own module. `states_under` is never consulted.
    #[tokio::test]
    async fn foreign_vp_outside_module_resolves_by_ancestry() {
        let ancestry = vec![go_state("dev/app", &[("release", linux_amd64())])];
        // Empty universe: a resolution that wrongly consulted
        // `states_under(mgmt/go)` would find nothing and fail.
        let exec = UniverseExec {
            under: HashMap::new(),
        };
        let addr = Addr::new(
            PkgBuf::from("dev/app/graphql"),
            "build_lib".to_string(),
            VariantRef::new("release", "mgmt/go").to_args(),
        );
        let (f, vref) = resolve(&addr, &ancestry, "dev/app", &exec, false)
            .await
            .expect("foreign vp falls back to module-bounded ancestry");
        assert_eq!((f.goos.as_str(), f.goarch.as_str()), ("linux", "amd64"));
        assert_eq!(
            vref.pkg, "dev/app",
            "vp rebased to the target's own module, not the foreign `mgmt/go`"
        );
    }

    // ---- race ----

    fn race_addr(pkg: &str, variant: &str) -> Addr {
        Addr::new(
            PkgBuf::from(pkg),
            "build_test".to_string(),
            VariantRef::new(variant, "").with_race(true).to_args(),
        )
    }

    fn no_universe() -> UniverseExec {
        UniverseExec {
            under: HashMap::new(),
        }
    }

    /// On linux, a variant that explicitly declares `buildmode = "pie"` still
    /// resolves to `exe` under race. Otherwise `go tool link` would emit a binary
    /// that dies at startup with "ThreadSanitizer failed to allocate".
    ///
    /// It is resolved here, not at each consumer, so that the compile's `-shared`
    /// and the link's `-buildmode=` come from one value.
    #[tokio::test]
    async fn linux_race_resolves_pie_down_to_exe() {
        let pie_linux = variant_val(&[
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("buildmode", s("pie")),
        ]);
        let states = vec![go_state("app", &[("dev", pie_linux)])];
        let (f, vref) = resolve(
            &race_addr("app", "dev"),
            &states,
            "app",
            &no_universe(),
            false,
        )
        .await
        .expect("resolves");
        assert_eq!(f.buildmode, BuildMode::Exe, "linux race must not be PIE");
        assert!(!f.buildmode.needs_shared(), "and must drop -shared with it");
        assert!(f.race);
        assert!(vref.race, "the race flag threads onto dependency addrs");
    }

    /// darwin supports pie+race, so the same declaration is honoured there. The
    /// override applies only where Go forbids the combination.
    #[tokio::test]
    async fn darwin_race_keeps_a_declared_pie() {
        let pie_darwin = variant_val(&[
            ("goos", s("darwin")),
            ("goarch", s("arm64")),
            ("buildmode", s("pie")),
        ]);
        let states = vec![go_state("app", &[("dev", pie_darwin)])];
        let (f, _) = resolve(
            &race_addr("app", "dev"),
            &states,
            "app",
            &no_universe(),
            false,
        )
        .await
        .expect("resolves");
        assert_eq!(f.buildmode, BuildMode::Pie);
        assert!(f.buildmode.needs_shared());
    }

    /// An ordinary (non-race) build keeps the declared buildmode on linux too.
    #[tokio::test]
    async fn non_race_linux_keeps_a_declared_pie() {
        let pie_linux = variant_val(&[
            ("goos", s("linux")),
            ("goarch", s("amd64")),
            ("buildmode", s("pie")),
        ]);
        let states = vec![go_state("app", &[("dev", pie_linux)])];
        let addr = Addr::new(
            PkgBuf::from("app"),
            "build_test".to_string(),
            VariantRef::new("dev", "").to_args(),
        );
        let (f, vref) = resolve(&addr, &states, "app", &no_universe(), false)
            .await
            .expect("resolves");
        assert_eq!(f.buildmode, BuildMode::Pie);
        assert!(!f.race);
        assert!(!vref.race);
    }
}
