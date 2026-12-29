//! Deferred values: a driver option whose value is computed by another target.
//!
//! A driver option's value has to be a literal in the target's spec (e.g. in
//! the buildfile provider's BUILD file). But the value's
//! owner is usually somewhere else — a role ARN in the Terraform that created the
//! role, a registry per environment in a platform team's repo, a version in a
//! release process. Copying it in makes a second source of truth that someone has
//! to keep agreeing with the first, purely to satisfy heph.
//!
//! ```python
//! role = "${read://infra/cloud:role-arn}"
//! ```
//!
//! # Why this is not what every other build system does
//!
//! Gradle, Bazel, Buck2, Pants and Nix each shipped an answer, and they agree in
//! structure because they made the same choice: **the value crosses the boundary
//! as a bare string, and the thing that produced it never becomes a node in the
//! graph.** Three things follow mechanically. Change can only be detected by
//! re-running the producer eagerly on every invocation — which is why every one of
//! those systems documents some form of *"only use fast commands here"*. The cache
//! key can only be all-or-nothing: hash the string and over-invalidate, or hide it
//! and sanction staleness. And provenance ends at the string, so "why did this
//! rebuild?" bottoms out at `environment variable 'X' has changed`.
//!
//! Here the producer **is** a node. It declares its own inputs, so it re-runs when
//! the thing that defines the value changes and not otherwise; the consumer's key
//! derives from the Terraform state rather than from the ARN string; and
//! `heph inspect deps` can say which field wanted it.
//!
//! # The two moments
//!
//! At **parse**, the reference becomes an edge: the host walks the raw config,
//! finds every `${read://…}` at any nesting depth, and appends an [`Input`] with
//! `hashed: true, runtime: false`. At **run**, the bytes arrive: the host reads the
//! producer's output and hands the substituted value to the driver.
//!
//! The def hash covers the **unresolved** reference — that is what keeps
//! `heph query` and `heph inspect def` from triggering a build — while the
//! producer's content still reaches `hashin`, because `hashin` is the def hash plus
//! the hashouts of hashed inputs. The correct behaviour is a structural consequence
//! of where the work happens rather than a rule anyone has to follow.
//!
//! # Why the host and not the driver
//!
//! An earlier shape left three obligations on the plugin author: type the field,
//! collect its edges at parse, substitute at run. Both "remembers" fail *silently*
//! — a missed edge means the producer never builds and the value never enters the
//! key; a missed substitution means `"${read://infra:role-arn}"` is used as the
//! ARN. That is the exact bug class this exists to remove, reintroduced one layer
//! down. So the walk is host infrastructure over data every plugin transport
//! already carries, and a driver's whole diff is one field type.
//!
//! # Two edge shapes, and why only one ships
//!
//! `${read://…}` is `(hashed, not staged)` — the `hash_deps`/`runner` cell. It is
//! deliberately **not** `runtime: true`: that would merge the *producer's*
//! transitive tools, deps and env into every consumer (`collect_transitive_deps`
//! filters on `i.runtime`) and stage the producer's file into the consumer's
//! sandbox. A credential target must not inherit Terraform's environment.
//!
//! `${src://…}` — the sandbox *path* of an artifact — is the other cell and is not
//! implemented here; nor is `${env:NAME}`. Both are reserved by the decoder, so a
//! spec using one (e.g. the buildfile provider's BUILD file) gets a clear
//! refusal rather than a literal.

use crate::engine::Engine;
use crate::engine::driver::targetdef::{Input, InputMode, InputOrigin, TargetDef};
use crate::engine::driver::{DeferredValue, TargetAddr};
use crate::engine::references::{ReferenceRefused, check_key};
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use hcore::htvalue::Value;
use hcore::references::{Read, Reference, ReferenceKind, Template, read};
use hmodel::htaddr::Addr;
use hmodel::htpkg::PkgBuf;
use hplugin::provider::TargetSpec;
use std::collections::BTreeMap;
use std::sync::Arc;

/// The *contents* of a producer's single output.
pub use hcore::template::READ_KIND as READ;

/// The *contents* of a producer's single output, kept out of the consumer's
/// cache key.
///
/// The fourth cell: `(not hashed, not staged)`. Read at run exactly like
/// [`READ`], but the producer's content never reaches the consumer's
/// `hashin`, so it is built and read only when the consumer misses, and a hit
/// keeps whatever value it was built with — local and remote alike. That is
/// the point: a version stamp that should not relink a binary every time it
/// moves. The key says that there is one (part 4), so a heph that takes it for
/// text never shares an entry with this one; what it names is there only when
/// the driver hashes it.
pub use hcore::template::RUNTIME_READ_KIND as RUNTIME_READ;

/// The sandbox *path* of a producer's artifact.
///
/// The other edge shape: `(hashed, staged)`, because a path is only meaningful
/// once the bytes are in the sandbox. Filled in by the managed-driver layer
/// rather than here, since only the layer that staged the artifact knows where
/// it landed — under FUSE the sandbox root is redirected after the host set it.
pub use hcore::template::SRC_KIND as SRC;

/// A share of the run's *allotment* (`${resource:cpu}`, `${resource:memory}`).
///
/// Names no producer, so it adds no edge and nothing to `hashin`: the def hash
/// covers the reference text and never the number, which is what lets an
/// artifact built under one allotment serve a run under another. Substituted at
/// run from the allotment of the run that reads it.
pub use hcore::template::RESOURCE_KIND as RESOURCE;

/// The address an invocation's client bound for a declared endpoint
/// (`${endpoint:debug}` = `127.0.0.1:<port>`).
///
/// Like [`RESOURCE`], names no producer, so no edge and nothing in `hashin`:
/// the def hash covers the reference text, never the port (EP1). Substituted
/// at run from the run's own [`EndpointBinding`](hplugin::driver::EndpointBinding).
pub use hcore::template::ENDPOINT_KIND as ENDPOINT;

pub use hplugin::driver::RuntimeRef;

/// The largest a deferred value may be.
///
/// A value is one line — a role ARN, an image tag, a registry host. The cap is
/// what stops a one-line typo in a target's spec (e.g. in the buildfile
/// provider's BUILD file: a reference pointed at a Go binary)
/// from buffering the whole artifact in memory before failing.
const MAX_VALUE_BYTES: u64 = 64 * 1024;

/// `origin_id` prefix for a synthesized deferred edge.
///
/// Distinct from every dep prefix, so a deferred value can never collide with a
/// dep group, and so `heph inspect deps` reads as what it is: `option:` plus the
/// path through the config that wanted it.
pub const DEFERRED_ORIGIN_PREFIX: &str = "option";

/// Marks a `${src:}` edge as staged-but-not-transitively-merged.
///
/// `collect_transitive_deps` filters on `runtime`, and a `${src:}` input must be
/// `runtime: true` for the artifact to reach the sandbox at all — so the
/// exclusion needs its own mark. See [`inputs_for`].
pub use hplugin::driver::input_facts::DEFERRED_SRC_ANNOTATION;

/// One producer a reference names, and what the author asked of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Producer {
    /// Which decides the input it becomes ([`shape`]) and who substitutes.
    pub kind: ReferenceKind,
    /// The target, with any `|group` and `[filters]` the author wrote. Parsed by
    /// [`TargetAddr::parse`], the same function `deps` goes through, so a
    /// reference and a dep agree about what an address is.
    pub addr: TargetAddr,
}

/// The input a reference that names a target becomes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Shape {
    /// Its producer's content is in the consumer's key.
    hashed: bool,
    /// Its producer's files are in the consumer's sandbox.
    staged: bool,
    origin: InputOrigin,
}

/// The input a reference of `kind` becomes, or `None` for one that names no
/// target.
fn shape(kind: ReferenceKind) -> Option<Shape> {
    let (hashed, staged, origin) = match kind {
        ReferenceKind::Read => (true, false, InputOrigin::Read),
        // The fourth cell, `(not hashed, not staged)`. Unhashed is the whole
        // point (I1); unstaged, because the host reads the bytes, and that
        // also keeps the producer's `transitive` out of the consumer (I6).
        ReferenceKind::RuntimeRead => (false, false, InputOrigin::RuntimeRead),
        ReferenceKind::Src => (true, true, InputOrigin::Src),
        ReferenceKind::Resource | ReferenceKind::Endpoint => return None,
    };
    Some(Shape {
        hashed,
        staged,
        origin,
    })
}

/// One field of a target's config that holds references.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredRef {
    /// The field's whole text — a lone reference, or a template containing one.
    /// This is the key both ends agree on: a driver's `Deferred<T>` carries the
    /// text it decoded and knows nothing about where in the config it came from.
    pub raw: String,
    /// Every reference of this text, in order of appearance: what the key
    /// holds of them (its part 4).
    pub references: Vec<Reference>,
    /// The producers this text names, in order of appearance.
    pub producers: Vec<Producer>,
    /// The runtime values this text names (`${resource:…}`, `${endpoint:…}`),
    /// typed, in order of appearance: what the link-time checks read (ED16).
    pub runtime: Vec<RuntimeRef>,
    /// Where in the config it was found, e.g. `sources[0].present.env.CLOUD_ROLE`,
    /// spelled by no other field (`path_key`). Its edges' ids hold it, so it
    /// is in the cache key, and `heph inspect deps` says *which field* wanted
    /// an edge.
    pub path: String,
}

impl DeferredRef {
    /// Whether any producer here needs the sandbox, and therefore cannot be
    /// substituted until the artifact has been staged.
    pub fn needs_sandbox(&self) -> bool {
        self.producers.iter().any(|p| p.kind == ReferenceKind::Src)
    }

    /// The producers here whose contents heph reads: those it does not stage.
    fn values(&self) -> impl Iterator<Item = &Producer> {
        self.producers
            .iter()
            .filter(|p| shape(p.kind).is_some_and(|s| !s.staged))
    }
}

/// Refuse what a credential declaration may not reference: whatever becomes no
/// hashed input of the consumer, so that no kind is let through because nobody
/// thought of it here.
///
/// What a credential presents selects what its consumer may reach, so the
/// consumer's key has to hold it. The credential plugin refuses the same in a
/// presentation at parse; this is the host's own check, so a declaration from
/// any plugin is held to it.
pub fn refuse_in_credential(refs: &[DeferredRef], cred: &Addr) -> anyhow::Result<()> {
    let found = refs.iter().find_map(|r| {
        let unkeyed = |k: ReferenceKind| shape(k).is_none_or(|s| !s.hashed);
        let refused = r.references.iter().find(|r| unkeyed(r.kind()))?;
        Some((r, refused))
    });
    let Some((r, refused)) = found else {
        return Ok(());
    };
    let instead = match refused.kind() {
        ReferenceKind::RuntimeRead => "Use `${read://…}`, which is in the key",
        ReferenceKind::Endpoint => {
            "An endpoint is bound for one invocation of the target that declares it, and a \
             credential is acquired for whoever consumes it: move the reference into the \
             entrypoint's own config"
        }
        ReferenceKind::Resource => {
            "An allotment is one run's, and a credential is acquired for whoever consumes it: \
             write the value itself"
        }
        ReferenceKind::Read | ReferenceKind::Src => "Write the value itself",
    };
    anyhow::bail!(
        "credential {cred}: `{}` in `{}` — a credential refuses `{}`, whose value is in no cache \
         key, since what a credential presents selects what its consumer reaches. {instead}",
        r.raw,
        r.path,
        refused.text(),
    )
}

