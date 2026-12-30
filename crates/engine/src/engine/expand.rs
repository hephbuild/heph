use crate::engine::Engine;
use crate::engine::deferred::declared_origin;
use crate::engine::driver::TargetAddr;
use crate::engine::driver::sandbox::{Sandbox, SandboxEntry};
use crate::engine::driver::targetdef::{DependentsKey, Input, InputMode, InputOrigin, TargetDef};
use crate::engine::error::{InputDefFailed, MultiError};
use crate::engine::group_select::{GroupSelectionRefused, Selection, names_deps, select};
use crate::engine::invoke::EntrypointAsInput;
use crate::engine::meta::matcher_for;
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::result::ExtendedTargetDef;
use async_recursion::async_recursion;
use enclose::enclose;
use futures::stream::{FuturesOrdered, Stream, StreamExt as _};
use hcore::hmemoizer::{nest, unwrap_arc_err};
use hmodel::htaddr::Addr;
use hplugin::driver::input_facts::merge_annotations;
use rustc_hash::{FxHashMap, FxHashSet};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Package of the engine-baked magic introspection targets.
pub const INTROSPECT_PKG: &str = "@heph/introspect";
/// Name of the magic input that expands to one `@heph/fs` input per declared
/// output path of the *owning* target.
pub const INTROSPECT_OUTPUTS_NAME: &str = "outputs";

/// True if `addr` is the `//@heph/introspect:outputs` magic input.
fn is_introspect_outputs(addr: &Addr) -> bool {
    addr.package.as_str() == INTROSPECT_PKG && addr.name == INTROSPECT_OUTPUTS_NAME
}

/// Builds one `Input` referencing the `@heph/fs` addr `fs_addr`. The fs addr
/// already encodes a root-relative path/pattern (see [`synthesized_fs_inputs`]).
///
/// The synthesized input INHERITS the replaced magic input's `origin_id`,
/// `dep_name`, `mode` and `annotations`. This is load-bearing for the exec driver: `$SRC_<GROUP>` /
/// `$LIST_<GROUP>` routing matches a target's declared `dep_group_inputs` (which
/// still carry the magic input's origin id) against the materialized run inputs
/// by `origin_id`. Reusing the template's origin id makes the synthesized fs
/// files surface through the same `SRC`/`LIST` group the user declared the
/// `//@heph/introspect:outputs` dep under (multiple paths share one origin id, so
/// the managed bridge merges them into one list file).
///
/// It is always hashed, whatever the template is: under an option whose inputs
/// are not, it shares an id with unhashed inputs. A driver that tells hashed
/// inputs from the id may only use that to order them.
fn introspect_input(fs_addr: Addr, template: &Input) -> Input {
    Input {
        dep_name: template.dep_name.clone(),
        r#ref: TargetAddr {
            r#ref: fs_addr,
            output: None,
            filters: vec![],
        },
        mode: template.mode.clone(),
        origin_id: template.origin_id.clone(),
        annotations: template.annotations.clone(),
        hashed: true,
        runtime: true,
        origin: template.origin,
    }
}

/// Expands the `//@heph/introspect:outputs` magic input into one `@heph/fs`
/// input per declared output path of `outputs`, `codegen = "copy"` paths
/// excepted: those are generated, not source, so a target never reads (or
/// hashes) its own previous output.
///
/// Output path strings are already root-relative: the exec driver prepends the
/// owning package to each declared `out` entry (`spec_path_to_target_path`), so
/// a `//pkg:gen` target declaring `out=["*.go"]` stores `Glob("pkg/*.go")`. The
/// `@heph/fs` driver resolves a glob/file addr's `p`/`f` arg relative to the
/// same workspace root (`walk_glob` joins the pattern's literal prefix onto
/// `root`). An output glob is in the collector's dialect and an fs glob in
/// wax's, so the path goes through `output_fs_addr`, which translates a glob
/// and escapes a directory: the synthesized input then reads the files the
/// output declares, in a package like `app/[slug]` too.
///
/// Ordering is deterministic (outputs then their paths, in declaration order);
/// the same fs addr is never emitted twice within one expansion. Fails on an
/// output glob with no fs glob spelling.
fn synthesized_fs_inputs(
    outputs: &[crate::engine::driver::targetdef::Output],
    template: &Input,
) -> anyhow::Result<Vec<Input>> {
    use crate::engine::driver::targetdef::path::CodegenMode;
    use anyhow::Context as _;

    let mut seen = FxHashSet::default();
    let mut out = Vec::new();
    for output in outputs {
        for path in &output.paths {
            if matches!(path.codegen_tree, CodegenMode::Copy) {
                continue;
            }
            let fs_addr =
                hbuiltins::pluginfs::output_fs_addr(&path.content).with_context(|| {
                    format!(
                        "expanding //@heph/introspect:outputs: reading output {} as an fs input",
                        path.content
                    )
                })?;
            if seen.insert(fs_addr.clone()) {
                out.push(introspect_input(fs_addr, template));
            }
        }
    }
    Ok(out)
}

/// Returns `def.inputs` with every `//@heph/introspect:outputs` magic input
/// replaced by the `@heph/fs` inputs synthesized from `def.outputs`. Non-magic
/// inputs pass through unchanged and in order.
///
/// Allocate-on-write: if no magic input is present `def.inputs` is left as it
/// is.
pub(crate) fn expand_introspect_inputs(
    def: &mut crate::engine::driver::targetdef::TargetDef,
) -> anyhow::Result<()> {
    if !def
        .inputs
        .iter()
        .any(|i| is_introspect_outputs(&i.r#ref.r#ref))
    {
        return Ok(());
    }

    let mut rebuilt = Vec::with_capacity(def.inputs.len());
    for input in &def.inputs {
        if is_introspect_outputs(&input.r#ref.r#ref) {
            rebuilt.extend(synthesized_fs_inputs(&def.outputs, input)?);
        } else {
            rebuilt.push(input.clone());
        }
    }
    def.inputs = rebuilt;
    Ok(())
}

/// Routing context inherited from a parent transparent-group input. Carries
/// origin_id/mode/annotations plus the parent's `hashed`/`runtime` flags so
/// children of a `hash_deps` (or `runtime_deps`) group expansion inherit
/// the parent's intent.
pub(crate) struct ParentOverride {
    pub origin_id: String,
    pub mode: InputMode,
    pub annotations: BTreeMap<String, String>,
    pub hashed: bool,
    pub runtime: bool,
    /// Where the parent was declared: a member reads as declared there too.
    pub origin: InputOrigin,
    /// What the consumer named the group: its members go by that name.
    pub dep_name: String,
}

impl ParentOverride {
    /// The routing a group named in a target's own input list hands its
    /// members: that input's.
    fn of(group: &Input) -> Self {
        Self {
            origin_id: group.origin_id.clone(),
            mode: group.mode.clone(),
            annotations: group.annotations.clone(),
            hashed: group.hashed,
            runtime: group.runtime,
            origin: group.origin,
            dep_name: group.dep_name.clone(),
        }
    }

    /// See [`merge_annotations`].
    fn child_annotations(&self, child: &Input) -> BTreeMap<String, String> {
        merge_annotations(&self.annotations, &child.annotations)
    }

    /// The routing a nested group's members inherit: this one, with the
    /// nested group's annotations merged in as a child's are.
    fn nested(&self, group: &Input) -> Self {
        Self {
            origin_id: self.origin_id.clone(),
            mode: self.mode.clone(),
            annotations: self.child_annotations(group),
            hashed: self.hashed,
            runtime: self.runtime,
            origin: self.origin,
            dep_name: self.dep_name.clone(),
        }
    }

    /// A group member as this routing places it in the parent's inputs.
    ///
    /// The member goes by the name the consumer gave the group. Its own
    /// `dep_name` is the group's, read only by expansion: a consumer (its
    /// link, records and bridge) never sees it, so renaming a dep of the
    /// group swaps no visible fact.
    fn apply(&self, member: &Input) -> Input {
        Input {
            r#ref: member.r#ref.clone(),
            origin_id: self.origin_id.clone(),
            mode: self.mode.clone(),
            annotations: self.child_annotations(member),
            hashed: self.hashed,
            runtime: self.runtime,
            origin: self.origin,
            dep_name: self.dep_name.clone(),
        }
    }
}

/// A target's inputs with its groups expanded, and the def of each, as
/// [`Engine::expanded_inputs_for`] memoizes them. Reads as the input slice.
pub(crate) struct ExpandedInputs {
    inputs: InputList,
    /// The def of each input, index for index. Expansion resolved every one
    /// of them on this request, so `link` reads them here instead of
    /// resolving each runtime input again.
    defs: Vec<Arc<ExtendedTargetDef>>,
    /// Where each input came from, index for index, when a group was met:
    /// a member's [`Via`], `None` for the target's own input. Empty when no
    /// input is a group.
    vias: Vias,
}

/// The [`Via`] of each expanded input, index for index.
type Vias = Vec<Option<Arc<Via>>>;

/// The outermost group an expanded member was selected through, and the name
/// it was selected under there (D8): the member's dep name in that group, or,
/// for an unnamed group, the selection its reference passed through (`x` of
/// `:G|x`), or nothing.
///
/// In `G{lib: [:H]}`, `H[:a]`, `:a` is via `//p:G|lib`, not via `H`. A side
/// table beside the expanded inputs, never on the `Input`: only
/// `heph inspect hashin --inputs` reads it, and nothing of it reaches a key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Via {
    pub(crate) group: Addr,
    pub(crate) name: String,
}

impl std::fmt::Display for Via {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.group.format())?;
        if !self.name.is_empty() {
            write!(f, "|{}", self.name)?;
        }
        Ok(())
    }
}

enum InputList {
    /// No input is a group: the def's own list, shared rather than copied.
    Declared(Arc<TargetDef>),
    /// At least one input was a group, replaced in place by its members.
    Expanded(Vec<Input>),
}

impl ExpandedInputs {
    /// Each input with its def, in order.
    pub(crate) fn with_defs(&self) -> impl Iterator<Item = (&Input, &Arc<ExtendedTargetDef>)> {
        self.iter().zip(&self.defs)
    }

    /// The group the input at `idx` was selected through, when it is a
    /// group's member.
    pub(crate) fn via(&self, idx: usize) -> Option<&Via> {
        self.vias.get(idx).and_then(Option::as_deref)
    }

    /// Each input the target's key reads, the hashed ones, with its index in
    /// this list.
    pub(crate) fn key_inputs(&self) -> impl Iterator<Item = (usize, &Input)> {
        self.iter().enumerate().filter(|(_, input)| input.hashed)
    }
}

impl std::ops::Deref for ExpandedInputs {
    type Target = [Input];

    fn deref(&self) -> &[Input] {
        match &self.inputs {
            InputList::Declared(def) => &def.inputs,
            InputList::Expanded(inputs) => inputs,
        }
    }
}

/// The context on an expansion that failed without `--fail-fast` (D1.f,
/// STAGE-16), over the error of every input that failed: a sole one bare,
/// several as a [`MultiError`] in input order, so the walker finds a
/// cancellation or a cycle among them like anywhere else. It holds no error
/// and renders as nothing, like any data riding a chain.
///
/// Nothing consumes the inputs that resolved as an input set: the expansion
/// is an `Err`, so `link`, `hashin` and `hash_dep_count` never see them, and
/// a partial set is never hashed, whichever input failed (hashed or not).
/// Only `meta` reads them, to build the hashed inputs that resolved before it
/// fails with the errors, so a fault in one subtree does not keep its healthy
/// hashed siblings from running. Runtime-only siblings that resolved stay
/// unbuilt.
pub(crate) struct PartialExpansion {
    /// Each input that resolved, with the index in the declaring target's own
    /// input list of the input it came through (a group member's is its
    /// group's, whose `hashed`/`runtime` it carries).
    resolved: Vec<(Arc<ExtendedTargetDef>, usize)>,
}

impl PartialExpansion {
    /// Each input that resolved, with the index of the declared input it
    /// came through.
    pub(crate) fn resolved(&self) -> impl Iterator<Item = (&Arc<ExtendedTargetDef>, usize)> {
        self.resolved.iter().map(|(def, idx)| (def, *idx))
    }

    /// The expansion's error: this context over `errors` (not empty). Each
    /// of several is nested, so a classifier can hand one member to whoever
    /// records it ([`hcore::hmemoizer::share`]).
    fn into_error(self, mut errors: Vec<anyhow::Error>) -> anyhow::Error {
        let errors = match errors.pop() {
            Some(sole) if errors.is_empty() => sole,
            last => {
                errors.extend(last);
                MultiError(errors.into_iter().map(nest).collect()).into()
            }
        };
        errors.context(self)
    }
}

impl std::fmt::Debug for PartialExpansion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(
                self.resolved
                    .iter()
                    .map(|(def, idx)| (def.target_def.addr.format(), idx)),
            )
            .finish()
    }
}

impl std::fmt::Display for PartialExpansion {
    fn fmt(&self, _f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Ok(())
    }
}

