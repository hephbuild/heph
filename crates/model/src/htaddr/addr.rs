use crate::htpkg::PkgBuf;
use hashbrown::HashTable;
use hashbrown::hash_table::Entry;
use rustc_hash::FxBuildHasher;
use serde::Serialize;
use std::collections::BTreeMap;
use std::fmt::{Debug, Display, Write as _};
use std::hash::{BuildHasher, Hash, Hasher};
use std::ops::Deref;
use std::sync::{Arc, OnceLock, RwLock};
use xxhash_rust::xxh3::Xxh3Default;

#[derive(Debug, PartialEq, Eq)]
pub struct AddrInner {
    pub package: PkgBuf,
    pub name: String,
    pub args: BTreeMap<String, String>,
}

/// Writes the parts without a delimiter, so two addresses can write the same
/// bytes. That is enough for a map, which also compares the addresses. To tell
/// two addresses apart by a digest, use [`Addr::hash_str`].
///
/// No driver of heph hashes an `Addr` or a dep's whole `Input`, so these bytes
/// are in none of their def hashes. A plugin's driver may hash one.
impl Hash for AddrInner {
    fn hash<H: Hasher>(&self, h: &mut H) {
        Hasher::write(h, self.package.as_bytes());
        Hasher::write(h, self.name.as_bytes());
        for (k, v) in &self.args {
            Hasher::write(h, k.as_bytes());
            Hasher::write(h, v.as_bytes());
        }
    }
}

#[derive(Clone)]
pub struct Addr(Arc<AddrInner>);

// The intern table is sharded because one global mutex is a point of contention
// in `Addr::new` when there are many workers. The inner is hashed once: the hash
// chooses the shard, and the shard's table uses the same hash. A read takes the
// shard's read lock. An insert takes its write lock and looks again first.
//
// This hash is only for the table in memory. `Addr`'s `Hash`, which a def hash
// can see, does not depend on it.
const SHARDS: usize = 64;
/// `SHARDS.trailing_zeros()`.
const SHARD_BITS: u32 = 6;
/// How many top bits hashbrown keeps as the control byte of a slot (its "h2").
const H2_BITS: u32 = 7;

type InternShard = RwLock<HashTable<Arc<AddrInner>>>;

static INTERNED: OnceLock<[InternShard; SHARDS]> = OnceLock::new();

fn intern_shards() -> &'static [InternShard; SHARDS] {
    INTERNED.get_or_init(|| std::array::from_fn(|_| RwLock::new(HashTable::new())))
}

fn intern_hash(inner: &AddrInner) -> u64 {
    FxBuildHasher.hash_one(inner)
}

/// The shard that owns a key of hash `hash`.
///
/// It comes from the bits just below the top `H2_BITS`, because a shard's table
/// uses the others:
///
/// - The low bits choose a key's home bucket. With a shard from those, every key
///   of a shard would start in the same 1/`SHARDS` of its buckets.
/// - The top bits are the control byte that filters a probe. With a shard from
///   those, every key of a shard would have nearly the same control byte.
fn shard_index(hash: u64) -> usize {
    (hash >> (u64::BITS - H2_BITS - SHARD_BITS)) as usize & (SHARDS - 1)
}

fn intern(inner: AddrInner) -> Arc<AddrInner> {
    let hash = intern_hash(&inner);
    let shard = intern_shards()
        .get(shard_index(hash))
        .expect("shard index masked to SHARDS range");
    let is_inner = |e: &Arc<AddrInner>| **e == inner;

    {
        let r = shard.read().expect("addr intern shard poisoned");
        if let Some(existing) = r.find(hash, is_inner) {
            return existing.clone();
        }
    }

    let mut w = shard.write().expect("addr intern shard poisoned");
    match w.entry(hash, is_inner, |e| intern_hash(e)) {
        Entry::Occupied(e) => e.get().clone(),
        Entry::Vacant(e) => e.insert(Arc::new(inner)).get().clone(),
    }
}

impl Addr {
    pub fn new(package: PkgBuf, name: String, args: BTreeMap<String, String>) -> Self {
        Self(intern(AddrInner {
            package,
            name,
            args,
        }))
    }

    pub fn format(&self) -> String {
        format!("{}", self)
    }