/// Every field of a target's config that holds deferred references, by where it
/// is: the options and each map by key, a list by index. Never by a field's
/// text, which holds addresses, and none is merged with another that reads the
/// same: each is a place of its own in the key ([`edges`]).
///
/// Walks the raw `HashMap<String, Value>` the host already holds, so it needs to
/// know nothing about the driver's types — which matters, because references
/// nest: a credential's `sources = [heph.auth.oidc(present = {...})]` is a list of
/// maps of maps, and no flat per-field schema could describe a reference three
/// levels inside it.
///
/// Returns early for a config with no `${` anywhere, which is every target in
/// almost every workspace.
pub fn collect(
    config: &std::collections::HashMap<String, Value>,
    pkg: &PkgBuf,
) -> anyhow::Result<Vec<DeferredRef>> {
    Ok(search(config, pkg)?.references)
}

/// What one search of a target's options finds.
#[derive(Default)]
struct Found<'a> {
    references: Vec<DeferredRef>,
    /// Each option that holds a reference, by its name, with the strings that
    /// do split.
    split: Vec<(&'a str, Value)>,
    /// Whether there is a `${` at all, heph's or not.
    any: bool,
}

/// [`collect`], and the options split on the way.
fn search<'a>(
    config: &'a std::collections::HashMap<String, Value>,
    pkg: &PkgBuf,
) -> anyhow::Result<Found<'a>> {
    // Nothing to find in the overwhelming majority of targets, and this is the
    // `get_def` path — every target, every run, cache hits included. So the scan
    // comes first and allocates nothing: no key sort, no path `String`, no
    // tokenizing, just one `memchr`-shaped pass per string leaf looking for `${`.
    if !config_has_ref(config) {
        return Ok(Found::default());
    }

    let mut found = Found {
        any: true,
        ..Found::default()
    };
    let mut keys: Vec<&String> = config.keys().collect();
    // Deterministic: a synthesized input's position must not depend on hash order.
    keys.sort_unstable();
    for k in keys {
        check_key(k, "options")?;
        if let Some(v) = config.get(k)
            && any_ref(v)
            && let Some(v) = walk(v, &path_key(k), pkg, &mut found.references)?
        {
            found.split.push((k, v));
        }
    }
    Ok(found)
}

/// A spec as a driver parses it, and what the search that made it found.
pub struct SplitSpec {
    /// The spec, each string of its options that holds a reference split into
    /// a [`Value::Template`], or the spec itself when none does.
    pub spec: Arc<TargetSpec>,
    /// What [`collect`] finds in the options.
    pub references: Vec<DeferredRef>,
    /// Whether the options have a `${` at all, heph's or not.
    pub any: bool,
}

/// `spec` as a driver parses it. Refuses what [`collect`] refuses, before the
/// driver sees it.
///
/// Only the driver is handed the split form. The spec heph keeps stays text,
/// which is what every other reader of it (params, `heph inspect`, the
/// credential declarations) works on.
pub fn split_spec(spec: &Arc<TargetSpec>) -> anyhow::Result<SplitSpec> {
    let Found {
        references,
        split,
        any,
    } = search_for(spec)?;
    let spec = if split.is_empty() {
        Arc::clone(spec)
    } else {
        let mut driver_spec = TargetSpec::clone(spec);
        for (name, v) in split {
            if let Some(option) = driver_spec.config.get_mut(name) {
                *option = v;
            }
        }
        Arc::new(driver_spec)
    };
    Ok(SplitSpec {
        spec,
        references,
        any,
    })
}

/// [`search`] of `spec`'s options, a refusal said as its target's.
fn search_for(spec: &TargetSpec) -> anyhow::Result<Found<'_>> {
    #[cfg(test)]
    SEARCHED.lock().expect("searched").push(spec.addr.clone());
    search(&spec.config, &spec.addr.package).map_err(|e| match e.downcast::<ReferenceRefused>() {
        Ok(refused) => refused.of(&spec.addr),
        Err(e) => e.context(spec.addr.to_string()),
    })
}

/// The target of each [`search_for`] of this process: a second search of one
/// target finds the same, so only a count shows it.
#[cfg(test)]
pub(crate) static SEARCHED: std::sync::Mutex<Vec<Addr>> = std::sync::Mutex::new(Vec::new());

/// Whether any string anywhere in `config`, a map's keys included, contains a
/// `${…}`.
///
/// Deliberately not "any *deferred* reference": this is the cheap pre-scan, and
/// `${` is rare enough in a config that paying the full tokenize on a hit is free,
/// while paying it on every `${OUT}` would not be.
fn config_has_ref(config: &std::collections::HashMap<String, Value>) -> bool {
    config
        .iter()
        .any(|(k, v)| hcore::template::has_ref(k) || any_ref(v))
}

/// [`config_has_ref`] for one value.
fn any_ref(v: &Value) -> bool {
    match v {
        Value::String(s) => hcore::template::has_ref(s),
        Value::Template(_) => true,
        Value::List(items) => items.iter().any(any_ref),
        Value::Map(m) => config_has_ref(m),
        _ => false,
    }
}

/// A map's key as a step of a [`DeferredRef::path`]: quoted when it holds what
/// a path is made of, so two fields never spell one path (`a: {b: …}` and
/// `"a.b": …`), which would make them one place in the cache key.
pub(crate) fn path_key(key: &str) -> std::borrow::Cow<'_, str> {
    if key.is_empty() || key.contains(['.', '[', ']', '"', '|']) {
        format!("{key:?}").into()
    } else {
        key.into()
    }
}

/// Adds the references of `v` to `out`. Returns `v` with each string that holds
/// one split, or `None` if there is no such string.
fn walk(
    v: &Value,
    path: &str,
    pkg: &PkgBuf,
    out: &mut Vec<DeferredRef>,
) -> anyhow::Result<Option<Value>> {
    match v {
        Value::String(s) => match read(s) {
            Read::Template(t) => {
                out.push(deferred_ref(&t, pkg, path)?);
                return Ok(Some(Value::Template(Box::new(t))));
            }
            Read::Unsplittable { opening } => {
                return Err(ReferenceRefused::Unsplittable {
                    at: path.to_owned(),
                    opening: opening.to_owned(),
                }
                .into());
            }
            Read::Unclosed(e) => return Err(e.context(format!("in `{path}`"))),
            Read::Plain => {}
        },
        Value::Template(t) => out.push(deferred_ref(t, pkg, path)?),
        Value::List(items) => {
            let mut split: Option<Vec<Value>> = None;
            for (i, item) in items.iter().enumerate() {
                // The path is a diagnostic, so it is built only for the branches
                // that actually contain a reference — a `deps` group of two
                // hundred globbed entries would otherwise cost two hundred
                // discarded `String`s per `get_def`, on every target, on a warm
                // build.
                if any_ref(item)
                    && let Some(v) = walk(item, &format!("{path}[{i}]"), pkg, out)?
                    && let Some(at) = split.get_or_insert_with(|| items.clone()).get_mut(i)
                {
                    *at = v;
                }
            }
            return Ok(split.map(Value::List));
        }
        Value::Map(m) => {
            let mut split = None;
            let mut keys: Vec<&String> = m.keys().collect();
            keys.sort_unstable();
            for k in keys {
                check_key(k, path)?;
                if let Some(item) = m.get(k)
                    && any_ref(item)
                    && let Some(v) = walk(item, &format!("{path}.{}", path_key(k)), pkg, out)?
                    && let Some(at) = split.get_or_insert_with(|| m.clone()).get_mut(k)
                {
                    *at = v;
                }
            }
            return Ok(split.map(Value::Map));
        }
        _ => {}
    }
    Ok(None)
}

/// What the references of one string name.
fn deferred_ref(t: &Template, pkg: &PkgBuf, path: &str) -> anyhow::Result<DeferredRef> {
    let mut producers = Vec::new();
    let mut runtime = Vec::new();
    for reference in t.references() {
        let r = reference.as_ref();
        // A value only the run knows — its allotment, its endpoint binding:
        // no producer, so no edge. Accepted in every deferrable field and
        // recorded typed, so the link-time checks read one list: whether a
        // `${resource:…}` names a pool the target reserves
        // (`validate_resource_refs`), whether a `${endpoint:…}` names a
        // declared endpoint. A claimed `${endpoint:}` that is no name is
        // refused here.
        if let Some(rr) = RuntimeRef::parse(&r).with_context(|| format!("in `{path}`"))? {
            runtime.push(rr);
            continue;
        }
        let kind = reference.kind();
        // `TargetAddr::parse`, not a bare address parse: `|group` and `[filters]`
        // are how every other dep narrows a multi-output producer, and a
        // reference has exactly the same need.
        let addr = TargetAddr::parse(r.arg, pkg).with_context(|| {
            format!(
                "`{}` in `{path}`: {:?} is not a target address",
                r.raw, r.arg
            )
        })?;
        producers.push(Producer { kind, addr });
    }
    Ok(DeferredRef {
        raw: t.text().to_string(),
        references: t.references().cloned().collect(),
        producers,
        runtime,
        path: path.to_string(),
    })
}

/// Where the run reads the `i`th producer of `r`: the field, by its path in the
/// config, and which of the field's producers it is. It is the id of the input
/// that producer gets, and a pending `${src:}` field finds its staged file by
/// it.
///
/// `credential` is set when `r` is in the declaration of a credential the
/// target names, not in the target's own config: the position of that
/// credential, since its paths are into another config.
fn place(r: &DeferredRef, i: usize, credential: Option<usize>) -> String {
    let from = credential.map_or_else(String::new, |n| format!("credential[{n}]|"));
    let kind = r.producers.get(i).map_or("", |p| p.kind.word());
    format!("{DEFERRED_ORIGIN_PREFIX}|{from}{kind}|{}|{i}", r.path)
}

/// One input per place a producer of `refs` is named in, none merged with
/// another that names the same one.
///
/// Merged, `a=X b=Y c=X` and `a=X b=Y c=Y` have the same inputs, and nothing in
/// the key but a def hash that holds the addresses tells them apart. And which
/// place kept the input was decided by the addresses, so a rename moved keys.
/// A target is built and its value read once however many inputs name it.
fn edges(refs: &[DeferredRef], credential: Option<usize>) -> Vec<Input> {
    let mut out = Vec::new();
    for r in refs {
        for (i, producer) in r.producers.iter().enumerate() {
            // `deferred_ref` makes a producer of a kind that has a shape only.
            if let Some(shape) = shape(producer.kind) {
                out.push(input_of(producer, shape, place(r, i, credential)));
            }
        }
    }
    out
}