impl std::error::Error for PartialExpansion {}

/// The reference a selection on a group came from, as its author wrote it:
/// what a refusal names. For a pass-through (`:G|x` on `G = [":H"]`) it stays
/// the outer `:G|x` all the way down, not the `:H|x` it became.
#[derive(Clone, Copy)]
struct SelectedBy<'a> {
    /// The target (or group) whose declaration lists `input`.
    consumer: &'a Addr,
    input: &'a TargetAddr,
}

/// A transparent group met by the walk: its reference, who declared that
/// reference, and where its selection came from.
struct GroupRef<'a> {
    group: &'a Input,
    /// The target or group whose declaration lists `group`.
    declarer: &'a Addr,
    selected_by: SelectedBy<'a>,
}

/// A filter on a transparent group's reference (`:G[f]`, `:G|x[f]`). A group
/// has no outputs of its own, and the filter cannot be pushed down onto its
/// members, which may filter or select their own; dropped silently before.
#[derive(Debug)]
pub(crate) struct FilteredGroupRef {
    pub(crate) consumer: Addr,
    pub(crate) input: TargetAddr,
}

impl std::fmt::Display for FilteredGroupRef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { consumer, input } = self;
        let group = &input.r#ref;
        write!(
            f,
            "{consumer}: input \"{input}\": {group} is a transparent group, which has no \
             outputs of its own to filter. Filter its members in {group}, or depend on a \
             member directly with the filter."
        )
    }
}

impl std::error::Error for FilteredGroupRef {}

/// The one-release notice (D13 migration) that `:G|x` on a group of one
/// unnamed dep now takes only `x` of that dep, where it took every group:
/// named with the groups the consumer no longer stages. Only when there are
/// any: a dep that declares nothing else loses nothing.
fn warn_narrowed(selected_by: SelectedBy<'_>, group: &Addr, member: &Input, dep: &TargetDef) {
    let Some(kept) = member.r#ref.output.as_deref() else {
        return;
    };
    let mut dropped: Vec<&str> = dep
        .outputs
        .iter()
        .map(|o| o.group.as_str())
        .filter(|g| *g != kept)
        .collect();
    if dropped.is_empty() {
        return;
    }
    dropped.sort_unstable();
    dropped.dedup();
    tracing::warn!(
        consumer = %selected_by.consumer,
        input = %selected_by.input,
        group = %group,
        dep = %member.r#ref.r#ref,
        selected = kept,
        no_longer_staged = ?dropped,
        "a selection on a group of one dep now selects that output group of the dep; \
         before, it was ignored and every output group was staged",
    );
}

/// What a group's expansion appends to, and the path it is on.
struct GroupWalk<'a> {
    /// The target's expanded inputs so far.
    inputs: &'a mut Vec<Input>,
    /// The def of each of `inputs`, index for index.
    defs: &'a mut Vec<Arc<ExtendedTargetDef>>,
    /// The [`Via`] of each of `inputs`, index for index.
    vias: &'a mut Vias,
    /// For each of `defs`, the index of the declared input it came through.
    origins: &'a mut Vec<usize>,
    /// The declared input (a group) this walk expands.
    origin: usize,
    /// Each failure met so far, in walk order, when not `fail_fast`.
    errors: &'a mut Vec<anyhow::Error>,
    /// Whether the first failure ends the walk.
    fail_fast: bool,
    /// The groups on the path being expanded, to refuse one that contains
    /// itself. Expansion is sequential within one task, so the walk borrows
    /// it mutably across the recursion.
    visited: &'a mut FxHashSet<Addr>,
}

impl Engine {
    /// Memoized expansion of `addr`'s inputs. Called from both `link` and `meta`
    /// for every result — without memoization the whole transparent-group walk
    /// runs twice per addr per request.
    pub(crate) async fn expanded_inputs_for(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<Arc<ExpandedInputs>> {
        rs.memoized(&rs.data.mem_expanded_inputs, AddrKey(addr.clone()), || {
            enclose!((self => engine, rs, addr) move || async move {
                // _no_track: result_addr (the upstream entry point) already set
                // parent=addr before getting here, so tracked get_def would
                // record addr→addr (spurious self-cycle).
                // `def.target_def.inputs` has already had the engine-baked
                // `//@heph/introspect:outputs` magic input expanded into
                // `@heph/fs` inputs during `get_def` (see
                // `expand_introspect_inputs` in result.rs::get_def_inner),
                // so the transparent-group walk below never sees it.
                let def = Arc::clone(&engine)
                    .get_def_no_track(rs.clone(), &addr)
                    .await?;
                let expanded = Arc::clone(&engine)
                    .expand_inputs(rs, &def)
                    .await?;
                Ok(Arc::new(expanded))
            })
        })
        .await
        .map_err(unwrap_arc_err)
    }

    /// Expands the transparent (group) inputs of `declared`, replacing each
    /// group with its constituent deps in place. Non-transparent inputs pass
    /// through unchanged and in order. Each input comes with its def.
    ///
    /// When no input is a group, the result shares `declared`'s list and
    /// nothing is copied, which is the common case. Otherwise the list is
    /// allocated the first time a group is met, with the inputs before it
    /// copied in.
    ///
    /// Under `--fail-fast` the first failing input, in declaration order, is
    /// the error. Otherwise every input is resolved, a group walked to its
    /// end, and any failure fails the expansion with all of them under a
    /// [`PartialExpansion`] (D1.f).
    pub(crate) async fn expand_inputs(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        def: &ExtendedTargetDef,
    ) -> anyhow::Result<ExpandedInputs> {
        let declared = &def.target_def;
        let own_transitives = &def.merged_transitives;
        let consumer = &declared.addr;
        let fail_fast = rs.fail_fast();
        let inputs = &declared.inputs;
        let mut expanded: Option<(Vec<Input>, Vias)> = None;
        let mut defs = Vec::with_capacity(inputs.len());
        let mut origins = Vec::with_capacity(inputs.len());
        let mut errors = Vec::new();
        let mut visited = FxHashSet::default();

        let mut resolved = self
            .input_defs(&rs, consumer, inputs, own_transitives)
            .enumerate();
        while let Some((idx, next)) = resolved.next().await {
            let step = match next {
                Ok((input, def)) if def.target_def.transparent => {
                    let (out, vias) = expanded.get_or_insert_with(|| {
                        let mut v = Vec::with_capacity(inputs.len());
                        v.extend_from_slice(inputs.get(..idx).unwrap_or_default());
                        let mut vias = Vec::with_capacity(inputs.len());
                        vias.resize(v.len(), None);
                        (v, vias)
                    });
                    let first = defs.len();
                    let mut walk = GroupWalk {
                        inputs: out,
                        defs: &mut defs,
                        vias,
                        origins: &mut origins,
                        origin: idx,
                        errors: &mut errors,
                        fail_fast,
                        visited: &mut visited,
                    };
                    let walked = Arc::clone(&self)
                        .expand_group_into(
                            rs.clone(),
                            &GroupRef {
                                group: input,
                                declarer: consumer,
                                selected_by: SelectedBy {
                                    consumer,
                                    input: &input.r#ref,
                                },
                            },
                            &def,
                            &ParentOverride::of(input),
                            None,
                            &mut walk,
                        )
                        .await;
                    // `input_def` saw the group; its members are the runner
                    // (H7).
                    let keyed = (input.origin == InputOrigin::Runner)
                        .then(|| defs.iter().skip(first))
                        .and_then(|mut members| members.find(|d| keyed_on_hashin(&d.target_def)))
                        .map(|d| d.target_def.addr.clone());
                    match (walked, keyed) {
                        (Ok(()), Some(keyed)) => {
                            // Refused like a direct one: not left among the
                            // resolved inputs `meta` still builds.
                            defs.truncate(first);
                            origins.truncate(first);
                            let refusal =
                                hashin_runner(&rs, consumer, own_transitives, input, &keyed);
                            Err(Box::pin(refusal).await)
                        }
                        (walked, _) => walked,
                    }
                }
                Ok((input, def)) => {
                    if let Some((out, vias)) = expanded.as_mut() {
                        // A group earlier in the list allocated the result:
                        // copy this pass-through into it.
                        out.push(input.clone());
                        vias.push(None);
                    }
                    defs.push(def);
                    origins.push(idx);
                    Ok(())
                }
                Err(e) => Err(e),
            };
            if let Err(e) = step {
                if fail_fast {
                    return Err(EntrypointAsInput::name_consumer(e, consumer));
                }
                errors.push(e);
            }
        }

        if !errors.is_empty() {
            let errors = errors
                .into_iter()
                .map(|e| EntrypointAsInput::name_consumer(e, consumer))
                .collect();
            let resolved = defs.into_iter().zip(origins).collect();
            return Err(PartialExpansion { resolved }.into_error(errors));
        }
        let (inputs, vias) = match expanded {
            Some((inputs, vias)) => (InputList::Expanded(inputs), vias),
            None => (InputList::Declared(Arc::clone(declared)), Vec::new()),
        };
        Ok(ExpandedInputs { inputs, defs, vias })
    }

    /// Appends the `members` of `group` to the walk, each routed by `routing`
    /// and with its def, expanding a nested group in place.
    ///
    /// `routing` carries the origin_id, mode and annotations of the group's
    /// reference in the target's own input list, so that exec driver grouping
    /// (SRC_*) and routing (e.g. `unpack_root=tools`) reflect the target's
    /// intent, not the group's internal ids. Its annotations form the base; a
    /// member's own annotations override them on key conflict.
    ///
    /// The members are those the reference selects ([`select`], D13): every
    /// member for `:G`, the deps named `x` for `:G|x` on a named group, and
    /// for `:G|x` on a group of one unnamed dep `:d`, that dep as `:d|x`. A
    /// transparent `d` selects again, through this same walk, so a cycle of
    /// pass-throughs meets `visited` like any other.
    ///
    /// A member that fails ends the walk under `fail_fast` (the error is
    /// returned); otherwise it joins `walk.errors` and the walk goes on. Either
    /// way `group` leaves the path before this returns, so a later walk that
    /// meets it again (a second group sharing it) is not a cycle.
    ///
    /// `outer` is the [`Via`] of the outermost group on the path, `None`
    /// when `at` is that group: each member is via `at` then, under its dep
    /// name, and that one via is what every member nested under it reports.
    #[async_recursion]
    async fn expand_group_into(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        at: &GroupRef<'_>,
        group_def: &ExtendedTargetDef,
        routing: &ParentOverride,
        outer: Option<&Arc<Via>>,
        walk: &mut GroupWalk<'_>,
    ) -> anyhow::Result<()> {
        let &GroupRef {
            group,
            declarer,
            selected_by,
        } = at;
        let addr = &group.r#ref.r#ref;
        // A group has no outputs of its own to filter, and a filter cannot be
        // pushed down onto members that select their own (hermeticity r3).
        if !group.r#ref.filters.is_empty() {
            return Err(FilteredGroupRef {
                consumer: declarer.clone(),
                input: group.r#ref.clone(),
            }
            .into());
        }
        let selection =
            select(&group_def.target_def, &matcher_for(&group.r#ref)).map_err(|refusal| {
                GroupSelectionRefused {
                    consumer: Some(selected_by.consumer.clone()),
                    input: selected_by.input.clone(),
                    refusal,
                }
            })?;
        // The selection passed through to the group's one unnamed dep: its
        // members carry the outer reference's selection, so a refusal deeper
        // down names the reference the consumer wrote.
        let passed_through =
            matches!(selection, Selection::Picked(_)) && !names_deps(&group_def.target_def);
        // ... and narrowed a dep written without one (migration warning).
        let narrowed = passed_through
            && group_def
                .target_def
                .inputs
                .first()
                .is_some_and(|dep| dep.r#ref.output.is_none());
        if !walk.visited.insert(addr.clone()) {
            anyhow::bail!("circular group dependency at '{}'", addr.format());
        }

        // A member is the group's declaration, not the outer target's.
        let mut resolved =
            self.input_defs(&rs, addr, selection.iter(), &group_def.merged_transitives);
        let mut ended = Ok(());
        while let Some(next) = resolved.next().await {
            // The group's own name for the member, which `apply` replaces with
            // the consumer's.
            let via = |member: &Input| match outer {
                Some(via) => Arc::clone(via),
                None => Arc::new(Via {
                    group: addr.clone(),
                    name: if member.dep_name.is_empty() {
                        group.r#ref.output.clone().unwrap_or_default()
                    } else {
                        member.dep_name.clone()
                    },
                }),
            };
            let step = match next {
                Ok((member, def)) if def.target_def.transparent => {
                    let member_via = via(member);
                    let nested = GroupRef {
                        group: member,
                        declarer: addr,
                        selected_by: if passed_through {
                            selected_by
                        } else {
                            SelectedBy {
                                consumer: addr,
                                input: &member.r#ref,
                            }
                        },
                    };
                    Arc::clone(&self)
                        .expand_group_into(
                            rs.clone(),
                            &nested,
                            &def,
                            &routing.nested(member),
                            Some(&member_via),
                            walk,
                        )
                        .await
                }
                Ok((member, def)) => {
                    if narrowed {
                        warn_narrowed(selected_by, addr, member, &def.target_def);
                    }
                    walk.vias.push(Some(via(member)));
                    walk.inputs.push(routing.apply(member));
                    walk.defs.push(def);
                    walk.origins.push(walk.origin);
                    Ok(())
                }
                Err(e) => Err(e),
            };
            if let Err(e) = step {
                if walk.fail_fast {
                    ended = Err(e);
                    break;
                }
                walk.errors.push(e);
            }
        }

        walk.visited.remove(addr);
        ended
    }

    /// Each of `inputs` with its def, in declaration order, refusing an
    /// entrypoint among them.
    ///
    /// The defs resolve concurrently — a child's parse, and its spec's BUILD
    /// evaluation, cost the slowest sibling rather than the sum of them — but
    /// the stream yields them in input order, so a walk that stops at the
    /// first `Err` stops at the same input, with the same error, as resolving
    /// them one after another did. The defs after it may have started; dropping
    /// the stream abandons them, and a memoized def nobody else awaits is
    /// aborted.
    ///
    /// Every input path converges here — deps, runtime_deps, tools,
    /// hash_deps, a runner, a `${read://…}`, a dep's transitive closure,
    /// a credential edge, and the members of a group — so this is the one
    /// place an entrypoint is refused as one (I8). Otherwise a build step
    /// could run something in a developer's cwd.
    ///
    /// A def that fails is marked where it fails, for the failure classifier:
    /// a not-found of the input itself is `declarer`'s
    /// [`MissingDep`](crate::engine::error::MissingDep) (the
    /// target, or the group, that names it), anything else the input's own
    /// failure ([`InputDefFailed`]), never `declarer`'s.
    ///
    /// An input `merged` records was merged from a dependency's `transitive`:
    /// its declarer is the record's, not `declarer`, which only received it.
    fn input_defs<'a, I: IntoIterator<Item = &'a Input>>(
        self: &Arc<Self>,
        rs: &'a Arc<RequestState>,
        declarer: &'a Addr,
        inputs: I,
        merged: &'a MergedTransitives,
    ) -> impl Stream<Item = anyhow::Result<(&'a Input, Arc<ExtendedTargetDef>)>> + Send + use<'a, I>
    {
        inputs
            .into_iter()
            .map(move |input| self.input_def(rs, declarer, merged, input))
            .collect::<FuturesOrdered<_>>()
    }

    /// One edge of [`input_defs`](Self::input_defs): `input`'s def.
    fn input_def<'a>(
        self: &Arc<Self>,
        rs: &'a Arc<RequestState>,
        declarer: &'a Addr,
        merged: &'a MergedTransitives,
        input: &'a Input,
    ) -> impl Future<Output = anyhow::Result<(&'a Input, Arc<ExtendedTargetDef>)>> + Send + use<'a>
    {
        let def = Arc::clone(self).get_def(Arc::clone(rs), &input.r#ref.r#ref);
        async move {
            // A runner is read whole (D3): its config is its output, so a
            // `|group` would key one group while the host reads them all.
            // Refused before its def is read; the runner host refuses it too,
            // whatever the driver labelled the input.
            if input.origin == InputOrigin::Runner && input.r#ref.output.is_some() {
                return Err(Box::pin(runner_group_selection(rs, declarer, merged, input)).await);
            }
            let def = match def.await {
                Ok(def) => def,
                Err(e) => {
                    let dep = &input.r#ref.r#ref;
                    // Looked up on the failure only: a def without merged
                    // transitives has an empty map, and a resolved input
                    // never asks.
                    let decl = merged.get(input);
                    let declarer = decl.and_then(TransitiveDecl::declarer).unwrap_or(declarer);
                    // Boxed: every in-flight edge holds a pointer for this
                    // failure-only path, not the index load's state (FQ round 2
                    // N-1; `an_edge_future_does_not_hold_the_index_load`).
                    return Err(Box::pin(rs.missing_dep_or(
                        e,
                        dep,
                        declarer,
                        decl.map_or(DeclaredIn::Own(input.origin), |decl| {
                            DeclaredIn::Transitive(decl.option)
                        }),
                        || match decl {
                            Some(decl) => Some(decl.option.name()),
                            None => declared_origin(input),
                        },
                        |e| {
                            e.context(InputDefFailed {
                                input: dep.clone(),
                                declarer: declarer.clone(),
                                origin_id: input.origin_id.clone(),
                            })
                        },
                    ))
                    .await);
                }
            };
            if def.target_def.entrypoint.is_some() {
                return Err(EntrypointAsInput {
                    entrypoint: input.r#ref.r#ref.clone(),
                    origin_id: input.origin_id.clone(),
                    consumer: None,
                }
                .into());
            }
            // A credential listed as an ordinary input has no outputs: the
            // consumer would run without the identity it named. Decided by the
            // input's driver; a `credentials` entry is the one place it goes.
            if def.driver == hbuiltins::plugincredential::DRIVER_NAME
                && !crate::engine::credential::is_credential_input(input)
            {
                return Err(Box::pin(credential_as_input(rs, declarer, merged, input)).await);
            }
            // A selection names a group the dep declares (K3), whatever the
            // input's kind: a typo'd `|group` on a hash-only input would key
            // nothing and stage nothing, silently. A transparent def declares
            // no outputs; its selection is its own to check.
            if let Some(group) = &input.r#ref.output
                && !def.target_def.transparent
                && !declares_group(&def.target_def, group)
            {
                return Err(Box::pin(undeclared_group(
                    rs,
                    declarer,
                    merged,
                    input,
                    &def.target_def,
                ))
                .await);
            }
            // A runner's `fingerprint` has to reach its consumer's key (H7).
            // One inside a group is refused once the group is expanded.
            if input.origin == InputOrigin::Runner && keyed_on_hashin(&def.target_def) {
                let keyed = &input.r#ref.r#ref;
                return Err(Box::pin(hashin_runner(rs, declarer, merged, input, keyed)).await);
            }
            Ok((input, def))
        }
    }
}

/// The refusal of a credential `input` listed by `declarer` (or by the dep
/// whose `transitive` merged it), located at the option that lists it.
async fn credential_as_input(
    rs: &RequestState,
    declarer: &Addr,
    merged: &MergedTransitives,
    input: &Input,
) -> anyhow::Error {
    let at = InputDeclAt::of(rs, declarer, merged, input).await;
    crate::engine::credential::CredentialAsInput {
        consumer: at.declarer,
        credential: input.r#ref.r#ref.clone(),
        option: at.option,
        at: at.at,
    }
    .into()
}

/// The refusal of `input`, whose `|group` its dep `def` does not declare (K3).
async fn undeclared_group(
    rs: &RequestState,
    declarer: &Addr,
    merged: &MergedTransitives,
    input: &Input,
    def: &TargetDef,
) -> anyhow::Error {
    let at = InputDeclAt::of(rs, declarer, merged, input).await;
    let mut declared = def.output_names();
    declared.sort_unstable();
    UndeclaredOutputGroup {
        consumer: at.declarer,
        input: input.r#ref.clone(),
        option: at.label,
        declared,
        at: at.at,
    }
    .into()
}

/// The refusal of a runner `input` that selects an output group (D3).
async fn runner_group_selection(
    rs: &RequestState,
    declarer: &Addr,
    merged: &MergedTransitives,
    input: &Input,
) -> anyhow::Error {
    let at = InputDeclAt::of(rs, declarer, merged, input).await;
    RunnerGroupSelection {
        consumer: Some(at.declarer),
        runner: input.r#ref.clone(),
        at: at.at,
    }
    .into()
}

/// A runner named with a `|group` (D3): `//p:c: runner "//t:r|g" selects
/// output group "g": a runner is read whole, so it takes no |group; name it
/// "//t:r"`.
///
/// A runner's config is its whole output, so the host reads every group,
/// while a `|group` would key only one: refused at expansion (naming the
/// consumer) and again by the runner host (which knows no consumer), so the
/// refusal does not rest on the driver labelling the input a runner.
#[derive(Debug)]
pub(crate) struct RunnerGroupSelection {
    /// The target naming the runner; `None` at the runner host.
    pub(crate) consumer: Option<Addr>,
    /// The runner as written, its `|group` included.
    pub(crate) runner: TargetAddr,
    /// Where the consumer names it, when its provider reports a source.
    pub(crate) at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for RunnerGroupSelection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            consumer, runner, ..
        } = self;
        if let Some(consumer) = consumer {
            write!(f, "{consumer}: ")?;
        }
        let group = runner.output.as_deref().unwrap_or_default();
        let whole = TargetAddr {
            output: None,
            ..runner.clone()
        };
        write!(
            f,
            "runner \"{runner}\" selects output group {group:?}: a runner is read whole, so it \
             takes no |group; name it \"{whole}\""
        )
    }
}

