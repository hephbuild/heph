//! The scan, its caches and the rows it places: the `Scan` table and the
//! cache rows of the spec's Tests.

use crate::rows::{Applied, At, EntryGlobs, EntryRow, Expanded, Row, ScanSkip, expand, sort_dedup};
use crate::scan::{
    FileSkip, MAX_LINE_BYTES, MAX_MATCHES, MAX_SCAN_BYTES, PatternFailure, Scan, ScanCounters,
    Scanner, ScannerConfig, set_key,
};
use crate::{AttachDecl, AttachEntry, AttachPattern};
use hmodel::htaddr::{ParamValueRule, parse_addr};
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;

const GO: &str = r"^func ((?:Test|Fuzz)(?:[A-Z0-9_]\w*)?)\(\s*\w+\s+\*testing\.[TF]\)";

fn entry(files: &[&str], pattern: Option<&str>, bind: &[(&str, &str)]) -> AttachEntry {
    AttachEntry::new(&AttachDecl {
        files: files.iter().map(|f| (*f).to_owned()).collect(),
        line: None,
        pattern: pattern.map(str::to_owned),
        bind: bind
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
    })
    .expect("a valid entry")
}

fn go_run() -> AttachEntry {
    entry(&["*_test.go"], Some(GO), &[("test", "^{symbol}$")])
}

async fn expand_with(
    scanner: &Scanner,
    bytes: &[u8],
    entries: &[AttachEntry],
) -> (Expanded, Arc<Scan>) {
    let applied: Vec<Applied<'_>> = entries
        .iter()
        .map(|entry| Applied {
            entry,
            file: "x_test.go",
        })
        .collect();
    let scan = scanner
        .scan(Arc::from(bytes), crate::rows::patterns(&applied))
        .await;
    (expand(&applied, Some(&scan)), scan)
}

/// `(line, symbol)` of each symbol row.
fn symbols(e: &Expanded) -> Vec<(u32, String)> {
    e.rows
        .iter()
        .filter_map(|r| match &r.at {
            At::Symbol { line, symbol, .. } => Some((*line, symbol.to_string())),
            At::File | At::Line { .. } => None,
        })
        .collect()
}

fn codes(e: &Expanded) -> Vec<&'static str> {
    e.skipped.iter().map(ScanSkip::code).collect()
}

fn go_lines(names: impl IntoIterator<Item = String>) -> String {
    let mut s = String::new();
    for n in names {
        writeln!(s, "func {n}(t *testing.T) {{}}").expect("write");
    }
    s
}