/// The inputs a set of references contributes to a def.
///
/// `(hashed, not staged)`. See the module docs for why `runtime: true` would be
/// wrong in two separate ways.
pub fn inputs_for(refs: &[DeferredRef]) -> Vec<Input> {
    edges(refs, None)
}

/// The inputs a target gets through the credentials it names: `refs` of each,
/// in the order the target names them.
///
/// An edge says which credential it comes through by that one's position among
/// those that have any, never by its address: renaming a credential, or naming
/// one more that reads nothing, moves no key.
pub fn inputs_through_credentials<'a>(
    refs: impl IntoIterator<Item = &'a [DeferredRef]>,
) -> Vec<Input> {
    refs.into_iter()
        .filter(|refs| refs.iter().any(|r| !r.producers.is_empty()))
        .enumerate()
        .flat_map(|(n, refs)| edges(refs, Some(n)))
        .collect()
}

/// How a declared input's origin reads to its author: the typed
/// [`Input::origin`] its builder set (`deps`, `tools`, `${read://}`, …).
///
/// An input whose builder did not say ([`InputOrigin::Unspecified`]) names
/// no option (`None`). Its `origin_id` is internal correlation: it is never
/// read for its parts, and never shown in its place.
///
/// [`InputOrigin::Unspecified`]: hplugin::driver::targetdef::InputOrigin::Unspecified
pub(crate) fn declared_origin(input: &Input) -> Option<&'static str> {
    input.origin.label()
}

fn input_of(producer: &Producer, shape: Shape, origin_id: String) -> Input {
    let mut annotations = BTreeMap::new();
    if shape.staged {
        // The third cell: staged like a `deps` edge, but excluded from
        // `collect_transitive_deps`. Writing `${src://tools:go}` asks for a
        // path; it does not ask to inherit the producer's `transitive`
        // environment — which `apply_transitive` would fold into this target's
        // *def hash* from `std::env::var`, so a consumer's key would move with
        // the host environment of a target it only wanted a filename from.
        annotations.insert(DEFERRED_SRC_ANNOTATION.to_string(), String::new());
    }
    Input {
        dep_name: String::new(),
        r#ref: producer.addr.clone(),
        mode: InputMode::Standard,
        origin_id,
        annotations,
        hashed: shape.hashed,
        runtime: shape.staged,
        origin: shape.origin,
    }
}

impl Engine {
    /// Find every deferred reference in a target's config, refusing one the
    /// driver cannot understand.
    ///
    /// The gate is whole-driver and its default is `false`, which is what makes a
    /// mixed-version fleet safe: a plugin built before this feature says nothing
    /// about deferred values, so the host refuses a reference for it rather than
    /// letting its old `String` decoder read one as a literal and run the target
    /// with the reference text as the value.
    pub(crate) fn deferred_refs(
        &self,
        spec: &crate::engine::provider::TargetSpec,
        driver: &str,
    ) -> anyhow::Result<Vec<DeferredRef>> {
        let refs = search_for(spec)?.references;
        self.check_accepts(&spec.addr, driver, &refs)?;
        Ok(refs)
    }

    /// Refuse `refs`, the references in `addr`'s options, if `driver` takes
    /// none.
    pub(crate) fn check_accepts(
        &self,
        addr: &Addr,
        driver: &str,
        refs: &[DeferredRef],
    ) -> anyhow::Result<()> {
        // This runs for every target on every build, a full cache hit included,
        // and almost none has a reference. So `Driver::schema()` is asked only
        // once there is one: the derive rebuilds it from scratch on every call
        // (17 `DriverField`s for `exec`, 82 allocations and ~1.6 µs).
        let Some(first) = refs.first() else {
            return Ok(());
        };
        let accepts = self
            .drivers_by_name
            .get(driver)
            .is_some_and(|d| d.driver.schema().accepts_deferred);
        if !accepts {
            let r = &first.raw;
            anyhow::bail!(
                "{addr}: `{r}` is a deferred value, and the `{driver}` driver does not accept one. \
                 Either the field is not deferrable, or this plugin was built before deferred \
                 values existed — a plugin that predates them would decode the reference as a \
                 literal and run the target with that text as the value, so heph refuses it here \
                 instead. Rebuild the plugin against this heph, or move the value into a field \
                 that takes one"
            );
        }
        Ok(())
    }

    /// Resolve every reference on a def, ready for `RunRequest.deferred`.
    ///
    /// Runs inside `execute`, so a cache hit resolves nothing — and the producers
    /// have already been built, because they are `hashed` inputs that `hashin`
    /// waited on. What is left here is reading bytes.
    ///
    /// [`read_deferred`](Self::read_deferred) then [`render_deferred`], for a
    /// caller that has its allotment before it reads.
    pub(crate) async fn resolve_deferred(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &TargetDef,
        refs: &[DeferredRef],
        runtime: hplugin::driver::RuntimeValues<'_>,
    ) -> anyhow::Result<BTreeMap<String, DeferredValue>> {
        let by_addr = self.read_deferred(rs, def, refs).await?;
        Self::render_deferred(def, refs, &by_addr, runtime)
    }

    /// The bytes every `${read://…}` on a def names, keyed by address.
    ///
    /// The half of resolution that reads producers, and so the half `execute`
    /// runs *before* admission: nothing is reserved while a value is read.
    pub(crate) async fn read_deferred(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &TargetDef,
        refs: &[DeferredRef],
    ) -> anyhow::Result<BTreeMap<String, String>> {
        if refs.is_empty() {
            return Ok(BTreeMap::new());
        }
        self.deferred_values(rs, refs, &def.addr).await
    }

    /// Every reference on a def substituted, ready for `RunRequest.deferred`.
    ///
    /// The half of resolution that needs the run's allotment, so `execute`
    /// calls it once the reservation is in hand. One pass per field over the
    /// author's text: a field mixing `${read://…}`, `${resource:…}` and
    /// `${endpoint:…}` is substituted at once, and a producer's bytes are
    /// never re-scanned. The runtime kinds go through the one resolver
    /// ([`RuntimeValues`](hplugin::driver::RuntimeValues)), the same the
    /// managed layer finishes a `${src:}` field with.
    pub(crate) fn render_deferred(
        def: &TargetDef,
        refs: &[DeferredRef],
        by_addr: &BTreeMap<String, String>,
        runtime: hplugin::driver::RuntimeValues<'_>,
    ) -> anyhow::Result<BTreeMap<String, DeferredValue>> {
        let mut values: BTreeMap<String, DeferredValue> = BTreeMap::new();
        for r in refs {
            // Two fields with one text have one value: their inputs stage the
            // same files in the same place.
            if values.contains_key(&r.raw) {
                continue;
            }
            // A field naming a `${src://…}` cannot be finished here: the path
            // exists only once the artifact is staged, and under FUSE the
            // sandbox root is redirected after this runs. Hand it on whole,
            // together with the `read` values it also names, so the completing
            // pass runs **once** over the author's own text — half-substituting
            // it here and finishing later would re-scan a producer's bytes,
            // which is the re-interpretation `hcore::template` is single-pass to
            // prevent.
            if r.needs_sandbox() {
                values.insert(
                    r.raw.clone(),
                    DeferredValue::NeedsSandbox {
                        reads: r
                            .values()
                            .filter_map(|p| {
                                by_addr
                                    .get(&p.addr.to_string())
                                    .map(|v| (p.addr.to_string(), v.clone()))
                            })
                            .collect(),
                        srcs: r
                            .producers
                            .iter()
                            .enumerate()
                            .filter(|(_, p)| p.kind == ReferenceKind::Src)
                            .map(|(i, p)| (p.addr.to_string(), place(r, i, None)))
                            .collect(),
                    },
                );
                continue;
            }
            // `substitute`, not `render`: a driver option is somebody else's text.
            // `echo tmp.$$` is the shell's PID idiom and `${src:0:3}` is bash, so
            // heph replaces the one construct it owns and reproduces the rest
            // byte for byte — otherwise a field's meaning would change depending
            // on whether a reference happened to appear elsewhere in it.
            //
            // Single-pass, over pieces of the *input*, so a producer whose output
            // contains `${` is never re-interpreted.
            //
            // Every kind heph resolves, not a hand-written list: a kind left
            // out here would reach the command as literal text and the run
            // would be cached as a success (D10). No `${src:}` reaches this
            // point — a field naming one took the branch above.
            let rendered =
                hcore::template::substitute(&r.raw, hcore::template::DEFERRED_KINDS, |t| {
                    if let Some(v) = runtime
                        .resolve(t, &def.addr)
                        .with_context(|| format!("`{}` in `{}`", r.raw, r.path))?
                    {
                        return Ok(v);
                    }
                    let addr = TargetAddr::parse(t.arg, &def.addr.package)?;
                    by_addr
                        .get(&addr.to_string())
                        .cloned()
                        .ok_or_else(|| anyhow::anyhow!("no value for {addr}"))
                })?;
            values.insert(r.raw.clone(), DeferredValue::Ready(rendered));
        }
        Ok(values)
    }

    /// Every producer named by `refs`, resolved to its value, keyed by address.
    ///
    /// Separate from [`resolve_deferred`](Self::resolve_deferred) because the two
    /// consumers want different shapes: a driver is handed whole substituted
    /// fields, while the credential presentation substitutes token by token into
    /// templates the host itself renders.
    pub(crate) async fn deferred_values(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        refs: &[DeferredRef],
        consumer: &Addr,
    ) -> anyhow::Result<BTreeMap<String, String>> {
        let mut by_addr: BTreeMap<String, String> = BTreeMap::new();
        for r in refs {
            for p in r.values() {
                // One value per address whichever kind named it: `${read://a:b}`
                // and `${runtime_read://a:b}` are the same bytes, and only the
                // key differs.
                let key = p.addr.to_string();
                if by_addr.contains_key(&key) {
                    continue;
                }
                let origin = if p.kind == ReferenceKind::RuntimeRead {
                    InputOrigin::RuntimeRead
                } else {
                    InputOrigin::Read
                };
                let value = match self.read_deferred_value_cached(rs, &p.addr).await {
                    Ok(value) => value,
                    Err(e) => {
                        return Err(rs
                            .missing_dep_or(
                                e,
                                &p.addr.r#ref,
                                consumer,
                                crate::engine::expand::DeclaredIn::Own(origin),
                                || origin.label(),
                                |e| e.context(format!("{consumer}: `{}` in `{}`", r.raw, r.path)),
                            )
                            .await);
                    }
                };
                by_addr.insert(key, value);
            }
        }
        // A resolved value is not a secret (I7, U20): nothing scrubs it.
        Ok(by_addr)
    }