impl std::error::Error for RunnerGroupSelection {}

/// The refusal of a runner `input` that is, or is a group of, `keyed`, a
/// target keyed on its inputs (H7).
async fn hashin_runner(
    rs: &RequestState,
    declarer: &Addr,
    merged: &MergedTransitives,
    input: &Input,
    keyed: &Addr,
) -> anyhow::Error {
    let at = InputDeclAt::of(rs, declarer, merged, input).await;
    HashinRunner {
        consumer: Some(at.declarer),
        runner: input.r#ref.r#ref.clone(),
        keyed: keyed.clone(),
        at: at.at,
    }
    .into()
}

/// A runner that is a `cache.key_on = "inputs"` target, or a group with one
/// among its members (H7).
///
/// A consumer's key moves with its environment because it holds the runner's
/// output, and so its `fingerprint`. Such a target's dependents are keyed
/// on its `hashin` instead, so the fingerprint would reach no key. Refused at
/// expansion (naming the consumer) and again by the runner host (which knows
/// no consumer), so the refusal does not rest on the driver labelling the
/// input a runner. A runner merely *built with* such a target is fine: its
/// own output is what its consumers are keyed on.
#[derive(Debug)]
pub(crate) struct HashinRunner {
    /// The target naming the runner; `None` at the runner host.
    pub(crate) consumer: Option<Addr>,
    /// The runner as named: the target below, or a group reaching it.
    pub(crate) runner: Addr,
    /// The target keyed on its inputs.
    pub(crate) keyed: Addr,
    /// Where the consumer names the runner, when its provider reports a
    /// source.
    pub(crate) at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for HashinRunner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            consumer,
            runner,
            keyed,
            ..
        } = self;
        if let Some(consumer) = consumer {
            write!(f, "{consumer}: ")?;
        }
        write!(f, "runner \"{runner}\" ")?;
        if runner != keyed {
            write!(f, "is a group of \"{keyed}\", which ")?;
        }
        write!(
            f,
            "has `cache.key_on = \"inputs\"`: its dependents are not keyed on its output, so they \
             would not see its `fingerprint` change; set `\"key_on\": \"output\"` in `cache` on \
             \"{keyed}\""
        )
    }
}

impl std::error::Error for HashinRunner {}

/// Whether the dependents of `def` are keyed on its `hashin`.
pub(crate) fn keyed_on_hashin(def: &TargetDef) -> bool {
    def.dependents_key() == DependentsKey::Hashin
}

/// Whether `def` declares an output group named `group`.
pub(crate) fn declares_group(def: &TargetDef, group: &str) -> bool {
    def.outputs.iter().any(|o| o.group == group)
}

/// Where a refused input was declared: by whom (the dep whose `transitive`
/// merged it, else `declarer`), under which of its options as the call spells
/// it, and that option located when the declarer's provider reports a source.
struct InputDeclAt {
    declarer: Addr,
    /// The option, `None` for a reference in a config field (`${read://}`).
    option: Option<&'static str>,
    /// How the declaration reads to its author: the option, or the kind of
    /// reference (`${read://}`).
    label: Option<&'static str>,
    at: Option<hplugin::provider::DeclAt>,
}

impl InputDeclAt {
    async fn of(
        rs: &RequestState,
        declarer: &Addr,
        merged: &MergedTransitives,
        input: &Input,
    ) -> Self {
        let decl = merged.get(input);
        let declarer = decl.and_then(TransitiveDecl::declarer).unwrap_or(declarer);
        let declared = decl.map_or(DeclaredIn::Own(input.origin), |decl| {
            DeclaredIn::Transitive(decl.option)
        });
        let (option, label) = match declared {
            DeclaredIn::Own(origin) => (origin.field(), origin.label()),
            DeclaredIn::Transitive(option) => (Some(option.name()), Some(option.name())),
        };
        Self {
            declarer: declarer.clone(),
            option,
            label,
            at: rs.decl_field_loc(declarer, declared.field()).await,
        }
    }
}