    /// A hex digest of the address. It names the address's locks and its state on
    /// disk: its sandboxes, its spilled cache blobs, its `<home>/lock` files and
    /// a runner's gcroots.
    ///
    /// Two addresses never write the same bytes to the digest, because each part
    /// has its length before it and the arguments are counted. Without that,
    /// `//p:t@a=1b,b=2` and `//p:t@a=1,b=b2` would, and so would `//ab:c` and
    /// `//a:bc`. Users choose argument values, so such a pair can occur. [`Hash`]
    /// does not have this property.
    ///
    /// The digest is also in the sandbox id of a merged transitive and in a query
    /// input's `_origin` argument. None of these is in a def hash or a cache
    /// key.
    pub fn hash_str(&self) -> String {
        fn part(h: &mut Xxh3Default, s: &str) {
            h.update(&(s.len() as u64).to_le_bytes());
            h.update(s.as_bytes());
        }
        let mut h = Xxh3Default::new();
        part(&mut h, self.package.as_str());
        part(&mut h, &self.name);
        h.update(&(self.args.len() as u64).to_le_bytes());
        for (k, v) in &self.args {
            part(&mut h, k);
            part(&mut h, v);
        }
        format!("{:x}", h.digest())
    }
}

impl Deref for Addr {
    type Target = AddrInner;

    #[inline]
    fn deref(&self) -> &AddrInner {
        &self.0
    }
}

impl Debug for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        Debug::fmt(&*self.0, f)
    }
}

impl PartialEq for Addr {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        // Interning gives all `Addr`s of equal content the same `Arc`.
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Addr {}

impl Hash for Addr {
    #[inline]
    fn hash<H: Hasher>(&self, h: &mut H) {
        // By content, not by the pointer: a plugin's driver may hash an address
        // into its def hash, which has to be the same in every process.
        self.0.hash(h);
    }
}

impl Serialize for Addr {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.format())
    }
}

impl Display for Addr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "//{}:{}", self.package, self.name)?;
        if !self.args.is_empty() {
            write!(f, "@")?;
            for (i, (k, v)) in self.args.iter().enumerate() {
                if i > 0 {
                    write!(f, ",")?;
                }
                // Every value must parse back to itself (`quoted_value` in
                // parse.rs). So a value that cannot be bare is quoted, with `"`
                // and `\` escaped inside. A bare `[`, `]`, `{` or `}` would read
                // as a dep's filter list (`TargetAddr::parse`) or close a
                // `${src://…}` early. A bare trailing `\` would escape the `[` of
                // a filter list after it.
                if v.is_empty()
                    || v.ends_with('\\')
                    || v.contains([' ', ',', '|', '"', '[', ']', '{', '}'])
                {
                    write!(f, "{k}=\"")?;
                    for c in v.chars() {
                        if matches!(c, '"' | '\\') {
                            f.write_char('\\')?;
                        }
                        f.write_char(c)?;
                    }
                    f.write_char('"')?;
                } else {
                    write!(f, "{}={}", k, v)?;
                }
            }
        }
        Ok(())
    }
}

