use std::cell::RefCell;
use std::hash::Hasher;
use std::io::Write;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

static DEBUG_ENABLED: OnceLock<bool> = OnceLock::new();
static RUN_TS: OnceLock<String> = OnceLock::new();
static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

fn is_debug_enabled() -> bool {
    *DEBUG_ENABLED.get_or_init(|| std::env::var("HEPH_DEBUG_HASH").is_ok())
}

fn run_ts() -> &'static str {
    RUN_TS.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis().to_string())
            .unwrap_or_else(|_| "0".to_string())
    })
}

fn open_debug_file(target: &str) -> Option<std::io::BufWriter<std::fs::File>> {
    let safe = target.trim_start_matches('/').replace(['/', ':'], "-");
    let dir = std::path::Path::new("/tmp/debughash")
        .join(run_ts())
        .join(&safe);
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let seq = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    match std::fs::File::create(dir.join(format!("{}.txt", seq)).as_path()) {
        Ok(f) => Some(std::io::BufWriter::new(f)),
        Err(_) => None,
    }
}

/// Wraps any `Hasher`. If `HEPH_DEBUG_HASH` is set, it logs every write call as a
/// line in `/tmp/debughash/<run_ts>/<target>/<seq>.txt`. Without the variable, it
/// opens no file and costs one `OnceLock` check when it is created.
pub struct DebugHasher<H: Hasher> {
    inner: H,
    file: Option<RefCell<std::io::BufWriter<std::fs::File>>>,
}

impl<H: Hasher> DebugHasher<H> {
    pub fn new(inner: H, target: impl FnOnce() -> String) -> Self {
        let file = if is_debug_enabled() {
            open_debug_file(&target()).map(RefCell::new)
        } else {
            None
        };
        Self { inner, file }
    }

    /// Write `line()` into the log as `#:<line>`, and hash nothing. It names the
    /// bytes that follow, so a diff of two logs shows what changed and not only
    /// different hex. `line` runs only when the log is on.
    pub fn note(&mut self, line: impl FnOnce() -> String) {
        if self.file.is_some() {
            self.log_val("#", line());
        }
    }

    fn log_bytes(&mut self, bytes: &[u8]) {
        let failed = if let Some(ref cell) = self.file {
            let mut f = cell.borrow_mut();
            let mut hex = String::with_capacity(bytes.len() * 2);
            for b in bytes {
                hex.push_str(&format!("{b:02x}"));
            }
            writeln!(&mut *f, "{hex}").is_err()
        } else {
            false
        };
        if failed {
            self.file = None;
        }
    }

    fn log_val(&mut self, prefix: &str, val: impl std::fmt::Display) {
        let failed = if let Some(ref cell) = self.file {
            let mut f = cell.borrow_mut();
            writeln!(&mut *f, "{prefix}:{val}").is_err()
        } else {
            false
        };
        if failed {
            self.file = None;
        }
    }
}

impl<H: Hasher> Hasher for DebugHasher<H> {
    fn finish(&self) -> u64 {
        let result = self.inner.finish();
        if let Some(ref cell) = self.file {
            let mut f = cell.borrow_mut();
            drop(write!(&mut *f, "\n\n{result:x}\n"));
        }
        result
    }

    fn write(&mut self, bytes: &[u8]) {
        self.inner.write(bytes);
        self.log_bytes(bytes);
    }

    fn write_u8(&mut self, i: u8) {
        self.inner.write_u8(i);
        self.log_val("u8", i);
    }

    fn write_u16(&mut self, i: u16) {
        self.inner.write_u16(i);
        self.log_val("u16", i);
    }

    fn write_u32(&mut self, i: u32) {
        self.inner.write_u32(i);
        self.log_val("u32", i);
    }

    fn write_u64(&mut self, i: u64) {
        self.inner.write_u64(i);
        self.log_val("u64", i);
    }

    fn write_u128(&mut self, i: u128) {
        self.inner.write_u128(i);
        self.log_val("u128", i);
    }

    fn write_usize(&mut self, i: usize) {
        self.inner.write_usize(i);
        self.log_val("usize", i);
    }

    fn write_i8(&mut self, i: i8) {
        self.inner.write_i8(i);
        self.log_val("i8", i);
    }

    fn write_i16(&mut self, i: i16) {
        self.inner.write_i16(i);
        self.log_val("i16", i);
    }

    fn write_i32(&mut self, i: i32) {
        self.inner.write_i32(i);
        self.log_val("i32", i);
    }

    fn write_i64(&mut self, i: i64) {
        self.inner.write_i64(i);
        self.log_val("i64", i);
    }

    fn write_i128(&mut self, i: i128) {
        self.inner.write_i128(i);
        self.log_val("i128", i);
    }