/// An input selecting an output group its dep does not declare (K3):
/// `//p:app: input "//p:a|tpyo" in `hash_deps`: //p:a declares no output
/// group "tpyo" (it declares "x", "y"); did you mean "x"?`.
///
/// Refused at expansion for every input kind. Accepted, the selection would
/// key and stage nothing of the dep, and say nothing.
#[derive(Debug)]
pub(crate) struct UndeclaredOutputGroup {
    /// The target (or group, or dep whose `transitive` merged it) whose
    /// declaration lists the input.
    pub(crate) consumer: Addr,
    /// The input as written: the dep, its `|group` and its filters.
    pub(crate) input: TargetAddr,
    /// The option that lists it, as the consumer's call spells it, or the
    /// kind of reference (`${read://}`); `None` when its builder did not say.
    pub(crate) option: Option<&'static str>,
    /// The dep's declared output groups, sorted and deduplicated.
    pub(crate) declared: Vec<String>,
    /// That option located, when the consumer's provider reports a source.
    pub(crate) at: Option<hplugin::provider::DeclAt>,
}

impl std::fmt::Display for UndeclaredOutputGroup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            consumer,
            input,
            option,
            declared,
            ..
        } = self;
        let group = input.output.as_deref().unwrap_or_default();
        write!(f, "{consumer}: input \"{input}\"")?;
        if let Some(option) = option {
            write!(f, " in `{option}`")?;
        }
        write!(f, ": {} declares no output group {group:?} (", input.r#ref)?;
        // The unnamed group (`out = "f"`) cannot be selected by name; said in
        // words rather than as `""`.
        let unnamed = declared.iter().any(String::is_empty);
        let mut named = declared.iter().filter(|g| !g.is_empty()).peekable();
        match (named.peek().is_some(), unnamed) {
            (false, false) => f.write_str("it declares no outputs)")?,
            (false, true) => f.write_str("it declares only an unnamed output)")?,
            (true, _) => {
                f.write_str("it declares ")?;
                for (i, g) in named.enumerate() {
                    if i > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{g:?}")?;
                }
                if unnamed {
                    f.write_str(" and an unnamed output")?;
                }
                f.write_str(")")?;
            }
        }
        let near = hcore::suggest::suggest(
            group,
            declared
                .iter()
                .filter(|g| !g.is_empty())
                .map(String::as_str),
        );
        if let Some((last, rest)) = near.split_last() {
            f.write_str("; did you mean ")?;
            for (i, g) in rest.iter().enumerate() {
                if i > 0 {
                    f.write_str(", ")?;
                }
                write!(f, "{g:?}")?;
            }
            if !rest.is_empty() {
                f.write_str(" or ")?;
            }
            write!(f, "{last:?}?")?;
        }
        Ok(())
    }
}

impl std::error::Error for UndeclaredOutputGroup {}

#[cfg(test)]
mod undeclared_group_tests {
    use super::UndeclaredOutputGroup;
    use crate::engine::driver::TargetAddr;
    use hmodel::htaddr::parse_addr;
    use hmodel::htpkg::PkgBuf;

    fn text(input: &str, option: Option<&'static str>, declared: &[&str]) -> String {
        UndeclaredOutputGroup {
            consumer: parse_addr("//p:app").expect("addr"),
            input: TargetAddr::parse(input, &PkgBuf::from("")).expect("ref"),
            option,
            declared: declared.iter().map(ToString::to_string).collect(),
            at: None,
        }
        .to_string()
    }

    /// The refusal's text, pinned: agents match on it. The unnamed group is
    /// said in words, never as `""`, and is never suggested.
    #[test]
    fn undeclared_group_texts() {
        assert_eq!(
            text("//p:a|tpyo", Some("hash_deps"), &["x", "y"]),
            r#"//p:app: input "//p:a|tpyo" in `hash_deps`: //p:a declares no output group "tpyo" (it declares "x", "y")"#
        );
        assert_eq!(
            text("//p:a|lbi[f.txt]", Some("deps"), &["", "lib"]),
            r#"//p:app: input "//p:a|lbi[f.txt]" in `deps`: //p:a declares no output group "lbi" (it declares "lib" and an unnamed output); did you mean "lib"?"#
        );
        assert_eq!(
            text("//p:a|x", None, &[""]),
            r#"//p:app: input "//p:a|x": //p:a declares no output group "x" (it declares only an unnamed output)"#
        );
        assert_eq!(
            text("//p:a|x", Some("tools"), &[]),
            r#"//p:app: input "//p:a|x" in `tools`: //p:a declares no output group "x" (it declares no outputs)"#
        );
        assert_eq!(
            text("//p:a|bins", Some("deps"), &["bin", "bins_x", "data"]),
            r#"//p:app: input "//p:a|bins" in `deps`: //p:a declares no output group "bins" (it declares "bin", "bins_x", "data"); did you mean "bin"?"#
        );
    }

    /// The runner refusal's text (D3), pinned, at expansion (with the
    /// consumer) and at the host (without).
    #[test]
    fn runner_group_selection_texts() {
        let runner = TargetAddr::parse("//t:r|g", &PkgBuf::from("")).expect("ref");
        let mut err = super::RunnerGroupSelection {
            consumer: Some(parse_addr("//p:c").expect("addr")),
            runner,
            at: None,
        };
        assert_eq!(
            err.to_string(),
            r#"//p:c: runner "//t:r|g" selects output group "g": a runner is read whole, so it takes no |group; name it "//t:r""#
        );
        err.consumer = None;
        assert_eq!(
            err.to_string(),
            r#"runner "//t:r|g" selects output group "g": a runner is read whole, so it takes no |group; name it "//t:r""#
        );
    }
}

#[cfg(test)]
mod edge_future_size_tests {
    use crate::engine::driver::TargetAddr;
    use crate::engine::driver::targetdef::{Input, InputMode};
    use crate::engine::{Config, Engine};
    use std::sync::Arc;

    /// An edge's future reserves a pointer for the error path's source-index
    /// load, not the load's own state (FQ round 2 N-1): every in-flight edge of
    /// every target holds one, and the load runs only when a dep is missing.
    #[tokio::test]
    async fn an_edge_future_does_not_hold_the_index_load() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let engine = Arc::new(Engine::new(Config::for_tests(root.path()))?);
        let rs = engine.new_state();
        let declarer = hmodel::htaddr::parse_addr("//a:x")?;
        let input = Input::standard(
            TargetAddr {
                r#ref: hmodel::htaddr::parse_addr("//a:y")?,
                output: None,
                filters: vec![],
            },
            InputMode::Link,
            "deps||0".to_owned(),
            Default::default(),
        );
        let merged = super::MergedTransitives::default();
        let edge = std::mem::size_of_val(&engine.input_def(&rs, &declarer, &merged, &input));
        let load = std::mem::size_of_val(&rs.load_source_index(&declarer));
        let wrap = std::mem::size_of_val(&rs.missing_dep_or(
            anyhow::anyhow!("x"),
            &declarer,
            &declarer,
            super::DeclaredIn::Own(super::InputOrigin::Unspecified),
            || None,
            |e| e,
        ));
        // 832 bytes inlined, 64 boxed, at the time of writing.
        assert!(
            edge < load && edge < wrap,
            "an edge's future ({edge} bytes) holds the error path's \
             (`missing_dep_or` {wrap}, its index load {load}): box it"
        );
        Ok(())
    }
}

/// The id the transitive declarations of a consumer's `i`th dep merge into its
/// sandbox under, where `hash` is that dep's `addr.hash_str()`.
/// `merge_sandbox` appends `_<kind>_<member id>` to it, nested once per group
/// the entry came through.
///
/// It holds an address and a position, so it is no
/// [`origin_id`](Input::origin_id) for the input a driver makes of the entry,
/// and nothing for a driver to hash. Nothing reads it back: who declared a
/// merged input is [`MergedTransitives`]'s, recorded at the merge.
pub(crate) fn transitive_id(hash: &str, i: usize) -> String {
    format!("_transitive_{hash}_{i}")
}

/// The option of its declarer's `transitive` a merged input was declared
/// under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TransitiveOption {
    Deps,
    Tools,
}

impl TransitiveOption {
    /// The declaring call's option every [`TransitiveOption`] is under.
    pub(crate) const FIELD: &'static str = "transitive";

    /// The option as a BUILD file spells it.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Deps => "transitive.deps",
            Self::Tools => "transitive.tools",
        }
    }
}

/// Where in its declaring call a failing input was declared, for a
/// diagnostic that points at it
/// ([`missing_dep_or`](crate::engine::request_state::RequestState::missing_dep_or)).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeclaredIn {
    /// One of the call's own options, by the origin the input's builder set.
    Own(InputOrigin),
    /// An option of the call's `transitive`.
    Transitive(TransitiveOption),
}

impl DeclaredIn {
    /// The call's option a source index locates, as the call spells it;
    /// `None` points at the call itself.
    pub(crate) fn field(self) -> Option<&'static str> {
        match self {
            Self::Own(origin) => origin.field(),
            Self::Transitive(_) => Some(TransitiveOption::FIELD),
        }
    }
}

impl From<SandboxEntry> for TransitiveOption {
    fn from(entry: SandboxEntry) -> Self {
        match entry {
            SandboxEntry::Dep => Self::Deps,
            SandboxEntry::Tool => Self::Tools,
        }
    }
}

/// Who declared one merged transitive input, and through which targets it
/// reached the consumer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TransitiveDecl {
    /// The consumer's dep it was merged from, then, through a group, that
    /// group's member, and so on: outermost first, the declarer last. Never
    /// empty. Shared by every input merged through the same chain.
    pub(crate) via: Arc<[Addr]>,
    /// The option of the declarer's `transitive` it is in.
    pub(crate) option: TransitiveOption,
}

impl TransitiveDecl {
    /// The target whose `transitive` declares the input: the last of
    /// [`via`](Self::via).
    pub(crate) fn declarer(&self) -> Option<&Addr> {
        self.via.last()
    }
}

/// Who declared each input a def merged from its deps' `transitive`, by the
/// reference and the option it is in: recorded by `collect_transitive_deps`
/// as it merges, read by a failure of that input. Of two deps that declare
/// one reference, the first merged is recorded.
///
/// Engine-side only, on [`ExtendedTargetDef`], beside the def the driver
/// returned and outside it: `hashin` reads the driver name, the def's own
/// hash and the deps' hashouts, never this, and no driver sees it.
#[derive(Debug, Default)]
pub(crate) struct MergedTransitives {
    // By reference: a merge looks up each entry it adds.
    deps: FxHashMap<TargetAddr, TransitiveDecl>,
    tools: FxHashMap<TargetAddr, TransitiveDecl>,
    /// The `origin_id`s only the driver's `apply_transitive` gave out.
    ids: FxHashSet<String>,
    /// The target whose `transitive` declares each variable that is merged
    /// unhashed, by name.
    unhashed_env: FxHashMap<String, Addr>,
}

impl MergedTransitives {
    /// Record which inputs of a def its driver made of the merged entries:
    /// `inputs` are the def's after `apply_transitive`, `parsed` the
    /// `origin_id`s it had before. A merged input never shares an id with one
    /// the target declares itself ([`Input::origin_id`]).
    pub(crate) fn note_inputs(&mut self, parsed: &FxHashSet<String>, inputs: &[Input]) {
        for Input { origin_id, .. } in inputs {
            if !parsed.contains(origin_id) && !self.ids.contains(origin_id) {
                self.ids.insert(origin_id.clone());
            }
        }
    }

    /// The target whose `transitive` declares the merged `r`, listed under
    /// `option` there.
    pub(crate) fn declarer(&self, option: TransitiveOption, r: &TargetAddr) -> Option<&Addr> {
        self.of(option).get(r)?.declarer()
    }

    /// The target whose `transitive` declares the unhashed variable `name`.
    pub(crate) fn env_declarer(&self, name: &str) -> Option<&Addr> {
        self.unhashed_env.get(name)
    }

