//! What the target screen's Overview reads beside the per-target record:
//! when each phase first started, how long the run waited at admission and
//! how it got its slot, its cache outcome, and the run's shape (driver,
//! resources, declared outputs).
//!
//! The size per target is fixed. Nearly all runs share a shape with others,
//! so each shape is stored once.

use std::collections::{BTreeMap, HashMap};

use hcore::events::{AdmittedKind, BuildEventKind, CacheOutcomeKind};

use super::intern::Id;
use super::model::Record;
use crate::tui::progress::Op;

/// Cache bits: the target's `CacheOutcome`, and whether its hit was rebuilt.
/// Folded from the per-target events only, never from the events of a cache
/// tier. A target served from the remote is also a local miss, so the tier
/// events do not give a target's outcome (`tests/root/cache_tier_gate.rs`).
const LOCAL_HIT: u8 = 1;
const MISS: u8 = 1 << 1;
const REMOTE_HIT: u8 = 1 << 2;
/// A hit that was rebuilt anyway.
const REBUILT: u8 = 1 << 4;
/// The run's result is not cached (`cache = False`).
const NOT_CACHED: u8 = 1 << 5;

/// End bits: how the run ended, and whether it waits on the result lock.
const TIMED_OUT: u8 = 1;
/// Timed out, and heph stopped waiting for it after the grace period.
const ABANDONED: u8 = 1 << 1;
/// A result-lock wait is going on.
const LOCK_OPEN: u8 = 1 << 2;

/// One target's Overview facts. 40 bytes.
#[derive(Debug, Clone, Copy, Default)]
pub struct Detail {
    /// Each op's first start, indexed by [`Op::order`]. The value is the time
    /// in ms after the first stamp of [`Details`], plus one. 0 means that the
    /// op never started.
    op_start: [u32; 5],
    /// The start of the first wait on the result's lock and the end of the
    /// last one, on the same scale as `op_start`. 0 means that there was none,
    /// or that none ended.
    lock_start: u32,
    lock_end: u32,
    /// How long the run waited at admission (`ExecuteStart.queued_ms`).
    queued_ms: u32,
    /// The index of the run's [`Shape`], plus one. 0 before it ran.
    shape: u32,
    admitted: Option<AdmittedKind>,
    cache: u8,
    end: u8,
}

impl Detail {
    /// `Some(abandoned)` when the run hit its `timeout`. `abandoned` is true
    /// when heph stopped waiting for the run, whose process may still be
    /// running.
    pub fn timed_out(&self) -> Option<bool> {
        (self.end & TIMED_OUT != 0).then_some(self.end & ABANDONED != 0)
    }

    pub fn admitted(&self) -> Option<AdmittedKind> {
        self.admitted
    }

    pub fn queued_ms(&self) -> u64 {
        u64::from(self.queued_ms)
    }

    /// Whether the target ran (an `ExecuteStart` was seen).
    pub fn ran(&self) -> bool {
        self.shape != 0
    }

    /// The cache row's words: hit (and from which tier) or miss.
    pub fn cache_words(&self) -> Option<&'static str> {
        let c = self.cache;
        if c & REBUILT != 0 {
            Some("hit, rebuilt anyway")
        } else if c & REMOTE_HIT != 0 {
            Some("hit: remote")
        } else if c & LOCAL_HIT != 0 {
            Some("hit: local")
        } else if c & MISS != 0 {
            Some("miss")
        } else if c & NOT_CACHED != 0 {
            Some("not cached (cache = False)")
        } else {
            None
        }
    }
}

/// What a run looked like: its driver, the resources it declared and was
/// granted, and its declared output groups.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Shape {
    pub driver: String,
    pub declared: Option<BTreeMap<String, u64>>,
    pub reserved: Option<BTreeMap<String, u64>>,
    /// Declared output group names, in declaration order; `""` is the
    /// unnamed group.
    pub outputs: Vec<String>,
}

