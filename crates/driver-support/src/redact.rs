//! Scrubbing credential material out of a captured target's output, at the tee.
//!
//! One scrubber, shared: the engine's run log and a driver's own log file (a
//! driver may return its log as an artifact at the end of the run instead of
//! streaming it) both go through it, so redaction does not depend on which
//! side wrote the bytes.
//!
//! An interactive run has no tee, so none of this applies to it: every entrypoint
//! run and a build target's `--shell` go unscrubbed and unlogged, and `env` in such
//! a shell prints the tokens it holds. See `docs/CREDENTIALS.md`, "Redaction".
//!
//! # Why here and not at render
//!
//! Redacting where output is *displayed* misses everything that matters. The
//! captured log is packed into the cache as an artifact, lifted into the failure
//! event, and printed in the JSON output and the CI report — so by the time a
//! renderer sees it, the token is already on disk and on its way to a shared
//! remote. The tee is the one point every one of those paths passes through, and
//! it is upstream of all of them.
//!
//! # Why it holds bytes back
//!
//! A read boundary lands wherever the kernel put it, so a token can arrive split
//! across two chunks with nothing wrong with either half. Scanning per chunk would
//! let exactly that one through, and it would do so *intermittently*, which is
//! the worst possible failure shape for a secret. So the last `len(longest
//! secret) - 1` bytes of every chunk are held back and rescanned with the next
//! one.
//!
//! # What it does not do
//!
//! Redaction is **best-effort by construction**, and that is documented rather
//! than hidden. It is a substring replacement over a byte stream, so a short
//! secret cannot be scrubbed without corrupting output that merely happens to
//! contain those bytes — see [`REDACT_MIN_LEN`]. It also cannot see a secret the
//! target transformed: base64, a URL-encoding, or a token split across two lines
//! by the tool that printed it all pass through.

use hplugin::driver::REDACT_MIN_LEN;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

/// What a redacted run of bytes is replaced with.
///
/// Fixed-width and obviously not a value, so a log that has been scrubbed reads
/// as scrubbed rather than as a build that printed something odd.
const MARKER: &[u8] = b"[redacted]";

/// The secrets to scrub, shared by every stream of one run.
///
/// Built once per target and `None` when there is nothing to scrub — which is
/// every target that declares no credentials, so the hot path pays a null check.
pub struct Needles {
    /// Longest first, so a secret that contains another is replaced whole rather
    /// than leaving a scrubbed fragment inside a longer one.
    ///
    /// Each carries a prebuilt substring searcher. The naive
    /// `windows(n).position(…)` this replaced is `O(hay × needle)`, and a needle
    /// here is a whole session token — around a kilobyte — so a target printing a
    /// few megabytes of ordinary build output paid on the order of a thousand
    /// byte-comparisons per output byte, on the tee, in the middle of the run.
    needles: Vec<(Vec<u8>, memchr::memmem::Finder<'static>)>,
}

impl Needles {
    /// `None` when nothing needs scrubbing.
    pub fn new<I, S>(values: I) -> Option<Arc<Self>>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self::from_raw(
            values
                .into_iter()
                .map(|v| v.as_ref().as_bytes().to_vec())
                .collect(),
        )
    }

    /// `current`'s values (none for `None`) with `added` and without
    /// `removed`: the set a credential refresh swaps in ([`Redactor::set_needles`]).
    /// `None` when nothing is left to scrub.
    pub fn rebuilt<'a>(
        current: Option<&Self>,
        added: impl IntoIterator<Item = &'a str>,
        removed: &[impl AsRef<str>],
    ) -> Option<Arc<Self>> {
        let kept = current
            .into_iter()
            .flat_map(|n| n.needles.iter())
            .map(|(v, _)| v.as_slice())
            .filter(|v| !removed.iter().any(|r| r.as_ref().as_bytes() == *v))
            .map(<[u8]>::to_vec);
        Self::from_raw(
            kept.chain(added.into_iter().map(|v| v.as_bytes().to_vec()))
                .collect(),
        )
    }

    /// The values it scrubs, longest first.
    pub fn values(&self) -> impl Iterator<Item = &[u8]> {
        self.needles.iter().map(|(v, _)| v.as_slice())
    }

    /// How many values it scrubs.
    pub fn len(&self) -> usize {
        self.needles.len()
    }

    /// Never: a set with nothing to scrub is `None` instead.
    pub fn is_empty(&self) -> bool {
        self.needles.is_empty()
    }

    fn from_raw(mut raw: Vec<Vec<u8>>) -> Option<Arc<Self>> {
        // The floor, applied here as well as at the host so a driver that is
        // handed a short value by an older host still refuses to corrupt
        // ordinary output with it.
        raw.retain(|v| v.len() >= REDACT_MIN_LEN);
        if raw.is_empty() {
            return None;
        }
        raw.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
        raw.dedup();
        let needles = raw
            .into_iter()
            .map(|n| {
                let finder = memchr::memmem::Finder::new(&n).into_owned();
                (n, finder)
            })
            .collect();
        Some(Arc::new(Self { needles }))
    }
}