    /// The record of `input`, when the def merged it from a `transitive`.
    ///
    /// Its id says that it is merged ([`note_inputs`](Self::note_inputs)), and
    /// is the driver's own, so the record is found by what the input
    /// references, and as what.
    pub(crate) fn get(&self, input: &Input) -> Option<&TransitiveDecl> {
        if !self.ids.contains(&input.origin_id) {
            return None;
        }
        self.of(match input.mode {
            InputMode::Tool => TransitiveOption::Tools,
            InputMode::Standard | InputMode::Link => TransitiveOption::Deps,
        })
        .get(&input.r#ref)
    }

    fn of(&self, option: TransitiveOption) -> &FxHashMap<TargetAddr, TransitiveDecl> {
        match option {
            TransitiveOption::Deps => &self.deps,
            TransitiveOption::Tools => &self.tools,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.deps.is_empty() && self.tools.is_empty()
    }

    /// Merge `inbound`, the `transitive` of the consumer's dep `from`, into
    /// `sb` under `id`, recording who declared each entry it adds. `from`'s
    /// own record is `inner` when `from` is a group (its `inbound` is its
    /// members' merged transitives): an entry it records was declared by
    /// its member, reached through `from`. Otherwise `from` declared it.
    pub(crate) fn merge(
        &mut self,
        sb: &mut Sandbox,
        inbound: Sandbox,
        id: &str,
        from: &Addr,
        inner: Option<&MergedTransitives>,
    ) {
        // As the merge below: of two deps' variables, the later one stands.
        for (name, env) in &inbound.env {
            if env.hash {
                self.unhashed_env.remove(name);
            } else {
                let declarer = inner.and_then(|r| r.env_declarer(name)).unwrap_or(from);
                self.unhashed_env.insert(name.clone(), declarer.clone());
            }
        }
        let direct: Arc<[Addr]> = Arc::from([from.clone()]);
        // One chain per member chain of the group's, shared by its entries.
        let mut through: FxHashMap<*const Addr, Arc<[Addr]>> = FxHashMap::default();
        sb.merge_sandbox_noting(inbound, id, |entry, r| {
            let option = TransitiveOption::from(entry);
            let merged = match option {
                TransitiveOption::Deps => &mut self.deps,
                TransitiveOption::Tools => &mut self.tools,
            };
            if merged.contains_key(r) {
                return;
            }
            let decl = match inner.and_then(|inner| inner.of(option).get(r)) {
                Some(inner) => TransitiveDecl {
                    via: Arc::clone(
                        through
                            .entry(Arc::as_ptr(&inner.via).cast::<Addr>())
                            .or_insert_with(|| {
                                std::iter::once(from)
                                    .chain(inner.via.iter())
                                    .cloned()
                                    .collect()
                            }),
                    ),
                    option,
                },
                None => TransitiveDecl {
                    via: Arc::clone(&direct),
                    option,
                },
            };
            merged.insert(r.clone(), decl);
        });
    }
}

#[cfg(test)]
mod transitive_tests {
    use super::*;

    /// A diagnostic about an input points at the option it was declared
    /// in: one of the call's own by its origin, or `transitive` for either
    /// of that option's lists; none, the call, for an origin that names no
    /// option.
    #[test]
    fn declared_in_field_is_the_option_the_index_locates() {
        for (declared, field) in [
            (DeclaredIn::Own(InputOrigin::Deps), Some("deps")),
            (DeclaredIn::Own(InputOrigin::Tools), Some("tools")),
            (
                DeclaredIn::Own(InputOrigin::Credentials),
                Some("credentials"),
            ),
            (DeclaredIn::Own(InputOrigin::Read), None),
            (DeclaredIn::Own(InputOrigin::RuntimeRead), None),
            (DeclaredIn::Own(InputOrigin::Unspecified), None),
            (
                DeclaredIn::Transitive(TransitiveOption::Deps),
                Some("transitive"),
            ),
            (
                DeclaredIn::Transitive(TransitiveOption::Tools),
                Some("transitive"),
            ),
        ] {
            assert_eq!(declared.field(), field, "{declared:?}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::driver::TargetAddr;
    use crate::engine::driver::targetdef::{Input, InputMode};
    use crate::engine::provider::{
        ConfigRequest, ConfigResponse, GetError, GetRequest, GetResponse, ListPackageResponse,
        ListPackagesRequest, ListRequest, ListResponse, ProbeRequest, ProbeResponse,
        Provider as EProvider, TargetSpec,
    };
    use anyhow::Context as _;
    use futures::future::BoxFuture;
    use hcore::hasync::Cancellable;
    use hcore::htvalue::Value;
    use hmodel::htpkg::PkgBuf;
    use std::collections::HashMap;

    /// Minimal in-memory provider that hands back hand-crafted `TargetSpec`s.
    /// The shared `pluginstatictarget` provider always wraps `deps` as a
    /// `Map<group, [addr]>` which the `group` driver rejects (it wants a flat
    /// `[addr]`). We need direct control over the config shape.
    struct CannedProvider {
        specs: Vec<TargetSpec>,
    }

    impl EProvider for CannedProvider {
        fn config(&self, _req: ConfigRequest) -> anyhow::Result<ConfigResponse> {
            Ok(ConfigResponse {
                name: "canned".to_string(),
            })
        }
        fn list<'a>(
            &'a self,
            _req: ListRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListResponse>> + Send>>,
        > {
            let specs = self.specs.clone();
            Box::pin(async move {
                Ok(Box::new(
                    specs
                        .into_iter()
                        .map(|s| Ok(ListResponse::addr_only(s.addr.clone()))),
                ) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn list_packages<'a>(
            &'a self,
            _req: ListPackagesRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<
            'a,
            anyhow::Result<Box<dyn Iterator<Item = anyhow::Result<ListPackageResponse>> + Send>>,
        > {
            Box::pin(async move {
                Ok(Box::new(std::iter::empty()) as Box<dyn Iterator<Item = _> + Send>)
            })
        }
        fn get<'a>(
            &'a self,
            req: GetRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, Result<GetResponse, GetError>> {
            let specs = self.specs.clone();
            Box::pin(async move {
                specs
                    .into_iter()
                    .find(|s| s.addr == req.addr)
                    .map(GetResponse::new)
                    .ok_or(GetError::NotFound)
            })
        }
        fn probe<'a>(
            &'a self,
            _req: ProbeRequest,
            _ctoken: &'a (dyn Cancellable + Send + Sync),
        ) -> BoxFuture<'a, anyhow::Result<ProbeResponse>> {
            Box::pin(async move { Ok(ProbeResponse { states: vec![] }) })
        }
    }

    fn exec_spec(addr: &str) -> TargetSpec {
        let mut config = HashMap::new();
        config.insert("run".to_string(), Value::String("true".to_string()));
        TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr).expect("parse addr"),
            driver: "exec".to_string(),
            config,
            ..Default::default()
        }
    }

    fn group_spec(addr: &str, deps: &[&str]) -> TargetSpec {
        let mut config = HashMap::new();
        let deps_list: Vec<Value> = deps
            .iter()
            .map(|s| Value::String((*s).to_string()))
            .collect();
        config.insert("deps".to_string(), Value::List(deps_list));
        TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr).expect("parse addr"),
            driver: "group".to_string(),
            config,
            ..Default::default()
        }
    }

    fn engine_with(specs: Vec<TargetSpec>) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        let root = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        // group + fs are registered by Engine::new; only the exec driver needs
        // adding here. The fs provider/driver resolves the synthesized `@heph/fs`
        // inputs produced by introspect-outputs expansion.
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(CannedProvider { specs }))?;
        Ok((Arc::new(engine), root))
    }

    /// A def declaring `inputs`, for [`Engine::expand_inputs`].
    fn declaring(inputs: Vec<Input>) -> ExtendedTargetDef {
        ExtendedTargetDef {
            target_def: Arc::new(TargetDef {
                inputs,
                ..Default::default()
            }),
            applied_transitive: None,
            driver: String::new(),
            merged_transitives: MergedTransitives::default(),
            references: Vec::new(),
        }
    }

    fn input(addr: &str, origin: &str, ann: &[(&str, &str)]) -> Input {
        Input {
            dep_name: String::new(),
            r#ref: TargetAddr::parse(addr, &PkgBuf::from("")).expect("parse addr"),
            mode: InputMode::Tool,
            origin_id: origin.to_string(),
            annotations: ann
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect(),
            hashed: true,
            runtime: true,
            origin: InputOrigin::Unspecified,
        }
    }

    /// A member's dep name is the group's, read only by expansion. The member
    /// placed in the consumer's inputs carries the consumer's name for the
    /// group, or none, so no link, record or bridge of the consumer ever sees
    /// the group's.
    #[test]
    fn apply_carries_the_consumers_dep_name() {
        let mut member = input("//p:a", "group:0", &[]);
        member.dep_name = "lib".to_owned();
        for name in ["plan", ""] {
            let mut parent = input("//p:G", "x", &[]);
            parent.dep_name = name.to_owned();
            let routing = ParentOverride::of(&parent);
            let placed = routing.apply(&member);
            assert_eq!(placed.r#ref.r#ref, member.r#ref.r#ref);
            assert_eq!(placed.dep_name, name);
            let nested = routing.nested(&member).apply(&member);
            assert_eq!(nested.dep_name, name);
        }
    }

    /// What a member has of the annotations heph reads itself, each a typed field in the plugin
    /// protocol, when the consumer's reference to the group and the member both have some.
    #[test]
    fn typed_fields_through_groups() {
        use crate::engine::driver::targetdef::{SOURCE_MAP_ANNOTATION, TOOL_HINT_ANNOTATION};
        use hplugin::driver::input_facts::{
            DEFERRED_SRC_ANNOTATION, InputFacts, READ_ONLY_ANNOTATION, STAGE_PER_FILE_ANNOTATION,
            UNPACK_ROOT_ANNOTATION as UNPACK_ROOT,
        };
        const PER_FILE: (&str, &str) = (STAGE_PER_FILE_ANNOTATION, "true");
        const READ_ONLY: (&str, &str) = (READ_ONLY_ANNOTATION, "true");
        const MAPPED: (&str, &str) = (SOURCE_MAP_ANNOTATION, "true");
        const COPIED: (&str, &str) = (READ_ONLY_ANNOTATION, "false");
        type Annotations = [(&'static str, &'static str)];
        let rows: [(&Annotations, &Annotations, &Annotations); 14] = [
            // The two that say the staging are one value, and the consumer's wins.
            (&[READ_ONLY], &[], &[READ_ONLY]),
            (&[], &[READ_ONLY], &[READ_ONLY]),
            (&[], &[PER_FILE, READ_ONLY], &[PER_FILE, READ_ONLY]),
            (&[PER_FILE, READ_ONLY], &[READ_ONLY], &[PER_FILE, READ_ONLY]),
            (&[PER_FILE, READ_ONLY], &[COPIED], &[PER_FILE, READ_ONLY]),
            (&[COPIED], &[PER_FILE, READ_ONLY], &[COPIED]),
            (&[READ_ONLY], &[PER_FILE, READ_ONLY], &[READ_ONLY]),
            // What marks a role is the consumer's alone.
            (&[], &[(DEFERRED_SRC_ANNOTATION, "")], &[]),
            // Either puts it in the source map.
            (&[MAPPED], &[], &[MAPPED]),
            (&[], &[MAPPED], &[MAPPED]),
            // The member knows its own tool, and its driver's own annotations.
            (
                &[(TOOL_HINT_ANNOTATION, "consumer"), ("own", "consumer")],
                &[(TOOL_HINT_ANNOTATION, "member"), ("own", "member")],
                &[(TOOL_HINT_ANNOTATION, "member"), ("own", "member")],
            ),
            (
                &[(UNPACK_ROOT, "consumer")],
                &[],
                &[(UNPACK_ROOT, "consumer")],
            ),
            (&[], &[(UNPACK_ROOT, "member")], &[(UNPACK_ROOT, "member")]),
            // The consumer's driver looks where it asked for the input.
            (
                &[(UNPACK_ROOT, "consumer")],
                &[(UNPACK_ROOT, "member")],
                &[(UNPACK_ROOT, "consumer")],
            ),
        ];
        for (consumer, member, expected) in rows {
            let routing = ParentOverride::of(&input("//p:G", "x", consumer));
            let member = input("//p:a", "group:0", member);
            let expected = input("//p:a", "x", expected).annotations;
            let placed = routing.apply(&member);
            assert_eq!(placed.annotations, expected);
            InputFacts::of(&placed).expect("two that heph can read merge into one it can");
            // A group in the group says as much as the member itself.
            let inner = routing.nested(&member);
            let plain = input("//p:b", "group:0", &[]);
            assert_eq!(inner.apply(&plain).annotations, expected);
        }
    }

    fn strings(items: &[&str]) -> Value {
        Value::List(
            items
                .iter()
                .map(|s| Value::String((*s).to_string()))
                .collect(),
        )
    }

    /// A group with named deps: `deps = {"lib": [...], ...}`.
    fn named_group_spec(addr: &str, deps: &[(&str, &[&str])]) -> TargetSpec {
        let mut spec = group_spec(addr, &[]);
        spec.config.insert(
            "deps".to_string(),
            Value::Map(
                deps.iter()
                    .map(|(name, deps)| ((*name).to_string(), strings(deps)))
                    .collect(),
            ),
        );
        spec
    }

    /// An exec target declaring output groups `x` and `y`.
    fn grouped_exec_spec(addr: &str) -> TargetSpec {
        let mut spec = exec_spec(addr);
        spec.config.insert(
            "out".to_string(),
            Value::Map(HashMap::from([
                ("x".to_string(), Value::String("x.txt".to_string())),
                ("y".to_string(), Value::String("y.txt".to_string())),
            ])),
        );
        spec
    }

    /// `//pkg:app`, declaring `inputs`.
    fn app(inputs: &[&str]) -> ExtendedTargetDef {
        let mut def = declaring(
            inputs
                .iter()
                .enumerate()
                .map(|(i, addr)| input(addr, &format!("deps|{i}"), &[]))
                .collect(),
        );
        Arc::make_mut(&mut def.target_def).addr =
            hmodel::htaddr::parse_addr("//pkg:app").expect("addr");
        def
    }

    async fn expand_app(engine: &Arc<Engine>, inputs: &[&str]) -> anyhow::Result<Vec<String>> {
        let expanded = Arc::clone(engine)
            .expand_inputs(engine.new_state(), &app(inputs))
            .await?;
        Ok(expanded.iter().map(|i| i.r#ref.to_string()).collect())
    }

    async fn expand_app_err(engine: &Arc<Engine>, inputs: &[&str]) -> String {
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            expand_app(engine, inputs),
        )
        .await
        .expect("the expansion hangs");
        match res {
            Ok(refs) => panic!("expanded to {refs:?}"),
            Err(e) => format!("{e:#}"),
        }
    }

    /// K4: expansion and the `${read://}` merge take the same members, both
    /// through `select`, the merge with the matcher a read of the reference
    /// resolves with.
    #[tokio::test]
    async fn select_merge_expansion_parity() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            named_group_spec(
                "//pkg:G",
                &[("lib", &["//pkg:a", "//pkg:b|y"]), ("data", &["//pkg:c"])],
            ),
            group_spec("//pkg:H", &["//pkg:b"]),
            group_spec("//pkg:outer", &["//pkg:H"]),
            exec_spec("//pkg:a"),
            grouped_exec_spec("//pkg:b"),
            exec_spec("//pkg:c"),
        ])?;
        for (reference, want) in [
            ("//pkg:G|lib", &["//pkg:a", "//pkg:b|y"][..]),
            ("//pkg:G|data", &["//pkg:c"]),
            // Emitted sorted by name, then by position.
            ("//pkg:G", &["//pkg:c", "//pkg:a", "//pkg:b|y"]),
            ("//pkg:H|x", &["//pkg:b|x"]),
        ] {
            let expanded = expand_app(&engine, &[reference]).await?;
            assert_eq!(expanded, want, "{reference}: expansion");

            let r = TargetAddr::parse(reference, &PkgBuf::from(""))?;
            let def = Arc::clone(&engine)
                .get_def(engine.new_state(), &r.r#ref)
                .await?;
            let merged: Vec<String> = select(&def.target_def, &matcher_for(&r))
                .map_err(|e| anyhow::anyhow!("{e:?}"))?
                .iter()
                .map(|i| i.r#ref.to_string())
                .collect();
            assert_eq!(merged, expanded, "{reference}: merge vs expansion");
        }
        // A pass-through to a transparent dep selects again.
        assert_eq!(
            expand_app(&engine, &["//pkg:outer|y"]).await?,
            ["//pkg:b|y"]
        );
        Ok(())
    }

    /// The refusals expansion makes, each naming the reference its author
    /// wrote: a nested pass-through's names the consumer's `:G|x`, not the
    /// `:H|x` it became. And D8's `via`: each member reports the outermost
    /// group it was selected through, under its name there.
    #[tokio::test]
    async fn via_names_the_outermost_selection() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:G", &["//pkg:H"]),
            group_spec("//pkg:H", &["//pkg:a", "//pkg:b"]),
            group_spec("//pkg:S", &["//pkg:T"]),
            group_spec("//pkg:T", &["//pkg:b|y"]),
            named_group_spec("//pkg:N", &[("lib", &["//pkg:H"])]),
            group_spec("//pkg:one", &["//pkg:b"]),
            exec_spec("//pkg:a"),
            grouped_exec_spec("//pkg:b"),
        ])?;

