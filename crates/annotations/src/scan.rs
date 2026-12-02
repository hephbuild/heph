//! The symbol scan: a `symbols.pattern` run over a file's lines.
//!
//! Lines split at `\n`, `\r\n` and a lone `\r`, as LSP positions count them,
//! and a leading UTF-8 BOM is dropped, so an open buffer and the file on disk
//! give the same line numbers. Each line yields at most one symbol: group 1 of
//! the first match, when it participates and is not empty. A line over
//! [`MAX_LINE_BYTES`], or not UTF-8, is skipped whole.

use anyhow::Context as _;
use parking_lot::Mutex;
use regex::Regex;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, OnceLock};

/// A file larger than this is not scanned (`file_too_large`).
pub const MAX_SCAN_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// A line longer than this is skipped whole, even when a match would fit.
pub const MAX_LINE_BYTES: usize = 16 * 1024;
/// At most this many symbols per file; past it the row is `truncated`.
pub const MAX_SYMBOLS: usize = 10_000;
/// The compiled-size limit of a `symbols.pattern`; a larger one is refused.
pub const MAX_PATTERN_BYTES: usize = 1024 * 1024;
/// Compiled patterns kept, least recently used evicted.
pub const PATTERN_CACHE_CAP: usize = 64;

/// One symbol the pattern found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Symbol {
    pub name: String,
    /// 0-based, as the LSP counts lines.
    pub line: u32,
}

/// What a scan found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    pub symbols: Vec<Symbol>,
    /// More than [`MAX_SYMBOLS`] matched; the rest were dropped.
    pub truncated: bool,
}

/// The lines of `text` with their 0-based numbers, after dropping a leading
/// BOM. A trailing line without a newline is a line; the empty remainder
/// after a final newline is not.
pub fn lines(text: &[u8]) -> impl Iterator<Item = (u32, &[u8])> {
    let text = text.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(text);
    let mut rest = text;
    let mut n: u32 = 0;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let (line, next) = match rest.iter().position(|&b| b == b'\n' || b == b'\r') {
            Some(i) => {
                let (line, tail) = rest.split_at(i);
                let skip = if tail.starts_with(b"\r\n") { 2 } else { 1 };
                (line, tail.get(skip..).unwrap_or_default())
            }
            None => (rest, &[][..]),
        };
        rest = next;
        let this = n;
        n = n.saturating_add(1);
        Some((this, line))
    })
}

/// Run `pattern` over `text`'s lines.
pub fn scan(text: &[u8], pattern: &Regex) -> Scan {
    let mut out = Scan::default();
    // One set of capture slots for the whole file, not a `Captures` per line.
    let mut locs = pattern.capture_locations();
    for (line, bytes) in lines(text) {
        if bytes.len() > MAX_LINE_BYTES {
            continue;
        }
        let Ok(s) = std::str::from_utf8(bytes) else {
            continue;
        };
        let Some(name) = pattern
            .captures_read(&mut locs, s)
            .and_then(|_| locs.get(1))
            .and_then(|(start, end)| s.get(start..end))
            .filter(|n| !n.is_empty())
        else {
            continue;
        };
        if out.symbols.len() == MAX_SYMBOLS {
            out.truncated = true;
            break;
        }
        out.symbols.push(Symbol {
            name: name.to_string(),
            line,
        });
    }
    out
}

fn pattern_cache() -> &'static Mutex<lru::LruCache<String, Arc<Regex>>> {
    static CACHE: OnceLock<Mutex<lru::LruCache<String, Arc<Regex>>>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(lru::LruCache::new(
            NonZeroUsize::new(PATTERN_CACHE_CAP).unwrap_or(NonZeroUsize::MIN),
        ))
    })
}