    /// The contents of a producer's single output, read at most once per content.
    ///
    /// Keyed on what the read reads ([`read_key`](Self::read_key): the
    /// producer's `hashin`, or a group's selected members') and memoized on
    /// the engine, following
    /// `execrunner_host`'s rule: *cache the derived value, never the resolution*.
    /// The shape this feature invites is fan-out — one `//infra:registry`, every
    /// image target — and `result_addr` memoizes the *build* but not the artifact
    /// walk, so without this each consumer re-walks and re-reads the tar.
    ///
    /// Through the memoizer rather than a bare map so two concurrent misses
    /// single-flight rather than both doing the read.
    ///
    /// The producer is resolved *before* the cell, on `rs`, so the cell only
    /// reads bytes and waits on no target. The cell is the engine's, shared by
    /// every request: a build inside it would run on the graph of whichever
    /// request came first, and a joiner, which may hold a resource slot, would
    /// wait on that build with neither request's graph showing it (see
    /// [`wait_for_walk`](Self::wait_for_walk)).
    async fn read_deferred_value_cached(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &TargetAddr,
    ) -> anyhow::Result<String> {
        let key = Arc::clone(self).read_key(rs, addr).await?;
        // Already read on this engine: the producer's result is not needed.
        if let Some(Ok(value)) = self.deferred_values.peek(&key) {
            return Ok(value);
        }
        // `|group` narrows a multi-output producer exactly as it does on a dep,
        // so a value can be read from a target that also emits something else.
        let res = Arc::clone(self)
            .result_for(rs.clone(), addr, &crate::engine::ResultOptions::default())
            .await?;
        // Only a value is kept: a failed read is this request's, and the next
        // request on this engine reads again. Within the request, the
        // producer's own result stays memoized, so its other consumers do not
        // rebuild it.
        //
        // The eviction is a drop guard, not code after the `await`: the read
        // can finish with an error after this future stopped being polled (its
        // request dropped, a fail-fast sibling), and a finished cell outlives
        // its waiters, so code after the `await` would never run and the error
        // would stay memoized for the next request.
        let mut evict = EvictFailedRead {
            memo: &self.deferred_values,
            key: Some(key.clone()),
        };
        let value = self
            .deferred_values
            .once(
                key,
                enclose::enclose!((addr) move || async move {
                    Self::read_deferred_value(&addr, &res)
                }),
            )
            .await;
        if value.is_ok() {
            // A value stays: skip the shard lock on the hot path.
            evict.key = None;
        }
        drop(evict);
        value.map_err(hcore::hmemoizer::unwrap_arc_err)
    }