/// One bar of the Overview's timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Phase {
    pub glyph: char,
    pub label: &'static str,
    /// Unix ms.
    pub start_ms: u64,
    pub end_ms: u64,
    /// Time spent in it (summed when it ran more than once).
    pub ms: u64,
    /// Still going on.
    pub open: bool,
}

/// Every target's [`Detail`], by id, and the shapes they share.
#[derive(Debug, Default)]
pub struct Details {
    /// The first stamp seen. Every `op_start` counts from it.
    t0: Option<u64>,
    list: Vec<Detail>,
    shapes: Vec<Shape>,
    /// From a shape's hash to the indices (plus one) of the shapes with that
    /// hash.
    index: HashMap<u64, Vec<u32>>,
    /// The waits for a cache credential: `(start, end)` in unix ms, with no
    /// end while the wait goes on. They are not in [`Detail`], whose size
    /// budget has no room for them. There are few: only the targets in flight
    /// before a cache's first credential fetch wait.
    credential_waits: HashMap<Id, (u64, Option<u64>)>,
    /// The waits for a plugin asset's download, in the form of
    /// `credential_waits`.
    download_waits: HashMap<Id, (u64, Option<u64>)>,
}

/// A [`Shape`] borrowed from the event that carries it.
#[derive(Debug, Clone, Copy)]
struct ShapeRef<'a> {
    driver: &'a str,
    declared: Option<&'a BTreeMap<String, u64>>,
    reserved: Option<&'a BTreeMap<String, u64>>,
    outputs: &'a [String],
}

impl ShapeRef<'_> {
    fn hash(&self) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut h = std::hash::DefaultHasher::new();
        (self.driver, self.declared, self.reserved, self.outputs).hash(&mut h);
        h.finish()
    }

    fn is(&self, s: &Shape) -> bool {
        self.driver == s.driver
            && self.declared == s.declared.as_ref()
            && self.reserved == s.reserved.as_ref()
            && self.outputs == s.outputs.as_slice()
    }

    fn stored(self) -> Shape {
        Shape {
            driver: self.driver.to_owned(),
            declared: self.declared.cloned(),
            reserved: self.reserved.cloned(),
            outputs: self.outputs.to_vec(),
        }
    }
}

impl Details {
    /// Add the empty detail of a new target. Ids are dense, so the caller
    /// pushes one for each new id, in order.
    pub(super) fn push(&mut self) {
        self.list.push(Detail::default());
    }

    pub(super) fn get(&self, id: Id) -> Option<&Detail> {
        self.list.get(id as usize)
    }

    pub(super) fn shape(&self, d: &Detail) -> Option<&Shape> {
        let i = d.shape.checked_sub(1)?;
        self.shapes.get(i as usize)
    }