/// `pattern` compiled (Rust `regex` syntax), from the bounded cache when it
/// was compiled before. Refuses a pattern over the compiled-size limit and one
/// with no capture group 1.
pub fn compile_pattern(pattern: &str) -> anyhow::Result<Arc<Regex>> {
    if let Some(re) = pattern_cache().lock().get(pattern) {
        return Ok(Arc::clone(re));
    }
    let re = regex::RegexBuilder::new(pattern)
        .size_limit(MAX_PATTERN_BYTES)
        .build()
        .with_context(|| format!("compiling {pattern:?} (Rust `regex` syntax)"))?;
    if re.captures_len() < 2 {
        anyhow::bail!("{pattern:?} has no capture group: group 1 is the symbol's name");
    }
    let re = Arc::new(re);
    pattern_cache()
        .lock()
        .put(pattern.to_string(), Arc::clone(&re));
    Ok(re)
}

#[cfg(test)]
fn pattern_cache_len() -> usize {
    pattern_cache().lock().len()
}

/// A file read for a scan.
#[derive(Debug)]
pub enum FileText {
    Text(Vec<u8>),
    /// Over [`MAX_SCAN_FILE_BYTES`]: not read (`file_too_large`).
    TooLarge {
        size: u64,
        cap: u64,
    },
}