    /// The memo key of a read of `addr`: what identifies the bytes it reads.
    ///
    /// A producer's own `hashin` identifies its content: two consumers of one
    /// producer share a key, and a producer whose inputs moved does not. The
    /// group follows it, because `|out` and `|meta` on one producer are two
    /// different values.
    ///
    /// That holds because a driver whose result depends on more than its
    /// inputs' bytes says so ([`Input::origin_id`]). The producer's hashout is
    /// not at hand here: the memo is asked first so that a value already read
    /// needs no result of its producer.
    ///
    /// [`Input::origin_id`]: crate::engine::driver::targetdef::Input::origin_id
    ///
    /// A transparent group has no content of its own, and its `hashin` is
    /// every member's: computing it would build every member, while the read
    /// ([`result_for`](Self::result_for), the transparent merge) builds only
    /// those the selection takes. So the key is the members [`select`] takes,
    /// as a dep `addr` takes them (D13, K4), each by its own key and in order,
    /// behind `addr` itself so a group's read never shares a cell, nor an
    /// error naming it, with another producer's.
    ///
    /// [`select`]: crate::engine::group_select::select
    async fn read_key(
        self: Arc<Self>,
        rs: &Arc<RequestState>,
        addr: &TargetAddr,
    ) -> anyhow::Result<String> {
        let def = Arc::clone(&self).get_def(rs.clone(), &addr.r#ref).await?;
        if !def.target_def.transparent {
            let mut key = self.meta(rs.clone(), &addr.r#ref).await?.hashin;
            push_group(&mut key, addr);
            return Ok(key);
        }
        let mut key = addr.to_string();
        let mut visited = rustc_hash::FxHashSet::default();
        self.push_selected_keys(rs.clone(), addr, def, &mut visited, &mut key)
            .await?;
        Ok(key)
    }

    /// Appends, to `key`, `\0` and the key of each member of the transparent
    /// `group` (whose def is `def`) its reference `r` selects, a nested group's
    /// members in its place. `\0` is in no `hashin`, group name or address, so
    /// the members' keys stay apart.
    #[async_recursion::async_recursion]
    async fn push_selected_keys(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        r: &TargetAddr,
        def: Arc<crate::engine::result::ExtendedTargetDef>,
        visited: &mut rustc_hash::FxHashSet<Addr>,
        key: &mut String,
    ) -> anyhow::Result<()> {
        use crate::engine::group_select::{GroupSelectionRefused, select};

        // A pass-through cycle is refused where the consumer's own inputs
        // expand, before anything reads; this keeps the walk finite anyway.
        if !visited.insert(r.r#ref.clone()) {
            anyhow::bail!("circular group dependency at '{}'", r.r#ref.format());
        }
        let selection =
            select(&def.target_def, &crate::engine::meta::matcher_for(r)).map_err(|refusal| {
                GroupSelectionRefused {
                    consumer: None,
                    input: r.clone(),
                    refusal,
                }
            })?;
        for member in selection.iter() {
            let member = &member.r#ref;
            let member_def = Arc::clone(&self).get_def(rs.clone(), &member.r#ref).await?;
            if member_def.target_def.transparent {
                Arc::clone(&self)
                    .push_selected_keys(rs.clone(), member, member_def, visited, key)
                    .await?;
                continue;
            }
            let meta = Arc::clone(&self).meta(rs.clone(), &member.r#ref).await?;
            key.push('\0');
            key.push_str(&meta.hashin);
            push_group(key, member);
        }
        visited.remove(&r.r#ref);
        Ok(())
    }

    /// The contents of the single output of `addr`, whose result is `res`.
    ///
    /// Read through `walk`, not `reader`: an artifact is a packed stream, so
    /// `reader` hands back the tar rather than the file — which arrives as a value
    /// full of header bytes and fails at `execve` with "nul byte in provided
    /// data", a very long way from where the mistake was.
    fn read_deferred_value(
        addr: &TargetAddr,
        res: &crate::engine::EResult,
    ) -> anyhow::Result<String> {
        use hcore::hartifactcontent::WalkEntryKind;

        // Counted before anything is read. A reference pointed at an ordinary
        // build target — a binary, an image layer — would otherwise buffer its whole
        // output in memory and only then discover there is no single value, which
        // makes the *error* path the expensive one.
        let names = crate::engine::link::exposed_entry_paths(
            &res.artifacts,
            // No filter: every path. (`PathFilter::default()` matches none.)
            &hcore::hartifactcontent::PathFilter::new(&[]),
        )
        .with_context(|| format!("listing {addr}'s files"))?;
        if names.len() != 1 {
            anyhow::bail!(
                "{addr} produces {} files ({}), so there is no single value to read. A value \
                 producer emits one file — split the target, or narrow its `out`",
                names.len(),
                if names.is_empty() {
                    "none".to_string()
                } else {
                    names
                        .iter()
                        .map(|p| p.to_string_lossy())
                        .collect::<Vec<_>>()
                        .join(", ")
                }
            );
        }

        let mut body = Vec::new();
        for artifact in &res.artifacts {
            for entry in artifact.walk()? {
                let entry = entry?;
                let WalkEntryKind::File { mut data, .. } = entry.kind else {
                    continue;
                };
                let mut capped = std::io::Read::take(&mut data, MAX_VALUE_BYTES + 1);
                let read = std::io::copy(&mut capped, &mut body)
                    .with_context(|| format!("read {addr}'s output"))?;
                if read > MAX_VALUE_BYTES {
                    anyhow::bail!(
                        "{addr}'s output is larger than {MAX_VALUE_BYTES} bytes, which is not a \
                         value. A deferred value is one line — a role, a tag, a registry"
                    );
                }
            }
        }

        let text = String::from_utf8(body)
            .with_context(|| format!("{addr}'s output is not valid UTF-8"))?;
        // Surrounding whitespace is never part of the value. `echo`,
        // `printf '%s\n'` and `terraform output` all end with a newline; a file
        // committed on Windows ends with `\r\n`; a `yq`/`jq` pipeline can leave a
        // trailing space; and an author who indents a heredoc leaves leading
        // ones. None of that is a role ARN, an image tag or a registry host, and
        // trimming it here is the difference between a build that works and one
        // that fails inside somebody else's SDK with the value quoted back
        // looking correct.
        let text = text.trim();
        if text.is_empty() {
            anyhow::bail!(
                "{addr}'s output is empty. A silently-empty value is worse than a stopped build: \
                 it would reach the tool as an empty role, tag or registry"
            );
        }
        if text.contains('\n') {
            anyhow::bail!(
                "{addr}'s output has more than one line, and heph will not guess which one is the \
                 value. Make the producer emit one line"
            );
        }
        Ok(text.to_string())
    }
}

/// Appends `|group` to a read's key when `r` selects one: `|out` and `|meta`
/// on one producer are two different values.
fn push_group(key: &mut String, r: &TargetAddr) {
    if let Some(g) = &r.output {
        key.push('|');
        key.push_str(g);
    }
}

/// On drop, evicts `key`'s cell from the engine's deferred-value memo if that
/// cell holds a finished error.
///
/// `evict_if` removes only a cell that has published a value and whose value
/// is `Err`: a running cell (another request's read still in flight) and a
/// kept `Ok` are left alone. `key` is `None` once the read is known to have
/// succeeded.
struct EvictFailedRead<'a> {
    memo: &'a hcore::hmemoizer::Memoizer<String, Result<String, Arc<anyhow::Error>>>,
    key: Option<String>,
}

impl Drop for EvictFailedRead<'_> {
    fn drop(&mut self) {
        if let Some(key) = &self.key {
            self.memo.evict_if(key, Result::is_err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, Value)]) -> HashMap<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }
    fn s(v: &str) -> Value {
        Value::String(v.to_string())
    }
    fn pkg() -> PkgBuf {
        PkgBuf::from("auth")
    }

    /// The gate has to come before `Driver::schema()`, and this is the only way
    /// to see that it does.
    ///
    /// `schema()` is generated by `#[derive(Spec)]` and builds a fresh
    /// `Vec<DriverField>` — `name`, `doc` and a `ParamType` per field — on every
    /// call: 17 fields for `exec`, measured at 82 allocations and ~1.6 µs. This
    /// function runs for every target on every build, cache hits included, so
    /// asking the schema before knowing whether the config contains a `${` put
    /// that on the warm path of every workspace, including those using none of
    /// this. Nothing else observes the difference — the answers are identical
    /// either way — so without a counter the regression is invisible.
    #[tokio::test]
    async fn a_config_with_no_reference_never_asks_the_driver_for_its_schema() {
        use crate::engine::driver::{
            ApplyTransitiveResponse, ConfigRequest as DriverConfigRequest,
            ConfigResponse as DriverConfigResponse, Driver as RawDriver, ParseResponse, RunRequest,
            RunResponse,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct Counting(Arc<AtomicUsize>);

        #[async_trait::async_trait]
        impl RawDriver for Counting {
            fn config(&self, _r: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
                Ok(DriverConfigResponse {
                    name: "counting".to_string(),
                })
            }
            fn schema(&self) -> crate::engine::driver::DriverSchema {
                self.0.fetch_add(1, Ordering::SeqCst);
                crate::engine::driver::DriverSchema {
                    accepts_deferred: true,
                    ..Default::default()
                }
            }
            async fn parse(
                &self,
                _r: crate::engine::driver::ParseRequest,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<ParseResponse> {
                anyhow::bail!("not used")
            }
            async fn apply_transitive(
                &self,
                _r: crate::engine::driver::ApplyTransitiveRequest,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<ApplyTransitiveResponse> {
                anyhow::bail!("not used")
            }
            async fn run<'a, 'io>(
                &self,
                _r: RunRequest<'a, 'io>,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not used")
            }
            async fn run_shell<'a, 'io>(
                &self,
                _r: RunRequest<'a, 'io>,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not used")
            }
        }

        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut engine = crate::engine::Engine::new(crate::engine::Config::for_tests(dir.path()))
            .expect("engine");
        engine
            .register_driver({
                let calls = Arc::clone(&calls);
                move |_init| Box::new(Counting(calls))
            })
            .expect("register");
        let engine = Arc::new(engine);
        // Registration reads the schema once to refuse a reserved option name;
        // what is measured here is the per-spec walk after it.
        let registered = calls.load(Ordering::SeqCst);

        let spec = |cfg: HashMap<String, Value>| crate::engine::provider::TargetSpec {
            addr: hmodel::htaddr::parse_addr("//auth:t").expect("addr"),
            driver: "counting".to_string(),
            config: cfg,
            ..Default::default()
        };

        // A config with no `${` anywhere: answered without touching the driver.
        engine
            .deferred_refs(
                &spec(cfg(&[("run", s("echo hi")), ("out", s("o.txt"))])),
                "counting",
            )
            .expect("no refs");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            registered,
            "schema built for nothing"
        );

        // One that does carry a reference still consults it — the gate skips the
        // lookup, it does not remove it.
        engine
            .deferred_refs(&spec(cfg(&[("run", s("${read://infra:v}"))])), "counting")
            .expect("a reference");
        assert!(calls.load(Ordering::SeqCst) > registered);
    }

    /// The producer runs outside the engine-wide cell, on the request that
    /// reads it: while it runs no cell exists for another request to wait on,
    /// and its failure memoizes nothing. A read that fails on the producer's
    /// output (here, none) is evicted.
    #[tokio::test]
    async fn a_producer_runs_outside_the_shared_cell_and_no_failure_is_memoized()
    -> anyhow::Result<()> {
        use crate::engine::driver::targetdef::{CacheConfig, Output};
        use crate::engine::driver::{
            ApplyTransitiveResponse, ConfigRequest as DriverConfigRequest,
            ConfigResponse as DriverConfigResponse, Driver as RawDriver, ParseResponse, RunRequest,
            RunResponse,
        };
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::Notify;

        /// Runs only when let through, then fails, or once `empty` is set
        /// succeeds with no output.
        struct Gated {
            started: Arc<Notify>,
            gate: Arc<Notify>,
            empty: Arc<AtomicBool>,
        }

        #[async_trait::async_trait]
        impl RawDriver for Gated {
            fn config(&self, _r: DriverConfigRequest) -> anyhow::Result<DriverConfigResponse> {
                Ok(DriverConfigResponse {
                    name: "gated".to_string(),
                })
            }
            fn schema(&self) -> crate::engine::driver::DriverSchema {
                crate::engine::driver::DriverSchema::default()
            }
            async fn parse(
                &self,
                r: crate::engine::driver::ParseRequest,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<ParseResponse> {
                Ok(ParseResponse {
                    target_def: TargetDef {
                        addr: r.target_spec.addr.clone(),
                        outputs: vec![Output {
                            group: String::new(),
                            paths: vec![],
                        }],
                        cache: CacheConfig::on(false),
                        hash: vec![1, 2, 3, 4],
                        ..Default::default()
                    },
                })
            }
            async fn apply_transitive(
                &self,
                r: crate::engine::driver::ApplyTransitiveRequest,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<ApplyTransitiveResponse> {
                Ok(ApplyTransitiveResponse {
                    target_def: r.target_def,
                })
            }
            async fn run<'a, 'io>(
                &self,
                _r: RunRequest<'a, 'io>,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                self.started.notify_one();
                self.gate.notified().await;
                if self.empty.load(Ordering::SeqCst) {
                    return Ok(RunResponse::default());
                }
                anyhow::bail!("producer is broken")
            }
            async fn run_shell<'a, 'io>(
                &self,
                _r: RunRequest<'a, 'io>,
                _c: &(dyn hcore::hasync::Cancellable + Send + Sync),
            ) -> anyhow::Result<RunResponse> {
                anyhow::bail!("not used")
            }
        }

        let dir = hcore::fsutil::tempdir()?;
        let started = Arc::new(Notify::new());
        let gate = Arc::new(Notify::new());
        let mut engine = Engine::new(crate::engine::Config::for_tests(dir.path()))?;
        let empty = Arc::new(AtomicBool::new(false));
        engine.register_driver(enclose::enclose!((started, gate, empty) move |_init| {
            Box::new(Gated { started, gate, empty })
        }))?;
        let provider = hbuiltins::pluginstatictarget::Provider::new(vec![
            hbuiltins::pluginstatictarget::Target {
                addr: "//infra:v".to_string(),
                driver: "gated".to_string(),
                ..Default::default()
            },
        ])?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let addr = TargetAddr {
            r#ref: hmodel::htaddr::parse_addr("//infra:v")?,
            output: None,
            filters: vec![],
        };
        let key = Arc::clone(&engine)
            .meta(rs.clone(), &addr.r#ref)
            .await?
            .hashin;

        let mut read = Box::pin(engine.read_deferred_value_cached(&rs, &addr));
        tokio::select! {
            biased;
            () = started.notified() => {}
            r = &mut read => anyhow::bail!("the read finished before its producer ran: {r:?}"),
        }
        let cell_key = format!("{key:?}");
        assert!(
            !hcore::hmemoizer::inventory()
                .iter()
                .any(|c| c.tag == "deferred_value" && c.key == cell_key),
            "the producer runs inside the engine-wide cell"
        );
        gate.notify_one();
        let failed = read.await.expect_err("the producer failed");
        assert!(format!("{failed:#}").contains("producer is broken"));
        assert!(engine.deferred_values.peek(&key).is_none());

        // The next request runs the producer again; now its output is no value.
        empty.store(true, Ordering::SeqCst);
        gate.notify_one();
        let failed = engine
            .read_deferred_value_cached(&engine.new_state(), &addr)
            .await
            .expect_err("no file to read");
        assert!(
            format!("{failed:#}").contains("produces 0 files"),
            "{failed:#}"
        );
        assert!(
            engine.deferred_values.peek(&key).is_none(),
            "a failed read stays memoized"
        );
        Ok(())
    }

    fn spec_of(config: HashMap<String, Value>) -> Arc<TargetSpec> {
        Arc::new(TargetSpec {
            addr: Addr::new(pkg(), "b".to_owned(), BTreeMap::new()),
            config,
            ..TargetSpec::default()
        })
    }

    fn refusal(config: HashMap<String, Value>) -> String {
        let err = split_spec(&spec_of(config)).err().expect("refused");
        hplugin::diagnostic::find_diagnostic(&err)
            .expect("a diagnostic")
            .message
            .clone()
    }

    /// Each string that holds a reference is split, at any depth; the others
    /// stay strings, and so does the spec the driver's is made from.
    #[test]
    fn the_driver_gets_each_reference_split() {
        let spec = spec_of(cfg(&[
            (
                "run",
                Value::List(vec![s("a ${read://a:b}"), s("${VAR:-x}")]),
            ),
            (
                "env",
                Value::Map(HashMap::from([("X".to_owned(), s("${resource:cpu}"))])),
            ),
            ("esc", s("$${read://a:b}")),
        ]));
        let SplitSpec {
            spec: split,
            references,
            any,
        } = split_spec(&spec).expect("split");
        assert!(any);
        let is_template = |v: &Value| matches!(v, Value::Template(_));
        match (&split.config["run"], &split.config["env"]) {
            (Value::List(run), Value::Map(env)) => {
                assert!(is_template(&run[0]) && !is_template(&run[1]));
                assert!(is_template(&env["X"]));
            }
            other => panic!("{other:?}"),
        }
        assert!(!is_template(&split.config["esc"]));
        match &spec.config["env"] {
            Value::Map(env) => assert!(!is_template(&env["X"])),
            other => panic!("{other:?}"),
        }
        // The split form holds the same references, and has nothing to split.
        assert_eq!(
            references,
            collect(&spec.config, &pkg()).expect("the text's")
        );
        let again = split_spec(&split).expect("split already");
        assert_eq!(again.references, references);
        assert!(Arc::ptr_eq(&again.spec, &split));
        // Nothing to split: the spec itself, not a copy.
        for (text, any) in [("${VAR} $${read://a:b}", true), ("$VAR", false)] {
            let plain = spec_of(cfg(&[("run", s(text))]));
            let split = split_spec(&plain).expect("plain");
            assert!(Arc::ptr_eq(&plain, &split.spec), "{text}");
            assert_eq!(split.any, any, "{text}");
        }
    }

    /// A word heph does not know is text, in a value and in a key: the driver
    /// gets the spec itself, so nothing of it moves its def hash.
    #[test]
    fn unknown_word_is_text() {
        for text in [
            "${secret://x}",
            "$$${reader://x}",
            "${resource://cpu}",
            "${A:-${secret://x}}",
        ] {
            let map = Value::Map(HashMap::from([(text.to_owned(), s(text))]));
            let spec = spec_of(cfg(&[("env", map.clone()), (text, Value::List(vec![map]))]));
            let split = split_spec(&spec).expect(text).spec;
            assert!(Arc::ptr_eq(&spec, &split), "{text}");
        }
    }

    #[test]
    fn reference_that_cannot_be_split_is_refused() {
        let at = |v: &str| refusal(env_cfg("env", v));
        let b = spec_of(HashMap::new()).addr.format();
        for (v, opening) in [
            ("${read://a:b", "${read://"),
            ("${A:-${read://a:b}}", "${read://"),
            ("-j${resource:cpu", "${resource:"),
        ] {
            assert_eq!(
                at(v),
                format!(
                    "{b}: `env.X` has `{opening}` where heph cannot read it: the reference is \
                     not closed, or is inside another `${{…}}`. Give it a value of its own."
                )
            );
        }
        // Closed nowhere, and no reference begins in it: refused as ever.
        let err = split_spec(&spec_of(env_cfg("env", "sed 's/${/X/'")))
            .err()
            .expect("unclosed");
        assert!(format!("{err:#}").contains("in `env.X`"), "{err:#}");
    }

    /// A map key at any depth, the options' own names included.
    #[test]
    fn key_refuses() {
        let map = |k: &str| Value::Map(HashMap::from([(k.to_owned(), s("v"))]));
        let b = spec_of(HashMap::new()).addr.format();
        let says = |at: &str| {
            format!(
                "{b}: `{at}` has a reference in a key, `x${{read://a:b}}`; heph resolves \
                 references in values only."
            )
        };
        let k = "x${read://a:b}";
        assert_eq!(refusal(cfg(&[("env", map(k))])), says("env"));
        assert_eq!(
            refusal(cfg(&[("sources", Value::List(vec![map(k)]))])),
            says("sources[0]")
        );
        assert_eq!(refusal(cfg(&[(k, s("v"))])), says("options"));
        assert!(
            refusal(cfg(&[("env", map("${read://a"))])).contains("`env` has `${read://` where")
        );
    }

    #[test]
    fn escape_in_a_key_is_kept() {
        for k in ["$${read://a:b}", "${VAR}", "a${", "${read:"] {
            let inner = Value::Map(HashMap::from([(k.to_owned(), s("v"))]));
            let spec = spec_of(cfg(&[("a", Value::List(vec![inner]))]));
            let split = split_spec(&spec).expect(k).spec;
            assert!(Arc::ptr_eq(&spec, &split), "{k}");
        }
    }

    #[test]
    fn a_plain_config_finds_nothing_and_allocates_nothing() {
        let refs =
            collect(&cfg(&[("run", s("echo hi")), ("out", s("o.txt"))]), &pkg()).expect("collect");
        assert!(refs.is_empty());
    }

    #[test]
    fn a_reference_is_found_with_the_path_that_wanted_it() {
        let refs = collect(
            &cfg(&[("role", s("${read://infra/cloud:role-arn}"))]),
            &pkg(),
        )
        .expect("collect");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "role");
        assert_eq!(
            refs[0].producers[0].addr.to_string(),
            "//infra/cloud:role-arn"
        );
    }

    /// The shape a flat per-field schema could not describe, and the reason the
    /// walk is over the raw value tree: a credential's `sources` is a list of maps
    /// of maps.
    #[test]
    fn a_reference_nested_inside_a_list_of_maps_is_found() {
        let inner = Value::Map(HashMap::from([(
            "present".to_string(),
            Value::Map(HashMap::from([(
                "env".to_string(),
                Value::Map(HashMap::from([(
                    "CLOUD_ROLE".to_string(),
                    s("${read://infra/cloud:role-arn}"),
                )])),
            )])),
        )]));
        let refs =
            collect(&cfg(&[("sources", Value::List(vec![inner]))]), &pkg()).expect("collect");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].path, "sources[0].present.env.CLOUD_ROLE");
    }

    #[test]
    fn a_relative_address_resolves_against_the_declaring_package() {
        let refs = collect(&cfg(&[("role", s("${read://auth:arn}"))]), &pkg()).expect("collect");
        assert_eq!(refs[0].producers[0].addr.to_string(), "//auth:arn");
    }

    #[test]
    fn a_template_may_mix_literals_and_references() {
        let refs = collect(
            &cfg(&[(
                "image",
                s("${read://infra:registry}/app:${read://infra:version}"),
            )]),
            &pkg(),
        )
        .expect("collect");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].producers.len(), 2);
        assert_eq!(inputs_for(&refs).len(), 2, "one edge per producer");
    }

    #[test]
    fn one_producer_named_twice_has_an_input_per_place() {
        let list = Value::List(vec![s("${read://infra:x}"), s("${read://infra:x}")]);
        let refs = collect(
            &cfg(&[("b", list), ("a", s("${read://infra:x} ${read://infra:x}"))]),
            &pkg(),
        )
        .expect("collect");
        let ids: Vec<_> = inputs_for(&refs).into_iter().map(|i| i.origin_id).collect();
        assert_eq!(
            ids,
            [
                "option|read|a|0",
                "option|read|a|1",
                "option|read|b[0]|0",
                "option|read|b[1]|0",
            ],
        );
    }

    /// Two references in one field are read in two places: under one id,
    /// swapping the two producers' contents would keep the consumer's key.
    #[test]
    fn two_references_in_one_field_have_two_ids() {
        let refs = collect(
            &cfg(&[("image", s("${read://infra:registry}/${read://infra:tag}"))]),
            &pkg(),
        )
        .expect("collect");
        let ids: Vec<_> = inputs_for(&refs).into_iter().map(|i| i.origin_id).collect();
        assert_eq!(ids, ["option|read|image|0", "option|read|image|1"]);
    }

    /// Two fields never spell one path, whatever their keys hold: `a: {b}`
    /// and `"a.b"`, a list's entry and a key that reads like one.
    #[test]
    fn a_field_path_names_one_field() {
        let map = |pairs: &[(&str, Value)]| Value::Map(cfg(pairs));
        let vars = map(&[
            ("a.b", s("${read://p:one}")),
            ("a", map(&[("b", s("${read://p:two}"))])),
            ("l", Value::List(vec![s("${read://p:three}")])),
            ("l[0]", s("${read://p:four}")),
        ]);
        let refs = collect(&cfg(&[("vars", vars)]), &pkg()).expect("collect");
        let ids: std::collections::BTreeSet<_> =
            inputs_for(&refs).into_iter().map(|i| i.origin_id).collect();
        assert_eq!(ids.len(), 4, "{ids:?}");
    }

    /// An edge through a credential says which by its position among those
    /// that have edges: two credentials alike but for their names stay apart,
    /// renaming one moves nothing, nor does one without edges beside it. None
    /// shares an id with the target's own.
    #[test]
    fn an_edge_through_a_credential_carries_its_position() {
        let refs = |v: &str| collect(&cfg(&[("role", s(v))]), &pkg()).expect("collect");
        let (one, plain, two) = (refs("${read://p:one}"), refs("x"), refs("${read://p:two}"));
        let edges = |refs: &[&[DeferredRef]]| -> Vec<(String, String)> {
            inputs_through_credentials(refs.iter().copied())
                .into_iter()
                .map(|i| (i.r#ref.to_string(), i.origin_id))
                .collect()
        };
        let want = [
            ("//p:one", "option|credential[0]|read|role|0"),
            ("//p:two", "option|credential[1]|read|role|0"),
        ]
        .map(|(r, id)| (r.to_owned(), id.to_owned()));
        assert_eq!(edges(&[&one, &two]), want);
        assert_eq!(edges(&[&plain, &one, &plain, &two]), want);
        assert_eq!(inputs_for(&one)[0].origin_id, "option|read|role|0");
    }

    /// One `${src://…}` in two fields is two inputs, and each field finds the
    /// staged file by its own, also beside a `${read://…}` of the same target.
    #[test]
    fn a_src_reference_in_two_fields_is_found_by_its_own_id() {
        let def = TargetDef {
            addr: hmodel::htaddr::parse_addr("//p:t").expect("addr"),
            ..Default::default()
        };
        let refs = collect(
            &cfg(&[
                ("a", s("${src://t:tool} build")),
                ("b", s("run ${read://t:tool} ${src://t:tool}")),
            ]),
            &pkg(),
        )
        .expect("collect");
        let ids: Vec<_> = inputs_for(&refs).into_iter().map(|i| i.origin_id).collect();
        assert_eq!(ids, ["option|src|a|0", "option|read|b|0", "option|src|b|1"]);
        let read = BTreeMap::from([("//t:tool".to_owned(), "v".to_owned())]);
        let out = Engine::render_deferred(&def, &refs, &read, rt(None)).expect("render");
        let srcs: Vec<_> = out
            .iter()
            .map(|(field, value)| match value {
                DeferredValue::NeedsSandbox { srcs, .. } => srcs["//t:tool"].as_str(),
                DeferredValue::Ready(_) => panic!("{field}: {value:?}"),
            })
            .collect();
        assert_eq!(srcs, ["option|src|a|0", "option|src|b|1"]);
    }

    /// The cell that matters. `runtime: true` would merge the producer's
    /// transitive tools, deps and env into every consumer and stage its file into
    /// the sandbox — a credential target must not inherit Terraform's environment.
    #[test]
    fn a_deferred_edge_is_hashed_and_not_staged() {
        let refs = collect(&cfg(&[("role", s("${read://infra:arn}"))]), &pkg()).expect("collect");
        let inputs = inputs_for(&refs);
        assert!(inputs[0].hashed, "the producer's content must reach hashin");
        assert!(
            !inputs[0].runtime,
            "the producer's environment must not reach the consumer"
        );
        assert!(inputs[0].origin_id.starts_with("option|"));
    }

    /// A deferred edge says which kind of reference it came from, typed.
    #[test]
    fn a_deferred_edge_carries_its_kind() {
        let refs = collect(
            &cfg(&[
                ("a", s("${read://infra:arn}")),
                ("b", s("${src://tools:go}")),
            ]),
            &pkg(),
        )
        .expect("collect");
        let mut origins: Vec<_> = inputs_for(&refs)
            .iter()
            .map(|i| (i.r#ref.r#ref.format(), i.origin))
            .collect();
        origins.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            origins,
            [
                ("//infra:arn".to_owned(), InputOrigin::Read),
                ("//tools:go".to_owned(), InputOrigin::Src),
            ]
        );
    }

    fn origin_input(origin_id: &str, origin: InputOrigin) -> Input {
        Input {
            dep_name: String::new(),
            r#ref: TargetAddr::parse("//p:dep", &pkg()).expect("addr"),
            mode: InputMode::Standard,
            origin_id: origin_id.to_owned(),
            annotations: BTreeMap::new(),
            hashed: true,
            runtime: true,
            origin,
        }
    }

    /// Blame names the option from the typed origin, whatever the id's text
    /// would suggest: an id is never read for its parts.
    #[test]
    fn declared_origin_reads_the_typed_origin_not_the_id() {
        for (id, origin, want) in [
            ("dep|g|0", InputOrigin::Deps, "deps"),
            ("tool||0", InputOrigin::Tools, "tools"),
            ("scratch|0", InputOrigin::Scratch, "scratch"),
            ("credential|0", InputOrigin::Credentials, "credentials"),
            ("runtime_dep||0", InputOrigin::RuntimeDeps, "runtime_deps"),
            ("hash_dep||0", InputOrigin::HashDeps, "hash_deps"),
            ("option|read|run[0]", InputOrigin::Read, "${read://}"),
            ("option|src|run[0]", InputOrigin::Src, "${src://}"),
            // The id says one thing, the field another: the field wins.
            ("dep|g|0", InputOrigin::Tools, "tools"),
            ("option|src|env.X", InputOrigin::Credentials, "credentials"),
            ("anything", InputOrigin::Read, "${read://}"),
        ] {
            assert_eq!(
                declared_origin(&origin_input(id, origin)),
                Some(want),
                "{id} {origin:?}"
            );
        }
    }

    /// An input whose builder did not say names no option, even when its
    /// id reads like a known one: the id is internal correlation, never
    /// shown in the option's place.
    #[test]
    fn an_unspecified_origin_names_no_option() {
        for id in ["dep|g|0", "tool||0", "option|read|run[0]", "group:0", ""] {
            assert_eq!(
                declared_origin(&origin_input(id, InputOrigin::Unspecified)),
                None,
                "{id}"
            );
        }
    }

    #[test]
    fn an_unrecognized_kind_is_not_ours_and_is_left_alone() {
        let refs = collect(
            &cfg(&[("run", s("echo ${FOO:-default} ${OUT} $$literal"))]),
            &pkg(),
        )
        .expect("collect");
        assert!(refs.is_empty());
    }

    /// The two kinds are two *cells*, and the dedup has to know that.
    ///
    /// `collect` sorts refs by their whole field text, so `"${read://a:b}"`
    /// sorts before `"${src://a:b}"`. Deduping on the address alone therefore
    /// kept the `read` edge and dropped the `src` one — the artifact was never
    /// staged, `${src://a:b}` resolved to a path that did not exist, and which
    /// of the two survived depended on the surrounding literal characters.
    #[test]
    fn one_producer_named_by_both_kinds_gets_both_edges() {
        let both = |a: &str, b: &str| {
            let refs = collect(&cfg(&[("x", s(a)), ("y", s(b))]), &pkg()).expect("collect");
            let mut inputs = inputs_for(&refs);
            inputs.sort_by_key(|i| i.runtime);
            assert_eq!(inputs.len(), 2, "{a} {b}");
            assert!(!inputs[0].runtime, "read is not staged");
            assert!(inputs[1].runtime, "src is staged");
            assert!(inputs.iter().all(|i| i.hashed));
            assert_ne!(inputs[0].origin_id, inputs[1].origin_id);
            assert!(
                inputs[1].annotations.contains_key(DEFERRED_SRC_ANNOTATION),
                "src is excluded from the transitive merge"
            );
            assert!(!inputs[0].annotations.contains_key(DEFERRED_SRC_ANNOTATION));
        };
        // Both sort orders, because the bug depended on which text sorted first.
        both("${read://a:b}", "${src://a:b}");
        both("z ${src://a:b}", "a ${read://a:b}");
    }

    /// I6: the fourth cell. Unhashed (the producer's content stays out of the
    /// key), unstaged (the host reads the bytes, and `runtime: false` keeps the
    /// producer's `transitive` out), typed as a runtime read, and carrying no
    /// annotation — neither the `${src:}` mark nor a credential's.
    #[test]
    fn a_runtime_read_edge_is_unhashed_and_not_staged() {
        for text in [
            "${runtime_read://infra:version}",
            "v=${runtime_read://infra:version|txt}",
        ] {
            let refs = collect(&cfg(&[("run", s(text))]), &pkg()).expect(text);
            let inputs = inputs_for(&refs);
            assert_eq!(inputs.len(), 1, "{text}");
            let i = &inputs[0];
            assert!(
                !i.hashed,
                "{text}: the producer's content must not reach hashin"
            );
            assert!(!i.runtime, "{text}: a runtime read is never staged");
            assert_eq!(i.origin, InputOrigin::RuntimeRead, "{text}");
            assert!(i.annotations.is_empty(), "{text}: {:?}", i.annotations);
            assert!(
                i.origin_id.starts_with("option|runtime_read|"),
                "{text}: {}",
                i.origin_id
            );
            assert_eq!(i.r#ref.r#ref.format(), "//infra:version", "{text}");
        }
    }

    /// A credential may reference only what becomes a hashed input of its
    /// consumer: a kind that does not is refused, by that and by no list.
    #[test]
    fn a_credential_refuses_every_reference_no_key_holds() {
        let cred = hmodel::htaddr::parse_addr("//auth:c").expect("addr");
        let check = |text: &str| {
            let refs = collect(&cfg(&[("role", s(text))]), &pkg()).expect(text);
            refuse_in_credential(&refs, &cred)
        };
        for text in ["${read://p:a}", "${src://p:a}", "${resource}", "plain"] {
            check(text).expect(text);
        }
        for text in [
            "${runtime_read://p:a}",
            "${resource:cpu}",
            "${endpoint:debug}",
        ] {
            let err = check(&format!("${{read://p:a}}-{text}")).expect_err(text);
            let refused = format!("a credential refuses `{text}`, whose value is in no cache key");
            assert!(err.to_string().contains(&refused), "{err:#}");
        }
    }

    /// D11: a `${read:}` and a `${runtime_read:}` of one producer are two cells,
    /// whichever field text sorts first — and the hashed one is never the one
    /// dropped, or the producer's content would leave a key that asked for it.
    #[test]
    fn read_and_runtime_read_of_one_producer_keep_both_edges() {
        let both = |fields: &[(&str, &str)]| {
            let config: Vec<(&str, Value)> = fields.iter().map(|(k, v)| (*k, s(v))).collect();
            let refs = collect(&cfg(&config), &pkg()).expect("collect");
            let inputs = inputs_for(&refs);
            assert_eq!(inputs.len(), 2, "{fields:?}");
            let hashed: Vec<_> = inputs.iter().filter(|i| i.hashed).collect();
            assert_eq!(hashed.len(), 1, "{fields:?}: the hashed edge survives");
            assert_eq!(hashed[0].origin, InputOrigin::Read, "{fields:?}");
            let unhashed: Vec<_> = inputs.iter().filter(|i| !i.hashed).collect();
            assert_eq!(unhashed[0].origin, InputOrigin::RuntimeRead, "{fields:?}");
            assert!(
                inputs.iter().all(|i| !i.runtime),
                "{fields:?}: neither stages"
            );
            assert!(
                inputs.iter().all(|i| i.r#ref.r#ref.format() == "//a:b"),
                "{fields:?}"
            );
            assert_ne!(inputs[0].origin_id, inputs[1].origin_id, "{fields:?}");
        };
        // `read` text sorts first…
        both(&[("x", "${read://a:b}"), ("y", "${runtime_read://a:b}")]);
        // …and `runtime_read` text sorts first.
        both(&[("x", "z ${read://a:b}"), ("y", "a ${runtime_read://a:b}")]);
        // One field naming both, either way round.
        both(&[("x", "${runtime_read://a:b} ${read://a:b}")]);
        both(&[("x", "${read://a:b} ${runtime_read://a:b}")]);
    }

    /// D11, the staged side: `${src:}` and `${runtime_read:}` of one producer
    /// keep both edges, each in its own cell.
    #[test]
    fn src_and_runtime_read_of_one_producer() {
        let both = |a: &str, b: &str| {
            let refs = collect(&cfg(&[("x", s(a)), ("y", s(b))]), &pkg()).expect("collect");
            let inputs = inputs_for(&refs);
            assert_eq!(inputs.len(), 2, "{a} {b}");
            let src = inputs
                .iter()
                .find(|i| i.origin == InputOrigin::Src)
                .expect("src edge");
            assert!(src.hashed && src.runtime, "{a} {b}");
            assert!(src.annotations.contains_key(DEFERRED_SRC_ANNOTATION));
            let rr = inputs
                .iter()
                .find(|i| i.origin == InputOrigin::RuntimeRead)
                .expect("runtime_read edge");
            assert!(!rr.hashed && !rr.runtime, "{a} {b}");
            assert!(rr.annotations.is_empty());
        };
        both("${src://a:b}", "${runtime_read://a:b}");
        both("z ${src://a:b}", "a ${runtime_read://a:b}");
    }

    /// D10: one field naming every kind is substituted completely. Without a
    /// sandbox the host finishes it; with a `${src:}` it hands the runtime read
    /// on with the other values, so the completing pass (driver-support's
    /// `complete_deferred`, tested there under this name) has it.
    #[test]
    fn one_field_mixing_runtime_read_with_read_src_resource() {
        use hplugin::driver::Allotment;
        let def = TargetDef {
            addr: hmodel::htaddr::parse_addr("//auth:t").expect("addr"),
            ..Default::default()
        };
        let no_src = "${runtime_read://v:ver} ${read://c:cfg} -j${resource:cpu}";
        let with_src = "${src://t:tool} ${runtime_read://v:ver} ${read://c:cfg} -j${resource:cpu}";
        let refs = collect(&cfg(&[("a", s(no_src)), ("b", s(with_src))]), &pkg()).expect("collect");
        let by_addr = BTreeMap::from([
            ("//v:ver".to_string(), "1.2.3".to_string()),
            ("//c:cfg".to_string(), "on".to_string()),
        ]);
        let cpu = Allotment::new([("cpu".to_string(), "4".to_string())]);
        let out = Engine::render_deferred(&def, &refs, &by_addr, rt(Some(&cpu))).expect("render");

        match out.get(no_src) {
            Some(DeferredValue::Ready(v)) => assert_eq!(v, "1.2.3 on -j4"),
            other => panic!("{other:?}"),
        }
        match out.get(with_src) {
            Some(DeferredValue::NeedsSandbox { reads, srcs }) => {
                assert_eq!(
                    reads,
                    &BTreeMap::from([
                        ("//c:cfg".to_string(), "on".to_string()),
                        ("//v:ver".to_string(), "1.2.3".to_string()),
                    ]),
                    "the runtime read travels with the read values"
                );
                assert_eq!(srcs.keys().collect::<Vec<_>>(), ["//t:tool"]);
            }
            other => panic!("{other:?}"),
        }
    }

    /// A `${src:}` edge is `(hashed, staged)` and a `${read:}` edge is not.
    #[test]
    fn the_two_kinds_land_in_different_cells() {
        let src = inputs_for(&collect(&cfg(&[("v", s("${src://a:b}"))]), &pkg()).expect("collect"));
        assert_eq!(src.len(), 1);
        assert!(src[0].hashed && src[0].runtime);

        let read =
            inputs_for(&collect(&cfg(&[("v", s("${read://a:b}"))]), &pkg()).expect("collect"));
        assert_eq!(read.len(), 1);
        assert!(read[0].hashed && !read[0].runtime);
    }

    /// `|group` narrows a multi-output producer, exactly as it does on a dep.
    #[test]
    fn a_reference_may_name_an_output_group() {
        let refs = collect(&cfg(&[("v", s("${src://tools:cli|bin}"))]), &pkg()).expect("collect");
        assert_eq!(refs[0].producers[0].addr.output.as_deref(), Some("bin"));
        assert_eq!(refs[0].producers[0].addr.r#ref.format(), "//tools:cli");
    }

    /// Bash keeps every form it had: only an absolute address is heph's.
    #[test]
    fn a_shell_brace_form_is_not_collected() {
        for bash in [
            "${src:0:3}",
            "${src::3}",
            "${src::-1}",
            "${FOO:-default}",
            "${OUT}",
        ] {
            let refs = collect(&cfg(&[("run", s(bash))]), &pkg()).expect("collect");
            assert!(refs.is_empty(), "{bash}");
        }
    }

    /// An argument that *starts* like an address and then is not one is a typo,
    /// and is loud. One that never looked like an address at all is somebody
    /// else's syntax and is left alone — that is the whole claiming rule, and the
    /// two halves are tested together because the boundary is the point.
    #[test]
    fn a_malformed_address_is_rejected_but_a_shell_form_is_not() {
        let err = collect(&cfg(&[("role", s("${read://infra/role-arn}"))]), &pkg())
            .expect_err("a claimed argument that will not parse");
        let msg = format!("{err:#}");
        assert!(msg.contains("not a target address"), "{msg}");
        assert!(msg.contains("`role`"), "must name the field: {msg}");

        // Not claimed, so not heph's business — it reaches the tool verbatim,
        // exactly as it did before this feature existed.
        for untouched in ["${read:not an address}", "${read:infra:role-arn}"] {
            let refs = collect(&cfg(&[("role", s(untouched))]), &pkg()).expect("left alone");
            assert!(refs.is_empty(), "{untouched}");
        }
    }

    /// The order of synthesized inputs must not depend on `HashMap` iteration
    /// order, or a def's input list — and every diagnostic over it — reshuffles
    /// between runs.
    #[test]
    fn the_walk_is_deterministic() {
        let c = cfg(&[
            ("z", s("${read://infra:z}")),
            ("a", s("${read://infra:a}")),
            ("m", s("${read://infra:m}")),
        ]);
        let first = collect(&c, &pkg()).expect("collect");
        for _ in 0..8 {
            assert_eq!(collect(&c, &pkg()).expect("collect"), first);
        }
        let paths: Vec<&str> = first.iter().map(|r| r.path.as_str()).collect();
        assert_eq!(paths, vec!["a", "m", "z"]);
    }

    /// `{field: {"X": v}}` — one value of an env-shaped map.
    fn env_cfg(field: &str, v: &str) -> HashMap<String, Value> {
        cfg(&[(field, Value::Map(HashMap::from([("X".to_string(), s(v))])))])
    }

    /// `${resource:<pool name>}` is collected (so the link check and the run see
    /// it) but names no producer, so it adds no edge; an argument that is not a
    /// well-formed pool name is somebody else's text, collected as nothing.
    #[test]
    fn a_resource_reference_is_collected_without_an_edge() {
        let refs = collect(&env_cfg("env", "-j${resource:cpu}"), &pkg()).expect("collect");
        assert_eq!(refs.len(), 1);
        assert!(refs[0].producers.is_empty());
        assert!(inputs_for(&refs).is_empty(), "no producer, no edge");
        assert!(!refs[0].needs_sandbox());

        // Two in one value, and beside a `read`: one field, one edge.
        let refs = collect(
            &env_cfg(
                "runtime_env",
                "${resource:cpu}/${resource:memory}@${read://infra:x}",
            ),
            &pkg(),
        )
        .expect("collect");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].producers.len(), 1);
        assert_eq!(inputs_for(&refs).len(), 1);

        // Any well-formed pool name is claimed, known to the engine or not:
        // which ones are pools is the engine's, checked at link.
        for claimed in ["${resource:cpus}", "${resource:nope}", "${resource:gpu}"] {
            let refs = collect(&env_cfg("env", claimed), &pkg()).expect(claimed);
            assert_eq!(refs.len(), 1, "{claimed}");
            assert!(refs[0].producers.is_empty(), "{claimed}");
        }
        for other in [
            "${resource:}",
            "${resource:CPU}",
            "${resource:cpu:-1}",
            "${resource:-x}",
            "${resource://cpu}",
            "${resource:ćpu}",
            "${resources:cpu}",
            "${resource}",
            "$${resource:cpu}",
        ] {
            assert!(
                collect(&env_cfg("env", other), &pkg())
                    .expect("passes through")
                    .is_empty(),
                "{other}"
            );
            assert!(
                collect(&cfg(&[("vars", s(other))]), &pkg())
                    .expect("passes through")
                    .is_empty(),
                "{other}"
            );
        }
        // Shell nesting is somebody else's text, in a deferrable field too.
        let shell = "${INF_PUBLIC_MGMT_DOMAIN:-${INF_MGMT_DOMAIN}}";
        assert!(
            collect(&env_cfg("env", shell), &pkg())
                .expect("passes through")
                .is_empty()
        );
        assert_eq!(
            collect(
                &env_cfg("env", &format!("{shell} ${{resource:cpu}}")),
                &pkg()
            )
            .expect("collected")
            .len(),
            1
        );
        // Unterminated and nested fail in the tokenizer, naming the field.
        for broken in ["-j${resource:cpu", "${X:-${resource:cpu}}"] {
            let err = collect(&env_cfg("env", broken), &pkg()).expect_err(broken);
            assert!(format!("{err:#}").contains("`env.X`"), "{err:#}");
        }
    }

    /// `${resource:…}` is accepted in every deferrable field, not only the env
    /// maps: the engine gates nothing by field name.
    #[test]
    fn a_resource_reference_is_collected_in_any_field() {
        for (field, v) in [
            (
                "vars",
                Value::Map(HashMap::from([("N".to_string(), s("${resource:cpu}"))])),
            ),
            ("dest", s("reg/x:${resource:memory}")),
            ("run", Value::List(vec![s("make -j${resource:cpu}")])),
            ("env", s("${resource:cpu}")),
            (
                "sources",
                Value::List(vec![Value::Map(HashMap::from([(
                    "present".to_string(),
                    Value::Map(HashMap::from([(
                        "env".to_string(),
                        Value::Map(HashMap::from([("N".to_string(), s("${resource:cpu}"))])),
                    )])),
                )]))]),
            ),
        ] {
            let refs = collect(&cfg(&[(field, v)]), &pkg()).expect(field);
            assert_eq!(refs.len(), 1, "{field}");
            assert!(refs[0].producers.is_empty(), "{field}: no edge");
        }
    }

    #[test]
    fn a_resource_reference_renders_from_the_allotment() {
        use hplugin::driver::Allotment;
        let def = TargetDef {
            addr: hmodel::htaddr::parse_addr("//auth:t").expect("addr"),
            ..Default::default()
        };
        let refs = collect(
            &cfg(&[(
                "env",
                Value::Map(HashMap::from([
                    ("a".to_string(), s("-j${resource:cpu} ${FOO:-d} $$")),
                    ("b".to_string(), s("${read://infra:x}:${resource:cpu}")),
                    ("m".to_string(), s("${resource:memory}")),
                ])),
            )]),
            &pkg(),
        )
        .expect("collect");
        let by_addr = BTreeMap::from([("//infra:x".to_string(), "${resource:cpu}".to_string())]);
        let three = Allotment::new([
            ("cpu".to_string(), "3".to_string()),
            ("memory".to_string(), "4096".to_string()),
        ]);
        let out = Engine::render_deferred(&def, &refs, &by_addr, rt(Some(&three))).expect("render");
        let ready = |k: &str| match out.get(k) {
            Some(DeferredValue::Ready(v)) => v.clone(),
            other => panic!("{k}: {other:?}"),
        };
        assert_eq!(ready("-j${resource:cpu} ${FOO:-d} $$"), "-j3 ${FOO:-d} $$");
        // Single pass: a producer whose bytes look like a reference stays text.
        assert_eq!(
            ready("${read://infra:x}:${resource:cpu}"),
            "${resource:cpu}:3"
        );
        assert_eq!(ready("${resource:memory}"), "4096");

        // A pool the run was granted none of is left as written (the link
        // check refuses it for a known pool before any run).
        let no_mem = Allotment::new([("cpu".to_string(), "1".to_string())]);
        let out =
            Engine::render_deferred(&def, &refs, &by_addr, rt(Some(&no_mem))).expect("render");
        assert!(
            matches!(out.get("${resource:memory}"), Some(DeferredValue::Ready(v)) if v == "${resource:memory}")
        );

        // No allotment at all: heph's bug, said so.
        let err =
            Engine::render_deferred(&def, &refs, &by_addr, rt(None)).expect_err("no allotment");
        assert!(format!("{err:#}").contains("bug in heph"), "{err:#}");
    }

    static NO_ENDPOINTS: std::sync::LazyLock<hplugin::driver::EndpointBinding> =
        std::sync::LazyLock::new(Default::default);

    fn rt(allotment: Option<&hplugin::driver::Allotment>) -> hplugin::driver::RuntimeValues<'_> {
        hplugin::driver::RuntimeValues {
            allotment,
            endpoints: &NO_ENDPOINTS,
        }
    }

    /// `${endpoint:…}` is a typed runtime ref with no edge, rendered from the
    /// run's own binding as `127.0.0.1:<port>`; a field that also names a
    /// `${src:}` is handed on whole; with no port bound the render fails
    /// naming the endpoint; a claimed spelling that is no name is refused by
    /// the walk.
    #[test]
    fn an_endpoint_reference_is_typed_and_renders_from_the_binding() {
        use hplugin::driver::{Allotment, EndpointBinding, RuntimeValues};
        let def = TargetDef {
            addr: hmodel::htaddr::parse_addr("//p:t").expect("addr"),
            ..Default::default()
        };
        let run = "dlv --listen=${endpoint:debug} -j${resource:cpu} ${endpoint:x:-1}";
        let mixed = "${src://t:tool} ${endpoint:debug}";
        let refs = collect(&cfg(&[("a", s(run)), ("b", s(mixed))]), &pkg()).expect("collect");
        let debug = hmodel::endpoint::EndpointName::new("debug").expect("name");
        let by_raw = |raw: &str| refs.iter().find(|r| r.raw == raw).expect(raw);
        assert_eq!(
            by_raw(run).runtime,
            [
                RuntimeRef::Endpoint(debug.clone()),
                RuntimeRef::Resource(hplugin::provider::PoolName::cpu()),
            ]
        );
        assert!(by_raw(run).producers.is_empty());
        assert_eq!(inputs_for(&refs).len(), 1, "only the ${{src:}} is an edge");

        let cpu = Allotment::new([("cpu".to_string(), "2".to_string())]);
        let ports =
            EndpointBinding::new([(debug, std::num::NonZeroU16::new(41234).expect("port"))]);
        let runtime = RuntimeValues {
            allotment: Some(&cpu),
            endpoints: &ports,
        };
        let out = Engine::render_deferred(&def, &refs, &BTreeMap::new(), runtime).expect("render");
        assert!(
            matches!(out.get(run), Some(DeferredValue::Ready(v))
                if v == "dlv --listen=127.0.0.1:41234 -j2 ${endpoint:x:-1}"),
            "{out:?}"
        );
        assert!(
            matches!(out.get(mixed), Some(DeferredValue::NeedsSandbox { .. })),
            "{out:?}"
        );

        let err = Engine::render_deferred(&def, &refs, &BTreeMap::new(), rt(Some(&cpu)))
            .expect_err("unbound");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("`${endpoint:debug}`") && msg.contains("bound no port"),
            "{msg}"
        );

        for typo in ["${endpoint:}", "--listen=${endpoint:dëbug}"] {
            let err = collect(&cfg(&[("a", s(typo))]), &pkg()).expect_err(typo);
            assert!(
                format!("{err:#}").contains("is not an endpoint name"),
                "{typo}: {err:#}"
            );
        }
        // A credential declaration refuses one (EP2).
        let cred = hmodel::htaddr::parse_addr("//auth:c").expect("addr");
        let err = refuse_in_credential(&refs, &cred).expect_err("credential");
        assert!(
            format!("{err:#}").contains("refuses `${endpoint:debug}`"),
            "{err:#}"
        );
    }
}