/// How many of one credential's materials a redaction set keeps: the current
/// one and the 4 it replaced. The value of a material older than that leaves
/// the set, so a run refreshing a token every few minutes for a day does not
/// grow its scrubber without bound; if the target prints that value later, it
/// is not scrubbed (R-E7 in `docs/CREDENTIALS.md`, "Redaction").
pub const KEPT_MATERIALS: usize = 5;

/// Which values of a redaction set are which credential's, one entry per
/// material, oldest first: what a refresh needs to add its material's values
/// and drop the values of the material [`KEPT_MATERIALS`] refreshes old.
///
/// The set itself (a run log's [`Needles`], a failure scrub, the plugin log
/// set) is the caller's; this only says what to add and what to remove. Its
/// `Debug` shows counts, never a value.
///
/// A value leaves only once nothing holds it: no kept material of any
/// credential, and no value [`pin`](Self::pin)ned. The caller
/// [`seed`](Self::seed)s each credential its run was handed at spawn, so a
/// credential that never refreshes still holds its value when another one,
/// handed the same value, refreshes past it.
#[derive(Default)]
pub struct MaterialHistory {
    /// Keyed by the credential's resolution key; each material is its values
    /// at or over [`REDACT_MIN_LEN`], sorted and deduplicated.
    by_key: HashMap<Box<str>, VecDeque<Material>>,
    /// How many kept materials, of every credential, have each value: a
    /// value is in here exactly when some kept material has it, so whether
    /// anything still holds a value is one lookup, not a scan of every
    /// credential's history.
    holders: HashMap<Arc<str>, usize>,
    /// Values held by no credential named here, for the history's life.
    pinned: std::collections::HashSet<Arc<str>>,
}

/// One material's values that can be scrubbed, sorted, without duplicates.
type Material = Box<[Arc<str>]>;

/// What [`MaterialHistory::rotate`] says to change in the set.
#[derive(Default)]
pub struct Rotated {
    /// The new material's values: empty when it is not new.
    pub added: Vec<Arc<str>>,
    /// The values of the material that left that no kept material, of any
    /// credential, still holds.
    pub removed: Vec<Arc<str>>,
}

impl Rotated {
    /// Whether the set stays as it is.
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}

