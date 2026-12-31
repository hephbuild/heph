use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{DependentsKey, Input, TargetDef};
use crate::engine::expand::{ExpandedInputs, PartialExpansion};
use crate::engine::key_record::{KEY_FORMAT_NAME, KeyRecord};
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::result::ExtendedTargetDef;
use crate::engine::{Engine, OutputMatcher, ResultOptions};
use anyhow::Context;
use async_recursion::async_recursion;
use enclose::enclose;
use hcore::debug_hash::DebugHasher;
use hcore::hmemoizer::{downcast_chain_ref, unwrap_arc_err};
use hmodel::htaddr::Addr;
use hplugin::driver::InputHash;
use hplugin::eresult::{ArtifactMeta, EResult, MetaKind};
pub(crate) use key_bytes::{InputParts, KeyParts, PathPart, ReferencePart, input_parts};
use key_bytes::{
    KIND_OUTPUT, KIND_SUPPORT, LaterPart, RecordScratch, num, put_bytes, put_driver,
    put_later_parts, put_outputs, put_paths, put_record, put_references,
};
use std::hash::Hasher;
use std::ops::Range;
use std::sync::Arc;
use xxhash_rust::xxh3::{Xxh3Default, xxh3_64};

#[derive(Clone)]
pub struct ResultMeta {
    pub hashin: String,
    /// Every target of the hashed closure whose dependents are keyed on its
    /// `hashin` ([`DependentsKey::Hashin`]), through cached deps too. This key
    /// was made without them having run on this machine.
    pub realize: Arc<[Addr]>,
    /// The [`derived_entries`] its dependents are keyed on, when that is what
    /// they are keyed on: made once, shared by every one of them.
    pub(crate) derived: Option<Arc<[ArtifactMeta]>>,
}

/// What a dep contributes to its consumers' keys: the entries their records
/// select from ([`keyed_entries`]), and what those are made of.
pub(crate) struct DepKey {
    pub entries: Arc<[ArtifactMeta]>,
    pub keyed_on: DependentsKey,
}