/// Read `path` for a scan: only a regular file, its size checked before the
/// read. A FIFO, a directory or a device is refused without blocking.
pub fn read_file_capped(path: &Path) -> anyhow::Result<FileText> {
    let meta = std::fs::metadata(path).with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    if meta.len() > MAX_SCAN_FILE_BYTES {
        return Ok(FileText::TooLarge {
            size: meta.len(),
            cap: MAX_SCAN_FILE_BYTES,
        });
    }
    // Non-blocking open, so a path swapped for a FIFO after the check above
    // cannot hang the caller; checked again on the open file.
    let file = {
        use std::os::unix::fs::OpenOptionsExt as _;
        std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
            .with_context(|| format!("opening {}", path.display()))?
    };
    let meta = file
        .metadata()
        .with_context(|| format!("reading {}", path.display()))?;
    if !meta.is_file() {
        anyhow::bail!("{} is not a regular file", path.display());
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take(MAX_SCAN_FILE_BYTES + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {}", path.display()))?;
    let size = u64::try_from(buf.len()).unwrap_or(u64::MAX);
    if size > MAX_SCAN_FILE_BYTES {
        return Ok(FileText::TooLarge {
            size,
            cap: MAX_SCAN_FILE_BYTES,
        });
    }
    Ok(FileText::Text(buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GO: &str = r"^func ((?:Test|Benchmark|Fuzz)(?:[A-Z0-9_]\w*)?)\(";

    fn names(text: &str, pattern: &str) -> Vec<(String, u32)> {
        let re = compile_pattern(pattern).unwrap();
        scan(text.as_bytes(), &re)
            .symbols
            .into_iter()
            .map(|s| (s.name, s.line))
            .collect()
    }

    fn one(name: &str, line: u32) -> Vec<(String, u32)> {
        vec![(name.to_string(), line)]
    }

    #[test]
    fn go_pattern_table() {
        assert_eq!(
            names("func TestCharge(t *testing.T) {", GO),
            one("TestCharge", 0)
        );
        assert_eq!(names("func Testify(t *testing.T) {", GO), vec![]);
        assert_eq!(names("func (s *Suite) TestX() {", GO), vec![]);
        assert_eq!(names("func Test(t *testing.T) {", GO), one("Test", 0));
    }

    #[test]
    fn line_endings_and_bom() {
        let crlf = "package p\r\n\r\nfunc TestA(t) {\r\n}\r\n";
        assert_eq!(names(crlf, GO), one("TestA", 2));
        let lone_cr = "package p\r\rfunc TestA(t) {\r}";
        assert_eq!(names(lone_cr, GO), one("TestA", 2));
        let bom = "\u{feff}func TestA(t) {\n";
        assert_eq!(names(bom, GO), one("TestA", 0));
        // Mixed endings: each kind is one break, as the LSP counts lines.
        let mixed = "a\nb\r\nc\rfunc TestM(t)\n";
        assert_eq!(names(mixed, GO), one("TestM", 3));
        let numbered: Vec<u32> = lines(mixed.as_bytes()).map(|(n, _)| n).collect();
        assert_eq!(numbered, vec![0, 1, 2, 3]);
    }

    #[test]
    fn empty_and_no_trailing_newline() {
        assert_eq!(names("", GO), vec![]);
        assert_eq!(names("x\nfunc TestEnd(t)", GO), one("TestEnd", 1));
        assert_eq!(lines(b"a\n").count(), 1);
    }

    #[test]
    fn non_ascii_and_invalid_utf8() {
        let re = compile_pattern(r#"test\("([^"]*)""#).unwrap();
        assert_eq!(
            names("test(\"été ☃\", () => {})", r#"test\("([^"]*)""#),
            one("été ☃", 0)
        );
        let mut text = b"test(\"a\")\n".to_vec();
        text.extend_from_slice(b"test(\"\xff\")\n");
        text.extend_from_slice(b"test(\"c\")\n");
        let got: Vec<String> = scan(&text, &re)
            .symbols
            .into_iter()
            .map(|s| s.name)
            .collect();
        assert_eq!(got, vec!["a", "c"]);
    }

    #[test]
    fn group_one_must_participate_and_be_non_empty() {
        assert_eq!(names("func (", r"^func (Test\w+)?\("), vec![]);
        assert_eq!(names("a\nb\n", "^()"), vec![]);
        // Several matches on one line: group 1 of the first.
        assert_eq!(names("it(a) it(b)", r"it\((\w)\)"), one("a", 0));
    }

    #[test]
    fn long_lines_are_skipped_whole() {
        let long = format!("func TestLong(t) {}", "x".repeat(MAX_LINE_BYTES));
        assert_eq!(names(&long, GO), vec![]);
        let mib = "y".repeat(1024 * 1024);
        assert_eq!(names(&format!("{mib}\nfunc TestB(t)"), GO), one("TestB", 1));
    }

    #[test]
    fn matches_are_capped() {
        let text = "func TestX(t)\n".repeat(MAX_SYMBOLS + 5);
        let re = compile_pattern(GO).unwrap();
        let s = scan(text.as_bytes(), &re);
        assert_eq!(s.symbols.len(), MAX_SYMBOLS);
        assert!(s.truncated);
        let exact = "func TestX(t)\n".repeat(MAX_SYMBOLS);
        assert!(!scan(exact.as_bytes(), &re).truncated);
    }

    #[test]
    fn patterns_are_compiled_once_and_the_cache_is_bounded() {
        let a = compile_pattern(r"^unique_once_(\w+)").unwrap();
        let b = compile_pattern(r"^unique_once_(\w+)").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        for i in 0..PATTERN_CACHE_CAP * 2 {
            let re = compile_pattern(&format!("^evict{i}_(\\w+)")).unwrap();
            assert_eq!(scan(format!("evict{i}_n").as_bytes(), &re).symbols.len(), 1);
        }
        assert!(pattern_cache_len() <= PATTERN_CACHE_CAP);
    }

    #[test]
    fn pattern_refusals() {
        let err = compile_pattern("(unclosed").expect_err("invalid");
        assert!(
            format!("{err:#}").contains("Rust `regex` syntax"),
            "{err:#}"
        );
        let err = compile_pattern(r"^func Test\w+").expect_err("no group");
        assert!(format!("{err:#}").contains("no capture group"), "{err:#}");
        let err = compile_pattern(r"(\w{1000}){1000}").expect_err("oversized");
        assert!(format!("{err:#}").contains("compiling"), "{err:#}");
    }

    #[test]
    fn reads_only_capped_regular_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.go");
        std::fs::write(&file, "func TestA(t)\n").unwrap();
        match read_file_capped(&file).unwrap() {
            FileText::Text(t) => assert_eq!(t, b"func TestA(t)\n"),
            other => panic!("{other:?}"),
        }
        read_file_capped(dir.path()).expect_err("a directory");
        let big = dir.path().join("big");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(1024 * 1024 * 1024).unwrap();
        assert!(matches!(
            read_file_capped(&big).unwrap(),
            FileText::TooLarge { .. }
        ));
        let fifo = dir.path().join("fifo");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let err = read_file_capped(&fifo).expect_err("fifo");
        assert!(format!("{err:#}").contains("not a regular file"), "{err:#}");
    }
}