impl MaterialHistory {
    /// Record `new` as the current material of the credential resolved under
    /// `key`, and say what the set must add and remove.
    ///
    /// `held` is the material `new` replaces. It is recorded first when `key`
    /// has no history here yet, so the material the set was seeded with
    /// before the first refresh counts as one of the kept ones and leaves in
    /// its turn. A material already kept (another run of the same credential
    /// adopted it first) changes nothing, and does not move.
    pub fn rotate<'a>(
        &mut self,
        key: &str,
        held: impl IntoIterator<Item = &'a str>,
        new: impl IntoIterator<Item = &'a str>,
    ) -> Rotated {
        let new = material(new);
        if new.is_empty() {
            return Rotated::default();
        }
        let kept = match self.by_key.get_mut(key) {
            Some(kept) => kept,
            None => self.by_key.entry(key.into()).or_default(),
        };
        if kept.is_empty() {
            let held = material(held);
            if !held.is_empty() {
                hold(&mut self.holders, &held);
                kept.push_back(held);
            }
        }
        if kept.contains(&new) {
            return Rotated::default();
        }
        let added = new.to_vec();
        hold(&mut self.holders, &new);
        kept.push_back(new);
        let mut gone: Vec<Arc<str>> = Vec::new();
        while kept.len() > KEPT_MATERIALS {
            let Some(old) = kept.pop_front() else {
                break;
            };
            for v in old.into_vec() {
                // Removed once the last kept material having it left, and
                // only if nothing pinned it.
                if let std::collections::hash_map::Entry::Occupied(mut n) = self.holders.entry(v) {
                    *n.get_mut() -= 1;
                    if *n.get() == 0 {
                        let (v, _) = n.remove_entry();
                        if !self.pinned.contains(&v) {
                            gone.push(v);
                        }
                    }
                }
            }
        }
        gone.sort_unstable();
        Rotated {
            added,
            removed: gone,
        }
    }

    /// Whether a kept material of the credential resolved under `key` has
    /// exactly the values of `values` that can be scrubbed: what
    /// [`rotate`](Self::rotate) with them would change nothing for. True when
    /// none of them can be.
    pub fn keeps<'a>(&self, key: &str, values: impl IntoIterator<Item = &'a str>) -> bool {
        let mut values: Vec<&str> = values
            .into_iter()
            .filter(|v| v.len() >= REDACT_MIN_LEN)
            .collect();
        if values.is_empty() {
            return true;
        }
        values.sort_unstable();
        values.dedup();
        self.by_key.get(key).is_some_and(|kept| {
            kept.iter()
                .any(|m| m.len() == values.len() && m.iter().zip(&values).all(|(a, b)| **a == **b))
        })
    }

    /// Record `values` as the material the credential resolved under `key`
    /// holds, when it has no history here yet: what a run was handed at
    /// spawn. A credential that never refreshes keeps it for the history's
    /// life; one that does lets it go in its turn, as [`rotate`](Self::rotate)'s
    /// `held`.
    pub fn seed<'a>(&mut self, key: &str, values: impl IntoIterator<Item = &'a str>) {
        if self.by_key.contains_key(key) {
            return;
        }
        let values = material(values);
        if !values.is_empty() {
            hold(&mut self.holders, &values);
            self.by_key.insert(key.into(), VecDeque::from([values]));
        }
    }

    /// Hold `values` for the history's life, whichever credential's they
    /// are: spawn-time values no [`seed`](Self::seed)ed credential names.
    pub fn pin<'a>(&mut self, values: impl IntoIterator<Item = &'a str>) {
        self.pinned.extend(material(values).into_vec());
    }

    /// Whether a kept material of any credential, or a pinned value, has
    /// `value`.
    pub fn holds(&self, value: &str) -> bool {
        self.pinned.contains(value) || self.holders.contains_key(value)
    }

    /// How many materials are kept for the credential resolved under `key`.
    pub fn kept(&self, key: &str) -> usize {
        self.by_key.get(key).map_or(0, VecDeque::len)
    }
}

impl std::fmt::Debug for MaterialHistory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MaterialHistory")
            .field(
                "kept",
                &self
                    .by_key
                    .iter()
                    .map(|(k, v)| (k, v.len()))
                    .collect::<Vec<_>>(),
            )
            .field("pinned", &self.pinned.len())
            .finish()
    }
}

/// Count one more kept material having each of `material`'s values.
fn hold(holders: &mut HashMap<Arc<str>, usize>, material: &Material) {
    for v in material.iter() {
        *holders.entry(Arc::clone(v)).or_default() += 1;
    }
}

/// `values` as a [`Material`]: those at or over [`REDACT_MIN_LEN`].
fn material<'a>(values: impl IntoIterator<Item = &'a str>) -> Material {
    let mut out: Vec<Arc<str>> = values
        .into_iter()
        .filter(|v| v.len() >= REDACT_MIN_LEN)
        .map(Arc::from)
        .collect();
    out.sort_unstable();
    out.dedup();
    out.into_boxed_slice()
}

/// Per-stream redaction state.
///
/// One per stream, never shared: the held-back tail is a property of *this*
/// byte sequence, and interleaving two streams through one buffer would splice
/// them together.
pub struct Redactor {
    needles: Arc<Needles>,
    /// Bytes seen but not yet emitted.
    buf: Vec<u8>,
}

impl Redactor {
    pub fn new(needles: Arc<Needles>) -> Self {
        Self {
            needles,
            buf: Vec::new(),
        }
    }

