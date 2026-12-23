use crate::engine::driver::TargetAddr;
use crate::engine::driver::targetdef::{InputMode, InputSlot, ProducerShown, TOOL_HINT_ANNOTATION};
use crate::engine::expand::{ExpandedInputs, KeyInput, PartialExpansion, Place};
use crate::engine::key_record::KeyRecord;
use crate::engine::request_state::{AddrKey, RequestState};
use crate::engine::result::ExtendedTargetDef;
use crate::engine::{EResult, Engine, OutputMatcher, ResultOptions};
use anyhow::Context;
use async_recursion::async_recursion;
use enclose::enclose;
use hcore::debug_hash::DebugHasher;
use hcore::hmemoizer::{downcast_chain_ref, unwrap_arc_err};
use hmodel::htaddr::Addr;
use hplugin::eresult::{ArtifactMeta, MetaKind};
use std::hash::Hasher;
use std::ops::Range;
use std::sync::Arc;
use xxhash_rust::xxh3::Xxh3Default;

#[derive(Clone)]
pub struct ResultMeta {
    pub hashin: String,
}

impl Engine {
    pub async fn meta(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<ResultMeta> {
        crate::engine::credential_flight::debug_assert_no_producer_flight("meta", addr);
        // Called with `addr` as the parent from `inner_result_addr`, which
        // already tracked it. Called from anywhere else (`inspect hashin`, a
        // fixpoint check), it enters the graph here, as `result_addr` does:
        // tracked, and parent of what it resolves. Without that the walk
        // under it records no edge, so a cycle back to `addr` waits on this
        // very cell instead of failing (GRAPH-06).
        let rs = if rs.parent() == Some(addr) {
            rs
        } else {
            rs.track_dep(addr).map_err(anyhow::Error::new)?;
            rs.with_parent(addr.clone())
        };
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
    /// before it can hash `addr`: what it builds, or finds cached. The
    /// expansion is memoized in `rs`, so a `meta` on the same state that
    /// follows does not expand the inputs again.
    pub async fn hash_dep_count(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<usize> {
        let inputs = self.expanded_inputs_for(rs, addr).await?;
        Ok(inputs
            .iter()
            .filter(|input| input.hashed)
            .map(|input| &input.r#ref.r#ref)
            .collect::<std::collections::HashSet<_>>()
            .len())
    }

    #[async_recursion]
    async fn inner_meta(
        self: Arc<Self>,
        rs: Arc<RequestState>,
        addr: &Addr,
    ) -> anyhow::Result<ResultMeta> {
        // _no_track: meta is invoked from inner_result_addr after parent was
        // already set to addr — tracked get_def would record addr→addr.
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

        // `results` is the hashed inputs' results, index for index.
        let deps = inputs
            .key_inputs()
            .map(|(_, input)| input)
            .zip(results.iter().map(|r| &**r));
        let hashin = self.hashin(&def, deps).with_context(|| "hashin")?;

        Ok(ResultMeta { hashin })
    }

    /// The cache key (format `k3`, D4).
    ///
    /// A preamble — `k3\0`, the driver name and the def hash, each behind its
    /// u64-LE length — then one record per hashed input in `deps` (see
    /// [`write_record`]). The records are sorted bytewise, so the inputs'
    /// order reaches the key only through the [`Place`] each one binds; they
    /// are a multiset, so a dep listed twice contributes twice. All records
    /// share one buffer, and each is streamed into the hasher in sorted order:
    /// no copy of a hashout is made.
    ///
    /// A dep's addr reaches no key, unless its slot says the run sees it
    /// (`InputSlot::shows`): under `HEPH_DEBUG_HASH` each record is
    /// noted in the trace with the dep, its selection and every keyed entry
    /// (a note hashes nothing), so a diff of two traces says which dep, group
    /// and kind moved.
    pub(crate) fn hashin<'a>(
        &self,
        def: &ExtendedTargetDef,
        deps: impl IntoIterator<Item = (KeyInput<'a>, &'a EResult)>,
    ) -> anyhow::Result<String> {
        let mut h = DebugHasher::new(Xxh3Default::new(), || {
            format!("hashin_{}", def.target_def.addr.format())
        });

        let mut buf: Vec<u8> = Vec::new();
        let mut records: Vec<(Range<usize>, KeyInput<'a>, &'a EResult)> = Vec::new();
        let mut scratch = RecordScratch::default();
        for (input, res) in deps {
            let start = buf.len();
            write_record(&mut buf, &mut scratch, input, &res.artifacts_meta)?;
            records.push((start..buf.len(), input, res));
        }
        records.sort_unstable_by(|(a, ..), (b, ..)| buf.get(a.clone()).cmp(&buf.get(b.clone())));

        // Driver name is part of the cache key: swapping drivers under the
        // same addr (e.g. `bash` → `sh`, or a custom driver re-registration)
        // must invalidate cached artifacts even when the produced
        // `TargetDef` bytes happen to match. Both are length-prefixed: a
        // cdylib's def hash may be raw bytes, which must not run into the
        // first record.
        Hasher::write(&mut h, KEY_FORMAT);
        write_len_prefixed(&mut h, def.driver.as_bytes());
        write_len_prefixed(&mut h, &def.target_def.hash);

        for (span, input, res) in records {
            h.note(|| describe_record(input, &res.artifacts_meta));
            let record = buf
                .get(span)
                .context("a key record's span lies outside its buffer")?;
            Hasher::write(&mut h, record);
        }

        Ok(format!("{:x}", h.finish()))
    }

    /// The expanded inputs of `def`, and the result of each hashed one, in the
    /// order the hashed inputs appear in them.
    ///
    /// An expansion that failed is never hashed: this fails with its errors.
    /// It first builds the hashed inputs that resolved (D1.f), so their own
    /// failures are found and their successes cached, as they would have been
    /// had the broken input not been there. Runtime-only inputs that resolved
    /// stay unbuilt: nothing would consume them.
    async fn inputs_result_meta(
        self: Arc<Self>,
        rc: Arc<RequestState>,
        def: &ExtendedTargetDef,
    ) -> anyhow::Result<(Arc<ExpandedInputs>, Vec<Arc<EResult>>)> {
        let declared = &def.target_def;
        let inputs = match Arc::clone(&self)
            .expanded_inputs_for(rc.clone(), &declared.addr)
            .await
        {
            Ok(inputs) => inputs,
            Err(e) => {
                if let Some(partial) = downcast_chain_ref::<PartialExpansion>(&e) {
                    let hashed: Vec<&Addr> = partial
                        .resolved()
                        .filter(|(_, idx)| declared.inputs.get(*idx).is_some_and(|i| i.hashed))
                        .map(|(def, _)| &def.target_def.addr)
                        .collect();
                    // Each one's failure is its own scope's to record; the
                    // expansion's errors are what this target fails with.
                    let opts = ResultOptions::default();
                    let _built: Vec<anyhow::Result<Arc<EResult>>> =
                        futures::future::join_all(hashed.into_iter().map(|input| {
                            Arc::clone(&self).result_addr(
                                rc.clone(),
                                input,
                                OutputMatcher::None,
                                &opts,
                            )
                        }))
                        .await;
                }
                return Err(e);
            }
        };

        let fail_fast = rc.fail_fast();
        // Only `hashed=true` inputs contribute their hashout to the parent's
        // hashin. `runtime_deps` (hashed=false) are still materialized via
        // the link/execute path, but must not alter the cache key.
        let futures = inputs.iter().filter(|input| input.hashed).map(|input| {
            enclose!((self => engine, rc) async move {
                engine.key_result(rc, &input.r#ref.r#ref).await
            })
        });

        let results = crate::engine::fanout::join_all_failable(futures, fail_fast).await?;
        Ok((inputs, results))
    }

    /// The result of `dep` a consumer's key reads: no artifacts, only the
    /// `artifacts_meta` its records key ([`keyed_entries`]). Memoized per
    /// request, so staging's D7 check ([`check_staged_within_key`]) reads the
    /// very entries the key did.
    pub(crate) async fn key_result(
        self: Arc<Self>,
        rc: Arc<RequestState>,
        dep: &Addr,
    ) -> anyhow::Result<Arc<EResult>> {
        self.result_addr(rc, dep, OutputMatcher::None, &ResultOptions::default())
            .await
    }
}

/// The [`OutputMatcher`] a consumer reads a dep referenced as `r` with (D2):
/// the one group it names, or every group when it names none. The read side
/// of [`selects`]: what it matches is what the key record holds.
pub(crate) fn matcher_for(r: &TargetAddr) -> OutputMatcher {
    match &r.output {
        Some(g) => OutputMatcher::Exact(vec![g.clone()]),
        None => OutputMatcher::All,
    }
}

/// The key format's tag, first in every key. Bumped when what a key means
/// changes; `k2` and `k3` are never reused (K6).
const KEY_FORMAT: &[u8] = b"k3\0";

/// A record's first byte: the form of its [`Place`].
const PLACE_UNORDERED: u8 = 0;
const PLACE_ORDERED: u8 = 1;
const PLACE_UNSTATED: u8 = 2;

/// What a slot's record binds of its input's producer ([`ProducerShown`]).
const SHOWS_NOTHING: u8 = 0;
const SHOWS_PACKAGE: u8 = 1;
const SHOWS_ADDRESS: u8 = 2;

/// An input's [`InputMode`].
const MODE_STANDARD: u8 = 0;
const MODE_LINK: u8 = 1;
const MODE_TOOL: u8 = 2;

/// An entry's first byte: its [`MetaKind`]. [`MetaKind::Opaque`] has none,
/// since it never reaches a key ([`keyed_entries`]).
const KIND_OUTPUT: u8 = 0;
const KIND_SUPPORT: u8 = 1;

/// Whether the selection of `r` sees the output group `group`: the one it
/// names, or every group when it names none.
pub(crate) fn selects(r: &TargetAddr, group: &str) -> bool {
    r.output.as_deref().is_none_or(|g| g == group)
}

/// The entries of a dep's `meta` that the key record of an input referencing
/// it as `r` holds (D2): every [`MetaKind::Support`] entry, whatever `r`
/// selected (K5), and every [`MetaKind::Output`] entry of a group it
/// [`selects`]. A selection with no group keys every Output entry, without
/// reading the dep's def.
///
/// Fails, naming the dep, when `meta` holds an [`MetaKind::Opaque`] entry: a
/// hashout whose group and type are unknown cannot be keyed by group, and one
/// reaching a key is a bug, not data.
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

/// D7: every artifact a run stages from a hashed input, referenced as `r`,
/// is among that input's [`keyed_entries`] of the dep's `meta`: K1's backstop
/// on the staging path. An Output artifact matches an entry by hashout and by
/// a group the staging selected, a support file by hashout.
///
/// A violation is a heph bug, never a user error: it names the consumer, the
/// dep, the group and the artifact, and fails the target in every build
/// profile (O1), since a run reading what its key does not hold is a silently
/// wrong cache entry.
pub(crate) fn check_staged_within_key(
    consumer: &Addr,
    r: &TargetAddr,
    meta: &[ArtifactMeta],
    staged: &StagedHashouts<'_>,
) -> anyhow::Result<()> {
    let keyed: std::collections::HashSet<(MetaKind, &str, &str)> = keyed_entries(r, meta)?
        .map(|m| {
            // Support entries are keyed whatever their group (K5): probe them
            // by hashout alone.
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

/// Buffers [`write_record`] reuses from one record to the next.
#[derive(Default)]
struct RecordScratch<'a> {
    filters: Vec<&'a str>,
    entries: Vec<&'a ArtifactMeta>,
}

/// Append `input`'s key record to `buf` (K2, D4), in this order:
///
/// 1. its [`Place`]: the form's byte, then the position (when ordered), the
///    slot's option and name and what the run sees of the producer's
///    address, or the index, the `origin_id` and the producer's whole address
///    when no slot is stated;
/// 2. its `runtime` flag, its mode, and its annotations but the tool hint,
///    which is text for the user;
/// 3. its selected group (or none) and its sorted filters;
/// 4. its [`keyed_entries`] sorted by `(hashout, group, kind)`.
///
/// Every number is a u64-LE, every variable-length field is behind its u64-LE
/// length, every list behind its u64-LE count, so no two records encode the
/// same, and a record ends where its own bytes say.
fn write_record<'a>(
    buf: &mut Vec<u8>,
    scratch: &mut RecordScratch<'a>,
    KeyInput { input, place }: KeyInput<'a>,
    meta: &'a [ArtifactMeta],
) -> anyhow::Result<()> {
    let r = &input.r#ref;
    match place {
        Place::Unordered(slot) => {
            buf.push(PLACE_UNORDERED);
            put_slot(buf, slot, r);
        }
        Place::Ordered(slot, position) => {
            buf.push(PLACE_ORDERED);
            buf.extend_from_slice(&position.to_le_bytes());
            put_slot(buf, slot, r);
        }
        Place::Unstated { origin_id, index } => {
            buf.push(PLACE_UNSTATED);
            buf.extend_from_slice(&index.to_le_bytes());
            put_bytes(buf, origin_id.as_bytes());
            put_bytes(buf, r.r#ref.format().as_bytes());
        }
    }
    buf.push(u8::from(input.runtime));
    let annotations = || {
        input
            .annotations
            .iter()
            .filter(|(k, _)| k.as_str() != TOOL_HINT_ANNOTATION)
    };
    put_len(buf, annotations().count());
    for (k, v) in annotations() {
        put_bytes(buf, k.as_bytes());
        put_bytes(buf, v.as_bytes());
    }
    buf.push(match input.mode {
        InputMode::Standard => MODE_STANDARD,
        InputMode::Link => MODE_LINK,
        InputMode::Tool => MODE_TOOL,
    });
    match &r.output {
        Some(group) => {
            buf.push(1);
            put_bytes(buf, group.as_bytes());
        }
        None => buf.push(0),
    }

    scratch.filters.clear();
    scratch.filters.extend(r.filters.iter().map(String::as_str));
    scratch.filters.sort_unstable();
    put_len(buf, scratch.filters.len());
    for filter in &scratch.filters {
        put_bytes(buf, filter.as_bytes());
    }

    scratch.entries.clear();
    scratch.entries.extend(keyed_entries(&input.r#ref, meta)?);
    scratch.entries.sort_unstable_by(|a, b| {
        (a.hashout.as_str(), a.group.as_str(), a.kind).cmp(&(
            b.hashout.as_str(),
            b.group.as_str(),
            b.kind,
        ))
    });
    put_len(buf, scratch.entries.len());
    for m in &scratch.entries {
        buf.push(match m.kind {
            MetaKind::Output => KIND_OUTPUT,
            MetaKind::Support => KIND_SUPPORT,
            MetaKind::Opaque => {
                anyhow::bail!("dep {}: an opaque artifact reached its key", r.r#ref)
            }
        });
        put_bytes(buf, m.group.as_bytes());
        put_bytes(buf, m.hashout.as_bytes());
    }
    Ok(())
}

/// `input`'s key record over its dep's `meta`, as a `hashin` holds it
/// ([`write_record`]), for a key made elsewhere that must tell apart what a
/// `hashin` does: the credential key of a producer.
pub(crate) fn key_record(input: KeyInput<'_>, meta: &[ArtifactMeta]) -> anyhow::Result<Vec<u8>> {
    let mut buf = Vec::new();
    write_record(&mut buf, &mut RecordScratch::default(), input, meta)?;
    Ok(buf)
}

/// A slot's option and name, and what the run sees of the address `r` names.
fn put_slot(buf: &mut Vec<u8>, slot: &InputSlot, r: &TargetAddr) {
    put_bytes(buf, slot.option.as_bytes());
    put_bytes(buf, slot.name.as_bytes());
    match slot.shows {
        ProducerShown::Nothing => buf.push(SHOWS_NOTHING),
        ProducerShown::Package => {
            buf.push(SHOWS_PACKAGE);
            put_bytes(buf, r.r#ref.package.as_str().as_bytes());
        }
        ProducerShown::Address => {
            buf.push(SHOWS_ADDRESS);
            put_bytes(buf, r.r#ref.format().as_bytes());
        }
    }
}

fn put_len(buf: &mut Vec<u8>, len: usize) {
    buf.extend_from_slice(&(len as u64).to_le_bytes());
}

fn put_bytes(buf: &mut Vec<u8>, bytes: &[u8]) {
    put_len(buf, bytes.len());
    buf.extend_from_slice(bytes);
}

fn write_len_prefixed(h: &mut impl Hasher, bytes: &[u8]) {
    h.write(&(bytes.len() as u64).to_le_bytes());
    h.write(bytes);
}

/// The `HEPH_DEBUG_HASH` note of `input`'s record: its [`KeyRecord`] (D8),
/// which dep, how it was selected, each keyed entry's kind, group and
/// hashout, and each group left out.
fn describe_record(input: KeyInput<'_>, meta: &[ArtifactMeta]) -> String {
    match KeyRecord::of(input, meta, None) {
        Ok(record) => record.to_string(),
        Err(e) => format!("{}: {e:#}", input.input.r#ref),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Config;
    use crate::engine::driver::targetdef::{CacheConfig, Input, TargetDef};
    use crate::engine::expand::Places;
    use hmodel::htpkg::PkgBuf;
    use hplugin::eresult::ArtifactMeta;
    use std::collections::BTreeMap;

    fn test_engine() -> (Engine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("tempdir");
        let _rt = crate::engine::test_rt_enter();
        let engine = Engine::new(Config {
            parallelism: None,
            ..Config::for_tests(dir.path())
        })
        .expect("engine");
        (engine, dir)
    }

    fn ext_def(driver: &str, hash: Vec<u8>) -> ExtendedTargetDef {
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

    fn out(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::output(hashout, group)
    }

    fn sup(hashout: &str, group: &str) -> ArtifactMeta {
        ArtifactMeta::support(hashout, group)
    }

    fn dep_addr(name: &str) -> Addr {
        Addr::new(PkgBuf::from("dep"), name.to_string(), BTreeMap::new())
    }

    /// A hashed `dep`-mode input on `r`, e.g. `//dep:a|x[f]`.
    fn input(r: &str) -> Input {
        input_mode(r, InputMode::Standard)
    }

    fn input_mode(r: &str, mode: InputMode) -> Input {
        Input::standard(
            TargetAddr::parse(r, &PkgBuf::from("")).expect("target addr"),
            mode,
            "dep0".to_owned(),
            BTreeMap::new(),
        )
        .with_slot(InputSlot::unordered("deps", ""))
    }

    /// `i` as the only hashed input of its target.
    fn place(i: &Input) -> KeyInput<'_> {
        Places::default().next(i)
    }

    /// The hashin of `def` whose hashed inputs and their results are `deps`.
    fn key_of(engine: &Engine, def: &ExtendedTargetDef, deps: &[(Input, EResult)]) -> String {
        let mut places = Places::default();
        engine
            .hashin(def, deps.iter().map(|(i, r)| (places.next(i), r)))
            .expect("hashin")
    }

    /// The bytes of one key record.
    fn record(input: KeyInput<'_>, res: &EResult) -> Vec<u8> {
        key_record(input, &res.artifacts_meta).expect("record")
    }

    /// Golden freeze of a record's bytes in each form. A change moves every
    /// key: bump `KEY_FORMAT` with it.
    #[test]
    fn record_bytes_are_frozen() {
        let res = res([out("h1", "g")]);
        let mut input = input_mode("//dep:a|g", InputMode::Tool);
        input.annotations = BTreeMap::from([
            ("k".to_owned(), "v".to_owned()),
            (TOOL_HINT_ANNOTATION.to_owned(), "install it".to_owned()),
        ]);
        // runtime, one annotation, mode, selection, no filter, one entry.
        let rest: &[u8] = b"\x01\
            \x01\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0k\x01\0\0\0\0\0\0\0v\
            \x02\
            \x01\x01\0\0\0\0\0\0\0g\
            \0\0\0\0\0\0\0\0\
            \x01\0\0\0\0\0\0\0\
            \x00\x01\0\0\0\0\0\0\0g\x02\0\0\0\0\0\0\0h1";
        let check = |slot: Option<InputSlot>, head: &[u8]| {
            let input = Input {
                slot,
                ..input.clone()
            };
            let mut places = Places::default();
            places.next(&input);
            assert_eq!(record(places.next(&input), &res), [head, rest].concat());
        };
        let tools: &[u8] = b"\x05\0\0\0\0\0\0\0tools\x01\0\0\0\0\0\0\0t";
        check(
            Some(InputSlot::unordered("tools", "t")),
            &[b"\x00", tools, b"\x00"].concat(),
        );
        check(
            Some(InputSlot::unordered("tools", "t").showing(ProducerShown::Package)),
            &[b"\x00", tools, b"\x01\x03\0\0\0\0\0\0\0dep"].concat(),
        );
        check(
            Some(InputSlot::unordered("tools", "t").showing(ProducerShown::Address)),
            &[b"\x00", tools, b"\x02\x07\0\0\0\0\0\0\0//dep:a"].concat(),
        );
        check(
            Some(InputSlot::ordered("tools", "t")),
            &[b"\x01\x01\0\0\0\0\0\0\0", tools, b"\x00"].concat(),
        );
        check(
            None,
            b"\x02\x01\0\0\0\0\0\0\0\x04\0\0\0\0\0\0\0dep0\x07\0\0\0\0\0\0\0//dep:a",
        );
    }

    /// The key of two inputs, `a` with content `1` and `b` with content `2`,
    /// each in the slot given.
    fn two(engine: &Engine, a: (&str, Option<InputSlot>), b: (&str, Option<InputSlot>)) -> String {
        let make = |(r, slot): (&str, Option<InputSlot>), content: &str| {
            let input = Input { slot, ..input(r) };
            (input, dep(&[content]))
        };
        key(engine, &[make(a, "1"), make(b, "2")])
    }

    /// A key binds which content fills which slot, and no address: trading
    /// slots moves it, a rename does not.
    #[test]
    fn slots_bind_content_not_addresses() {
        let (engine, _dir) = test_engine();
        let slot = |name: &str| Some(InputSlot::unordered("deps", name));
        let base = two(&engine, ("//p:a", slot("x")), ("//p:b", slot("y")));
        let traded = two(&engine, ("//p:a", slot("y")), ("//p:b", slot("x")));
        let renamed = two(&engine, ("//p:c", slot("x")), ("//q:d", slot("y")));
        assert_ne!(base, traded);
        assert_eq!(base, renamed);
    }

    /// The order of a slot's inputs reaches the key only when the driver says
    /// the run sees it, or says nothing.
    #[test]
    fn order_reaches_the_key_of_an_ordered_or_unstated_slot() {
        let (engine, _dir) = test_engine();
        let moves = |slot: Option<InputSlot>| {
            let pair = |r: &str, content: &str| {
                let input = Input {
                    slot: slot.clone(),
                    ..input(r)
                };
                (input, dep(&[content]))
            };
            let there = key(&engine, &[pair("//p:a", "1"), pair("//p:b", "2")]);
            let back = key(&engine, &[pair("//p:b", "2"), pair("//p:a", "1")]);
            there != back
        };
        assert!(!moves(Some(InputSlot::unordered("deps", ""))));
        assert!(moves(Some(InputSlot::ordered("layers", ""))));
        assert!(moves(None));
    }

    /// What the run sees of a producer's address is keyed, and no more.
    #[test]
    fn shown_producer_is_keyed() {
        let (engine, _dir) = test_engine();
        let key = |r: &str, shows| {
            let slot = InputSlot::unordered("tools", "").showing(shows);
            key(&engine, &[(input(r).with_slot(slot), dep(&["1"]))])
        };
        let package = |r| key(r, ProducerShown::Package);
        assert_eq!(package("//p:a"), package("//p:b"));
        assert_ne!(package("//p:a"), package("//p/q:a"));
        let address = |r| key(r, ProducerShown::Address);
        assert_ne!(address("//p:a"), address("//p:b"));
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

    /// Golden freeze of the cache-key digest (format `k2`). The hashin folds
    /// the format tag, the driver name, the target-def hash, and one record per
    /// hashed input. A change to this constant means the cache key drifted —
    /// every cached artifact across versions would silently invalidate, so
    /// this value must not change casually. Re-pinned for `k2` and `k3` (K6).
    #[test]
    fn hashin_is_stable_and_keyed_on_driver_and_inputs() {
        let (engine, _dir) = test_engine();
        let def = ext_def("bash", vec![1, 2, 3]);
        let deps = [dep(&["ccc", "aaa"]), dep(&["bbb"])];

        let h = hashin_of(&engine, &def, &deps);
        assert_eq!(h, "2892c95fdf035305", "cache-key digest must stay stable");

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

    /// A driver that states no slot has not said what its run sees, so its
    /// inputs' addresses are keyed: a rename misses rather than risk a stale
    /// result.
    #[test]
    fn a_slotless_input_keys_its_producer() {
        let (engine, _dir) = test_engine();
        let base = two(&engine, ("//p:a", None), ("//p:b", None));
        let renamed = two(&engine, ("//p:c", None), ("//p:b", None));
        let moved = two(&engine, ("//q:a", None), ("//p:b", None));
        assert_ne!(base, renamed);
        assert_ne!(base, moved);
    }

    /// Who declared a merged transitive is the engine's record beside the
    /// def, never part of the key: a def that recorded merges keys as the
    /// same def without the record (the golden digest above).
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
        assert_eq!(hashin_of(&engine, &recorded, &deps), "2892c95fdf035305");
    }

    /// A target with no hashed dep folds nothing after the preamble. A dep
    /// with no artifacts still contributes its record (its mode, selection and
    /// an empty entry list), so it moves the key, and each one more moves it
    /// again: records are a multiset.
    #[test]
    fn hashin_of_deps_with_no_artifacts_keeps_their_records() {
        let (engine, _dir) = test_engine();
        let none = hashin_over(&engine, &[]);
        assert_eq!(none, "e27008e10da31a0b", "a no-dep key must not move");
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
            forward, "be14234005ba17a0",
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
        let record = record(place(&dep_in), &dep_res);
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

    /// Every key moves once (K6): no k2 key equals the k1 key of the same
    /// target, so an old and a new heph never share a revision.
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
        // The k1 writer above is faithful: it reproduces the last k1 golden.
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
            .hashin(&ext_def("bash", vec![1]), [(place(&i), &opaque)])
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

    /// D7: staging within the key passes; staging an artifact the input's
    /// record does not hold — an unselected group, a hashout the dep never
    /// recorded, an unrecorded support file — fails the target with an error
    /// naming the consumer, the dep, the group and the artifact, as a heph bug.
    /// A plain error, not a `debug_assert!`: it holds in release too (O1).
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