impl Default for Addr {
    fn default() -> Self {
        Addr::new(PkgBuf::from(""), String::new(), BTreeMap::new())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intern_returns_same_arc_for_equal_addrs() {
        let a = Addr::new(PkgBuf::from("foo/bar"), "baz".to_string(), BTreeMap::new());
        let b = Addr::new(PkgBuf::from("foo/bar"), "baz".to_string(), BTreeMap::new());
        assert!(Arc::ptr_eq(&a.0, &b.0));
        assert_eq!(a, b);
    }

    #[test]
    fn intern_distinguishes_different_addrs() {
        let a = Addr::new(PkgBuf::from("foo"), "a".to_string(), BTreeMap::new());
        let b = Addr::new(PkgBuf::from("foo"), "b".to_string(), BTreeMap::new());
        assert!(!Arc::ptr_eq(&a.0, &b.0));
        assert_ne!(a, b);
    }

    #[test]
    fn intern_concurrent_inserts_share_arc() {
        let pkg = "concurrent/pkg";
        let name = "tgt";
        let threads: Vec<_> = (0..16)
            .map(|_| {
                std::thread::spawn(move || {
                    Addr::new(PkgBuf::from(pkg), name.to_string(), BTreeMap::new())
                })
            })
            .collect();
        let addrs: Vec<Addr> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        let first = &addrs[0];
        for a in &addrs[1..] {
            assert!(Arc::ptr_eq(&first.0, &a.0));
        }
    }

    /// The threads intern the same set of distinct addrs, so the shards' tables
    /// grow and rehash while other threads read them. Equal addrs must still
    /// come back as one instance.
    #[test]
    fn intern_concurrent_distinct_inserts_share_arcs() {
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(|| {
                    (0..2000)
                        .map(|i| {
                            Addr::new(
                                PkgBuf::from("concurrent/many"),
                                format!("t{i}"),
                                BTreeMap::new(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        let runs: Vec<Vec<Addr>> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        for run in &runs[1..] {
            for (a, b) in runs[0].iter().zip(run) {
                assert!(Arc::ptr_eq(&a.0, &b.0), "{a} interned twice");
            }
        }
    }

    /// A shard's table uses the low bits of the same hash (home bucket) and the
    /// top `H2_BITS` (control byte). If the shard index used any of them, the
    /// keys of a shard would reach only a part of its buckets or of its control
    /// bytes.
    #[test]
    fn shard_index_is_disjoint_from_the_tables_bits() {
        let low = (1u64 << (u64::BITS - H2_BITS - SHARD_BITS)) - 1;
        let h2 = !0u64 << (u64::BITS - H2_BITS);
        for i in 0..4096u64 {
            let hash = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
            assert_eq!(shard_index(hash), shard_index(hash ^ low), "{hash:#x}");
            assert_eq!(shard_index(hash), shard_index(hash ^ h2), "{hash:#x}");
        }
    }

    /// Real addrs spread across the shards, and the keys of one shard spread
    /// across that shard's home buckets.
    #[test]
    fn intern_hashes_spread_across_shards_and_within_one() {
        let mut shards = std::collections::HashSet::new();
        let mut homes_in_shard0 = std::collections::HashSet::new();
        for i in 0..8192 {
            let inner = AddrInner {
                package: PkgBuf::from(format!("pkg/{}", i % 97)),
                name: format!("target{i}"),
                args: BTreeMap::new(),
            };
            let hash = intern_hash(&inner);
            shards.insert(shard_index(hash));
            if shard_index(hash) == 0 {
                homes_in_shard0.insert(hash & (SHARDS as u64 - 1));
            }
        }
        assert_eq!(shards.len(), SHARDS, "addrs reached only {shards:?}");
        // About 128 keys are in shard 0. If the shard came from the low bits,
        // they would all have the same value here.
        assert!(
            homes_in_shard0.len() > SHARDS / 2,
            "shard 0's keys start in only {} of {SHARDS} bucket positions",
            homes_in_shard0.len()
        );
    }

    fn addr(package: &str, name: &str, args: &[(&str, &str)]) -> Addr {
        Addr::new(
            PkgBuf::from(package),
            name.to_string(),
            args.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        )
    }

    /// The addresses of a pair differ only in where one part ends and the next
    /// begins. Without the length of each part, both would write the same bytes.
    #[test]
    fn hash_str_tells_part_boundaries_apart() {
        let pairs = [
            // The end of one value moved into the next value.
            (
                addr("p", "t", &[("a", "1b"), ("b", "2")]),
                addr("p", "t", &[("a", "1"), ("b", "b2")]),
            ),
            // Key/value boundary.
            (
                addr("p", "t", &[("ab", "c")]),
                addr("p", "t", &[("a", "bc")]),
            ),
            // Package/name boundary.
            (addr("ab", "c", &[]), addr("a", "bc", &[])),
            // Name/first-key boundary.
            (
                addr("p", "ta", &[("b", "c")]),
                addr("p", "t", &[("ab", "c")]),
            ),
            // One arg against two with the same bytes in a row.
            (
                addr("p", "t", &[("a", "bcd")]),
                addr("p", "t", &[("a", "b"), ("c", "d")]),
            ),
            // No args against an arg with an empty value, its key in the name.
            (addr("p", "tk", &[]), addr("p", "t", &[("k", "")])),
        ];
        for (a, b) in &pairs {
            assert_ne!(a, b);
            assert_ne!(a.hash_str(), b.hash_str(), "{a} and {b} share a hash");
        }
    }

    #[test]
    fn hash_str_is_a_function_of_the_address() {
        let a = addr("p/q", "t", &[("x", "1"), ("y", "2")]);
        // The same address, with its args given in the other order.
        let b = addr("p/q", "t", &[("y", "2"), ("x", "1")]);
        assert_eq!(a, b);
        assert_eq!(a.hash_str(), b.hash_str());
    }
}