    /// The row key of an event that this folds, besides op boundaries: the
    /// address as a string. A `ResultEnd` carries a typed address, which is
    /// formatted in the canonical form that its `ResultStart` carried.
    pub(super) fn addr_of(kind: &BuildEventKind) -> Option<std::borrow::Cow<'_, str>> {
        match kind {
            BuildEventKind::ExecuteStart { addr, .. }
            | BuildEventKind::CacheOutcome { addr, .. }
            | BuildEventKind::CacheHitRebuilt { addr, .. }
            | BuildEventKind::ResultLockWaitStart { addr, .. }
            | BuildEventKind::ResultLockWaitEnd { addr }
            | BuildEventKind::RemoteCacheCredentialWaitStart { addr, .. }
            | BuildEventKind::RemoteCacheCredentialWaitEnd { addr, .. } => {
                Some(addr.as_str().into())
            }
            BuildEventKind::ResultEnd { addr, .. } => Some(addr.format().into()),
            _ => None,
        }
    }

    /// `at` on the stamps' scale, plus one (0 is "never").
    fn rel(&mut self, at: u64) -> u32 {
        let t0 = *self.t0.get_or_insert(at);
        u32::try_from(at.saturating_sub(t0))
            .unwrap_or(u32::MAX - 1)
            .saturating_add(1)
    }

    /// `op` started on `id` at `at`. Only the op's first start is kept.
    pub(super) fn op_started(&mut self, id: Id, op: Op, at: u64) {
        let rel = self.rel(at);
        if let Some(slot) = self
            .list
            .get_mut(id as usize)
            .and_then(|d| d.op_start.get_mut(usize::from(op.order())))
            && *slot == 0
        {
            *slot = rel;
        }
    }

    /// `id` starts to wait for a download at `at`, or stops when `waits` is
    /// false. The bar spans the first wait's start to the last one's end.
    pub(super) fn download_wait(&mut self, id: Id, waits: bool, at: u64) {
        let end = (!waits).then_some(at);
        self.download_waits.entry(id).or_insert((at, end)).1 = end;
    }

    pub(super) fn fold(&mut self, id: Id, kind: &BuildEventKind, at: u64) {
        let end_bits = match kind {
            // The bar spans the first wait's start to the last one's end.
            BuildEventKind::RemoteCacheCredentialWaitStart { .. } => {
                self.credential_waits.entry(id).or_insert((at, None)).1 = None;
                return;
            }
            BuildEventKind::RemoteCacheCredentialWaitEnd { .. } => {
                if let Some(w) = self.credential_waits.get_mut(&id) {
                    w.1 = Some(at);
                }
                return;
            }
            BuildEventKind::ResultLockWaitStart { .. } => {
                let rel = self.rel(at);
                if let Some(d) = self.list.get_mut(id as usize) {
                    if d.lock_start == 0 {
                        d.lock_start = rel;
                    }
                    d.end |= LOCK_OPEN;
                }
                return;
            }
            BuildEventKind::ResultLockWaitEnd { .. } => {
                let rel = self.rel(at);
                if let Some(d) = self.list.get_mut(id as usize)
                    && d.end & LOCK_OPEN != 0
                {
                    d.lock_end = rel;
                    d.end &= !LOCK_OPEN;
                }
                return;
            }
            BuildEventKind::ResultEnd { timed_out, .. } => match timed_out {
                Some(t) if t.abandoned => TIMED_OUT | ABANDONED,
                Some(_) => TIMED_OUT,
                None => 0,
            },
            _ => 0,
        };
        if let BuildEventKind::ResultEnd { .. } = kind {
            let rel = self.rel(at);
            if let Some(d) = self.list.get_mut(id as usize) {
                if d.end & LOCK_OPEN != 0 {
                    d.lock_end = rel;
                }
                d.end = (d.end & !LOCK_OPEN) | end_bits;
            }
            return;
        }
        let bit = match kind {
            BuildEventKind::ExecuteStart {
                driver,
                cache,
                declared,
                reserved,
                queued_ms,
                admitted,
                output_groups,
                ..
            } => {
                let shape = self.intern(ShapeRef {
                    driver,
                    declared: declared.as_ref(),
                    reserved: reserved.as_ref(),
                    outputs: output_groups,
                });
                if let Some(d) = self.list.get_mut(id as usize) {
                    d.shape = shape;
                    d.queued_ms = queued_ms.map_or(0, |q| u32::try_from(q).unwrap_or(u32::MAX));
                    d.admitted = *admitted;
                }
                if *cache { 0 } else { NOT_CACHED }
            }
            BuildEventKind::CacheOutcome { outcome, .. } => match outcome {
                CacheOutcomeKind::LocalHit => LOCAL_HIT,
                CacheOutcomeKind::RemoteHit => REMOTE_HIT,
                CacheOutcomeKind::Miss => MISS,
                CacheOutcomeKind::Unknown => 0,
            },
            BuildEventKind::CacheHitRebuilt { .. } => REBUILT,
            _ => 0,
        };
        if let Some(d) = self.list.get_mut(id as usize) {
            d.cache |= bit;
        }
    }

    /// `shape`'s index plus one. The shape is stored the first time it is
    /// seen. The lookup borrows it, so a start whose shape is known copies
    /// nothing. The index keeps only the hash, so a shape is stored once.
    fn intern(&mut self, shape: ShapeRef<'_>) -> u32 {
        let hash = shape.hash();
        let known = self.index.get(&hash).and_then(|candidates| {
            candidates.iter().copied().find(|&i| {
                i.checked_sub(1)
                    .and_then(|k| self.shapes.get(k as usize))
                    .is_some_and(|s| shape.is(s))
            })
        });
        if let Some(i) = known {
            return i;
        }
        self.shapes.push(shape.stored());
        let i = u32::try_from(self.shapes.len()).unwrap_or(u32::MAX);
        self.index.entry(hash).or_default().push(i);
        i
    }

    /// When `op` first started, in unix ms.
    fn start_of(&self, d: &Detail, op: Op) -> Option<u64> {
        let rel = *d.op_start.get(usize::from(op.order()))?;
        let rel = rel.checked_sub(1)?;
        Some(self.t0?.saturating_add(u64::from(rel)))
    }

    /// The bars of `r`'s timeline, by start: the waits, and each op from its
    /// first start for the time it took. The wait at admission comes before
    /// the run. A bar that is still open runs to `now_ms`.
    pub(super) fn phases(&self, id: Id, r: &Record, d: &Detail, now_ms: u64) -> Vec<Phase> {
        let mut out = Vec::new();
        for (label, waits) in [
            ("cred wait", &self.credential_waits),
            ("asset wait", &self.download_waits),
        ] {
            let Some(&(start, end)) = waits.get(&id) else {
                continue;
            };
            let end_ms = end.unwrap_or(now_ms).max(start);
            out.push(Phase {
                glyph: '⧖',
                label,
                start_ms: start,
                end_ms,
                ms: end_ms - start,
                open: end.is_none(),
            });
        }
        // The wait on the result's lock, while another heph process builds
        // it: from the start of the first wait to the end of the last one.
        if let (Some(t0), Some(first)) = (self.t0, d.lock_start.checked_sub(1)) {
            let start = t0.saturating_add(u64::from(first));
            let open = d.end & LOCK_OPEN != 0;
            let end = match d.lock_end.checked_sub(1) {
                _ if open => now_ms.max(start),
                Some(e) => t0.saturating_add(u64::from(e)).max(start),
                None => start,
            };
            out.push(Phase {
                glyph: '⧖',
                label: "lock wait",
                start_ms: start,
                end_ms: end,
                ms: end - start,
                open,
            });
        }
        if let Some(exec) = self.start_of(d, Op::Execute)
            && d.queued_ms > 0
        {
            let q = u64::from(d.queued_ms);
            out.push(Phase {
                glyph: '⧗',
                label: "queued",
                start_ms: exec.saturating_sub(q),
                end_ms: exec,
                ms: q,
                open: false,
            });
        }
        for op in Op::BY_ORDER {
            let Some(start) = self.start_of(d, op) else {
                continue;
            };
            let open = r.op_open() && r.op() == Some(op);
            let live = if open {
                now_ms.saturating_sub(r.op_since_ms)
            } else {
                0
            };
            let ms = r.op_ms(op).saturating_add(live);
            out.push(Phase {
                glyph: op.icon(),
                label: op_label(op),
                start_ms: start,
                end_ms: if open {
                    now_ms.max(start)
                } else {
                    start.saturating_add(ms)
                },
                ms,
                open,
            });
        }
        out.sort_by_key(|p| p.start_ms);
        out
    }
}