impl Engine {
    pub async fn meta(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<ResultMeta> {
        crate::engine::credential_flight::debug_assert_no_producer_flight("meta", addr);
        // `inner_result_addr` calls this with `addr` as the parent, and has
        // already tracked it. Any other caller (`inspect hashin`, a fixpoint
        // check) enters the graph here, as in `result_addr`: `addr` is
        // tracked, and is the parent of what it resolves. Without that the
        // walk under it records no edge, so a cycle back to `addr` waits on
        // this same cell forever instead of failing.
        let rs = if rs.parent() == Some(addr) {
            rs
        } else {
            rs.track_dep(addr).map_err(anyhow::Error::new)?;
            rs.with_parent(addr.clone())
        };
        let _resolving = self.resolving(&rs).await?;
        let res = rs
            .memoized(&rs.data.mem_meta, AddrKey(addr.clone()), || {
                enclose!((self => engine, rs, addr) move || async move {
                    engine.inner_meta(rs, &addr).await
                })
            })
            .await
            .map_err(unwrap_arc_err)?;
        Ok(res)
    }

    /// How many distinct targets [`meta`](Self::meta) needs the results of
    /// before it can hash `addr`: what it builds, or finds cached. A dep keyed
    /// on its `hashin` is not one: its result is not needed. The expansion is
    /// memoized in `rs`, so a `meta` on the same state that follows does not
    /// expand the inputs again.
    pub async fn hash_dep_count(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<usize> {
        let inputs = self.expanded_inputs_for(rs, addr).await?;
        Ok(inputs
            .with_defs()
            .filter(|(input, def)| {
                input.hashed && def.target_def.dependents_key() == DependentsKey::Hashout
            })
            .map(|(input, _)| &input.r#ref.r#ref)
            .collect::<std::collections::HashSet<_>>()
            .len())
    }

    #[async_recursion]
    async fn inner_meta(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<ResultMeta> {
        // Not the tracked `get_def`: the parent is already `addr` here, so it
        // would record an edge from `addr` to itself.
        let def = Arc::clone(&self).get_def_no_track(rs.clone(), addr).await?;
        // `inputs_result_meta` expands under `def.target_def.addr`; it must be
        // the addr this meta is for.
        debug_assert_eq!(def.target_def.addr, *addr);
        let (inputs, results) = self.clone().inputs_result_meta(rs.clone(), &def).await?;
        // Expansion replaced every transparent group with its members, each
        // keeping its own selection: no key path resolves a transparent def.
        debug_assert!(
            inputs
                .with_defs()
                .all(|(_, def)| !def.target_def.transparent),
            "{addr}: an expanded input is a transparent group",
        );

        // `results` is the hashed inputs' entries, index for index.
        let deps = inputs
            .key_inputs()
            .zip(results.iter())
            .map(|((_, input), dep)| (input, dep.keyed_on, &*dep.entries));
        let hashin = self.hashin(&def, deps).with_context(|| "hashin")?;
        let realize = rs.data.realize_sets.of_inputs(&inputs);
        let target_def = &*def.target_def;
        let derived = match target_def.dependents_key() {
            DependentsKey::Hashin => {
                rs.data.realize_sets.record_hashin(addr, &realize);
                Some(derived_entries(
                    &hashin,
                    target_def,
                    std::env::consts::OS,
                    std::env::consts::ARCH,
                ))
            }
            DependentsKey::Hashout => {
                rs.data.realize_sets.record(addr, &realize);
                None
            }
        };

        Ok(ResultMeta {
            hashin,
            realize,
            derived,
        })
    }

    /// The cache key: the format's name ([`KEY_FORMAT_NAME`]), `-` and 16 hex
    /// digits. Every store files a result under this text, so one that
    /// another format made is never found, whatever its hash.
    ///
    /// [`write_key`] says what it hashes. A dep's addr is not in there, except
    /// for a tool's package and the producer of an input in the source map.
    ///
    /// Under `HEPH_DEBUG_HASH` the trace notes each record with the dep, its
    /// selection and every keyed entry. So a diff of two traces says which
    /// dep, group and kind moved. A note hashes nothing. What a dep's entries
    /// are made of is only for that note: the key holds the entries alone.
    pub(crate) fn hashin<'a>(
        &self,
        def: &ExtendedTargetDef,
        deps: impl IntoIterator<Item = (&'a Input, DependentsKey, &'a [ArtifactMeta])>,
    ) -> anyhow::Result<String> {
        let mut h = DebugHasher::new(Xxh3Default::new(), || {
            format!("hashin_{}", def.target_def.addr.format())
        });
        let parts = KeyParts::of(def);
        write_key(&mut h, &parts, deps, parts.later())?;
        Ok(format!("{KEY_FORMAT_NAME}-{:016x}", h.finish()))
    }

    /// The expanded inputs of `def`, and what each hashed one is keyed on, in
    /// the order the hashed inputs appear in them.
    ///
    /// An expansion that failed is never hashed: this fails with its errors.
    /// It first builds the hashed inputs that resolved. So their own failures
    /// are found and their successes cached, as without the broken input.
    /// Runtime-only inputs that resolved stay unbuilt: nothing would consume
    /// them.
    async fn inputs_result_meta(
        self: Arc<Self>,
        rc: Arc<RequestState>,
        def: &ExtendedTargetDef,
    ) -> anyhow::Result<(Arc<ExpandedInputs>, Vec<DepKey>)> {
        let declared = &def.target_def;
        let inputs = match Arc::clone(&self)
            .expanded_inputs_for(rc.clone(), &declared.addr)
            .await
        {
            Ok(inputs) => inputs,
            Err(e) => {
                if let Some(partial) = downcast_chain_ref::<PartialExpansion>(&e) {
                    let hashed: Vec<&TargetDef> = partial
                        .resolved()
                        .filter(|(_, idx)| declared.inputs.get(*idx).is_some_and(|i| i.hashed))
                        .map(|(def, _)| &*def.target_def)
                        .collect();
                    // Each input's own scope records its failure; this target
                    // fails with the expansion's errors. As for a whole
                    // expansion, an input keyed on its `hashin` is not run.
                    let _built: Vec<anyhow::Result<DepKey>> = futures::future::join_all(
                        hashed
                            .into_iter()
                            .map(|input| Arc::clone(&self).dep_key(rc.clone(), input)),
                    )
                    .await;
                }
                return Err(e);
            }
        };

        let fail_fast = rc.fail_fast();
        // Only `hashed=true` inputs contribute their hashout to the parent's
        // hashin. `runtime_deps` (hashed=false) are still materialized via
        // the link/execute path, but must not alter the cache key.
        let futures = inputs
            .with_defs()
            .filter(|(input, _)| input.hashed)
            .map(|(_, def)| {
                enclose!((self => engine, rc) async move {
                    engine.dep_key(rc, &def.target_def).await
                })
            });

        let results = crate::engine::fanout::join_all_failable(futures, fail_fast).await?;
        Ok((inputs, results))
    }

    /// What `dep` contributes to its consumers' keys, the one answer every
    /// key path reads. It is the hashes of the dep's real output. For a dep
    /// whose dependents are keyed on its `hashin`, it is [`derived_entries`],
    /// whether or not the dep ran here.
    ///
    /// Both are memoized per request, so the check at staging
    /// ([`check_staged_within_key`]) reads the same entries as the key.
    pub(crate) async fn dep_key(
        self: Arc<Self>,
        rc: Arc<RequestState>,
        dep: &TargetDef,
    ) -> anyhow::Result<DepKey> {
        let opts = ResultOptions::default();
        let keyed_on = dep.dependents_key();
        let entries = match keyed_on {
            DependentsKey::Hashout => Arc::clone(
                &self
                    .result_addr(rc, &dep.addr, OutputMatcher::None, &opts)
                    .await?
                    .artifacts_meta,
            ),
            DependentsKey::Hashin => {
                match Arc::clone(&self).meta(rc.clone(), &dep.addr).await {
                    Ok(meta) => meta.derived.with_context(|| {
                        format!("{} has no entries to key its dependents on", dep.addr)
                    })?,
                    Err(e) => {
                        // `meta` announces nothing. The dep's own scope fails
                        // on the same memoized error and says whose it is, so
                        // the consumer is not blamed for it.
                        self.result_addr(rc, &dep.addr, OutputMatcher::None, &opts)
                            .await?;
                        return Err(e);
                    }
                }
            }
        };
        Ok(DepKey { entries, keyed_on })
    }
}

/// Writes what a target's key is the hash of, part by part, in the order of
/// the table in `docs/CACHE_KEYS.md`. `parts` is what the key holds of the
/// target itself, `deps` are the hashed inputs, and `later` the facts that the
/// format did not know when it was made. It is given no def: what is in a key
/// is in [`KeyParts`], which `heph inspect hashin --inputs` shows whole.
///
/// The records are sorted bytewise, so the inputs' order never reaches the
/// key; they are a multiset, so a dep listed twice contributes twice. All of
/// them share one buffer, and each is streamed into the hasher in sorted
/// order: no copy of a hashout is made.
fn write_key<'a, H: Hasher>(
    h: &mut DebugHasher<H>,
    parts: &KeyParts<'_>,
    deps: impl IntoIterator<Item = (&'a Input, DependentsKey, &'a [ArtifactMeta])>,
    later: Vec<LaterPart>,
) -> anyhow::Result<()> {
    let KeyParts {
        driver,
        def_hash,
        references,
        outputs,
        support_files,
    } = parts;
    let mut buf: Vec<u8> = Vec::new();
    let mut part = |what: &str, put: &dyn Fn(&mut Vec<u8>)| {
        buf.clear();
        put(&mut buf);
        h.note(|| what.to_owned());
        h.write(&buf);
    };
    part("format, driver and def hash", &|buf| {
        put_driver(buf, driver, def_hash);
    });
    part("references", &|buf| put_references(buf, references));
    part("outputs", &|buf| put_outputs(buf, outputs));
    part("support files", &|buf| put_paths(buf, support_files));

    buf.clear();
    type Record<'a> = (Range<usize>, &'a Input, DependentsKey, &'a [ArtifactMeta]);
    let deps = deps.into_iter();
    let (at_least, at_most) = deps.size_hint();
    let expected = at_most.unwrap_or(at_least);
    let mut records: Vec<Record<'a>> = Vec::with_capacity(expected);
    // About what the record of a dep with one output takes.
    buf.reserve(expected.saturating_mul(128));
    let mut scratch = RecordScratch::default();
    for (input, keyed_on, meta) in deps {
        let start = buf.len();
        put_record(&mut buf, &mut scratch, input, meta)?;
        records.push((start..buf.len(), input, keyed_on, meta));
    }
    records.sort_unstable_by(|(a, ..), (b, ..)| buf.get(a.clone()).cmp(&buf.get(b.clone())));

    h.write(&num(records.len()));
    for (span, input, keyed_on, meta) in records {
        h.note(|| describe_record(input, keyed_on, meta));
        let record = buf
            .get(span)
            .context("a key record's span lies outside its buffer")?;
        h.write(record);
    }

    if !later.is_empty() {
        buf.clear();
        put_later_parts(&mut buf, later);
        h.note(|| "later parts".to_owned());
        h.write(&buf);
    }
    Ok(())
}

/// The key entries that replace the output of `def`, whose `hashin` is
/// `hashin`: one per output group and one for its support files, on `os` and
/// `arch`.
///
/// The support entry is always there: without a run, it is unknown whether the
/// target makes support files. The paths an entry stands for are in `hashin`.
/// The package is not, and a run sees it in `$PWD`, so two targets with one
/// `hashin` can make different files. That is why an entry holds the package;
/// the target's own cache entry is stored under its address and does not need
/// it.
///
/// The name is not in an entry. A renamed target still re-keys its dependents
/// when its driver hashes the address into the def, since `hashin` holds that.
/// The `hashin:` prefix keeps an entry apart from every hash of content, which
/// is bare hex.
pub(crate) fn derived_entries(
    hashin: &str,
    def: &TargetDef,
    os: &str,
    arch: &str,
) -> Arc<[ArtifactMeta]> {
    let package = def.addr.package.as_str();
    let entry = |kind: u8, group: &str| {
        let mut buf = Vec::new();
        for part in ["heph dependents key v2", hashin, package, os, arch, group] {
            put_bytes(&mut buf, part.as_bytes());
        }
        buf.push(kind);
        format!("hashin:{:016x}", xxh3_64(&buf))
    };
    def.output_names()
        .into_iter()
        .map(|group| ArtifactMeta::output(entry(KIND_OUTPUT, &group), group))
        .chain(std::iter::once_with(|| {
            ArtifactMeta::support(entry(KIND_SUPPORT, ""), "")
        }))
        .collect()
}

/// The [`OutputMatcher`] a consumer reads a dep referenced as `r` with: the
/// one group it names, or every group when it names none. It must match the
/// same groups as [`selects`], which decides what the key record holds.
pub(crate) fn matcher_for(r: &TargetAddr) -> OutputMatcher {
    match &r.output {
        Some(g) => OutputMatcher::Exact(vec![g.clone()]),
        None => OutputMatcher::All,
    }
}

/// Whether the selection of `r` sees the output group `group`: the one it
/// names, or every group when it names none.
pub(crate) fn selects(r: &TargetAddr, group: &str) -> bool {
    r.output.as_deref().is_none_or(|g| g == group)
}

/// The entries of a dep's `meta` that the key record of an input referencing
/// it as `r` holds: every [`MetaKind::Support`] entry, whatever `r` selected,
/// and every [`MetaKind::Output`] entry of a group it [`selects`]. A selection
/// with no group keys every Output entry, without reading the dep's def.
///
/// Fails, naming the dep, when `meta` holds an [`MetaKind::Opaque`] entry. A
/// hashout whose group and type are unknown cannot be keyed by group, and one
/// that reaches a key is a bug in heph.
pub(crate) fn keyed_entries<'a>(
    r: &'a TargetAddr,
    meta: &'a [ArtifactMeta],
) -> anyhow::Result<impl Iterator<Item = &'a ArtifactMeta> + Clone + 'a> {
    if let Some(m) = meta.iter().find(|m| m.kind == MetaKind::Opaque) {
        anyhow::bail!(
            "dep {}: artifact {} carries no output group or type, so no key can \
             select it; this is a heph bug, please report it",
            r.r#ref,
            m.hashout,
        );
    }
    Ok(meta.iter().filter(move |m| match m.kind {
        MetaKind::Support => true,
        MetaKind::Output => selects(r, &m.group),
        // Refused above.
        MetaKind::Opaque => false,
    }))
}

/// The hashouts a run stages from one hashed dep, by what they are staged as.
#[derive(Debug, Default)]
pub(crate) struct StagedHashouts<'a> {
    /// The dep's output groups the staging selected.
    pub groups: &'a [String],
    /// The hashouts of the Output artifacts staged from those groups.
    pub outputs: Vec<String>,
    /// The hashouts of the support files staged beside them.
    pub support: Vec<String>,
}