    /// Feed a chunk; returns the bytes that are now safe to emit.
    ///
    /// Every returned byte is past every possible secret boundary: replacement
    /// happens *before* the emit split, and the split leaves behind exactly the
    /// tail that could still be the beginning of a secret.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.buf.extend_from_slice(chunk);
        self.scrub();
        let keep = self.partial_tail();
        let emit_len = self.buf.len() - keep;
        let rest = self.buf.split_off(emit_len);
        std::mem::replace(&mut self.buf, rest)
    }

    /// Scrub with `needles` from now on: a credential refreshed mid-run. The
    /// bytes held back as a possible start of a secret stay held, and the
    /// next [`Self::push`] or [`Self::finish`] scans them with the new set, so
    /// a secret the target was printing across the swap is still caught.
    pub fn set_needles(&mut self, needles: Arc<Needles>) {
        self.needles = needles;
    }

    /// Flush at end of stream. Nothing is held back after this.
    pub fn finish(&mut self) -> Vec<u8> {
        self.scrub();
        std::mem::take(&mut self.buf)
    }

    /// How many trailing bytes could still turn out to be the start of a secret.
    ///
    /// **This is what keeps an interactive session alive.** Holding back a flat
    /// `len(longest secret) - 1` bytes — the obvious implementation — blanks a
    /// `--shell` prompt and makes a streaming `terraform apply` look stalled,
    /// because a session token is around a kilobyte and a prompt is twenty bytes.
    /// Holding back only a genuine partial match means ordinary output keeps
    /// nothing back at all: the answer is `0` unless the chunk really did end
    /// mid-token.
    ///
    /// Cost is bounded by the longest needle and paid only on the tail: for each
    /// needle, the candidate split points are the positions of its first byte in
    /// the last `len(needle) - 1` bytes, which `memchr` finds without scanning
    /// byte by byte.
    fn partial_tail(&self) -> usize {
        let mut keep = 0usize;
        for (needle, _) in &self.needles.needles {
            let window = (needle.len().saturating_sub(1)).min(self.buf.len());
            if window <= keep {
                // Longest-first ordering means no shorter needle can beat a
                // longer partial match already found.
                continue;
            }
            let start = self.buf.len() - window;
            let tail = self.buf.get(start..).unwrap_or_default();
            let Some(first) = needle.first().copied() else {
                continue;
            };
            for pos in memchr::memchr_iter(first, tail) {
                let k = tail.len() - pos;
                if k <= keep {
                    break;
                }
                let candidate = tail.get(pos..).unwrap_or_default();
                if needle.get(..candidate.len()) == Some(candidate) {
                    keep = k;
                    break;
                }
            }
        }
        keep.min(self.buf.len())
    }

    /// Replace every occurrence of every needle in the pending buffer.
    ///
    /// Longest-first, so a secret that is a substring of another does not leave a
    /// `[redacted]` embedded in the longer one — which would both look wrong and
    /// reveal the longer secret's shape.
    fn scrub(&mut self) {
        for (needle, finder) in &self.needles.needles {
            if needle.is_empty() {
                continue;
            }
            let mut from = 0usize;
            while let Some(pos) = finder.find(self.buf.get(from..).unwrap_or_default()) {
                let at = from + pos;
                self.buf
                    .splice(at..at + needle.len(), MARKER.iter().copied());
                from = at + MARKER.len();
            }
        }
    }
}