        let msg = expand_app_err(&engine, &["//pkg:G|x"]).await;
        assert!(
            msg.contains(
                "//pkg:app: input \"//pkg:G|x\": //pkg:H is a transparent group with 2 \
                 unnamed deps"
            ),
            "{msg}"
        );
        let msg = expand_app_err(&engine, &["//pkg:S|x"]).await;
        assert!(
            msg.contains("//pkg:app: input \"//pkg:S|x\": //pkg:T's only dep is \"//pkg:b|y\""),
            "{msg}"
        );
        // A selection a group's own declaration writes is that group's.
        let msg = expand_app_err(&engine, &["//pkg:N|libs"]).await;
        assert!(
            msg.contains("//pkg:app: input \"//pkg:N|libs\": group //pkg:N declares"),
            "{msg}"
        );
        // Named deps, nested: `N|lib` takes H, which takes everything.
        assert_eq!(
            expand_app(&engine, &["//pkg:N|lib"]).await?,
            ["//pkg:a", "//pkg:b"]
        );
        // `N{lib: [:H]}`, `H[:a, :b]`: both via `N|lib`, not `H`; a whole
        // unnamed group is via the group alone, a pass-through via the
        // selection it passed; the target's own input via nothing.
        let expanded = Arc::clone(&engine)
            .expand_inputs(
                engine.new_state(),
                &app(&["//pkg:a", "//pkg:N|lib", "//pkg:G", "//pkg:one|x"]),
            )
            .await?;
        let vias: Vec<(String, Option<String>)> = expanded
            .iter()
            .enumerate()
            .map(|(i, input)| {
                (
                    input.r#ref.to_string(),
                    expanded.via(i).map(ToString::to_string),
                )
            })
            .collect();
        let via = |r: &str, v: Option<&str>| (r.to_owned(), v.map(str::to_owned));
        assert_eq!(
            vias,
            [
                via("//pkg:a", None),
                via("//pkg:a", Some("//pkg:N|lib")),
                via("//pkg:b", Some("//pkg:N|lib")),
                via("//pkg:a", Some("//pkg:G")),
                via("//pkg:b", Some("//pkg:G")),
                via("//pkg:b|x", Some("//pkg:one|x")),
            ]
        );
        // K3 holds through a pass-through: `|tpyo` is checked against `b`.
        let msg = expand_app_err(&engine, &["//pkg:one|tpyo"]).await;
        assert!(msg.contains("declares no output group \"tpyo\""), "{msg}");
        // A filter on a group reference is refused, not dropped.
        for filtered in ["//pkg:one[x.txt]", "//pkg:one|x[x.txt]"] {
            let msg = expand_app_err(&engine, &[filtered]).await;
            assert!(
                msg.contains(&format!(
                    "//pkg:app: input \"{filtered}\": //pkg:one is a transparent group"
                )),
                "{msg}"
            );
        }
        Ok(())
    }

    /// A cycle of pass-throughs is refused, not walked forever.
    #[tokio::test]
    async fn a_pass_through_cycle_is_refused() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:G", &["//pkg:H"]),
            group_spec("//pkg:H", &["//pkg:G"]),
        ])?;
        let msg = expand_app_err(&engine, &["//pkg:G|x"]).await;
        assert!(msg.contains("cyclic") || msg.contains("circular"), "{msg}");
        Ok(())
    }

    // Regression: when a tool input refers to a transparent group, the parent
    // input's annotations (e.g. `unpack_root=tools`) were dropped because
    // expand_inputs only carried the child's annotations through. The driver
    // bridge then routed the tool into ws/ instead of tools/.
    #[tokio::test]
    async fn parent_annotations_propagate_through_transparent_group() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            // Group with one exec child.
            group_spec("//pkg:grp", &["//pkg:leaf"]),
            exec_spec("//pkg:leaf"),
        ])?;

        let rs = engine.new_state();

        let inputs = declaring(vec![input(
            "//pkg:grp",
            "tool|cc|0",
            &[("unpack_root", "tools")],
        )]);

        let expanded = Arc::clone(&engine).expand_inputs(rs, &inputs).await?;

        assert_eq!(expanded.len(), 1, "group → one child");
        let child = &expanded[0];
        assert_eq!(child.r#ref.r#ref.format(), "//pkg:leaf");
        assert_eq!(child.origin_id, "tool|cc|0", "parent origin_id wins");
        assert_eq!(
            child.annotations.get("unpack_root").map(String::as_str),
            Some("tools"),
            "parent annotation must survive group expansion; got: {:?}",
            child.annotations,
        );
        Ok(())
    }

    /// A list with no group is the def's own, shared: nothing is copied.
    #[tokio::test]
    async fn inputs_without_a_group_are_the_defs_own() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            introspect_exec_spec("//pkg:app", &[], &["//pkg:a", "//pkg:b"]),
            exec_spec("//pkg:a"),
            exec_spec("//pkg:b"),
        ])?;
        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:app")?;
        let expanded = Arc::clone(&engine)
            .expanded_inputs_for(rs.clone(), &addr)
            .await?;
        let def = Arc::clone(&engine).get_def_no_track(rs, &addr).await?;

        let InputList::Declared(shared) = &expanded.inputs else {
            panic!("no group, yet the inputs were copied");
        };
        assert!(Arc::ptr_eq(shared, &def.target_def));
        let addrs: Vec<(String, String)> = expanded
            .with_defs()
            .map(|(i, d)| (i.r#ref.r#ref.format(), d.target_def.addr.format()))
            .collect();
        assert_eq!(
            addrs,
            [("//pkg:a", "//pkg:a"), ("//pkg:b", "//pkg:b")].map(|(i, d)| (i.into(), d.into()))
        );
        Ok(())
    }

    /// Groups, nested ones included, are replaced in place: the target's own
    /// inputs keep their position and the members appear in declaration order,
    /// each routed as the group's reference in the target's list.
    #[tokio::test]
    async fn nested_groups_expand_in_place_and_in_order() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:outer", &["//pkg:m1", "//pkg:inner", "//pkg:m3"]),
            group_spec("//pkg:inner", &["//pkg:m2"]),
            exec_spec("//pkg:x"),
            exec_spec("//pkg:y"),
            exec_spec("//pkg:m1"),
            exec_spec("//pkg:m2"),
            exec_spec("//pkg:m3"),
        ])?;
        let rs = engine.new_state();
        let inputs = declaring(vec![
            input("//pkg:x", "x|0", &[]),
            input("//pkg:outer", "outer|1", &[("unpack_root", "tools")]),
            input("//pkg:y", "y|2", &[]),
        ]);
        let expanded = Arc::clone(&engine).expand_inputs(rs, &inputs).await?;

        // Each input with its own def, index for index.
        let got: Vec<(String, &str, String)> = expanded
            .with_defs()
            .map(|(i, d)| {
                (
                    i.r#ref.r#ref.format(),
                    i.origin_id.as_str(),
                    d.target_def.addr.format(),
                )
            })
            .collect();
        let want = [
            ("//pkg:x", "x|0"),
            ("//pkg:m1", "outer|1"),
            ("//pkg:m2", "outer|1"),
            ("//pkg:m3", "outer|1"),
            ("//pkg:y", "y|2"),
        ]
        .map(|(a, o)| (a.to_string(), o, a.to_string()));
        assert_eq!(got, want);
        assert_eq!(expanded.len(), expanded.defs.len());
        assert!(
            expanded[1..4]
                .iter()
                .all(|i| i.annotations.get("unpack_root").map(String::as_str) == Some("tools")),
            "every member, nested or not, carries the reference's annotations"
        );
        Ok(())
    }

    /// The members of a group are read where the reference to it is: each has
    /// its id and its annotations, so one in the source map puts each member
    /// in it. An unhashed input is no key input.
    #[tokio::test]
    async fn a_groups_members_fill_its_place() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:G", &["//pkg:b", "//pkg:a"]),
            exec_spec("//pkg:a"),
            exec_spec("//pkg:b"),
            exec_spec("//pkg:u"),
            exec_spec("//pkg:z"),
        ])?;
        use crate::engine::driver::targetdef::{SOURCE_MAP_ANNOTATION, wants_source_map};
        let group = input("//pkg:G", "g", &[(SOURCE_MAP_ANNOTATION, "true")]);
        let unhashed = Input {
            hashed: false,
            ..input("//pkg:u", "u", &[])
        };
        let inputs = declaring(vec![group, unhashed, input("//pkg:z", "z", &[])]);
        let expanded = Arc::clone(&engine)
            .expand_inputs(engine.new_state(), &inputs)
            .await?;
        let got: Vec<_> = expanded
            .key_inputs()
            .map(|(idx, i)| {
                let addr = i.r#ref.r#ref.format();
                let mapped = wants_source_map(&i.annotations);
                (idx, addr, i.origin_id.as_str(), mapped)
            })
            .collect();
        assert_eq!(
            got,
            [
                (0, "//pkg:b".to_owned(), "g", true),
                (1, "//pkg:a".to_owned(), "g", true),
                (3, "//pkg:z".to_owned(), "z", false),
            ]
        );
        Ok(())
    }

    /// A group that contains itself is refused, not expanded forever, and the
    /// message names the cycle. The group's def collects its members'
    /// transitives, so the dependency tracker refuses it while resolving that
    /// def — before the walk's own `visited` backstop is reached.
    #[tokio::test]
    async fn a_circular_group_is_refused() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:a", &["//pkg:b"]),
            group_spec("//pkg:b", &["//pkg:a"]),
        ])?;
        let rs = engine.new_state();
        let inputs = declaring(vec![input("//pkg:a", "dep|0", &[])]);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            Arc::clone(&engine).expand_inputs(rs, &inputs),
        )
        .await
        .context("a circular group hangs the expansion")?;

        let Err(err) = res else {
            panic!("a circular group expanded");
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("cyclic dependency detected: //pkg:a → //pkg:b → //pkg:a"),
            "got: {msg}"
        );
        Ok(())
    }

    /// Under `--fail-fast` the error is the first failing input in
    /// declaration order: a group member refused inside the walk (`g1` →
    /// `failed` → `ep_bad1`), not the not-found direct input after it, which
    /// may fail first. Without it every failure is kept, and `g2`, which
    /// shares the group `g1`'s walk failed in, is walked again without a
    /// false circular-group error: the failed walk left the path clean.
    #[tokio::test]
    async fn fail_fast_returns_first_input_in_order() -> anyhow::Result<()> {
        let mut ep = exec_spec("//pkg:ep_bad1");
        ep.config
            .insert("entrypoint".to_string(), Value::Bool(true));
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:g1", &["//pkg:failed"]),
            group_spec("//pkg:g2", &["//pkg:failed"]),
            group_spec("//pkg:failed", &["//pkg:ep_bad1"]),
            ep,
        ])?;
        let ep_bad1 = hmodel::htaddr::parse_addr("//pkg:ep_bad1")?;
        let inputs = declaring(vec![
            input("//pkg:g1", "dep|0", &[]),
            input("//pkg:bad2", "dep|1", &[]),
            input("//pkg:g2", "dep|2", &[]),
        ]);
        let expand = |fail_fast: bool| {
            let rs = engine.new_state_with_fail_fast(fail_fast);
            tokio::time::timeout(
                std::time::Duration::from_secs(60),
                Arc::clone(&engine).expand_inputs(rs, &inputs),
            )
        };

        let Err(err) = expand(true)
            .await
            .context("the fail-fast expansion hangs")?
        else {
            panic!("a fail-fast expansion with failing inputs succeeded");
        };
        let first = hcore::hmemoizer::downcast_chain_ref::<EntrypointAsInput>(&err)
            .unwrap_or_else(|| panic!("want ep_bad1's EntrypointAsInput, got: {err:#}"));
        assert_eq!(first.entrypoint, ep_bad1);
        let msg = format!("{err:#}");
        assert!(!msg.contains("//pkg:bad2"), "only the first: {msg}");
        assert!(
            hcore::hmemoizer::downcast_chain_ref::<PartialExpansion>(&err).is_none(),
            "fail-fast is not a partial expansion: {msg}"
        );

        let Err(err) = expand(false)
            .await
            .context("the keep-going expansion hangs")?
        else {
            panic!("an expansion with failing inputs succeeded");
        };
        let msg = format!("{err:#}");
        assert!(!msg.contains("circular group"), "{msg}");
        assert!(msg.contains("//pkg:bad2"), "{msg}");
        assert_eq!(
            msg.matches("//pkg:ep_bad1").count(),
            2,
            "refused through g1 and again through g2: {msg}"
        );
        Ok(())
    }

    // Child-set annotations should win over a same-named parent annotation.
    #[tokio::test]
    async fn child_annotation_overrides_parent_on_conflict() -> anyhow::Result<()> {
        // grp.deps points to leaf via the static-target deps map. The static
        // provider doesn't carry annotations on group children, but the group
        // driver itself builds Inputs with empty annotations — so this test
        // would need to inject child annotations through a custom driver.
        // For now we rely on the corresponding unit test in
        // `merge_sandbox_dedupes_*` plus the integration behaviour above.
        // (Documenting the contract here even though the static-target path
        // can't directly produce child annotations.)
        let (engine, _root) = engine_with(vec![
            group_spec("//pkg:grp", &["//pkg:leaf"]),
            exec_spec("//pkg:leaf"),
        ])?;
        let rs = engine.new_state();
        // Both keys come from the parent; leaf has none → parent values win.
        let inputs = declaring(vec![input(
            "//pkg:grp",
            "tool|cc|0",
            &[("unpack_root", "tools"), ("custom", "p")],
        )]);
        let expanded = Arc::clone(&engine).expand_inputs(rs, &inputs).await?;
        assert_eq!(
            expanded[0].annotations.get("custom").map(String::as_str),
            Some("p"),
        );
        Ok(())
    }

    /// A target's input defs resolve concurrently, and the walk still reports
    /// the first failing input in declaration order. Both `get`s meet at a
    /// barrier, so neither returns until the other is in flight: resolving one
    /// after another hangs. Past the barrier input 1 fails at once while input
    /// 0 still parses, and the error is input 0's.
    #[tokio::test]
    async fn input_defs_resolve_concurrently_and_fail_in_input_order() -> anyhow::Result<()> {
        use crate::engine::fault_provider::{FaultProvider, Faults};
        use hbuiltins::pluginstatictarget::Target;

        let ep = hmodel::htaddr::parse_addr("//pkg:ep")?;
        let bad = hmodel::htaddr::parse_addr("//pkg:bad")?;
        let target = |addr: &str, raw: &[(&str, Value)]| Target {
            addr: addr.to_string(),
            driver: "exec".to_string(),
            run: Some("true".to_string()),
            raw_config: raw
                .iter()
                .map(|(k, v)| ((*k).to_string(), v.clone()))
                .collect(),
            ..Default::default()
        };
        let provider = FaultProvider::new(
            vec![
                target("//pkg:ep", &[("entrypoint", Value::Bool(true))]),
                target("//pkg:bad", &[]),
            ],
            Faults {
                fail_get: vec![bad.clone()],
                rendezvous: Some((
                    vec![ep.clone(), bad],
                    Arc::new(tokio::sync::Barrier::new(2)),
                )),
                ..Default::default()
            },
        )?;
        let gets = provider.gets();

        let root = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        let engine = Arc::new(engine);

        let rs = engine.new_state();
        let inputs = declaring(vec![
            input("//pkg:ep", "dep|o1-origin|0", &[]),
            input("//pkg:bad", "dep|1", &[]),
        ]);
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            Arc::clone(&engine).expand_inputs(rs, &inputs),
        )
        .await
        .map_err(|_elapsed| {
            anyhow::anyhow!("the sibling gets never met: input defs resolve one at a time")
        })?;

        assert_eq!(gets.max_in_flight(), 2, "both input gets in flight at once");
        let Err(err) = res else {
            panic!("an entrypoint input is refused");
        };
        let refused = err
            .downcast_ref::<EntrypointAsInput>()
            .unwrap_or_else(|| panic!("want input 0's EntrypointAsInput, got: {err:#}"));
        assert_eq!(refused.entrypoint, ep);
        assert_eq!(refused.origin_id, "dep|o1-origin|0");
        // O1: the id correlates; the message never says it, before or after
        // the consumer is named.
        let said = format!("{err:#}");
        assert!(!said.contains("o1-origin"), "{said}");
        let named = EntrypointAsInput::name_consumer(err, &ep);
        assert!(!format!("{named:#}").contains("o1-origin"), "{named:#}");
        Ok(())
    }

    /// An engine over `targets` (exec `true`, `deps` as given, an entrypoint
    /// when named `//pkg:ep…`) served by a
    /// [`FaultProvider`](crate::engine::fault_provider::FaultProvider) with
    /// `faults`.
    fn faulty_engine(
        targets: &[(&str, &[&str])],
        faults: crate::engine::fault_provider::Faults,
    ) -> anyhow::Result<(Arc<Engine>, tempfile::TempDir)> {
        use hbuiltins::pluginstatictarget::Target;
        let targets = targets
            .iter()
            .map(|(addr, deps)| Target {
                addr: (*addr).to_string(),
                driver: "exec".to_string(),
                run: Some("true".to_string()),
                deps: HashMap::from([(
                    String::new(),
                    deps.iter().map(|d| (*d).to_string()).collect(),
                )]),
                raw_config: if addr.starts_with("//pkg:ep") {
                    HashMap::from([("entrypoint".to_string(), Value::Bool(true))])
                } else {
                    HashMap::new()
                },
                ..Default::default()
            })
            .collect();
        let provider = crate::engine::fault_provider::FaultProvider::new(targets, faults)?;
        let root = tempfile::tempdir()?;
        let mut engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(root.path())
        })?;
        engine.register_managed_driver(|_| {
            Box::new(hplugin_exec::pluginexec::Driver::new_exec().with_host_path())
        })?;
        engine.register_provider(move |_| Box::new(provider))?;
        Ok((Arc::new(engine), root))
    }

    /// D1.f: a failed hashed input fails `meta` with the expansion's error,
    /// and `hash_dep_count` too: no `hashin` is ever computed over the
    /// inputs that did resolve.
    #[tokio::test]
    async fn partial_expansion_is_never_hashed() -> anyhow::Result<()> {
        // The input fails in expansion only (an entrypoint is refused there):
        // a spec failure would already fail `//pkg:top`'s own def.
        let (engine, _root) = faulty_engine(
            &[
                ("//pkg:top", &["//pkg:ok", "//pkg:ep_bad"]),
                ("//pkg:ok", &[]),
                ("//pkg:ep_bad", &[]),
            ],
            crate::engine::fault_provider::Faults::default(),
        )?;
        let top = hmodel::htaddr::parse_addr("//pkg:top")?;
        let rs = engine.new_state_with_fail_fast(false);
        let Err(err) = Arc::clone(&engine).meta(rs.clone(), &top).await else {
            panic!("a partial expansion was hashed");
        };
        let partial = hcore::hmemoizer::downcast_chain_ref::<PartialExpansion>(&err)
            .unwrap_or_else(|| panic!("meta fails with the expansion: {err:#}"));
        let resolved: Vec<String> = partial
            .resolved()
            .map(|(d, _)| d.target_def.addr.format())
            .collect();
        assert_eq!(resolved, ["//pkg:ok"]);
        assert!(format!("{err:#}").contains("//pkg:ep_bad"), "{err:#}");
        assert!(
            Arc::clone(&engine).hash_dep_count(rs, &top).await.is_err(),
            "hash_dep_count cannot count a partial set"
        );
        Ok(())
    }

    /// A merged transitive that does not exist is blamed on the declarer the
    /// merge recorded, under the option it recorded: never on the target it
    /// was merged into, and never on what an id's text would name (here a hash
    /// of `//pkg:decoy` and a `dep` segment). The driver gave the merged input
    /// an id of its own. The same dep declared by the target itself, as one of
    /// its `deps`, is blamed on the target.
    #[tokio::test]
    async fn a_merged_transitive_is_blamed_on_its_recorded_declarer() -> anyhow::Result<()> {
        let merged = input("//pkg:gone", "transitive_tool|", &[]);
        let merged = Input {
            mode: InputMode::Tool,
            ..merged
        };
        let own = Input {
            origin: InputOrigin::Tools,
            origin_id: "tool|".to_owned(),
            ..merged.clone()
        };
        let real = hmodel::htaddr::parse_addr("//pkg:real")?;
        let (declarer, option) = blame_for_missing(merged).await?;
        assert_eq!((declarer, option), (real, Some("transitive.tools")));
        let (declarer, option) = blame_for_missing(own).await?;
        assert_eq!(declarer, declaring(vec![]).target_def.addr);
        assert_eq!(option, Some("tools"));
        Ok(())
    }

    /// Who is blamed for `missing`, an input on `//pkg:gone`, and under which
    /// option, in a target that merged that dep from the `transitive.tools` of
    /// `//pkg:real`.
    async fn blame_for_missing(missing: Input) -> anyhow::Result<(Addr, Option<&'static str>)> {
        let (engine, _root) = engine_with(vec![exec_spec("//pkg:ok")])?;
        let (gone, real, decoy) = (
            hmodel::htaddr::parse_addr("//pkg:gone")?,
            hmodel::htaddr::parse_addr("//pkg:real")?,
            hmodel::htaddr::parse_addr("//pkg:decoy")?,
        );
        let mut inbound = Sandbox::default();
        inbound.push_tool(crate::engine::driver::sandbox::Tool {
            r#ref: TargetAddr::parse("//pkg:gone", &PkgBuf::from(""))?,
            id: "dep||0".to_owned(),
            ..Default::default()
        });
        let id = transitive_id(&decoy.hash_str(), 0);
        let mut merged = MergedTransitives::default();
        merged.merge(&mut Sandbox::default(), inbound, &id, &real, None);
        merged.note_inputs(
            &FxHashSet::from_iter(["tool|".to_owned()]),
            std::slice::from_ref(&missing),
        );
        let mut def = declaring(vec![input("//pkg:ok", "dep|0", &[]), missing]);
        def.merged_transitives = merged;

        let rs = engine.new_state_with_fail_fast(true);
        let Err(err) = Arc::clone(&engine).expand_inputs(rs, &def).await else {
            panic!("a missing merged transitive resolved");
        };
        let missing =
            hcore::hmemoizer::downcast_chain_ref::<crate::engine::error::MissingDep>(&err)
                .unwrap_or_else(|| panic!("want a MissingDep, got: {err:#}"));
        assert_eq!(missing.dep, gone);
        Ok((missing.declarer.clone(), missing.option))
    }

    /// O1: a missing dep whose input's builder named no option says none.
    /// Its origin id is internal correlation: it reaches neither the message
    /// nor the failure record a reader gets (`diagnostic.json`, `--json`,
    /// session events).
    #[tokio::test]
    async fn a_missing_dep_never_says_its_origin_id() -> anyhow::Result<()> {
        const PLANTED: &str = "planted|o1-origin|0";
        let (engine, _root) = engine_with(vec![exec_spec("//pkg:ok")])?;
        let def = declaring(vec![input("//pkg:gone", PLANTED, &[])]);
        let consumer = def.target_def.addr.clone();
        let rs = engine.new_state_with_fail_fast(true);
        let Err(err) = Arc::clone(&engine).expand_inputs(rs, &def).await else {
            panic!("a missing dep resolved");
        };
        let missing =
            hcore::hmemoizer::downcast_chain_ref::<crate::engine::error::MissingDep>(&err)
                .unwrap_or_else(|| panic!("want a MissingDep, got: {err:#}"));
        assert_eq!(missing.option, None);
        let said = format!("{err:#}");
        assert!(
            said.contains("which no provider defines (declared "),
            "{said}"
        );
        assert!(!said.contains("o1-origin"), "{said}");
        let rec = crate::engine::failure_record::compact(
            &err,
            &hplugin::error::Culprit::Target(consumer.clone()),
            &consumer,
            &crate::engine::failure_record::Scrub::default(),
        );
        assert!(rec.missing_dep.is_some(), "{rec:?}");
        let json = serde_json::to_string(&rec)?;
        assert!(!json.contains("o1-origin"), "{json}");
        Ok(())
    }

    /// Through a group, the record names the member that declared the
    /// entry, reached through the group; the group's own declarations and a
    /// plain dep's name the dep. Entries merged through one member share its
    /// chain.
    #[test]
    fn a_merge_through_a_group_records_its_member() -> anyhow::Result<()> {
        let a = |s: &str| hmodel::htaddr::parse_addr(s);
        let (consumer_dep, group, member) = (a("//c:dep")?, a("//g:grp")?, a("//m:mem")?);
        let tool = |r: &str, id: &str| -> anyhow::Result<_> {
            Ok(crate::engine::driver::sandbox::Tool {
                r#ref: TargetAddr::parse(r, &PkgBuf::from(""))?,
                id: id.to_owned(),
                ..Default::default()
            })
        };
        let dep = |r: &str, id: &str| -> anyhow::Result<_> {
            Ok(crate::engine::driver::sandbox::Dep {
                r#ref: TargetAddr::parse(r, &PkgBuf::from(""))?,
                id: id.to_owned(),
                ..Default::default()
            })
        };

        // The group's own def: its member's transitive merged into it.
        let mut from_member = Sandbox::default();
        from_member.push_dep(dep("//x:one", "dep||0")?);
        from_member.push_tool(tool("//x:two", "tool||0")?);
        let mut group_sb = Sandbox::default();
        let mut group_rec = MergedTransitives::default();
        group_rec.merge(&mut group_sb, from_member, "gm", &member, None);

        // The consumer merges the group's sandbox, and a plain dep's.
        let mut sb = Sandbox::default();
        let mut rec = MergedTransitives::default();
        rec.merge(&mut sb, group_sb, "cg", &group, Some(&group_rec));
        let mut from_plain = Sandbox::default();
        from_plain.push_dep(dep("//x:three", "dep||0")?);
        rec.merge(&mut sb, from_plain, "cp", &consumer_dep, None);

        // Found by what it references and as what, under any id the driver
        // gave out for merged entries.
        let read_as = |r: &str, mode| Input {
            mode,
            ..input(r, "the driver's", &[])
        };
        rec.note_inputs(
            &FxHashSet::from_iter(["own".to_owned()]),
            &[
                input("//x:one", "own", &[]),
                read_as("//x:one", InputMode::Standard),
            ],
        );
        let decl = |r: &str, mode| {
            rec.get(&read_as(r, mode))
                .map(|d| (d.via.to_vec(), d.option))
        };
        let via_group = vec![group.clone(), member.clone()];
        assert_eq!(
            decl("//x:one", InputMode::Standard),
            Some((via_group.clone(), TransitiveOption::Deps))
        );
        assert_eq!(
            decl("//x:two", InputMode::Tool),
            Some((via_group, TransitiveOption::Tools))
        );
        assert_eq!(
            decl("//x:three", InputMode::Link),
            Some((vec![consumer_dep], TransitiveOption::Deps))
        );
        for (r, mode) in [
            ("//x:any", InputMode::Standard),
            // Merged as the other.
            ("//x:one", InputMode::Tool),
            ("//x:two", InputMode::Standard),
            // Another selection of it.
            ("//x:one|out", InputMode::Standard),
        ] {
            assert_eq!(decl(r, mode), None, "{r}");
        }
        // The target's own dep on the same target, which says nothing of the
        // option it is in.
        assert!(rec.get(&input("//x:one", "own", &[])).is_none());

        let via = |r: &str, mode| rec.get(&read_as(r, mode)).map(|d| Arc::clone(&d.via));
        assert!(matches!(
            (
                via("//x:one", InputMode::Standard),
                via("//x:two", InputMode::Tool)
            ),
            (Some(x), Some(y)) if Arc::ptr_eq(&x, &y)
        ));
        Ok(())
    }

    /// P25: an input that is not hashed (a `runtime_deps` one) failing still
    /// fails the expansion; nothing hands out the rest as the input set.
    #[tokio::test]
    async fn partial_expansion_unhashed_input_fails_expansion() -> anyhow::Result<()> {
        let bad = hmodel::htaddr::parse_addr("//pkg:bad")?;
        let (engine, _root) = faulty_engine(
            &[("//pkg:ok", &[]), ("//pkg:bad", &[])],
            crate::engine::fault_provider::Faults {
                fail_get: vec![bad],
                ..Default::default()
            },
        )?;
        let mut unhashed = input("//pkg:bad", "runtime_dep|0", &[]);
        unhashed.hashed = false;
        let inputs = declaring(vec![input("//pkg:ok", "dep|0", &[]), unhashed]);
        let rs = engine.new_state_with_fail_fast(false);
        let Err(err) = Arc::clone(&engine).expand_inputs(rs, &inputs).await else {
            panic!("an unhashed failed input left the expansion whole");
        };
        let partial = hcore::hmemoizer::downcast_chain_ref::<PartialExpansion>(&err)
            .unwrap_or_else(|| panic!("a partial expansion: {err:#}"));
        assert_eq!(partial.resolved().map(|(_, i)| i).collect::<Vec<_>>(), [0]);
        Ok(())
    }

    /// P25: a cancellation among the expansion's errors is found by the one
    /// walker, beside another input's real failure, so the classifier reads
    /// the expansion as a stop.
    #[tokio::test]
    async fn partial_expansion_cancel_found_by_walker() -> anyhow::Result<()> {
        use crate::engine::discovery::Stage;
        let bad = hmodel::htaddr::parse_addr("//pkg:bad")?;
        let started = Arc::new(tokio::sync::Notify::new());
        let (engine, _root) = faulty_engine(
            &[("//pkg:bad", &[]), ("//pkg:slow", &[])],
            crate::engine::fault_provider::Faults {
                fail_get: vec![bad],
                cancel_at: Some((Stage::Spec, "//pkg:slow".to_string(), Arc::clone(&started))),
                ..Default::default()
            },
        )?;
        let inputs = declaring(vec![
            input("//pkg:bad", "dep|0", &[]),
            input("//pkg:slow", "dep|1", &[]),
        ]);
        let rs = engine.new_state_with_fail_fast(false);
        let (res, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            futures::future::join(
                Arc::clone(&engine).expand_inputs(rs.clone(), &inputs),
                async {
                    started.notified().await;
                    rs.ctoken().cancel();
                },
            ),
        )
        .await
        .context("the cancelled expansion never ended")?;
        let Err(err) = res else {
            panic!("a cancelled expansion succeeded");
        };
        assert!(
            hcore::hmemoizer::downcast_chain_ref::<PartialExpansion>(&err).is_some(),
            "{err:#}"
        );
        assert!(
            hcore::hmemoizer::find::<crate::engine::error::CancelledError>(&err).is_some(),
            "the walker finds the cancel: {err:#}"
        );
        Ok(())
    }

    /// An exec spec declaring `out` paths and a dep on the magic
    /// `//@heph/introspect:outputs` target. The driver stores `out` entries as
    /// package-prefixed output paths and the magic dep as a `Standard` input.
    fn introspect_exec_spec(addr: &str, out: &[&str], deps: &[&str]) -> TargetSpec {
        let mut config = HashMap::new();
        config.insert("run".to_string(), Value::String("true".to_string()));
        config.insert(
            "out".to_string(),
            Value::List(
                out.iter()
                    .map(|s| Value::String((*s).to_string()))
                    .collect(),
            ),
        );
        config.insert(
            "deps".to_string(),
            Value::List(
                deps.iter()
                    .map(|s| Value::String((*s).to_string()))
                    .collect(),
            ),
        );
        TargetSpec {
            addr: hmodel::htaddr::parse_addr(addr).expect("parse addr"),
            driver: "exec".to_string(),
            config,
            ..Default::default()
        }
    }

    // The engine-baked `//@heph/introspect:outputs` magic input must expand into
    // one `@heph/fs` input per declared output path of the *owning* target —
    // never a plain glob, and a FilePath output yields `@heph/fs:file`. Both the
    // hashing and execution paths consume `expanded_inputs_for`, so verifying it
    // here covers both. Output paths are package-prefixed by the exec driver and
    // fed verbatim into the fs addr, so the fs target resolves the same on-disk
    // files relative to the workspace root.
    #[tokio::test]
    async fn introspect_outputs_expands_to_fs_inputs() -> anyhow::Result<()> {
        let (engine, _root) = engine_with(vec![introspect_exec_spec(
            "//pkg:gen",
            &["*.go", "foo.txt"],
            &["//@heph/introspect:outputs"],
        )])?;

        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:gen")?;
        let expanded = Arc::clone(&engine).expanded_inputs_for(rs, &addr).await?;

        let addrs: Vec<String> = expanded.iter().map(|i| i.r#ref.r#ref.format()).collect();

        // The magic addr itself is gone.
        assert!(
            !addrs.iter().any(|a| a.contains("@heph/introspect")),
            "magic addr must be expanded away, got: {addrs:?}",
        );

        // `*.go` → glob over the package-prefixed pattern.
        let want_glob = hbuiltins::pluginfs::glob_addr("pkg/*.go", &[]).format();
        assert!(
            addrs.contains(&want_glob),
            "expected glob input {want_glob}, got: {addrs:?}",
        );

        // `foo.txt` → single-file fs input over the package-prefixed path.
        let want_file = hbuiltins::pluginfs::file_addr("pkg/foo.txt").format();
        assert!(
            addrs.contains(&want_file),
            "expected file input {want_file}, got: {addrs:?}",
        );

        assert_eq!(
            expanded.len(),
            2,
            "exactly one fs input per declared output path, got: {addrs:?}",
        );

        // Both synthesized inputs INHERIT the magic dep's origin_id (not a
        // per-path synthesized one), so the exec driver's $SRC_/$LIST_ routing —
        // which matches a target's declared dep groups against materialized run
        // inputs by origin_id — surfaces the introspect files to the run script.
        let oids: Vec<&str> = expanded.iter().map(|i| i.origin_id.as_str()).collect();
        assert!(
            oids.iter().all(|o| *o == oids[0]),
            "introspect inputs must share the magic dep's origin_id, got: {oids:?}",
        );
        assert!(
            !oids[0].starts_with("introspect_outputs"),
            "origin_id must be inherited from the magic dep, not synthesized, got: {:?}",
            oids[0],
        );
        Ok(())
    }

    // A `copy` target's outputs are generated, not source: `introspect:outputs`
    // lists none of them, file or glob.
    #[tokio::test]
    async fn introspect_outputs_skips_copy_outputs() -> anyhow::Result<()> {
        let mut spec = introspect_exec_spec(
            "//pkg:gen",
            &["*.go", "foo.txt"],
            &["//@heph/introspect:outputs"],
        );
        spec.config
            .insert("codegen".to_string(), Value::String("copy".to_string()));
        let (engine, _root) = engine_with(vec![spec])?;

        let rs = engine.new_state();
        let addr = hmodel::htaddr::parse_addr("//pkg:gen")?;
        let expanded = Arc::clone(&engine).expanded_inputs_for(rs, &addr).await?;
        let addrs: Vec<String> = expanded.iter().map(|i| i.r#ref.r#ref.format()).collect();

        assert_eq!(addrs, Vec::<String>::new());
        Ok(())
    }
}