/// Checks that every artifact a run stages from a hashed input, referenced as
/// `r`, is among that input's [`keyed_entries`] of the dep's `meta`. An Output
/// artifact matches an entry by hashout and by a group the staging selected, a
/// support file by hashout.
///
/// A run that reads what its key does not hold makes a cache entry that is
/// silently wrong. So a violation fails the target in every build profile. It
/// is a heph bug, never a user error, and the message names the consumer, the
/// dep, the group and the artifact.
pub(crate) fn check_staged_within_key(
    consumer: &Addr,
    r: &TargetAddr,
    meta: &[ArtifactMeta],
    staged: &StagedHashouts<'_>,
) -> anyhow::Result<()> {
    let keyed: std::collections::HashSet<(MetaKind, &str, &str)> = keyed_entries(r, meta)?
        .map(|m| {
            // Support entries are keyed whatever their group, so they are
            // looked up by hashout alone.
            let group = if m.kind == MetaKind::Support {
                ""
            } else {
                m.group.as_str()
            };
            (m.kind, group, m.hashout.as_str())
        })
        .collect();
    let beyond = |kind: MetaKind, group: &str, hashout: &str| {
        anyhow::anyhow!(
            "{consumer}: staged artifact {hashout} ({kind:?} of group {group:?}) of dep {r} \
             is not in the dep's key record: the run would read what its cache key does not \
             hold. This is a heph bug; please report it with the output of \
             `heph inspect hashin {consumer}`",
        )
    };
    for hashout in &staged.outputs {
        let in_key = staged
            .groups
            .iter()
            .any(|g| keyed.contains(&(MetaKind::Output, g.as_str(), hashout.as_str())));
        if !in_key {
            // Name the group the dep recorded the artifact under, if any.
            let group = meta
                .iter()
                .find(|m| {
                    m.kind == MetaKind::Output
                        && m.hashout == *hashout
                        && staged.groups.contains(&m.group)
                })
                .map_or("<unrecorded>", |m| m.group.as_str());
            return Err(beyond(MetaKind::Output, group, hashout));
        }
    }
    for hashout in &staged.support {
        if !keyed.contains(&(MetaKind::Support, "", hashout.as_str())) {
            return Err(beyond(MetaKind::Support, "<unrecorded>", hashout));
        }
    }
    Ok(())
}

/// [`check_staged_within_key`] for a dep keyed on its `hashin`. Its entries
/// hold no hash of content to compare, so this checks that the key record holds
/// every group staged. Its support files are keyed whatever was selected.
pub(crate) fn check_staged_groups_within_key(
    consumer: &Addr,
    r: &TargetAddr,
    entries: &[ArtifactMeta],
    groups: &[String],
) -> anyhow::Result<()> {
    let keyed = keyed_entries(r, entries)?;
    for group in groups {
        if !keyed
            .clone()
            .any(|m| m.kind == MetaKind::Output && m.group == *group)
        {
            anyhow::bail!(
                "{consumer}: staged group {group:?} of dep {r} is not in the dep's key record: \
                 the run would read what its cache key does not hold. This is a heph bug; please \
                 report it with the output of `heph inspect hashin {consumer}`",
            );
        }
    }
    Ok(())
}