/// An op's name on the timeline.
fn op_label(op: Op) -> &'static str {
    match op {
        Op::RemoteCacheRead => "remote read",
        Op::ScratchPrepare => "scratch",
        Op::Execute => "execute",
        Op::LocalCacheWrite => "local write",
        Op::RemoteCacheWrite => "remote write",
    }
}

#[cfg(test)]
mod tests {
    use super::{Detail, Details};
    use hcore::events::BuildEventKind;
    use std::collections::BTreeMap;

    /// Runs of the same shape share one stored shape. A shape that differs in
    /// any part is stored on its own.
    #[test]
    fn shapes_are_stored_once_and_told_apart() {
        let start = |driver: &str, cpu: u64, outputs: &[&str]| BuildEventKind::ExecuteStart {
            output_groups: outputs.iter().map(|s| (*s).to_owned()).collect(),
            log_not_streamed: false,
            addr: "//p:x".into(),
            driver: driver.into(),
            cache: true,
            declared: Some(BTreeMap::from([("cpu".to_owned(), cpu)])),
            reserved: None,
            queued_ms: None,
            admitted: None,
        };
        let events = [
            start("exec", 1, &["", "bin"]),
            start("exec", 1, &["", "bin"]),
            start("exec", 2, &["", "bin"]),
            start("exec", 1, &["bin", ""]),
            start("bash", 1, &["", "bin"]),
            start("exec", 1, &["", "bin"]),
        ];
        let mut d = Details::default();
        for (id, kind) in (0..).zip(&events) {
            d.push();
            d.fold(id, kind, 1_000);
        }
        let shape = |id: u32| {
            let detail = d.get(id).expect("detail");
            d.shape(detail).expect("shape").clone()
        };
        assert_eq!(d.shapes.len(), 4, "{:#?}", d.shapes);
        assert_eq!(shape(0), shape(1));
        assert_eq!(shape(0), shape(5));
        for other in 2..5 {
            assert_ne!(shape(0), shape(other), "{other}");
        }
        assert_eq!(shape(4).driver, "bash");
        assert_eq!(shape(3).outputs, ["bin", ""]);
    }