/// `s` with every needle replaced: one whole text, through the same scrubber
/// the tee uses, for a caller that holds a complete string rather than a
/// stream (a failure's text, a plugin's log line).
pub fn redact_str(needles: &Arc<Needles>, s: &str) -> String {
    let mut r = Redactor::new(Arc::clone(needles));
    let mut out = r.push(s.as_bytes());
    out.extend(r.finish());
    // A needle is a whole `str` and the marker is ASCII, so the bytes stay
    // UTF-8; lossy only as a guard.
    match String::from_utf8(out) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn needles(vs: &[&str]) -> Arc<Needles> {
        Needles::new(vs.iter().copied()).expect("some needles")
    }

    fn run(r: &mut Redactor, chunks: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for c in chunks {
            out.extend(r.push(c));
        }
        out.extend(r.finish());
        out
    }

    #[test]
    fn a_secret_in_one_chunk_is_replaced() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        let out = run(&mut r, &[b"token=s3cr3t-value done\n"]);
        assert_eq!(out, b"token=[redacted] done\n");
    }

    /// The failure this exists to prevent: a read boundary lands wherever the
    /// kernel put it, so per-chunk scanning lets a split secret through — and
    /// does it intermittently.
    #[test]
    fn a_secret_split_across_a_read_boundary_is_still_caught() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        let out = run(&mut r, &[b"token=s3cr", b"3t-value done\n"]);
        assert_eq!(out, b"token=[redacted] done\n");
    }

    #[test]
    fn a_secret_split_one_byte_at_a_time_is_still_caught() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        let input = b"a s3cr3t-value b";
        let chunks: Vec<&[u8]> = input.chunks(1).collect();
        assert_eq!(run(&mut r, &chunks), b"a [redacted] b");
    }

    #[test]
    fn every_occurrence_is_replaced() {
        let mut r = Redactor::new(needles(&["abcdefgh"]));
        assert_eq!(
            run(&mut r, &[b"abcdefgh abcdefgh"]),
            b"[redacted] [redacted]"
        );
    }

    #[test]
    fn ordinary_output_is_untouched_byte_for_byte() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        let text = b"compiling 42 files in 3.1s\n" as &[u8];
        assert_eq!(run(&mut r, &[text]), text);
    }

    /// A secret that contains another must not end up with a `[redacted]`
    /// embedded in it — that both looks wrong and reveals the longer one's shape.
    #[test]
    fn the_longest_secret_wins() {
        let mut r = Redactor::new(needles(&["abcdefgh", "abcdefghijkl"]));
        assert_eq!(run(&mut r, &[b"x abcdefghijkl y"]), b"x [redacted] y");
    }

    /// The stated limit. A short secret cannot be scrubbed without corrupting
    /// output that merely happens to contain those bytes.
    #[test]
    fn a_secret_shorter_than_the_floor_is_not_scrubbed_and_that_is_documented() {
        assert!(Needles::new(["abc"]).is_none());
        assert_eq!(REDACT_MIN_LEN, 8);
    }

    #[test]
    fn no_secrets_means_no_redactor_at_all() {
        assert!(Needles::new(Vec::<String>::new()).is_none());
    }

    /// The property that keeps `--shell` usable and a streaming build legible:
    /// ordinary output is emitted immediately, not held back by the length of the
    /// longest secret.
    #[test]
    fn ordinary_output_is_not_held_back_at_all() {
        let mut r = Redactor::new(needles(&["a-very-long-session-token-value"]));
        // A shell prompt. A flat `len(longest) - 1` hold-back would show nothing
        // until ~30 more bytes arrived.
        assert_eq!(r.push(b"$ "), b"$ ");
        assert_eq!(r.push(b"echo hi\n"), b"echo hi\n");
    }

    /// …and a chunk that really does end mid-secret holds back exactly that much.
    #[test]
    fn only_a_genuine_partial_match_is_held_back() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        // Ends with `s3cr`, which is a prefix of the needle.
        assert_eq!(r.push(b"tok=s3cr"), b"tok=");
        assert_eq!(r.push(b"3t-value!"), b"[redacted]!");
    }

    /// A tail that looks like a prefix but is not must not be held back.
    #[test]
    fn a_near_miss_tail_is_emitted() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        // `s3cx` is not a prefix of the needle, but shares its first byte.
        assert_eq!(r.push(b"tok=s3cx"), b"tok=s3cx");
    }

    /// The carry between writes never exceeds `len(longest secret) - 1` bytes,
    /// whatever the chunking: that bound is what makes a live log trail the
    /// process by at most one secret's worth of bytes.
    #[test]
    fn the_carry_is_at_most_the_longest_secret_minus_one() {
        let long = "a-very-long-session-token-value";
        let mut r = Redactor::new(needles(&["s3cr3t-value", long]));
        // Every proper prefix of each secret, as the end of a chunk: the worst
        // case for the hold-back.
        for secret in ["s3cr3t-value", long] {
            for cut in 1..secret.len() {
                let chunk = format!("x{}", secret.get(..cut).expect("ascii"));
                r.push(chunk.as_bytes());
                assert!(
                    r.buf.len() < long.len(),
                    "carried {} bytes after `{chunk}`",
                    r.buf.len()
                );
            }
        }
        // A chunk of nothing but secret prefixes stacked end to end still keeps
        // only one partial match.
        r.push(
            long.get(..long.len() - 1)
                .expect("ascii")
                .repeat(4)
                .as_bytes(),
        );
        assert!(r.buf.len() < long.len());
    }

    /// stdout and stderr each carry their own tail: a half secret on one stream
    /// and its other half on the other is two unrelated streams, not a secret,
    /// and a secret split within either stream is still caught while the other
    /// stream's writes interleave with it.
    #[test]
    fn each_stream_carries_independently() {
        let n = needles(&["s3cr3t-value"]);
        let mut out = Redactor::new(n.clone());
        let mut err = Redactor::new(n);

        let mut o = out.push(b"out=s3cr");
        let mut e = err.push(b"err=s3cr");
        o.extend(out.push(b"3t-value\n"));
        // stderr's carry is untouched by stdout completing its secret.
        assert_eq!(err.buf, b"s3cr");
        e.extend(err.push(b"3t-xxxxx\n"));
        o.extend(out.finish());
        e.extend(err.finish());

        assert_eq!(o, b"out=[redacted]\n");
        assert_eq!(e, b"err=s3cr3t-xxxxx\n");

        // Halves across the two streams are not joined into a secret.
        let n = needles(&["s3cr3t-value"]);
        let (mut out, mut err) = (Redactor::new(n.clone()), Redactor::new(n));
        let mut o = out.push(b"s3cr");
        let mut e = err.push(b"3t-value");
        o.extend(out.finish());
        e.extend(err.finish());
        assert_eq!(
            (o.as_slice(), e.as_slice()),
            (&b"s3cr"[..], &b"3t-value"[..])
        );
    }

    #[test]
    fn nothing_is_held_back_after_finish() {
        let mut r = Redactor::new(needles(&["s3cr3t-value"]));
        let mut out = r.push(b"tail");
        out.extend(r.finish());
        assert_eq!(out, b"tail");
    }

    /// A swap keeps the held-back tail and scans it with the new set: the old
    /// secret split across the swap is caught, and so is the new one.
    #[test]
    fn set_needles_keeps_the_held_back_tail() {
        let old = needles(&["old-s3cr3t-value"]);
        let mut r = Redactor::new(Arc::clone(&old));
        let mut out = r.push(b"a old-s3cr");
        let new = Needles::rebuilt(Some(&old), ["new-s3cr3t-value"], &[] as &[&str]).expect("set");
        r.set_needles(new);
        out.extend(r.push(b"3t-value b new-s3cr3t-value c"));
        out.extend(r.finish());
        assert_eq!(out, b"a [redacted] b [redacted] c");
    }

    #[test]
    fn rebuilt_adds_and_removes_values() {
        let n = needles(&["value-one-0123", "value-two-0123"]);
        let n = Needles::rebuilt(Some(&n), ["value-three-0123", "short"], &["value-one-0123"])
            .expect("set");
        assert_eq!(n.len(), 2);
        assert_eq!(
            redact_str(&n, "value-one-0123 value-two-0123 value-three-0123"),
            "value-one-0123 [redacted] [redacted]"
        );
        assert!(Needles::rebuilt(Some(&n), [], &["value-two-0123", "value-three-0123"]).is_none());
        assert!(Needles::rebuilt(None, ["value-four-0123"], &[] as &[&str]).is_some());
    }

    fn strs(v: &[Arc<str>]) -> Vec<&str> {
        v.iter().map(|s| &**s).collect()
    }

    /// The material held before the first refresh counts as one of the kept
    /// ones; past [`KEPT_MATERIALS`] the oldest leaves, and a material
    /// already kept changes nothing.
    #[test]
    fn a_history_keeps_the_current_material_and_the_four_before_it() {
        let mut h = MaterialHistory::default();
        let tok = |i: usize| format!("token-number-{i:04}");
        let r = h.rotate("k", [tok(0).as_str()], [tok(1).as_str()]);
        assert_eq!(strs(&r.added), [tok(1)]);
        assert!(r.removed.is_empty());
        for i in 2..=4 {
            let r = h.rotate("k", [tok(i - 1).as_str()], [tok(i).as_str()]);
            assert!(r.removed.is_empty(), "{i}");
        }
        assert_eq!(h.kept("k"), KEPT_MATERIALS);
        let r = h.rotate("k", [tok(4).as_str()], [tok(5).as_str()]);
        assert_eq!(strs(&r.added), [tok(5)]);
        assert_eq!(strs(&r.removed), [tok(0)]);
        assert_eq!(h.kept("k"), KEPT_MATERIALS);
        // Another run adopting a kept material: nothing to do.
        assert!(
            h.rotate("k", [tok(2).as_str()], [tok(4).as_str()])
                .is_empty()
        );
        // Under the floor: nothing to scrub, nothing recorded.
        assert!(h.rotate("k", [], ["short"]).is_empty());
    }

    /// A value another credential still keeps does not leave the set.
    #[test]
    fn a_value_another_credential_keeps_is_not_removed() {
        let mut h = MaterialHistory::default();
        h.rotate("b", [], ["shared-value-0123"]);
        h.rotate("a", ["shared-value-0123"], ["a-value-0001-xx"]);
        let mut removed = Vec::new();
        for i in 2..=6 {
            let r = h.rotate("a", [], [format!("a-value-{i:04}-xx").as_str()]);
            removed.extend(r.removed);
        }
        assert_eq!(strs(&removed), ["a-value-0001-xx"]);
        assert!(h.holds("shared-value-0123"));
        assert!(format!("{h:?}").find("value").is_none());
        // The last holder letting it go removes it, once.
        let mut removed = Vec::new();
        for i in 1..=5 {
            let r = h.rotate("b", [], [format!("b-value-{i:04}-xx").as_str()]);
            removed.extend(r.removed);
        }
        assert_eq!(strs(&removed), ["shared-value-0123"]);
        assert!(!h.holds("shared-value-0123"));
    }

    /// A value two materials of one credential have is held until both
    /// leave; `keeps` names exactly a kept material.
    #[test]
    fn a_value_is_held_until_every_material_having_it_leaves() {
        let mut h = MaterialHistory::default();
        let shared = "shared-part-0123";
        h.rotate("k", [], [shared, "first-part-0123"]);
        h.rotate("k", [], [shared, "second-part-0123"]);
        assert!(h.keeps("k", ["first-part-0123", shared, "short"]));
        assert!(!h.keeps("k", [shared]));
        assert!(!h.keeps("other", [shared, "first-part-0123"]));
        assert!(h.keeps("other", ["short"]));
        let mut removed = Vec::new();
        for i in 1..=4 {
            removed.extend(
                h.rotate("k", [], [format!("next-part-{i:04}").as_str()])
                    .removed,
            );
        }
        assert_eq!(strs(&removed), ["first-part-0123"]);
        assert!(h.holds(shared));
        let r = h.rotate("k", [], ["next-part-0005"]);
        assert_eq!(strs(&r.removed), ["second-part-0123", shared]);
        assert!(!h.holds(shared));
    }

    /// HE2: two credentials handed the same value at spawn, one refreshing
    /// six times: the value outlives the refreshing one's history, because
    /// the other still holds it. A pinned value is never removed.
    #[test]
    fn a_spawn_value_another_holder_holds_outlives_six_rotations() {
        let t0 = "shared-spawn-token-0000";
        let tok = |i: usize| format!("file-token-{i:04}-xx");
        let rotate_six = |h: &mut MaterialHistory| {
            let mut removed = Vec::new();
            let mut held = t0.to_string();
            for i in 1..=6 {
                let new = tok(i);
                removed.extend(h.rotate("file", [held.as_str()], [new.as_str()]).removed);
                held = new;
            }
            removed
        };

        let mut h = MaterialHistory::default();
        h.seed("file", [t0]);
        h.seed("env", [t0]);
        assert_eq!(strs(&rotate_six(&mut h)), [tok(1)]);
        assert!(h.holds(t0));
        // A second seed of a credential with a history changes nothing.
        h.seed("env", ["another-value-0123"]);
        assert!(!h.holds("another-value-0123"));

        // Alone, the refreshing credential lets it go at the fifth.
        let mut h = MaterialHistory::default();
        h.seed("file", [t0]);
        assert_eq!(strs(&rotate_six(&mut h)), [t0, tok(1).as_str()]);

        let mut h = MaterialHistory::default();
        h.pin([t0]);
        assert_eq!(strs(&rotate_six(&mut h)), [tok(1)]);
    }
}