/// What a run is told in place of the content hash of each artifact of `res`
/// staged from `r`, a dep keyed on its `hashin`: the text of its group's entry
/// among `entries`, and that of the support entry for its support files. No
/// key holds the content of either.
pub(crate) fn staged_key_texts(
    r: &TargetAddr,
    entries: &[ArtifactMeta],
    groups: &[String],
    res: &EResult,
) -> anyhow::Result<StagedKeyTexts> {
    let text = |kind: MetaKind, group: &str| {
        let entry = entries.iter().find(|m| m.kind == kind && m.group == group);
        let entry = entry.with_context(|| {
            format!("dep {r}: its group {group:?} ({kind:?}) has no entry for a key")
        })?;
        Ok::<_, anyhow::Error>(InputHash::KeyedOnInputs(entry.hashout.as_str().into()))
    };
    let outputs = match groups {
        [group] if !res.artifacts.is_empty() => {
            vec![text(MetaKind::Output, group)?; res.artifacts.len()]
        }
        _ => res
            .output_groups(|group| groups.iter().any(|g| g == group))
            .with_context(|| format!("dep {r}"))?
            .into_iter()
            .map(|group| text(MetaKind::Output, group))
            .collect::<anyhow::Result<_>>()?,
    };
    let support = text(MetaKind::Support, "")?;
    Ok(StagedKeyTexts { outputs, support })
}

/// See [`staged_key_texts`].
pub(crate) struct StagedKeyTexts {
    /// Of `EResult::artifacts`, one for each.
    pub outputs: Vec<InputHash>,
    /// Of every support file.
    pub support: InputHash,
}

/// `input`'s key record over its dep's `meta`, as a `hashin` holds it
/// ([`put_record`]). It is for the credential key of a producer, which is made
/// elsewhere and must tell apart what a `hashin` does. A [`LaterPart`] about
/// an input is not in it.
pub(crate) fn key_record(input: &Input, meta: &[ArtifactMeta]) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    put_record(&mut buf, &mut RecordScratch::default(), input, meta)?;
    Ok(buf)
}