/// `scan_adversarial`: the spec's Scan table, one case per row.
#[tokio::test(flavor = "multi_thread")]
async fn scan_adversarial() {
    let scanner = Scanner::default();
    let go = [go_run()];
    let rows = |bytes: Vec<u8>| {
        let scanner = scanner.clone();
        let go = go.clone();
        async move { expand_with(&scanner, &bytes, &go).await }
    };

    // Rows.
    let (e, _) =
        rows(b"func TestCharge(t *testing.T) {\n}\nfunc Test(t *testing.T) {}\n".to_vec()).await;
    assert_eq!(symbols(&e), [(1, "TestCharge".into()), (3, "Test".into())]);
    assert_eq!(e.rows[0].bind[0].1.as_str(), "^TestCharge$");

    // No rows: a lowercase continuation, the wrong signature, TestMain, a method.
    let (e, _) = rows(
        b"func Testcharge(t *testing.T) {}\nfunc TestHelper(x int) {}\n\
          func TestMain(m *testing.M) {}\nfunc (s *S) TestX(t *testing.T) {}\n"
            .to_vec(),
    )
    .await;
    assert_eq!(e, Expanded::default());

    // CRLF: lines match and no capture holds the `\r`.
    let (e, scan) =
        rows(b"func TestA(t *testing.T) {\r\n}\r\nfunc TestB(t *testing.T) {}\r\n".to_vec()).await;
    assert_eq!(symbols(&e), [(1, "TestA".into()), (3, "TestB".into())]);
    assert_eq!(scan.lines, 3);
    let tail = [entry(&["*_test.go"], Some(r"^x (.*)$"), &[])];
    let (e, _) = expand_with(&scanner, b"x abc\r\n", &tail).await;
    assert_eq!(symbols(&e), [(1, "abc".into())]);
    // A lone `\r` is not a line break.
    let (e, scan) = expand_with(&scanner, b"x a\rb\nx c", &tail).await;
    assert_eq!(symbols(&e), [(1, "a\rb".into()), (2, "c".into())]);
    assert_eq!(scan.lines, 2);

    // A BOM before line 1.
    let (e, _) = rows(b"\xEF\xBB\xBFfunc TestA(t *testing.T) {}\n".to_vec()).await;
    assert_eq!(symbols(&e), [(1, "TestA".into())]);

    // An empty file; no trailing newline.
    let (e, scan) = rows(Vec::new()).await;
    assert_eq!((e, scan.lines), (Expanded::default(), 0));
    let (e, scan) = rows(b"package x\nfunc TestA(t *testing.T) {}".to_vec()).await;
    assert_eq!(symbols(&e), [(2, "TestA".into())]);
    assert_eq!(scan.lines, 2);

    // A 4,097-byte line is not matched; 4,096 is. A 5 MB single line.
    let at = |len: usize| {
        let mut line = b"func TestA(t *testing.T) {".to_vec();
        line.resize(len, b' ');
        line.extend_from_slice(b"\nfunc TestB(t *testing.T) {}\n");
        line
    };
    let (e, _) = rows(at(MAX_LINE_BYTES)).await;
    assert_eq!(symbols(&e), [(1, "TestA".into()), (2, "TestB".into())]);
    assert!(e.skipped.is_empty());
    let (e, _) = rows(at(MAX_LINE_BYTES + 1)).await;
    assert_eq!(symbols(&e), [(2, "TestB".into())]);
    assert_eq!(
        e.skipped,
        [ScanSkip::LineTooLong {
            lines: 1,
            first_line: 1
        }]
    );
    let (e, _) = rows(at(5_000_000)).await;
    assert_eq!(codes(&e), ["line_too_long"]);

    // An 8 MiB + 1 file: file rows still appear, pattern rows do not.
    let with_file = [entry(&["*_test.go"], None, &[]), go_run()];
    let mut big = go_lines(["TestA".into()]).into_bytes();
    big.resize(MAX_SCAN_BYTES + 1, b'\n');
    let (e, scan) = expand_with(&scanner, &big, &with_file).await;
    assert_eq!(
        scan.file,
        Some(FileSkip::TooLarge {
            size: (MAX_SCAN_BYTES + 1) as u64
        })
    );
    assert_eq!(
        e.rows.iter().map(|r| &r.at).collect::<Vec<_>>(),
        [&At::File]
    );
    assert_eq!(codes(&e), ["file_too_large"]);
    // Exactly 8 MiB is scanned.
    big.truncate(MAX_SCAN_BYTES);
    let (e, _) = expand_with(&scanner, &big, &with_file).await;
    assert_eq!(symbols(&e), [(1, "TestA".into())]);

    // A NUL in the first 8 KiB; one past it is text.
    let mut nul = go_lines(["TestA".into()]).into_bytes();
    nul.extend_from_slice(b"\0\n");
    let (e, _) = expand_with(&scanner, &nul, &with_file).await;
    assert_eq!(codes(&e), ["binary"]);
    assert_eq!(e.rows.len(), 1);
    let mut late = go_lines(["TestA".into()]).into_bytes();
    late.resize(8 * 1024, b'\n');
    late.extend_from_slice(b"\0\n");
    let (e, _) = rows(late).await;
    assert_eq!(symbols(&e), [(1, "TestA".into())]);

    // 10,001 matches.
    let many = go_lines((0..=MAX_MATCHES).map(|i| format!("Test{i}")));
    let (e, _) = rows(many.into_bytes()).await;
    assert_eq!(e.rows.len(), MAX_MATCHES);
    assert_eq!(
        e.skipped,
        [ScanSkip::MatchesTruncated {
            kept: MAX_MATCHES as u32
        }]
    );

    // A capture that is no param value.
    let bound = [entry(
        &["*_test.go"],
        Some(r"^x (.*)$"),
        &[("t", "{symbol}")],
    )];
    let (e, _) = expand_with(
        &scanner,
        "x a\"b\nx a\u{7}b\nx ${y}\nx -k\nx ok\n".as_bytes(),
        &bound,
    )
    .await;
    assert_eq!(symbols(&e), [(5, "ok".into())]);
    let unaddressable: Vec<_> = e
        .skipped
        .iter()
        .map(|s| match s {
            ScanSkip::ValueUnaddressable { line, rule, .. } => (*line, *rule),
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(
        unaddressable,
        [
            (Some(1), ParamValueRule::Quote),
            (Some(2), ParamValueRule::ControlOrFormat),
            (Some(3), ParamValueRule::TemplateOpen),
            (Some(4), ParamValueRule::LeadingDash),
        ]
    );

    // Non-ASCII: kept as UTF-8, numbered by lines.
    let (e, _) = rows(
        "// café\nfunc Test_café(t *testing.T) {}\n"
            .as_bytes()
            .to_vec(),
    )
    .await;
    assert_eq!(symbols(&e), [(2, "Test_café".into())]);

    // Invalid UTF-8 on one line skips that line only.
    let (e, scan) =
        rows(b"func TestA(t *testing.T) {} \xFF\nfunc TestB(t *testing.T) {}\n".to_vec()).await;
    assert_eq!(symbols(&e), [(2, "TestB".into())]);
    assert_eq!(scan.invalid_utf8_lines, 1);

    // Two entries with one pattern: one scan, rows for both.
    let counters = Arc::new(ScanCounters::default());
    let fresh = Scanner::new(ScannerConfig::default(), counters.clone());
    let twice = [go_run(), entry(&["*_test.go"], Some(GO), &[])];
    let (e, scan) = expand_with(&fresh, go_lines(["TestA".into()]).as_bytes(), &twice).await;
    assert_eq!(scan.patterns.len(), 1);
    assert_eq!(e.rows.iter().map(|r| r.entry).collect::<Vec<_>>(), [0, 1]);
    assert_eq!((counters.runs(), counters.compiles()), (1, 1));

    // `{symbols}` over 2,000 tests: one value under 64 KiB. Past 64 KiB the
    // file row is unaddressable, and the other entry's symbol rows stay.
    let file_run = [
        entry(&["*_test.go"], Some(GO), &[("test", "^(?:{symbols})$")]),
        go_run(),
    ];
    let (e, _) = expand_with(
        &scanner,
        go_lines((0..2001).map(|i| format!("Test{i:05}"))).as_bytes(),
        &file_run,
    )
    .await;
    let file_rows: Vec<&EntryRow> = e.rows.iter().filter(|r| r.at == At::File).collect();
    assert_eq!(file_rows.len(), 1);
    let value = file_rows[0].bind[0].1.as_str();
    assert!(
        value.len() < 64 * 1024 && value.starts_with("^(?:Test00000|Test00001|"),
        "{}",
        value.len()
    );
    assert_eq!(e.rows.len(), 2002);
    let (e, _) = expand_with(
        &scanner,
        go_lines((0..5000).map(|i| format!("TestALongerName{i:05}"))).as_bytes(),
        &file_run,
    )
    .await;
    assert!(e.rows.iter().all(|r| r.at != At::File));
    assert_eq!(e.rows.len(), 5000);
    assert!(matches!(
        e.skipped.as_slice(),
        [ScanSkip::ValueUnaddressable {
            entry: 0,
            line: None,
            rule: ParamValueRule::TooLong,
            ..
        }]
    ));

    // Two capture groups are refused at declaration; a pattern that compiles
    // over the size limit is skipped at scan.
    assert!(matches!(
        AttachPattern::new(r"^func (Test)(\w*)").map_err(|e| e.rule),
        Err(crate::PatternRule::TooManyCaptures(2))
    ));
    let huge = [entry(&["*_test.go"], Some(r"^(\w{1000})"), &[])];
    let (e, scan) = expand_with(&scanner, b"abc\n", &huge).await;
    assert_eq!(scan.patterns[0].failure, Some(PatternFailure::TooLarge));
    assert_eq!(codes(&e), ["pattern_too_large"]);
}

/// `bind_templates`, the application half: what a match binds, per form.
#[tokio::test(flavor = "multi_thread")]
async fn bind_templates() {
    let scanner = Scanner::default();
    let src =
        "it(\"rejects (expired) codes\")\nit(\"accepts codes\")\nit(\"rejects (expired) codes\")\n";
    let entries = [
        // `{file}` with no pattern: one file row.
        entry(&["*.ts"], None, &[("file", "{file}")]),
        // `{symbol}` and `|re`: one row per match.
        entry(
            &["*.ts"],
            Some(r#"^it\("([^"]+)"\)"#),
            &[("t", "{file}::{symbol|re}")],
        ),
        // `{symbols}`: one file row, deduplicated, in order.
        entry(
            &["*.ts"],
            Some(r#"^it\("([^"]+)"\)"#),
            &[("t", "{{{symbols|re}}}")],
        ),
        // No capture: rows, binding only `{file}`.
        entry(&["*.ts"], Some(r"^it\("), &[("f", "{file}")]),
    ];
    let applied: Vec<Applied<'_>> = entries
        .iter()
        .map(|entry| Applied {
            entry,
            file: "sub/cart.test.ts",
        })
        .collect();
    let scan = scanner
        .scan(Arc::from(src.as_bytes()), crate::rows::patterns(&applied))
        .await;
    let e = expand(&applied, Some(&scan));
    let got: Vec<(usize, Option<u32>, Vec<String>)> = e
        .rows
        .iter()
        .map(|r| {
            (
                r.entry,
                r.at.line(),
                r.bind
                    .iter()
                    .map(|(k, v)| format!("{k}={}", v.as_str()))
                    .collect(),
            )
        })
        .collect();
    let row = |entry, line, binds: &[&str]| {
        (
            entry,
            line,
            binds.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>(),
        )
    };
    assert_eq!(
        got,
        [
            row(0, None, &["file=sub/cart.test.ts"]),
            row(
                1,
                Some(1),
                &[r"t=sub/cart.test.ts::rejects \(expired\) codes"]
            ),
            row(1, Some(2), &["t=sub/cart.test.ts::accepts codes"]),
            row(
                1,
                Some(3),
                &[r"t=sub/cart.test.ts::rejects \(expired\) codes"]
            ),
            row(2, None, &[r"t={rejects \(expired\) codes|accepts codes}"]),
            row(3, Some(1), &["f=sub/cart.test.ts"]),
            row(3, Some(2), &["f=sub/cart.test.ts"]),
            row(3, Some(3), &["f=sub/cart.test.ts"]),
        ]
    );
    assert!(e.skipped.is_empty());
    // A pattern row with no capture shows the whole match.
    assert!(matches!(&e.rows[5].at, At::Symbol { symbol, .. } if &**symbol == "it("));

    // An empty capture binds nothing: unaddressable, and left out of `{symbols}`.
    let empty = [
        entry(&["*.ts"], Some(r"^t\((\w*)\)"), &[("t", "{symbol}")]),
        entry(&["*.ts"], Some(r"^t\((\w*)\)"), &[("t", "{symbols}")]),
    ];
    let applied: Vec<Applied<'_>> = empty
        .iter()
        .map(|entry| Applied {
            entry,
            file: "a.ts",
        })
        .collect();
    let scan = scanner
        .scan(
            Arc::from(&b"t()\nt(b)\n"[..]),
            crate::rows::patterns(&applied),
        )
        .await;
    let e = expand(&applied, Some(&scan));
    assert_eq!(
        e.rows
            .iter()
            .map(|r| (r.entry, r.at.line(), r.bind[0].1.as_str()))
            .collect::<Vec<_>>(),
        [(0, Some(2), "b"), (1, None, "b")]
    );
    assert!(matches!(
        e.skipped.as_slice(),
        [ScanSkip::ValueUnaddressable {
            entry: 0,
            line: Some(1),
            rule: ParamValueRule::Empty,
            ..
        }]
    ));
}

/// `ranges`: a symbol row runs to the line before its entry's next match, the
/// last to the end of the file; another entry's matches do not end it; a line
/// before the first match selects file rows only.
#[tokio::test(flavor = "multi_thread")]
async fn ranges() {
    let scanner = Scanner::default();
    let src = "package x\n\nfunc TestA(t *testing.T) {}\n// a\nfunc FuzzB(f *testing.F) {}\n\
               func helper() {}\nfunc TestC(t *testing.T) {}\n\n\n";
    let entries = [
        entry(&["*_test.go"], None, &[]),
        go_run(),
        entry(&["*_test.go"], Some(r"^func (helper)\("), &[]),
    ];
    let (e, _) = expand_with(&scanner, src.as_bytes(), &entries).await;
    let ranges: Vec<(usize, u32, u32)> = e
        .rows
        .iter()
        .filter_map(|r| match r.at {
            At::Symbol { line, end_line, .. } => Some((r.entry, line, end_line)),
            At::File | At::Line { .. } => None,
        })
        .collect();
    assert_eq!(ranges, [(1, 3, 4), (1, 5, 6), (1, 7, 9), (2, 6, 9)]);
    let at = |line| {
        e.rows
            .iter()
            .filter(|r| r.at.holds(line))
            .map(|r| (r.entry, r.at.line()))
            .collect::<Vec<_>>()
    };
    assert_eq!(at(1), [(0, None)]);
    assert_eq!(at(4), [(0, None), (1, Some(3))]);
    assert_eq!(at(6), [(0, None), (1, Some(5)), (2, Some(6))]);
    assert_eq!(at(9), [(0, None), (1, Some(7)), (2, Some(6))]);

    // A fixed line selects only its own line.
    let line = AttachEntry::new(&AttachDecl {
        files: vec!["x_test.go".into()],
        line: Some(4),
        ..AttachDecl::default()
    })
    .expect("ok");
    let e = expand(
        &[Applied {
            entry: &line,
            file: "x_test.go",
        }],
        None,
    );
    assert_eq!(e.rows[0].at, At::Line { line: 4 });
    assert!(e.rows[0].at.holds(4) && !e.rows[0].at.holds(5));
}

/// `scan_cache_keyed_by_content`.
#[tokio::test(flavor = "multi_thread")]
async fn scan_cache_keyed_by_content() {
    let counters = Arc::new(ScanCounters::default());
    let scanner = Scanner::new(ScannerConfig::default(), counters.clone());
    let p = AttachPattern::new(GO).expect("ok");
    let a = go_lines(["TestA".into()]);
    let b = go_lines(["TestB".into()]);
    let scan = |s: &str| scanner.scan(Arc::from(s.as_bytes()), [&p]);

    let first = scan(&a).await;
    assert!(Arc::ptr_eq(&first, &scan(&a).await), "the same bytes hit");
    assert_eq!(counters.runs(), 1);
    scan(&b).await;
    assert_eq!(counters.runs(), 2, "one changed byte misses");
    assert!(Arc::ptr_eq(&first, &scan(&a).await), "an undo hits");
    assert_eq!((counters.runs(), counters.requests()), (2, 4));

    // The pattern-set key is derived from the patterns' content.
    let key = |s: &[&str]| set_key(&s.iter().map(|s| Arc::from(*s)).collect::<Vec<_>>());
    assert_eq!(
        key(&["a", "b"]),
        key(&[String::from("a").as_str(), String::from("b").as_str()])
    );
    assert_ne!(key(&["ab"]), key(&["a", "b"]));
    assert_ne!(key(&["a"]), key(&["b"]));
    // Order and duplicates of the request do not matter.
    let q = AttachPattern::new(r"^x").expect("ok");
    scanner.scan(Arc::from(a.as_bytes()), [&q, &p]).await;
    scanner.scan(Arc::from(a.as_bytes()), [&p, &q, &p]).await;
    assert_eq!((counters.runs(), counters.set_compiles()), (3, 2));

    // The entry bound evicts files with no match ...
    for i in 0..5000 {
        scan(&format!("// {i}\n")).await;
    }
    assert!(scanner.cached_scans() <= 4096, "{}", scanner.cached_scans());
    // ... and the weight bound evicts heavy scans.
    for i in 0..40 {
        scan(&go_lines((0..MAX_MATCHES).map(|j| format!("Test{i}_{j}")))).await;
    }
    assert!(
        scanner.cached_weight() <= 16 * 1024 * 1024,
        "{}",
        scanner.cached_weight()
    );
    assert!(scanner.cached_scans() >= 1);
}

/// `scan_single_flight_off_loop`: two concurrent scans of one key run once,
/// on the blocking pool. The scan cache keeps nothing, so a single run means
/// the second waited on the first rather than hit the cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scan_single_flight_off_loop() {
    let counters = Arc::new(ScanCounters::default());
    let scanner = Scanner::new(
        ScannerConfig {
            scan_weight: 1,
            scan_entries: 1,
            ..ScannerConfig::default()
        },
        counters.clone(),
    );
    let p = AttachPattern::new(GO).expect("ok");
    // About 8 MiB of lines: the first scan takes long enough for the second
    // to find it in flight.
    let bytes: Arc<[u8]> =
        Arc::from(go_lines((0..200_000).map(|i| format!("TestCase{i:07}"))).into_bytes());
    assert!(bytes.len() <= MAX_SCAN_BYTES);
    let (x, y) = tokio::join!(
        scanner.scan(bytes.clone(), [&p]),
        scanner.scan(bytes.clone(), [&p])
    );
    assert!(Arc::ptr_eq(&x, &y));
    assert_eq!((counters.runs(), counters.runs_off_loop()), (1, 1));
    // Nothing was kept: a later scan runs again.
    scanner.scan(bytes, [&p]).await;
    assert_eq!((counters.runs(), counters.runs_off_loop()), (2, 2));
}

/// `pattern_cache_shared`: 5,000 identical patterns compile once; decode
/// validation does not compile.
#[tokio::test(flavor = "multi_thread")]
async fn pattern_cache_shared() {
    let counters = Arc::new(ScanCounters::default());
    let scanner = Scanner::new(ScannerConfig::default(), counters.clone());
    let patterns: Vec<AttachPattern> = (0..5000)
        .map(|_| AttachPattern::new(&String::from(GO)).expect("ok"))
        .collect();
    assert_eq!(counters.compiles(), 0, "validation compiles nothing");
    let src = go_lines(["TestA".into()]);
    let scan = scanner.scan(Arc::from(src.as_bytes()), &patterns).await;
    assert_eq!(scan.patterns.len(), 1);
    // Every package's file, each with its own copy of the string.
    for i in 0..100 {
        let p = AttachPattern::new(&String::from(GO)).expect("ok");
        scanner
            .scan(Arc::from(go_lines([format!("Test{i}")]).as_bytes()), [&p])
            .await;
    }
    assert_eq!((counters.compiles(), counters.set_compiles()), (1, 1));
    // Another set holding the pattern reuses its compiled regex.
    let other = AttachPattern::new(r"^func (main)\(").expect("ok");
    scanner
        .scan(Arc::from(src.as_bytes()), [&patterns[0], &other])
        .await;
    assert_eq!((counters.compiles(), counters.set_compiles()), (2, 2));
}

/// `regexset_over_limit_falls_back`: a union over 4 MiB scans pattern by
/// pattern, with the same rows.
#[tokio::test(flavor = "multi_thread")]
async fn regexset_over_limit_falls_back() {
    // Each compiles under 1 MiB; eight of them are over 4 MiB together.
    let entries: Vec<AttachEntry> = (0..8)
        .map(|i| {
            entry(
                &["*.txt"],
                Some(&format!(r"^{i}(\w{{16}})")),
                &[("t", "{symbol}")],
            )
        })
        .collect();
    let mut src = String::new();
    for line in 0..40 {
        writeln!(src, "{}abcdefghijklmnop", line % 9).expect("write");
    }
    let run = |config| {
        let entries = entries.clone();
        let src = src.clone();
        async move {
            let scanner = Scanner::new(config, Arc::default());
            let applied: Vec<Applied<'_>> = entries
                .iter()
                .map(|entry| Applied {
                    entry,
                    file: "a.txt",
                })
                .collect();
            let scan = scanner
                .scan(Arc::from(src.as_bytes()), crate::rows::patterns(&applied))
                .await;
            (scan.pattern_by_pattern, expand(&applied, Some(&scan)))
        }
    };
    let (fell_back, rows) = run(ScannerConfig::default()).await;
    let (one_set, expected) = run(ScannerConfig {
        set_size_limit: 64 * 1024 * 1024,
        ..ScannerConfig::default()
    })
    .await;
    assert!(fell_back && !one_set);
    assert_eq!(rows, expected);
    // Lines starting `8` match none of `0`..`7`.
    assert_eq!(rows.rows.len(), 40 - 4);
    assert!(rows.skipped.is_empty());
}

/// The compiled-pattern and compiled-set caches stay within their entry
/// bounds however many distinct patterns go through: the default's 64, and
/// a small configured bound.
#[test]
fn compiled_caches_are_bounded() {
    for (bound, config) in [
        (64, ScannerConfig::default()),
        (
            4,
            ScannerConfig {
                pattern_entries: 4,
                set_entries: 4,
                ..ScannerConfig::default()
            },
        ),
    ] {
        let scanner = Scanner::new(config, Arc::default());
        for i in 0..200 {
            let pattern: Arc<str> = Arc::from(format!("^p{i}$"));
            scanner.scan_sources(format!("p{i}\n").as_bytes(), &[pattern]);
            let (patterns, sets) = scanner.cached_compiled();
            assert!(patterns <= bound, "{patterns} patterns over {bound}");
            assert!(sets <= bound, "{sets} sets over {bound}");
        }
        let (patterns, sets) = scanner.cached_compiled();
        assert!(patterns > 0 && sets > 0, "nothing cached");
    }
}

/// `pattern_invalid`, the scan half: a pattern that fails to compile anyway is
/// skipped as `pattern_invalid`, and its entry's other rows are unaffected.
#[test]
fn pattern_invalid() {
    let counters = Arc::new(ScanCounters::default());
    let scanner = Scanner::new(ScannerConfig::default(), counters.clone());
    // Validation would refuse `(`; the scan must not trust that it did.
    let scan = scanner.scan_sources(b"(x\n", &[Arc::from("("), Arc::from(r"^\((x)")]);
    assert!(matches!(
        scan.patterns[0].failure,
        Some(PatternFailure::Invalid(_))
    ));
    assert_eq!(scan.matches.len(), 1);
    // The failure is cached with the pattern: no recompile.
    scanner.scan_sources(b"(y\n", &[Arc::from("(")]);
    assert_eq!(counters.compiles(), 2);

    // An entry whose pattern failed: a `pattern_invalid` skip, no rows; the
    // file row of another entry stays.
    let go = go_run();
    let file = entry(&["*_test.go"], None, &[]);
    let mut scan =
        (*scanner.scan_sources(b"func TestA(t *testing.T) {}\n", &[Arc::from(GO)])).clone();
    let mut info = scan.patterns.to_vec();
    info[0].failure = Some(PatternFailure::Invalid("boom".into()));
    scan.patterns = info.into();
    let e = expand(
        &[
            Applied {
                entry: &file,
                file: "x_test.go",
            },
            Applied {
                entry: &go,
                file: "x_test.go",
            },
        ],
        Some(&scan),
    );
    assert_eq!(
        e.rows.iter().map(|r| &r.at).collect::<Vec<_>>(),
        [&At::File]
    );
    assert_eq!(codes(&e), ["pattern_invalid"]);
}

fn row(addr: &str, at: At) -> Row {
    Row {
        addr: parse_addr(addr).expect(addr),
        title: "t".into(),
        doc: "".into(),
        at,
        argv: Vec::new(),
        cwd: PathBuf::new(),
        entrypoint: true,
        cached: false,
        endpoints: Vec::new(),
    }
}

/// `file_targets_sort_dedup`: rows sorted by `(line, addr)`, file rows first,
/// deduplicated by `(addr, line)`.
#[test]
fn file_targets_sort_dedup() {
    let sym = |line| At::Symbol {
        line,
        end_line: line,
        symbol: "S".into(),
    };
    let mut rows = vec![
        row("//p:b", sym(3)),
        row("//p:a@test=X", sym(3)),
        row("//p:a", At::File),
        row("//p:b", sym(3)),
        row("//p:a@test=X", At::Line { line: 3 }),
        row("//p:a", sym(1)),
        row("//p:a", At::File),
        row("//q:a", sym(1)),
        row("//p:a@test=A", sym(3)),
    ];
    sort_dedup(&mut rows);
    let got: Vec<(String, Option<u32>)> = rows
        .iter()
        .map(|r| (r.addr.format(), r.at.line()))
        .collect();
    let want = [
        ("//p:a", None),
        ("//p:a", Some(1)),
        ("//q:a", Some(1)),
        ("//p:a@test=A", Some(3)),
        ("//p:a@test=X", Some(3)),
        ("//p:b", Some(3)),
    ];
    assert_eq!(
        got,
        want.iter()
            .map(|(a, l)| (parse_addr(a).expect(a).format(), *l))
            .collect::<Vec<_>>()
    );
    // The first of a duplicate pair is kept.
    assert!(matches!(rows[4].at, At::Symbol { .. }));
}

/// `attach_wax_semantics`, compiled once: the resolver's [`EntryGlobs`] agrees
/// with [`AttachGlob::matches`](crate::AttachGlob::matches).
#[test]
fn attach_wax_semantics_compiled() {
    let globs = |files: &[&str]| EntryGlobs::new(&entry(files, None, &[])).expect("compiles");
    let go = globs(&["*_test.go"]);
    assert!(go.matches(Path::new("x_test.go")));
    assert!(!go.matches(Path::new("sub/x_test.go")));
    assert!(!go.matches(Path::new("X_TEST.GO")));
    let deep = globs(&["**/*_test.go", "main.go"]);
    assert!(deep.matches(Path::new("sub/nested_pkg/x_test.go")));
    assert!(deep.matches(Path::new("main.go")));
    assert!(!deep.matches(Path::new("sub/main.go")));
}

/// A whole-file skip is reported only when an entry asked for a scan.
#[test]
fn no_pattern_no_scan_skips() {
    let file = entry(&["*.go"], None, &[]);
    let skipped = Scan {
        file: Some(FileSkip::Binary),
        ..(*Scanner::default().scan_sources(b"\0", &[])).clone()
    };
    let e = expand(
        &[Applied {
            entry: &file,
            file: "a.go",
        }],
        Some(&skipped),
    );
    assert_eq!(e.rows.len(), 1);
    assert!(e.skipped.is_empty());
}