    /// The cache row shows the target's `CacheOutcome`. A remote hit reads as
    /// a hit although a local miss came first, and a full miss is one miss.
    /// The tier events change nothing.
    #[test]
    fn the_cache_row_reads_the_outcome_not_the_tiers() {
        use hcore::events::{CacheHitKind, CacheOutcomeKind};
        let a = || "//p:x".to_owned();
        let outcome = |outcome| BuildEventKind::CacheOutcome {
            addr: a(),
            outcome,
            reason: None,
            stale_host_path: None,
        };
        let cases = [
            (
                vec![
                    BuildEventKind::LocalCacheMiss { addr: a() },
                    BuildEventKind::RemoteCacheHit {
                        addr: a(),
                        cache: None,
                    },
                    outcome(CacheOutcomeKind::RemoteHit),
                ],
                Some("hit: remote"),
            ),
            (
                vec![
                    BuildEventKind::LocalCacheMiss { addr: a() },
                    BuildEventKind::RemoteCacheMiss { addr: a() },
                    outcome(CacheOutcomeKind::Miss),
                ],
                Some("miss"),
            ),
            (
                vec![
                    BuildEventKind::LocalCacheHit { addr: a() },
                    outcome(CacheOutcomeKind::LocalHit),
                    BuildEventKind::CacheHitRebuilt {
                        addr: a(),
                        was: CacheHitKind::Local,
                    },
                ],
                Some("hit, rebuilt anyway"),
            ),
            // Tier events alone are not an outcome.
            (
                vec![
                    BuildEventKind::LocalCacheMiss { addr: a() },
                    BuildEventKind::RemoteCacheMiss { addr: a() },
                ],
                None,
            ),
        ];
        for (events, want) in cases {
            let mut d = Details::default();
            d.push();
            // Like the model, fold only the events that `addr_of` routes here.
            for kind in events.iter().filter(|k| Details::addr_of(k).is_some()) {
                d.fold(0, kind, 1_000);
            }
            assert_eq!(d.get(0).expect("detail").cache_words(), want, "{events:?}");
        }
    }

    #[test]
    fn detail_size_budget() {
        // The budget is 100 bytes per target. The record takes 56 of them.
        assert!(
            std::mem::size_of::<Detail>() <= 40,
            "Detail is {} bytes",
            std::mem::size_of::<Detail>()
        );
    }
}