/// The `HEPH_DEBUG_HASH` note of `input`'s record, from its [`KeyRecord`]:
/// which dep, how it was selected, each keyed entry's kind, group and
/// hashout, and each group left out.
fn describe_record(input: &Input, keyed_on: DependentsKey, meta: &[ArtifactMeta]) -> String {
    match KeyRecord::of(input, keyed_on, meta, None) {
        Ok(record) => record.to_string(),
        Err(e) => format!("{}: {e:#}", input.r#ref),
    }
}

mod key_bytes;

#[cfg(test)]
mod tests {
    mod k4;
    mod protocol_key;

    use super::*;
    use crate::engine::driver::targetdef::{
        CacheConfig, InputMode, SOURCE_MAP_ANNOTATION, TargetDef,
    };
    use crate::engine::{Config, EResult};
    use hmodel::htpkg::PkgBuf;
    use hplugin::eresult::ArtifactMeta;
    use std::collections::BTreeMap;

    pub(super) fn test_engine() -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (engine, dir)
    }

    pub(super) fn ext_def(driver: &str, hash: Vec<u8>) -> ExtendedTargetDef {
        let target_def = Arc::new(TargetDef {
            addr: Addr::new(PkgBuf::from("pkg"), "tgt".to_string(), BTreeMap::new()),
            cache: CacheConfig::on(true),
            hash,
            ..Default::default()
        });
        ExtendedTargetDef {
            target_def,
            applied_transitive: None,
            driver: driver.to_string(),
            merged_transitives: Default::default(),
            references: Vec::new(),
        }
    }

    /// A dep whose every artifact is an output of the group `out`.
    fn dep(hashouts: &[&str]) -> EResult {
        res(hashouts.iter().map(|h| out(h, "out")))
    }

    fn res(metas: impl IntoIterator<Item = ArtifactMeta>) -> EResult {
        EResult {
            artifacts_meta: metas.into_iter().collect(),
            ..Default::default()
        }
    }

    pub(super) fn out(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::output(hashout, group)
    }

    pub(super) fn sup(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::support(hashout, group)
    }

    fn dep_addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("dep"), name.to_string(), BTreeMap::new())
    }

    /// A hashed `dep`-mode input on `r`, e.g. `//dep:a|x[f]`.
    pub(super) fn input(r: &str) -> Input {
        input_mode(r, InputMode::Standard)
    }

    fn input_mode(r: &str, mode: InputMode) -> Input {
        Input::standard(
            TargetAddr::parse(r, &PkgBuf::from("")).expect("target addr"),
            mode,
            "dep0".to_owned(),
            BTreeMap::new(),
        )
    }

    /// The hashin of `def` whose hashed inputs and their results are `deps`.
    fn key_of(engine: &Engine, def: &ExtendedTargetDef, deps: &[(Input, EResult)]) -> String {
        engine
            .hashin(
                def,
                deps.iter()
                    .map(|(i, r)| (i, DependentsKey::Hashout, &*r.artifacts_meta)),
            )
            .expect("hashin")
    }

    /// The bytes of one key record.
    fn record(input: &Input, res: &EResult) -> Vec<u8> {
        key_record(input, &res.artifacts_meta).expect("record")
    }

    /// The key of the inputs `(ref, origin id, content)`, in order, each
    /// carrying `annotation`.
    fn key_annotated(
        engine: &Engine,
        annotation: Option<(&str, &str)>,
        inputs: &[(&str, &str, &str)],
    ) -> String {
        let deps: Vec<_> = inputs
            .iter()
            .map(|(r, origin_id, content)| {
                let mut input = input(r);
                input.origin_id = (*origin_id).to_owned();
                input
                    .annotations
                    .extend(annotation.map(|(k, v)| (k.to_owned(), v.to_owned())));
                (input, dep(&[content]))
            })
            .collect();
        key(engine, &deps)
    }

    /// A key binds which content is read under which id, and no address:
    /// trading ids moves it, a rename does not. The id is opaque: two that
    /// differ in any byte are two places.
    #[test]
    fn ids_bind_content_not_addresses() {
        let (engine, _dir) = test_engine();
        let two = |a, b| key_annotated(&engine, None, &[a, b]);
        let base = two(("//p:a", "x", "1"), ("//p:b", "y", "2"));
        assert_ne!(base, two(("//p:a", "y", "1"), ("//p:b", "x", "2")));
        assert_eq!(base, two(("//p:c", "x", "1"), ("//q:d", "y", "2")));
        assert_ne!(base, two(("//p:a", "x|0", "1"), ("//p:b", "y", "2")));
    }

    /// The order of inputs that share an id reaches no key: a driver whose
    /// result depends on it puts it in the ids.
    #[test]
    fn order_reaches_no_key() {
        let (engine, _dir) = test_engine();
        let two = |a, b| key_annotated(&engine, None, &[a, b]);
        let (a, b) = (("//p:a", "d", "1"), ("//p:b", "d", "2"));
        assert_eq!(two(a, b), two(b, a));
    }

    /// Of one content, a tool's key moves with its package, where it is
    /// staged, and not with its name. A dep's moves with neither.
    #[test]
    fn a_tools_package_is_keyed() {
        let (engine, _dir) = test_engine();
        let key = |r: &str, mode| key(&engine, &[(input_mode(r, mode), dep(&["1"]))]);
        let tool = |r| key(r, InputMode::Tool);
        assert_eq!(tool("//p:a"), tool("//p:b"));
        assert_ne!(tool("//p:a"), tool("//p/q:a"));
        let standard = |r| key(r, InputMode::Standard);
        assert_eq!(standard("//p:a"), standard("//p/q:b"));
    }

    /// A derived entry moves with the dep's `hashin` and package and the host's
    /// OS and arch, and with nothing else: the paths are in the `hashin`, and
    /// the name is not in there. There is one per group and one for support
    /// files, and none reads as a content hash.
    #[test]
    fn hashin_mode_entry_covers_hashin_and_host() {
        use crate::engine::driver::targetdef::Output;
        use crate::engine::driver::targetdef::path::{CodegenMode, Content, Path};
        let path = |p: &str| Path {
            content: Content::FilePath(p.to_owned()),
            codegen_tree: CodegenMode::None,
            collect: true,
        };
        let def = |name: &str, bin: &str, support: &[&str]| TargetDef {
            addr: dep_addr(name),
            outputs: [("bin", bin), ("lib", "l")]
                .map(|(group, p)| Output {
                    group: group.to_owned(),
                    paths: vec![path(p)],
                })
                .into(),
            support_files: support.iter().map(|p| path(p)).collect(),
            ..Default::default()
        };
        let base = derived_entries("h", &def("a", "b", &[]), "linux", "x86_64");
        assert_eq!(
            base.iter()
                .map(|m| (m.kind, m.group.as_str()))
                .collect::<Vec<_>>(),
            [
                (MetaKind::Output, "bin"),
                (MetaKind::Output, "lib"),
                (MetaKind::Support, "")
            ]
        );
        assert!(base.iter().all(|m| m.hashout.starts_with("hashin:")));
        let hashouts =
            |m: &[ArtifactMeta]| -> Vec<String> { m.iter().map(|m| m.hashout.clone()).collect() };
        let base = hashouts(&base);
        // The bytes by hand, from the table in `docs/CACHE_KEYS.md`: a change
        // re-keys every dependent of every such target.
        let front = b"\x16\0\0\0\0\0\0\0heph dependents key v2\
            \x01\0\0\0\0\0\0\0h\x03\0\0\0\0\0\0\0dep\
            \x05\0\0\0\0\0\0\0linux\x06\0\0\0\0\0\0\0x86_64";
        let ends: [&[u8]; 3] = [
            b"\x03\0\0\0\0\0\0\0bin\0",
            b"\x03\0\0\0\0\0\0\0lib\0",
            b"\0\0\0\0\0\0\0\0\x01",
        ];
        let golden = ends.map(|end| {
            let hash = xxh3_64(&[&front[..], end].concat());
            format!("hashin:{hash:016x}")
        });
        assert_eq!(base, golden);
        // How many of the three entries each difference moves.
        let moved = |hashin: &str, def: &TargetDef, os: &str, arch: &str| {
            let now = hashouts(&derived_entries(hashin, def, os, arch));
            base.iter().zip(&now).filter(|(a, b)| a != b).count()
        };
        let same = def("a", "b", &[]);
        assert_eq!(moved("h2", &same, "linux", "x86_64"), 3);
        assert_eq!(moved("h", &same, "macos", "x86_64"), 3);
        assert_eq!(moved("h", &same, "linux", "aarch64"), 3);
        let elsewhere = Addr::new(PkgBuf::from("dep2"), "a".to_owned(), BTreeMap::new());
        let elsewhere = TargetDef {
            addr: elsewhere,
            ..def("a", "b", &[])
        };
        assert_eq!(moved("h", &elsewhere, "linux", "x86_64"), 3);
        for stays in [
            def("z", "b", &[]),
            def("a", "c", &[]),
            def("a", "b", &["s"]),
        ] {
            assert_eq!(moved("h", &stays, "linux", "x86_64"), 0);
        }
    }

    /// The hashin of a `bash` target over `deps`.
    fn key(engine: &Engine, deps: &[(Input, EResult)]) -> String {
        key_of(engine, &ext_def("bash", vec![1, 2, 3]), deps)
    }

    /// The hashin of `def` whose hashed deps resolved to `deps`, each an
    /// unselected input on `//dep:<index>`.
    fn hashin_of(engine: &Engine, def: &ExtendedTargetDef, deps: &[EResult]) -> String {
        let deps: Vec<(Input, EResult)> = deps
            .iter()
            .enumerate()
            .map(|(i, r)| (input(&format!("//dep:{i}")), r.clone()))
            .collect();
        key_of(engine, def, &deps)
    }

    /// The hashin of a `bash` target whose hashed deps resolved to `deps`.
    fn hashin_over(engine: &Engine, deps: &[EResult]) -> String {
        hashin_of(engine, &ext_def("bash", vec![1, 2, 3]), deps)
    }

    /// The key of a def with two hashed inputs, in the format `k4`, as a
    /// literal. A change to it is a miss in every cache, so it never changes.
    #[test]
    fn hashin_is_stable_and_keyed_on_driver_and_inputs() {
        let (engine, _dir) = test_engine();
        let def = ext_def("bash", vec![1, 2, 3]);
        let deps = [dep(&["ccc", "aaa"]), dep(&["bbb"])];

        let h = hashin_of(&engine, &def, &deps);
        assert_eq!(h, "k4-d3dff6f0b434605c", "a recorded key must not move");

        // Driver name and input hashouts both fold into the key.
        assert_ne!(
            h,
            hashin_of(&engine, &ext_def("sh", vec![1, 2, 3]), &deps),
            "driver name is part of the cache key"
        );
        assert_ne!(
            h,
            hashin_of(&engine, &def, &[dep(&["aaa", "bbb", "ddd"])]),
            "input hashouts are part of the cache key"
        );
        // A dep's addr only names it in the debug trace.
        let renamed = [
            (input("//other:names"), deps[0].clone()),
            (input("//more:names"), deps[1].clone()),
        ];
        assert_eq!(
            h,
            key_of(&engine, &def, &renamed),
            "a dep's addr is not part of the cache key"
        );
    }

    /// An input in the source map keys its producer, whose address the run is
    /// told: a rename misses.
    #[test]
    fn a_source_mapped_input_keys_its_producer() {
        let (engine, _dir) = test_engine();
        let renamed = |annotation| {
            key_annotated(&engine, Some(annotation), &[("//p:a", "d", "1")])
                != key_annotated(&engine, Some(annotation), &[("//p:c", "d", "1")])
        };
        assert!(renamed((SOURCE_MAP_ANNOTATION, "true")));
        assert!(!renamed(("note", "true")));
    }

    /// The engine records beside the def who declared a merged transitive, and
    /// that record is never part of the key. A def with it has the same key as
    /// the def without it.
    #[test]
    fn hashin_ignores_who_declared_a_merged_transitive() {
        use crate::engine::driver::TargetAddr;
        use crate::engine::driver::sandbox::{Dep, Sandbox};
        use crate::engine::expand::MergedTransitives;
        let (engine, _dir) = test_engine();
        let deps = [dep(&["ccc", "aaa"]), dep(&["bbb"])];
        let bare = ext_def("bash", vec![1, 2, 3]);

        let mut recorded = ext_def("bash", vec![1, 2, 3]);
        let mut inbound = Sandbox::default();
        inbound.push_dep(Dep {
            r#ref: TargetAddr::parse("//d:x", &PkgBuf::from("")).expect("addr"),
            id: "dep||0".to_owned(),
            ..Default::default()
        });
        let mut merged = MergedTransitives::default();
        merged.merge(
            &mut Sandbox::default(),
            inbound,
            "_transitive_ab_0",
            &dep_addr("declarer"),
            None,
        );
        assert!(!merged.is_empty(), "the merge recorded its declarer");
        recorded.merged_transitives = merged;

        assert_eq!(
            hashin_of(&engine, &recorded, &deps),
            hashin_of(&engine, &bare, &deps)
        );
        assert_eq!(hashin_of(&engine, &recorded, &deps), "k4-d3dff6f0b434605c");
    }

    /// A target with no hashed dep folds nothing after the preamble. A dep
    /// with no artifacts still contributes its record (its mode, selection and
    /// an empty entry list), so it moves the key, and each one more moves it
    /// again: records are a multiset.
    #[test]
    fn hashin_of_deps_with_no_artifacts_keeps_their_records() {
        let (engine, _dir) = test_engine();
        let none = hashin_over(&engine, &[]);
        assert_eq!(none, "k4-da8885603dea338c", "a no-dep key must not move");
        let one = hashin_over(&engine, &[dep(&[])]);
        assert_ne!(one, none);
        assert_ne!(hashin_over(&engine, &[dep(&[]), dep(&[])]), one);
    }

    /// A dep with many artifacts (a big glob, an unpacked tree) keys the same
    /// whatever order it lists them in. Split across two deps, it is two
    /// records, a different key. The constant is the record of
    /// `h00000`..`h01499` in the group `out`.
    #[test]
    fn hashin_of_a_many_artifact_dep_ignores_their_order() {
        let (engine, _dir) = test_engine();
        let hashouts: Vec<String> = (0..1500).map(|i| format!("h{i:05}")).collect();
        let refs: Vec<&str> = hashouts.iter().map(String::as_str).collect();

        let forward = hashin_over(&engine, &[dep(&refs)]);
        assert_eq!(
            forward, "k4-32ba995eafad0ca8",
            "a many-artifact key must not move"
        );

        let mut reversed = refs.clone();
        reversed.reverse();
        assert_eq!(forward, hashin_over(&engine, &[dep(&reversed)]));
        // A deterministic shuffle: stride through the list by a step coprime
        // with its length.
        let shuffled: Vec<&str> = (0..refs.len())
            .map(|i| refs[(i * 7919) % refs.len()])
            .collect();
        assert_eq!(forward, hashin_over(&engine, &[dep(&shuffled)]));
        let (a, b) = refs.split_at(700);
        let split = hashin_over(&engine, &[dep(b), dep(a)]);
        assert_ne!(forward, split, "two inputs are two records");
        assert_eq!(split, hashin_over(&engine, &[dep(a), dep(b)]));
    }

    /// The same bytes moving from one group of a dep to another move the keys
    /// of the consumers of those two groups, and of the consumer of all of
    /// them (the entries carry their group); a consumer of a third group keeps
    /// its key.
    #[test]
    fn bytes_moving_between_groups_moves_their_consumers() {
        let (engine, _dir) = test_engine();
        let before = res([out("h1", "x"), out("h2", "y"), out("h3", "z")]);
        let after = res([out("h1", "y"), out("h2", "y"), out("h3", "z")]);
        for (r, moves) in [
            ("//dep:a|x", true),
            ("//dep:a|y", true),
            ("//dep:a", true),
            ("//dep:a|z", false),
        ] {
            let was = key(&engine, &[(input(r), before.clone())]);
            let now = key(&engine, &[(input(r), after.clone())]);
            assert_eq!(was != now, moves, "{r}");
        }
    }

    /// `:a|x` with `:a|y` keys both groups and nothing else; `:a` with `:a|x`
    /// keys every group, and `x` twice (each input its own record).
    #[test]
    fn same_dep_two_groups_keys_both() {
        let (engine, _dir) = test_engine();
        let base = |x: &str, y: &str, z: &str| res([out(x, "x"), out(y, "y"), out(z, "z")]);
        let both = |r: &EResult| {
            key(
                &engine,
                &[
                    (input("//dep:a|x"), r.clone()),
                    (input("//dep:a|y"), r.clone()),
                ],
            )
        };
        let k = both(&base("x1", "y1", "z1"));
        assert_ne!(k, both(&base("x2", "y1", "z1")), "x is keyed");
        assert_ne!(k, both(&base("x1", "y2", "z1")), "y is keyed");
        assert_eq!(k, both(&base("x1", "y1", "z2")), "z is not");
        let x_only = key(&engine, &[(input("//dep:a|x"), base("x1", "y1", "z1"))]);
        assert_ne!(k, x_only);

        let all_and_x = |r: &EResult| {
            key(
                &engine,
                &[
                    (input("//dep:a"), r.clone()),
                    (input("//dep:a|x"), r.clone()),
                ],
            )
        };
        let k = all_and_x(&base("x1", "y1", "z1"));
        assert_ne!(
            k,
            all_and_x(&base("x1", "y1", "z2")),
            "all groups are keyed"
        );
        assert_ne!(k, all_and_x(&base("x2", "y1", "z1")));
        assert_ne!(
            k,
            key(&engine, &[(input("//dep:a"), base("x1", "y1", "z1"))]),
            "the `|x` record adds to the `:a` one"
        );
    }

    /// Records are a multiset: the same input listed twice keys twice.
    #[test]
    fn duplicate_records_move_key() {
        let (engine, _dir) = test_engine();
        let a = (input("//dep:a"), dep(&["h"]));
        assert_ne!(
            key(&engine, std::slice::from_ref(&a)),
            key(&engine, &[a.clone(), a.clone()])
        );
        assert_ne!(
            key(&engine, &[a.clone(), a.clone()]),
            key(&engine, &[a.clone(), a.clone(), a])
        );
    }

    /// Every field is length-prefixed, so no two different records, and no
    /// preamble and record, encode the same.
    #[test]
    fn entry_encoding_is_unambiguous() {
        let (engine, _dir) = test_engine();
        let one = |r: &str, metas: Vec<ArtifactMeta>| key(&engine, &[(input(r), res(metas))]);

        // Group and hashout cannot run into each other.
        assert_ne!(
            one("//dep:a", vec![out("bc", "a")]),
            one("//dep:a", vec![out("c", "ab")])
        );
        // Two hashouts are not their concatenation.
        assert_ne!(
            one("//dep:a", vec![out("a", "g"), out("b", "g")]),
            one("//dep:a", vec![out("ab", "g")])
        );
        // The kind is bound: the same bytes as output and as support differ.
        assert_ne!(
            one("//dep:a", vec![out("h", "g")]),
            one("//dep:a", vec![sup("h", "g")])
        );
        // Filters are bound one by one.
        assert_ne!(
            one("//dep:a[x,y]", vec![out("h", "g")]),
            one("//dep:a[xy]", vec![out("h", "g")])
        );
        // The empty group is a selection, distinct from none.
        let empty_group = Input::standard(
            TargetAddr {
                r#ref: dep_addr("a"),
                output: Some(String::new()),
                filters: vec![],
            },
            InputMode::Standard,
            "dep0".to_owned(),
            BTreeMap::new(),
        );
        let entries = res([out("h", "")]);
        assert_ne!(
            key(&engine, &[(empty_group, entries.clone())]),
            key(&engine, &[(input("//dep:a"), entries)])
        );
        // Non-ASCII group names are compared by their bytes: a precomposed
        // and a decomposed `é` are two groups.
        assert_ne!(
            one("//dep:a|\u{e9}", vec![out("h", "\u{e9}")]),
            one("//dep:a|e\u{301}", vec![out("h", "e\u{301}")])
        );
        // A long name is written whole: one byte shorter is another key.
        let long = "g".repeat(70_000);
        let shorter = "g".repeat(69_999);
        assert_ne!(
            one(&format!("//dep:a|{long}"), vec![out("h", &long)]),
            one(&format!("//dep:a|{shorter}"), vec![out("h", &shorter)])
        );

        // The preamble cannot run into the first record: a raw def hash whose
        // tail is a record's bytes, with no input, is not the shorter def hash
        // with that record.
        let dep_in = input("//dep:a");
        let dep_res = dep(&["h"]);
        let record = record(&dep_in, &dep_res);
        let mut longer_hash = vec![1, 2, 3];
        longer_hash.extend_from_slice(&record);
        assert_ne!(
            key_of(&engine, &ext_def("bash", longer_hash), &[]),
            key_of(
                &engine,
                &ext_def("bash", vec![1, 2, 3]),
                &[(dep_in, dep_res)]
            )
        );
        // Nor can the driver name run into the def hash.
        assert_ne!(
            key_of(&engine, &ext_def("bash", vec![1, 2, 3]), &[]),
            key_of(
                &engine,
                &ext_def("bas", [b"h".as_slice(), &[1, 2, 3]].concat()),
                &[]
            )
        );
    }

    /// Every key's text: the format's name, `-` and 16 digits, short hashes
    /// padded. A plugin gets it as `RunRequest.hashin`, whose form is frozen:
    /// 1 to 64 of `[a-z0-9-]`, the first a letter or a digit.
    #[test]
    fn hashin_form() {
        let (engine, _dir) = test_engine();
        let mut padded = 0;
        for n in 0..200u8 {
            let key = hashin_of(&engine, &ext_def("bash", vec![n]), &[]);
            let hex = key
                .strip_prefix(KEY_FORMAT_NAME)
                .and_then(|rest| rest.strip_prefix('-'))
                .expect("the format's name");
            assert_eq!(hex.len(), 16, "{key}");
            let digit = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
            assert!(hex.bytes().all(digit), "{key}");
            padded += usize::from(hex.starts_with('0'));
        }
        assert!(padded > 0, "no key here needs a zero in front");
        let first = KEY_FORMAT_NAME.bytes().next().expect("a name");
        assert!(first.is_ascii_lowercase());
        assert!(
            KEY_FORMAT_NAME
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        );
    }

    /// The k1 key, written as heph wrote it before `k2`: the driver name, `0`,
    /// the def hash, then every hashout sorted and written raw.
    fn k1_key(def: &ExtendedTargetDef, deps: &[EResult]) -> String {
        let mut h = Xxh3Default::new();
        let mut hashouts: Vec<&str> = deps
            .iter()
            .flat_map(|d| d.artifacts_meta.iter().map(|m| m.hashout.as_str()))
            .collect();
        hashouts.sort_unstable();
        h.write(def.driver.as_bytes());
        h.write(&[0]);
        h.write(&def.target_def.hash);
        for hashout in hashouts {
            h.write(hashout.as_bytes());
        }
        format!("{:x}", h.finish())
    }

    /// No key equals the k1 key of the same target, so this heph and one that
    /// writes k1 keys never share a revision.
    #[test]
    fn k2_key_differs_from_k1() {
        let (engine, _dir) = test_engine();
        let def = ext_def("bash", vec![1, 2, 3]);
        for deps in [
            vec![],
            vec![dep(&["aaa"])],
            vec![dep(&["ccc", "aaa"]), dep(&["bbb"])],
        ] {
            let k1 = k1_key(&def, &deps);
            assert_ne!(hashin_of(&engine, &def, &deps), k1);
        }
        // A recorded k1 key: it proves that the k1 writer above is right.
        assert_eq!(
            k1_key(&def, &[dep(&["ccc", "aaa"]), dep(&["bbb"])]),
            "49fb4d47cf278c4f"
        );
    }

    /// An `Opaque` entry (a hashout with no group or type) never reaches a
    /// key: keying it fails, naming the dep, in release as in debug.
    #[test]
    fn opaque_meta_never_keys() {
        let (engine, _dir) = test_engine();
        let opaque = res([out("h1", "x"), ArtifactMeta::opaque("h2")]);
        let i = input("//dep:a|x");
        let err = keyed_entries(&i.r#ref, &opaque.artifacts_meta)
            .map(|_| ())
            .expect_err("an opaque entry is refused");
        assert!(err.to_string().contains("//dep:a"), "{err:#}");
        let err = engine
            .hashin(
                &ext_def("bash", vec![1]),
                [(&i, DependentsKey::Hashout, &*opaque.artifacts_meta)],
            )
            .expect_err("an opaque entry fails the key");
        assert!(format!("{err:#}").contains("//dep:a"), "{err:#}");
    }

    /// A record binds its input's mode, so a dep moving between `deps` and
    /// `tools` moves the key; it binds no position, so reordering the inputs
    /// does not.
    #[test]
    fn input_mode_bound_order_free() {
        let (engine, _dir) = test_engine();
        let r = dep(&["h"]);
        let as_dep = key(&engine, &[(input("//dep:a"), r.clone())]);
        let as_tool = key(
            &engine,
            &[(input_mode("//dep:a", InputMode::Tool), r.clone())],
        );
        let as_link = key(
            &engine,
            &[(input_mode("//dep:a", InputMode::Link), r.clone())],
        );
        assert_ne!(as_dep, as_tool);
        assert_ne!(as_dep, as_link);
        assert_ne!(as_tool, as_link);

        let a = (input("//dep:a|x"), res([out("1", "x")]));
        let b = (input_mode("//dep:b", InputMode::Tool), dep(&["2"]));
        let c = (input("//dep:c[f]"), dep(&["3"]));
        assert_eq!(
            key(&engine, &[a.clone(), b.clone(), c.clone()]),
            key(&engine, &[c, a, b])
        );
    }

    /// A selected group that is declared but produced nothing keys its record
    /// alone: stable whatever the dep's other groups hold.
    #[test]
    fn empty_selected_group_stable_key() {
        let (engine, _dir) = test_engine();
        let k = key(&engine, &[(input("//dep:a|x"), res([out("y1", "y")]))]);
        assert_eq!(
            k,
            key(&engine, &[(input("//dep:a|x"), res([out("y2", "y")]))])
        );
        assert_eq!(k, key(&engine, &[(input("//dep:a|x"), res([]))]));
        assert_ne!(k, key(&engine, &[]), "the record itself is keyed");
    }

    /// A selected dep whose group is empty keeps its record, support files
    /// included: they are staged whenever a group is selected, so they key.
    #[test]
    fn empty_selected_member_keeps_record() {
        let (engine, _dir) = test_engine();
        let i = input("//dep:a|x");
        let with_support = |s: &str| key(&engine, &[(i.clone(), res([sup(s, "y")]))]);
        assert_ne!(with_support("s1"), with_support("s2"));
        assert_ne!(with_support("s1"), key(&engine, &[(i.clone(), res([]))]));
        let metas = [sup("s1", "y"), out("o1", "y")];
        let keyed: Vec<&str> = keyed_entries(&i.r#ref, &metas)
            .expect("keyed")
            .map(|m| m.hashout.as_str())
            .collect();
        assert_eq!(
            keyed,
            ["s1"],
            "support always keyed, the unselected output not"
        );
    }

    /// Staging within the key passes. Staging an artifact that the input's
    /// record does not hold fails the target: an unselected group, a hashout
    /// the dep never recorded, an unrecorded support file. The error names the
    /// consumer, the dep, the group and the artifact, and says it is a heph
    /// bug. It is a plain error, not a `debug_assert!`, so it holds in release
    /// too.
    #[test]
    fn staging_beyond_key_fails_target() {
        let consumer = Addr::new(PkgBuf::from("c"), "t".to_string(), BTreeMap::new());
        let r = input("//dep:a|x").r#ref;
        let metas = [out("hx", "x"), out("hy", "y"), sup("hs", "y")];
        let x = ["x".to_string()];
        let y = ["y".to_string()];
        let staged = |groups, outputs: &[&str], support: &[&str]| StagedHashouts {
            groups,
            outputs: outputs.iter().map(|s| s.to_string()).collect(),
            support: support.iter().map(|s| s.to_string()).collect(),
        };

        check_staged_within_key(&consumer, &r, &metas, &staged(&x, &["hx"], &["hs"]))
            .expect("what linking selected is what the key holds");
        check_staged_within_key(&consumer, &r, &metas, &staged(&x, &[], &[]))
            .expect("staging less than the key is fine");

        let beyond = |s: StagedHashouts<'_>| {
            format!(
                "{:#}",
                check_staged_within_key(&consumer, &r, &metas, &s).expect_err("staged beyond key")
            )
        };
        let err = beyond(staged(&y, &["hy"], &[]));
        for part in [
            "//c:t",
            "//dep:a|x",
            "\"y\"",
            "hy",
            "heph bug",
            "heph inspect hashin //c:t",
        ] {
            assert!(err.contains(part), "missing {part:?}: {err}");
        }
        let err = beyond(staged(&x, &["hz"], &[]));
        assert!(err.contains("hz") && err.contains("<unrecorded>"), "{err}");
        let err = beyond(staged(&x, &["hx"], &["hz"]));
        assert!(err.contains("hz") && err.contains("Support"), "{err}");
        // An opaque entry fails the check as it fails the key.
        let opaque = [ArtifactMeta::opaque("ho")];
        check_staged_within_key(&consumer, &r, &opaque, &StagedHashouts::default())
            .expect_err("an opaque entry cannot be keyed");
    }

    /// The entries of a dep keyed on its `hashin` are not hashes of content. A
    /// staged group with no entry of its own fails the target, whether the dep
    /// never declared it or the reference left it out.
    #[test]
    fn staging_a_group_beyond_the_derived_entries_fails_target() {
        let consumer = Addr::new(PkgBuf::from("c"), "t".to_string(), BTreeMap::new());
        let entries = [out("dx", "x"), out("dy", "y"), sup("ds", "")];
        let check = |r: &str, groups: &[&str]| {
            let groups: Vec<String> = groups.iter().map(|g| g.to_string()).collect();
            check_staged_groups_within_key(&consumer, &input(r).r#ref, &entries, &groups)
        };
        check("//dep:a", &["x", "y"]).expect("both are in the key");
        check("//dep:a|x", &["x"]).expect("the selected one is");
        check("//dep:a|x", &[]).expect("support files alone are always keyed");

        // The last is the support files' entry, which is no output group.
        for (r, groups, beyond) in [
            ("//dep:a", ["x", "z"], "\"z\""),
            ("//dep:a|x", ["x", "y"], "\"y\""),
            ("//dep:a", ["x", ""], "\"\""),
        ] {
            let err = check(r, &groups).expect_err("staged beyond key");
            let err = format!("{err:#}");
            for part in ["//c:t", r, beyond, "heph bug", "heph inspect hashin //c:t"] {
                assert!(err.contains(part), "missing {part:?}: {err}");
            }
        }
    }

    #[test]
    fn selects_names_one_group_or_all() {
        let any = TargetAddr::parse("//dep:a", &PkgBuf::from("")).expect("addr");
        let x = TargetAddr::parse("//dep:a|x", &PkgBuf::from("")).expect("addr");
        assert!(selects(&any, "x") && selects(&any, ""));
        assert!(selects(&x, "x"));
        assert!(!selects(&x, "xx") && !selects(&x, ""));
    }

    #[test]
    fn matcher_for_reads_what_selects_keys() {
        let any = TargetAddr::parse("//dep:a", &PkgBuf::from("")).expect("addr");
        let x = TargetAddr::parse("//dep:a|x", &PkgBuf::from("")).expect("addr");
        assert!(matches!(matcher_for(&any), OutputMatcher::All));
        assert!(matches!(matcher_for(&x), OutputMatcher::Exact(g) if g == ["x"]));
    }
}