    fn write_isize(&mut self, i: isize) {
        self.inner.write_isize(i);
        self.log_val("isize", i);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::hash::Hash;
    use xxhash_rust::xxh3::{Xxh3Default, xxh3_64};

    /// Records the bytes it gets. Like `Xxh3Default`, it implements only `write`,
    /// so std's default methods encode everything else.
    #[derive(Default)]
    struct Recorder(Vec<u8>);

    impl Hasher for Recorder {
        fn finish(&self) -> u64 {
            0
        }

        fn write(&mut self, bytes: &[u8]) {
            self.0.extend_from_slice(bytes);
        }
    }

    #[track_caller]
    fn check(value: impl Hash, want: &[&[u8]]) {
        let want = want.concat();
        let mut recorder = DebugHasher::new(Recorder::default(), String::new);
        value.hash(&mut recorder);
        assert_eq!(recorder.inner.0, want);
        let mut hasher = DebugHasher::new(Xxh3Default::new(), String::new);
        value.hash(&mut hasher);
        assert_eq!(hasher.finish(), xxh3_64(&want));
    }

    /// `n` as a `u64`, a `usize`, a length or an enum's variant.
    const fn num(n: u8) -> [u8; 8] {
        [n, 0, 0, 0, 0, 0, 0, 0]
    }

    #[derive(Hash)]
    struct Struct {
        text: String,
        flag: bool,
    }

    #[derive(Hash)]
    enum Plain {
        A,
        B,
    }

    #[derive(Hash)]
    enum Fields {
        Unit,
        Tuple(String, u8),
        Named { list: Vec<String> },
    }

    #[derive(Hash)]
    enum Single {
        Only,
    }

    /// The bytes that Rust's `Hash` makes of the types in a def. The def hashes of
    /// the drivers use them, so they are part of every cache key. Rust does not
    /// promise to keep them between releases.
    ///
    /// If this fails after a toolchain update, every def hash has changed. Never
    /// record the new bytes here. Write our own encoding that gives the old bytes,
    /// and hash defs with it.
    #[test]
    fn rust_hashes_what_a_def_is_made_of_to_these_bytes() {
        // A text has no length, but ends with a byte that is never in UTF-8.
        check("ab", &[b"ab\xff"]);
        check(String::from("ab"), &[b"ab\xff"]);
        check("", &[b"\xff"]);

        // An integer is its bytes at its own width, the lowest byte first.
        check(0x12_u8, &[&[0x12]]);
        check(0x1234_u16, &[&[0x34, 0x12]]);
        check(0x1234_5678_u32, &[&[0x78, 0x56, 0x34, 0x12]]);
        check(
            0x1234_5678_9abc_def0_u64,
            &[&[0xf0, 0xde, 0xbc, 0x9a, 0x78, 0x56, 0x34, 0x12]],
        );
        check(3_usize, &[&num(3)]);
        check(-2_i32, &[&[0xfe, 0xff, 0xff, 0xff]]);
        check(-2_i64, &[&[0xfe, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]]);
        check(false, &[&[0]]);
        check(true, &[&[1]]);

        // A list is its length, then its items.
        check(vec!["a", "bc"], &[&num(2), b"a\xff", b"bc\xff"]);
        check(["a", "bc"].as_slice(), &[&num(2), b"a\xff", b"bc\xff"]);
        check(["a", "bc"], &[&num(2), b"a\xff", b"bc\xff"]);
        check(Vec::<String>::new(), &[&num(0)]);
        check(b"xy".as_slice(), &[&num(2), b"xy"]);
        check(vec![1_u32, 2], &[&num(2), &[1, 0, 0, 0], &[2, 0, 0, 0]]);
        check(vec![true, false], &[&num(2), &[1], &[0]]);
        check(BTreeSet::from(["b", "a"]), &[&num(2), b"a\xff", b"b\xff"]);
        check(
            BTreeMap::from([("k", vec!["v"]), ("a", vec![])]),
            &[&num(2), b"a\xff", &num(0), b"k\xff", &num(1), b"v\xff"],
        );

        // An enum is the number of its variant, then the fields.
        check(None::<String>, &[&num(0)]);
        check(Some("a"), &[&num(1), b"a\xff"]);
        check(Plain::A, &[&num(0)]);
        check(Plain::B, &[&num(1)]);
        check(Fields::Unit, &[&num(0)]);
        check(Fields::Tuple("a".to_owned(), 7), &[&num(1), b"a\xff", &[7]]);
        let list = vec!["a".to_owned()];
        check(Fields::Named { list }, &[&num(2), &num(1), b"a\xff"]);
        // An enum with a single variant has no number.
        check(Single::Only, &[]);

        // A struct and a tuple are their fields. A reference is its value.
        let text = "a".to_owned();
        check(Struct { text, flag: true }, &[b"a\xff", &[1]]);
        check(("a", 5_u8, false), &[b"a\xff", &[5], &[0]]);
        let reference: &&str = &"a";
        check(reference, &[b"a\xff"]);
        check((), &[]);
    }
}
