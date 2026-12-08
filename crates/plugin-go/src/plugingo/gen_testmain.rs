/// Port of the Go `generate_test_main.go` reference implementation.
///
/// Parses Go test source files using a simple line-by-line approach (no full AST),
/// then generates the `testmain.go` bootstrap file that the Go test framework requires.
use anyhow::Context;
use std::io::{BufRead, BufReader};
use std::path::Path;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestFunc {
    pub package: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Example {
    pub package: String,
    pub name: String,
    pub output: String,
    pub unordered: bool,
}

/// Metadata extracted from test source files.
#[derive(Debug, Default)]
pub struct Analysis {
    pub tests: Vec<TestFunc>,
    pub benchmarks: Vec<TestFunc>,
    pub fuzz_targets: Vec<TestFunc>,
    pub examples: Vec<Example>,
    pub test_main: Option<TestFunc>,
    pub import_path: String,
    pub import_test: bool,
    pub import_xtest: bool,
    pub need_test: bool,
    pub need_xtest: bool,
    /// Always true for modern Go (≥1.18).
    pub is_go1_18: bool,
}

#[derive(Debug, Default)]
struct PartialAnalysis {
    tests: Vec<TestFunc>,
    benchmarks: Vec<TestFunc>,
    fuzz_targets: Vec<TestFunc>,
    // examples are omitted (require full AST)
    test_main: Option<TestFunc>,
    need_test: bool,
    need_xtest: bool,
}

/// Parse Go source for test functions using a line-by-line heuristic.
///
/// Matches lines that begin with `func ` at column 0 (no leading whitespace) and
/// inspects the function name and parameter type. Correctly ignores method
/// declarations (receiver between `func` and the name) and nested/indented funcs.
///
/// Streams lines from `reader` so file content never has to be held in full.
fn process_reader<R: BufRead>(pkg_label: &str, reader: R) -> std::io::Result<PartialAnalysis> {
    let mut result = PartialAnalysis::default();

    // Comment/raw-string state carried across lines: a `/* … */` block or a
    // backtick raw string can span multiple lines, and a `func Test…` sitting
    // inside either must NOT be scanned as a real test (the bug: a commented-out
    // `func TestDiblManual` at column 0 got pulled into testmain.go).
    let mut state = ScanState::default();
    for line in reader.lines() {
        let line = line?;
        let code = blank_comments(&line, &mut state);
        process_line(pkg_label, &code, &mut result);
    }

    let has_findings = !result.tests.is_empty()
        || !result.benchmarks.is_empty()
        || !result.fuzz_targets.is_empty()
        || result.test_main.is_some();
    if has_findings {
        match pkg_label {
            "_test" => result.need_test = true,
            "_xtest" => result.need_xtest = true,
            _ => {}
        }
    }
    Ok(result)
}

/// Multi-line scanner state: inside a `/* … */` block comment, or inside a
/// backtick raw string — both can span lines.
#[derive(Default)]
struct ScanState {
    in_block_comment: bool,
    in_raw_string: bool,
}

/// Return `line` with comment bytes blanked to spaces (column positions
/// preserved so the column-0 `func ` check still holds), tracking block-comment
/// and raw-string state across lines via `state`. Handles `//` line comments,
/// `/* … */` block comments, `"…"`/`'…'` (with `\` escapes) and backtick raw
/// strings so a `/*` or `func` *inside* a literal is not mistaken for code.
/// Go block comments do not nest. Operates on bytes; only ASCII delimiters are
/// inspected, non-ASCII bytes inside literals are preserved.
fn blank_comments(line: &str, state: &mut ScanState) -> String {
    // Bounds-checked accessor: blank one byte to a space if in range.
    fn blank(buf: &mut [u8], idx: usize) {
        if let Some(b) = buf.get_mut(idx) {
            *b = b' ';
        }
    }

    let mut out = line.as_bytes().to_vec();
    let mut i = 0;
    while let Some(&c) = out.get(i) {
        let next = out.get(i + 1).copied();
        if state.in_raw_string {
            // Raw-string content (and its closing backtick) is a literal, not
            // code — blank it so a `func Test…` on a line inside it is not scanned.
            if c == b'`' {
                state.in_raw_string = false;
            }
            blank(&mut out, i);
            i += 1;
        } else if state.in_block_comment {
            if c == b'*' && next == Some(b'/') {
                state.in_block_comment = false;
                blank(&mut out, i);
                blank(&mut out, i + 1);
                i += 2;
            } else {
                blank(&mut out, i);
                i += 1;
            }
        } else if c == b'/' && next == Some(b'/') {
            // Line comment: blank the rest of the line.
            for b in out.iter_mut().skip(i) {
                *b = b' ';
            }
            break;
        } else if c == b'/' && next == Some(b'*') {
            state.in_block_comment = true;
            blank(&mut out, i);
            blank(&mut out, i + 1);
            i += 2;
        } else if c == b'`' {
            state.in_raw_string = true;
            blank(&mut out, i);
            i += 1;
        } else if c == b'"' || c == b'\'' {
            // Interpreted string / rune: skip to the matching quote, honoring
            // `\` escapes. Go does not allow a newline inside these, so any
            // unterminated quote ends at the line break. Content is code (kept).
            let quote = c;
            i += 1;
            while let Some(&q) = out.get(i) {
                if q == b'\\' {
                    i += 2;
                    continue;
                }
                i += 1;
                if q == quote {
                    break;
                }
            }
        } else {
            i += 1;
        }
    }
    // Lossy is safe: only ASCII delimiter bytes were rewritten to spaces; any
    // multi-byte UTF-8 sequences inside literals were stepped over intact.
    String::from_utf8_lossy(&out).into_owned()
}

fn process_line(pkg_label: &str, line: &str, result: &mut PartialAnalysis) {
    let Some(rest) = line.strip_prefix("func ") else {
        return;
    };
    // Receiver check: `func (r *T) Name(` → skip (method)
    if rest.starts_with('(') {
        return;
    }
    let Some((name_raw, params)) = rest.split_once('(') else {
        return;
    };
    let name = name_raw.trim();
    if name.is_empty() {
        return;
    }
    let params = &format!("({}", params);

    if name == "TestMain" {
        if params_match_type(params, "M") {
            result.test_main = Some(TestFunc {
                name: name.to_string(),
                package: pkg_label.to_string(),
            });
        } else if params_match_type(params, "T") {
            result.tests.push(TestFunc {
                name: name.to_string(),
                package: pkg_label.to_string(),
            });
        }
        return;
    }

    if is_test_name(name, "Test") && params_match_type(params, "T") {
        result.tests.push(TestFunc {
            name: name.to_string(),
            package: pkg_label.to_string(),
        });
    } else if is_test_name(name, "Benchmark") && params_match_type(params, "B") {
        result.benchmarks.push(TestFunc {
            name: name.to_string(),
            package: pkg_label.to_string(),
        });
    } else if is_test_name(name, "Fuzz") && params_match_type(params, "F") {
        result.fuzz_targets.push(TestFunc {
            name: name.to_string(),
            package: pkg_label.to_string(),
        });
    }
}

/// Returns true if `name` looks like a test/benchmark/fuzz function with the given prefix.
///
/// Mirrors Go's heuristic: the character after the prefix (if any) must not be a lowercase letter.
fn is_test_name(name: &str, prefix: &str) -> bool {
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    if rest.is_empty() {
        return true; // bare "Test", "Benchmark", "Fuzz" are valid
    }
    // First character after prefix must not be lowercase.
    !rest.starts_with(|c: char| c.is_lowercase())
}

/// Returns true if the parameter list contains `*testing.T`, `*testing.B`, etc. for `type_char`.
///
/// We accept either `*T` or `*testing.T` (the import alias can vary, but we only care about
/// the selector name matching `type_char`).
fn params_match_type(params: &str, type_char: &str) -> bool {
    // params looks like `(t *testing.T)` or `(t *T)` or `(m *testing.M)` etc.
    // We just scan for `*T` or `*testing.T` anywhere inside.
    params.contains(&format!("*testing.{}", type_char))
        || params.contains(&format!("*{}", type_char))
}

/// Analyse a set of test files (streamed line-by-line) and produce a combined [`Analysis`].
///
/// `files` is a slice of `(prefix, rel_name)` where `prefix` is `"_test"` (internal) or
/// `"_xtest"` (external) and `rel_name` is the source file name relative to `base_dir`.
/// `base_dir` is where the engine staged the inputs (e.g. `sandbox_pkg_dir`) — it is used
/// only to locate files on disk and is never recorded in the returned `Analysis`, so
/// caching downstream of this output remains hermetic.
pub fn analyze_test_main(
    import_path: &str,
    base_dir: &Path,
    files: &[(&str, &str)],
) -> anyhow::Result<Analysis> {
    let mut analysis = Analysis {
        import_path: import_path.to_string(),
        is_go1_18: true, // always assume modern Go
        ..Default::default()
    };

    for (prefix, name) in files {
        match *prefix {
            "_test" => analysis.import_test = true,
            "_xtest" => analysis.import_xtest = true,
            other => anyhow::bail!("unknown package prefix: {:?}", other),
        }

        let f = std::fs::File::open(base_dir.join(name))
            .with_context(|| format!("open {prefix} source {name}"))?;
        let partial = process_reader(prefix, BufReader::new(f))
            .with_context(|| format!("read {prefix} source {name}"))?;

        analysis.tests.extend(partial.tests);
        analysis.benchmarks.extend(partial.benchmarks);
        analysis.fuzz_targets.extend(partial.fuzz_targets);

        if let Some(tm) = partial.test_main {
            anyhow::ensure!(
                analysis.test_main.is_none(),
                "multiple definitions of TestMain in {name}"
            );
            analysis.test_main = Some(tm);
        }

        analysis.need_test = analysis.need_test || partial.need_test;
        analysis.need_xtest = analysis.need_xtest || partial.need_xtest;
    }

    Ok(analysis)
}

/// Generate the `testmain.go` source text from an [`Analysis`].
///
/// Output follows the template in the reference Go implementation, plus
/// D16's no-match check: a run whose filter matched nothing exits 1 instead
/// of passing.
///
/// `testing` does the matching, and the check reads what it did afterwards.
/// Every entry of the `tests`, `examples` and `fuzzTargets` slices is wrapped
/// to set `hephRanTest` when `testing` calls it, every benchmark to set
/// `hephRanBench` (atomically: tests run in parallel, and the binary may be a
/// race build). Once the run is over, `hephExit` reads the flags as `testing`
/// parsed them; see [`POST_RUN_CHECK_GO`] for the rule.
///
/// With a `TestMain`, the check runs once it returns, on the code `m.Run()`
/// left in `testing.M`. A `TestMain` that calls `os.Exit(m.Run())` itself
/// exits before the check, so its package keeps Go's own behaviour: a filter
/// that matches nothing passes (an accepted gap).
pub fn generate_testmain(analysis: &Analysis) -> String {
    let mut out = String::new();

    out.push_str("// Code generated by Heph for test binary. DO NOT EDIT.\n");
    out.push_str("package main\n");
    out.push_str("import (\n");
    out.push_str("\t\"flag\"\n");
    out.push_str("\t\"os\"\n");
    if analysis.test_main.is_some() {
        out.push_str("\t\"reflect\"\n");
    }
    out.push_str("\t\"sync/atomic\"\n");
    out.push_str("\t\"testing\"\n");
    out.push_str("\t\"testing/internal/testdeps\"\n");
    if analysis.import_test {
        let alias = if analysis.need_test { "_test" } else { "_" };
        out.push_str(&format!("\t{} {:?}\n", alias, analysis.import_path));
    }
    if analysis.import_xtest {
        let alias = if analysis.need_xtest { "_xtest" } else { "_" };
        let xtest_path = format!("{}_test", analysis.import_path);
        out.push_str(&format!("\t{} {:?}\n", alias, xtest_path));
    }
    out.push_str(")\n");
    out.push('\n');

    // Each entry calls the user's function through a wrapper that marks the
    // run first: `{"TestA", func(t *testing.T) { hephMark(&hephRanTest); _test.TestA(t) }}`.
    let entry = |f: &TestFunc, param: &str, ran: &str, arg: &str| {
        format!(
            "\t{{\"{name}\", func({param}) {{ hephMark(&{ran}); {pkg}.{name}({arg}) }}}},\n",
            name = f.name,
            pkg = f.package,
        )
    };

    out.push_str("var tests = []testing.InternalTest{\n");
    for tf in &analysis.tests {
        out.push_str(&entry(tf, "t *testing.T", "hephRanTest", "t"));
    }
    out.push_str("}\n");
    out.push('\n');

    out.push_str("var benchmarks = []testing.InternalBenchmark{\n");
    for tf in &analysis.benchmarks {
        out.push_str(&entry(tf, "b *testing.B", "hephRanBench", "b"));
    }
    out.push_str("}\n");
    out.push('\n');

    out.push_str("var examples = []testing.InternalExample{\n");
    for ex in &analysis.examples {
        out.push_str(&format!(
            "\t{{\"{name}\", func() {{ hephMark(&hephRanTest); {pkg}.{name}() }}, {:?}, {}}},\n",
            ex.output,
            ex.unordered,
            name = ex.name,
            pkg = ex.package,
        ));
    }
    out.push_str("}\n");
    out.push('\n');

    // fuzz targets (Go ≥ 1.18)
    if analysis.is_go1_18 {
        out.push_str("var fuzzTargets = []testing.InternalFuzzTarget{\n");
        for tf in &analysis.fuzz_targets {
            out.push_str(&entry(tf, "f *testing.F", "hephRanTest", "f"));
        }
        out.push_str("}\n");
        out.push('\n');
    }

    // init
    out.push_str("func init() {\n");
    out.push_str(&format!(
        "\ttestdeps.ImportPath = {:?}\n",
        analysis.import_path
    ));
    out.push_str("}\n");
    out.push('\n');

    // main
    out.push_str("func main() {\n");
    if analysis.is_go1_18 {
        out.push_str(
            "\tm := testing.MainStart(testdeps.TestDeps{}, tests, benchmarks, fuzzTargets, examples)\n",
        );
    } else {
        out.push_str(
            "\tm := testing.MainStart(testdeps.TestDeps{}, tests, benchmarks, examples)\n",
        );
    }
    let binary = testmain_binary_name(analysis);
    if let Some(tm) = &analysis.test_main {
        out.push_str(&format!("\t{}.{}(m)\n", tm.package, tm.name));
        out.push_str(&format!(
            "\thephExit(int(reflect.ValueOf(m).Elem().FieldByName(\"exitCode\").Int()), {binary:?})\n"
        ));
    } else {
        out.push_str(&format!("\thephExit(m.Run(), {binary:?})\n"));
    }
    out.push_str("}\n");
    out.push_str(POST_RUN_CHECK_GO);

    out
}

/// What the no-match message names the test binary by: the package's import
/// path, with `_test` for a testmain that links only the external test package.
///
/// Not the heph address: the testmain is a cached output whose def hash covers
/// the package (`golist_origin_id` + mode), not the address that asked for it,
/// so an address baked into it would be served to every other address that
/// shares the def.
fn testmain_binary_name(analysis: &Analysis) -> String {
    if analysis.import_xtest && !analysis.import_test {
        format!("{}_test", analysis.import_path)
    } else {
        analysis.import_path.clone()
    }
}

/// D16's check, run once the tests have: what `hephExit` decides from the
/// marks the wrapped entries set and the flags as `testing` parsed them
/// (`flag.Lookup`, nil for a flag this Go's `testing` lacks, which reads as
/// unset). It applies only to a run that passed; a failed run keeps its code.
///
/// - `-test.list` or `-test.fuzz` set: no check, the list and the fuzzer pick
///   their targets themselves.
/// - `-test.skip` set: no check. A skip that removes every matched test would
///   otherwise read as a stale filter, and the message would lie.
/// - `-test.run` set and not exactly `^$`, and no test, example or fuzz
///   target ran: exit 1 (`heph: -test.run "<pattern>" matched no test in
///   …`), whatever `-test.bench` says. So `TestA/sub` passes when `TestA`
///   exists, since `testing` runs `TestA` to look for `sub`.
/// - `-test.run` exactly `^$` selects no test on purpose: that is bench mode
///   (`bench_run`'s `-test.run ^$ -test.bench ^(?:X)$`, `go test`'s `-run ^$
///   -bench .`). There a non-empty `-test.bench` under which no benchmark ran
///   exits 1 (`heph: -test.bench "<pattern>" matched no benchmark in …`).
///   `-test.bench` without `-test.run ^$` is never checked.
///
/// `testing` does the matching, so the check agrees with it by construction:
/// flag parsing, `--`, the last flag winning, the pattern's levels, and an
/// invalid pattern (which `testing` reports and exits on before the check).
const POST_RUN_CHECK_GO: &str = r#"
// hephRanTest and hephRanBench are set when testing calls a test, example or
// fuzz target, or a benchmark: hephExit reads them once the run is over.
var hephRanTest, hephRanBench int32

func hephMark(ran *int32) { atomic.StoreInt32(ran, 1) }

// hephExit exits with code, or with 1 when the run passed but the filter it
// was given matched nothing, so a stale filter cannot read as a pass.
func hephExit(code int, binary string) {
	if code == 0 && hephFlag("test.list") == "" && hephFlag("test.fuzz") == "" &&
		hephFlag("test.skip") == "" {
		run, bench := hephFlag("test.run"), hephFlag("test.bench")
		name, pattern, kind := "", "", ""
		switch {
		case run != "" && run != "^$" && atomic.LoadInt32(&hephRanTest) == 0:
			name, pattern, kind = "-test.run", run, "test"
		case run == "^$" && bench != "" && atomic.LoadInt32(&hephRanBench) == 0:
			name, pattern, kind = "-test.bench", bench, "benchmark"
		}
		if name != "" {
			os.Stderr.WriteString("heph: " + name + " \"" + pattern + "\" matched no " + kind +
				" in " + binary + "; heph inspect file <file> lists its " + kind + "s\n")
			code = 1
		}
	}
	os.Exit(code)
}

// hephFlag is the value testing parsed for the flag name, or "" when this
// Go's testing has no such flag.
func hephFlag(name string) string {
	if f := flag.Lookup(name); f != nil {
		return f.Value.String()
	}
	return ""
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_process_source_finds_test() {
        let source = "package pkg\n\nfunc TestFoo(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert_eq!(partial.tests.len(), 1);
        assert_eq!(partial.tests[0].name, "TestFoo");
        assert_eq!(partial.tests[0].package, "_test");
    }

    #[test]
    fn test_block_commented_func_is_ignored() {
        // Regression: a `func Test…` at column 0 inside a `/* … */` block comment
        // must not be scanned as a test (it produced an undefined reference in
        // the generated testmain.go).
        let source = "package pkg\n\n\
            /* for manual testing only\n\
            func TestDiblManual(tt *testing.T) {\n\
            \ttt.Fatal(\"\")\n\
            }\n\
            */\n\n\
            func TestReal(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        let names: Vec<&str> = partial.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["TestReal"], "commented func must be skipped");
    }

    #[test]
    fn test_line_commented_func_is_ignored() {
        let source =
            "package pkg\n\n// func TestNope(t *testing.T) {}\nfunc TestYes(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        let names: Vec<&str> = partial.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["TestYes"]);
    }

    #[test]
    fn test_trailing_line_comment_keeps_func() {
        let source = "package pkg\n\nfunc TestFoo(t *testing.T) { // a comment\n}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert_eq!(partial.tests.len(), 1);
        assert_eq!(partial.tests[0].name, "TestFoo");
    }

    #[test]
    fn test_block_comment_open_in_string_does_not_swallow_funcs() {
        // A `/*` inside a string literal must NOT start a block comment that
        // would hide the real test below it.
        let source =
            "package pkg\n\nvar s = \"/* not a comment\"\nfunc TestKept(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        let names: Vec<&str> = partial.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["TestKept"]);
    }

    #[test]
    fn test_func_inside_raw_string_is_ignored() {
        // A backtick raw string spanning lines with `func Test…` inside is not code.
        let source = "package pkg\n\nvar tmpl = `\nfunc TestInRawString(t *testing.T) {}\n`\nfunc TestReal(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        let names: Vec<&str> = partial.tests.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["TestReal"]);
    }

    #[test]
    fn test_process_source_ignores_testify_match() {
        // "Testify" starts with "Test" but next char is 'i' (lowercase) → skip
        let source = "package pkg\n\nfunc Testify(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert!(partial.tests.is_empty());
    }

    #[test]
    fn test_process_source_finds_benchmark() {
        let source = "package pkg\n\nfunc BenchmarkFoo(b *testing.B) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert_eq!(partial.benchmarks.len(), 1);
        assert_eq!(partial.benchmarks[0].name, "BenchmarkFoo");
    }

    #[test]
    fn test_process_source_finds_fuzz() {
        let source = "package pkg\n\nfunc FuzzFoo(f *testing.F) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert_eq!(partial.fuzz_targets.len(), 1);
        assert_eq!(partial.fuzz_targets[0].name, "FuzzFoo");
    }

    #[test]
    fn test_process_source_finds_test_main() {
        let source = "package pkg\n\nfunc TestMain(m *testing.M) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert!(partial.test_main.is_some());
        assert_eq!(partial.test_main.as_ref().unwrap().name, "TestMain");
    }

    #[test]
    fn test_process_source_method_ignored() {
        // Method with receiver should be skipped
        let source = "package pkg\n\nfunc (s *Suite) TestFoo(t *testing.T) {}\n";
        let partial = process_reader("_test", source.as_bytes()).unwrap();
        assert!(partial.tests.is_empty());
    }

    #[test]
    fn test_is_test_name_prefix_only() {
        assert!(is_test_name("Test", "Test"));
        assert!(is_test_name("Benchmark", "Benchmark"));
        assert!(is_test_name("Fuzz", "Fuzz"));
    }

    #[test]
    fn test_is_test_name_uppercase_suffix() {
        assert!(is_test_name("TestFoo", "Test"));
        assert!(is_test_name("TestHTTP", "Test"));
    }

    #[test]
    fn test_is_test_name_lowercase_suffix_rejected() {
        assert!(!is_test_name("Testify", "Test"));
        assert!(!is_test_name("Benchmarking", "Benchmark"));
    }

    #[test]
    fn test_analyze_test_main_empty() {
        let analysis = analyze_test_main("example.com/pkg", Path::new("/tmp"), &[]).unwrap();
        assert!(analysis.tests.is_empty());
        assert!(!analysis.import_test);
        assert!(!analysis.import_xtest);
    }

    #[test]
    fn test_analyze_test_main_streams_from_base_dir() {
        let dir = hcore::fsutil::tempdir().unwrap();
        let name = "pkg_test.go";
        std::fs::write(
            dir.path().join(name),
            "package pkg\n\nfunc TestAdd(t *testing.T) {}\n",
        )
        .unwrap();

        let files = vec![("_test", name)];
        let analysis = analyze_test_main("example.com/pkg", dir.path(), &files).unwrap();
        assert_eq!(analysis.tests.len(), 1);
        assert_eq!(analysis.tests[0].name, "TestAdd");
        assert!(analysis.import_test);
        assert!(analysis.need_test);
    }

    #[test]
    fn test_generate_testmain_basic() {
        let analysis = Analysis {
            import_path: "example.com/pkg".to_string(),
            import_test: true,
            need_test: true,
            is_go1_18: true,
            tests: vec![TestFunc {
                name: "TestFoo".to_string(),
                package: "_test".to_string(),
            }],
            ..Default::default()
        };
        let out = generate_testmain(&analysis);
        assert!(out.contains("package main"));
        assert!(out.contains("TestFoo"));
        assert!(out.contains("_test"));
        assert!(out.contains("\"example.com/pkg\""));
        assert!(out.contains("testdeps.ImportPath"));
        assert!(out.contains("hephExit(m.Run(), \"example.com/pkg\")"));
        assert!(out.contains("fuzzTargets")); // go1.18
    }

    #[test]
    fn test_generate_testmain_with_test_main_func() {
        let analysis = Analysis {
            import_path: "example.com/pkg".to_string(),
            import_test: true,
            need_test: true,
            is_go1_18: true,
            test_main: Some(TestFunc {
                name: "TestMain".to_string(),
                package: "_test".to_string(),
            }),
            ..Default::default()
        };
        let out = generate_testmain(&analysis);
        assert!(out.contains("reflect"));
        assert!(out.contains("_test.TestMain(m)"));
        assert!(out.contains("exitCode"));
        assert!(!out.contains("m.Run()"));
    }

    #[test]
    fn test_generate_testmain_no_go118() {
        let analysis = Analysis {
            import_path: "example.com/pkg".to_string(),
            import_test: true,
            need_test: true,
            is_go1_18: false,
            ..Default::default()
        };
        let out = generate_testmain(&analysis);
        assert!(!out.contains("fuzzTargets"));
        assert!(
            out.contains("testing.MainStart(testdeps.TestDeps{}, tests, benchmarks, examples)")
        );
    }

    fn func(package: &str, name: &str) -> TestFunc {
        TestFunc {
            package: package.to_string(),
            name: name.to_string(),
        }
    }

    /// The analyses the golden test renders: one per shape of the output.
    fn golden_analyses() -> Vec<Analysis> {
        vec![
            // Both test packages, every kind of entry.
            Analysis {
                tests: vec![func("_test", "TestA"), func("_xtest", "TestB")],
                benchmarks: vec![func("_test", "BenchmarkA")],
                fuzz_targets: vec![func("_xtest", "FuzzA")],
                examples: vec![Example {
                    package: "_xtest".to_string(),
                    name: "ExampleA".to_string(),
                    output: "a\n".to_string(),
                    unordered: false,
                }],
                import_path: "example.com/pkg".to_string(),
                import_test: true,
                import_xtest: true,
                need_test: true,
                need_xtest: true,
                is_go1_18: true,
                ..Default::default()
            },
            // A TestMain.
            Analysis {
                tests: vec![func("_test", "TestA")],
                test_main: Some(func("_test", "TestMain")),
                import_path: "example.com/pkg".to_string(),
                import_test: true,
                need_test: true,
                is_go1_18: true,
                ..Default::default()
            },
            // The external test package alone.
            Analysis {
                tests: vec![func("_xtest", "TestB")],
                import_path: "example.com/pkg".to_string(),
                import_xtest: true,
                need_xtest: true,
                is_go1_18: true,
                ..Default::default()
            },
            // Before Go 1.18, no fuzz targets.
            Analysis {
                tests: vec![func("_test", "TestA")],
                import_path: "example.com/pkg".to_string(),
                import_test: true,
                need_test: true,
                is_go1_18: false,
                ..Default::default()
            },
        ]
    }

    /// Every `GO_TESTMAIN_FORMAT_VERSION` that shipped, with the digest of
    /// what `golden_analyses` rendered under it (`golden_testmain_digest`).
    ///
    /// **Append-only.** A row is history: it is never edited or removed, and
    /// a bump appends `(new version, new digest)`. The current version is the
    /// last row and has exactly one digest.
    ///
    /// A version listed with more than one digest is **retired**: it shipped
    /// with different bytes under one key, so a cache can hold either, and
    /// no build may use that version again.
    ///
    /// The digests are of `golden_analyses` as it stands: changing that set
    /// moves every digest, so it is frozen; a new shape gets its own test.
    const SHIPPED_TESTMAIN_FORMATS: &[(u32, &[&str])] = &[
        // Comment/string-aware scanner, no no-match guard (master before D16).
        (1, &["b58f564a5d179f76"]),
        // Retired: shipped with more than one digest. D16's `-test.run` guard,
        // then the `-test.bench` guard changed the bytes without a bump.
        (2, &["559328466f420d53", "b635ed5bfc204601"]),
        // D16's guard covers `-test.run` and `-test.bench`, naming the pattern.
        (3, &["c0bdc9e063bb03cc"]),
        // D16's check runs after the run, on what `testing` called and parsed.
        (4, &["f86e28de2f1df56c"]),
    ];

    /// The xxh3 of every golden analysis's generated testmain, each prefixed
    /// with its length.
    fn golden_testmain_digest() -> String {
        let mut hasher = xxhash_rust::xxh3::Xxh3::new();
        for analysis in golden_analyses() {
            let out = generate_testmain(&analysis);
            hasher.update(&(out.len() as u64).to_le_bytes());
            hasher.update(out.as_bytes());
        }
        format!("{:016x}", hasher.digest())
    }

    /// `generate_testmain`'s output is pinned to `GO_TESTMAIN_FORMAT_VERSION`.
    ///
    /// The version is what keys the generated testmain (the def hash is
    /// otherwise the golist input and the mode), so output that changes
    /// without a bump is served stale from a cache, local or remote, that an
    /// older heph filled. The current version must be the last row of
    /// `SHIPPED_TESTMAIN_FORMATS` and its digest the one rendered now: a
    /// change to the output fails here until a bump appends a row.
    #[test]
    fn go_testmain_format_golden() {
        let version = crate::plugingo::driver_testmain::GO_TESTMAIN_FORMAT_VERSION;
        let digest = golden_testmain_digest();
        let bump = format!(
            "bump GO_TESTMAIN_FORMAT_VERSION and append a row ({}, [\"{digest}\"]) \
             to SHIPPED_TESTMAIN_FORMATS",
            version + 1
        );

        let Some(&(last, shipped)) = SHIPPED_TESTMAIN_FORMATS.last() else {
            panic!("SHIPPED_TESTMAIN_FORMATS is empty");
        };
        assert_eq!(
            version, last,
            "GO_TESTMAIN_FORMAT_VERSION is {version} but the last shipped version is \
             {last}: a version is only ever appended to SHIPPED_TESTMAIN_FORMATS, \
             never reused"
        );
        assert_eq!(
            shipped.len(),
            1,
            "GO_TESTMAIN_FORMAT_VERSION {version} is retired (it shipped with more \
             than one digest, {shipped:?}): {bump}"
        );
        assert_eq!(
            shipped[0], digest,
            "the generated testmain changed: version {version} shipped as {}, the \
             output now digests to {digest}; {bump}",
            shipped[0]
        );
    }

    /// The history only grows: versions strictly increase and every row
    /// records at least one digest, so a row cannot be rewritten into place
    /// or a version reused.
    #[test]
    fn shipped_testmain_formats_are_append_only() {
        for row in SHIPPED_TESTMAIN_FORMATS {
            assert!(!row.1.is_empty(), "version {} records no digest", row.0);
        }
        for pair in SHIPPED_TESTMAIN_FORMATS.windows(2) {
            let ((prev, _), (next, _)) = (pair[0], pair[1]);
            assert!(
                next > prev,
                "SHIPPED_TESTMAIN_FORMATS goes from version {prev} to {next}: versions \
                 strictly increase, and a row is appended, never inserted"
            );
        }
    }

    /// The entry lines of the generated slice `var <name> = []testing.…{`.
    fn slice_entries<'a>(out: &'a str, name: &str) -> Vec<&'a str> {
        let start = format!("var {name} = []testing.");
        out.lines()
            .skip_while(|l| !l.starts_with(&start))
            .skip(1)
            .take_while(|l| *l != "}")
            .collect()
    }

    /// D16's check knows what ran because every entry `testing` can call
    /// marks it first: tests, examples and fuzz targets `hephRanTest`,
    /// benchmarks `hephRanBench`, then the user's function with its argument.
    #[test]
    fn testmain_marks_every_entry_before_calling_it() {
        let analyses = golden_analyses();
        let both = analyses.first().expect("a golden analysis");
        let out = generate_testmain(both);
        for (slice, ran, want) in [
            (
                "tests",
                "hephRanTest",
                ["_test.TestA(t)", "_xtest.TestB(t)"].as_slice(),
            ),
            ("benchmarks", "hephRanBench", &["_test.BenchmarkA(b)"]),
            ("examples", "hephRanTest", &["_xtest.ExampleA()"]),
            ("fuzzTargets", "hephRanTest", &["_xtest.FuzzA(f)"]),
        ] {
            let entries = slice_entries(&out, slice);
            assert_eq!(entries.len(), want.len(), "{slice}: {entries:?}");
            for (entry, call) in entries.iter().zip(want) {
                let mark = entry
                    .find(&format!("hephMark(&{ran}); "))
                    .unwrap_or_else(|| panic!("{slice}: {entry} does not mark {ran}"));
                let called = entry
                    .find(call)
                    .unwrap_or_else(|| panic!("{slice}: {entry} does not call {call}"));
                assert!(mark < called, "{slice}: {entry} marks after the call");
            }
        }
        // The marks are atomic: parallel tests write them, and the binary may
        // be a race build.
        assert!(out.contains("func hephMark(ran *int32) { atomic.StoreInt32(ran, 1) }"));
    }

    /// The check runs after the run, on its code: `m.Run()`'s, or, with a
    /// `TestMain`, the code it left in `testing.M` once it returns. It names
    /// the binary by its import path (`_test` for the external package alone),
    /// never a heph address.
    #[test]
    fn testmain_checks_its_filter_after_the_run() {
        let [both, with_main, xtest_only, pre_118]: [Analysis; 4] =
            golden_analyses().try_into().expect("four golden analyses");
        for (analysis, code, binary) in [
            (&both, "m.Run()", "example.com/pkg"),
            (&xtest_only, "m.Run()", "example.com/pkg_test"),
            (&pre_118, "m.Run()", "example.com/pkg"),
            (
                &with_main,
                "int(reflect.ValueOf(m).Elem().FieldByName(\"exitCode\").Int())",
                "example.com/pkg",
            ),
        ] {
            let out = generate_testmain(analysis);
            let main = out
                .split("\nfunc main() {\n")
                .nth(1)
                .and_then(|rest| rest.split("\n}\n").next())
                .expect("a main func");
            let lines: Vec<&str> = main.lines().map(str::trim).collect();
            let start = lines
                .iter()
                .position(|l| l.starts_with("m := testing.MainStart("))
                .expect("MainStart");
            if analysis.test_main.is_some() {
                assert_eq!(lines.get(start + 1), Some(&"_test.TestMain(m)"), "{main}");
            }
            assert_eq!(
                lines.last(),
                Some(&format!("hephExit({code}, {binary:?})").as_str()),
                "the check is the last thing main does: {main}"
            );
            // The check reads the flags as `testing` parsed them.
            for flag in [
                "test.run",
                "test.bench",
                "test.list",
                "test.fuzz",
                "test.skip",
            ] {
                assert!(out.contains(&format!("hephFlag(\"{flag}\")")), "{flag}");
            }
        }
    }

    /// Every package the generated testmain imports is in the importcfg the
    /// provider gives its compile and link (`TESTMAIN_IMPORTS`), or the
    /// compile fails on a missing import.
    #[test]
    fn testmain_imports_are_in_the_importcfg() {
        for analysis in golden_analyses() {
            let out = generate_testmain(&analysis);
            let imports = out
                .split("import (\n")
                .nth(1)
                .and_then(|rest| rest.split("\n)\n").next())
                .expect("an import block");
            for line in imports.lines() {
                let mut words = line.split_whitespace();
                let (Some(first), second) = (words.next(), words.next()) else {
                    continue;
                };
                // `_test "example.com/pkg"` is the package under test.
                if second.is_some() {
                    continue;
                }
                let path = first.trim_matches('"');
                assert!(
                    crate::plugingo::provider::TESTMAIN_IMPORTS.contains(&path),
                    "the testmain imports {path}, which TESTMAIN_IMPORTS lacks"
                );
            }
        }
    }

    /// The names the attach pattern plugin-go declares for its test
    /// entrypoints ("What plugin-go declares") finds in `src`, line by line:
    /// an editor runs it per line, without multi-line mode.
    fn pattern_names(src: &str) -> Vec<String> {
        let re = regex::Regex::new(crate::plugingo::target_attached::GO_TEST_PATTERN)
            .expect("the attach pattern compiles");
        src.lines()
            .filter_map(|line| re.captures(line))
            .filter_map(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .collect()
    }

    /// The names the testmain generator's scan registers as tests or fuzz
    /// targets in `src` (what `-test.run` can select), in source order.
    fn scan_names(src: &str) -> Vec<String> {
        let partial = process_reader("_test", src.as_bytes()).expect("scan");
        let mut found: Vec<(usize, String)> = partial
            .tests
            .into_iter()
            .chain(partial.fuzz_targets)
            .map(|f| {
                let at = src
                    .find(&format!("func {}(", f.name))
                    .or_else(|| src.find(&format!("func {} (", f.name)))
                    .expect("a scanned name is in the source");
                (at, f.name)
            })
            .collect();
        found.sort();
        found.into_iter().map(|(_, name)| name).collect()
    }

    /// Where the two agree. Every documented divergence has its own test below.
    #[test]
    fn plugin_go_pattern_agrees_with_testmain_scan() {
        let corpus = r#"package pkg

import "testing"

func TestA(t *testing.T) {}
func Test(t *testing.T) {}
func Test_underscore(t *testing.T) {}
func Test1(t *testing.T) {}
func TestTabs(	t	*testing.T) {}
func TestSpaced( t *testing.T) {}
func TestBlank(_ *testing.T) {}
func TestTrailing(t *testing.T) { // a trailing comment
}
func TestMain(t *testing.T) {}
func FuzzA(f *testing.F) {}
func Fuzz(f *testing.F) {}

// Neither: not a test by name, type, position or kind.
func Testlower(t *testing.T) {}
func TestMainM(m *testing.M) {}
func helper(t *testing.T) {}
func BenchmarkA(b *testing.B) {}
func TestWithB(b *testing.B) {}
func (s *suite) TestMethod(t *testing.T) {}
	func TestIndented(t *testing.T) {}
// func TestLineCommented(t *testing.T) {}
/* func TestBlockOneLine(t *testing.T) {} */
var _ = "func TestInString(t *testing.T) {}"
"#;
        let scanned = scan_names(corpus);
        assert_eq!(
            scanned,
            [
                "TestA",
                "Test",
                "Test_underscore",
                "Test1",
                "TestTabs",
                "TestSpaced",
                "TestBlank",
                "TestTrailing",
                "TestMain",
                "FuzzA",
                "Fuzz",
            ],
            "the corpus is what the scan finds"
        );
        assert_eq!(pattern_names(corpus), scanned);
    }

    /// The bench families' pattern (D23) finds the benchmarks the scan
    /// registers, and nothing `-test.run` selects.
    #[test]
    fn plugin_go_bench_pattern_agrees_with_testmain_scan() {
        let corpus = r#"package pkg

import "testing"

func BenchmarkA(b *testing.B) {}
func Benchmark(b *testing.B) {}
func Benchmark_x(b *testing.B) {}
func Benchmark2( b *testing.B) {}

// Neither: not a benchmark by name, type or kind.
func Benchmarklower(b *testing.B) {}
func BenchmarkWithT(t *testing.T) {}
func TestA(t *testing.T) {}
func FuzzA(f *testing.F) {}
func (s *suite) BenchmarkMethod(b *testing.B) {}
"#;
        let partial = process_reader("_test", corpus.as_bytes()).expect("scan");
        let scanned: Vec<String> = partial.benchmarks.into_iter().map(|f| f.name).collect();
        assert_eq!(
            scanned,
            ["BenchmarkA", "Benchmark", "Benchmark_x", "Benchmark2"],
            "the corpus is what the scan finds"
        );
        let re = regex::Regex::new(crate::plugingo::target_attached::GO_BENCH_PATTERN)
            .expect("the bench pattern compiles");
        let matched: Vec<String> = corpus
            .lines()
            .filter_map(|line| re.captures(line))
            .filter_map(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .collect();
        assert_eq!(matched, scanned);
    }

    #[test]
    fn pattern_diverges_on_a_non_ascii_name() {
        // Go's rule (and the scan's) is "the rune after the prefix is not
        // lowercase"; the pattern only knows ASCII.
        let src = "func TestÉté(t *testing.T) {}\n";
        assert_eq!(scan_names(src), ["TestÉté"]);
        assert!(pattern_names(src).is_empty());
        // A lowercase non-ASCII rune is no test for either.
        let src = "func Testé(t *testing.T) {}\n";
        assert!(scan_names(src).is_empty());
        assert!(pattern_names(src).is_empty());
    }

    #[test]
    fn pattern_diverges_on_an_aliased_testing_import() {
        // `*T` without `testing.` (a dot import): the scan accepts any `*T`,
        // the pattern wants `*testing.T`.
        let src = "func TestDot(t *T) {}\n";
        assert_eq!(scan_names(src), ["TestDot"]);
        assert!(pattern_names(src).is_empty());
        // A named alias (`tt "testing"`) is missed by both: the scan never
        // puts it in the testmain, so no filter can select it either.
        let src = "func TestAlias(t *tt.T) {}\n";
        assert!(scan_names(src).is_empty());
        assert!(pattern_names(src).is_empty());
    }

    #[test]
    fn pattern_diverges_on_a_prefix_with_the_wrong_type() {
        // The pattern takes `T` or `F` for either prefix; the scan pairs
        // `Test` with `*testing.T` and `Fuzz` with `*testing.F`.
        for (src, name) in [
            ("func TestX(f *testing.F) {}\n", "TestX"),
            ("func FuzzX(t *testing.T) {}\n", "FuzzX"),
        ] {
            assert!(scan_names(src).is_empty(), "{src}");
            assert_eq!(pattern_names(src), [name], "{src}");
        }
    }

    #[test]
    fn pattern_diverges_on_testing_tb() {
        // `*testing.TB` is not a test signature for `go test` either; the scan
        // takes it (`*testing.T` is a prefix of it), the pattern does not.
        let src = "func TestTB(t *testing.TB) {}\n";
        assert_eq!(scan_names(src), ["TestTB"]);
        assert!(pattern_names(src).is_empty());
    }

    #[test]
    fn pattern_diverges_on_a_multi_line_signature() {
        // The parameter on its own line: missed by both (the scan sees no type
        // on the `func` line, the pattern no `)` after it), so never in the
        // testmain.
        let src = "func TestWrapped(\n\tt *testing.T,\n) {}\n";
        assert!(scan_names(src).is_empty());
        assert!(pattern_names(src).is_empty());
        // The opposite shape: the type on the `func` line, more after it.
        let src = "func TestTwoParams(t *testing.T,\n\tx int) {}\n";
        assert_eq!(scan_names(src), ["TestTwoParams"]);
        assert!(pattern_names(src).is_empty());
    }

    #[test]
    fn pattern_diverges_inside_a_multi_line_block_comment() {
        let src = "/*\nfunc TestCommented(t *testing.T) {}\n*/\n";
        assert!(scan_names(src).is_empty());
        assert_eq!(pattern_names(src), ["TestCommented"]);
    }

    #[test]
    fn pattern_diverges_inside_a_multi_line_raw_string() {
        let src = "var src = `\nfunc TestInRaw(t *testing.T) {}\n`\n";
        assert!(scan_names(src).is_empty());
        assert_eq!(pattern_names(src), ["TestInRaw"]);
    }

    #[test]
    fn pattern_diverges_on_an_unnamed_parameter_or_a_space_before_it() {
        // Both valid Go `go test` accepts and gofmt keeps (the unnamed
        // parameter) or rewrites (the space); the pattern wants `name *type`
        // right after the name.
        for (src, name) in [
            ("func TestUnnamed(*testing.T) {}\n", "TestUnnamed"),
            ("func TestSpace (t *testing.T) {}\n", "TestSpace"),
        ] {
            assert_eq!(scan_names(src), [name], "{src}");
            assert!(pattern_names(src).is_empty(), "{src}");
        }
    }
}
