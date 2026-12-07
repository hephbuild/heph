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
/// Output matches the template in the reference Go implementation.
pub fn generate_testmain(analysis: &Analysis) -> String {
    let mut out = String::new();

    out.push_str("// Code generated by Heph for test binary. DO NOT EDIT.\n");
    out.push_str("package main\n");
    out.push_str("import (\n");
    out.push_str("\t\"os\"\n");
    if analysis.test_main.is_some() {
        out.push_str("\t\"reflect\"\n");
    }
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

    // tests slice
    out.push_str("var tests = []testing.InternalTest{\n");
    for tf in &analysis.tests {
        out.push_str(&format!(
            "\t{{\"{}\" , {}.{}}},\n",
            tf.name, tf.package, tf.name
        ));
    }
    out.push_str("}\n");
    out.push('\n');

    // benchmarks slice
    out.push_str("var benchmarks = []testing.InternalBenchmark{\n");
    for tf in &analysis.benchmarks {
        out.push_str(&format!(
            "\t{{\"{}\" , {}.{}}},\n",
            tf.name, tf.package, tf.name
        ));
    }
    out.push_str("}\n");
    out.push('\n');

    // examples slice
    out.push_str("var examples = []testing.InternalExample{\n");
    for ex in &analysis.examples {
        out.push_str(&format!(
            "\t{{\"{}\" , {}.{}, {:?}, {}}},\n",
            ex.name, ex.package, ex.name, ex.output, ex.unordered
        ));
    }
    out.push_str("}\n");
    out.push('\n');

    // fuzz targets (Go ≥ 1.18)
    if analysis.is_go1_18 {
        out.push_str("var fuzzTargets = []testing.InternalFuzzTarget{\n");
        for tf in &analysis.fuzz_targets {
            out.push_str(&format!(
                "\t{{\"{}\" , {}.{}}},\n",
                tf.name, tf.package, tf.name
            ));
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
    out.push_str(&format!(
        "\thephCheckFilter({:?})\n",
        testmain_binary_name(analysis)
    ));
    if analysis.is_go1_18 {
        out.push_str(
            "\tm := testing.MainStart(testdeps.TestDeps{}, tests, benchmarks, fuzzTargets, examples)\n",
        );
    } else {
        out.push_str(
            "\tm := testing.MainStart(testdeps.TestDeps{}, tests, benchmarks, examples)\n",
        );
    }
    if let Some(tm) = &analysis.test_main {
        out.push_str(&format!("\t{}.{}(m)\n", tm.package, tm.name));
        out.push_str("\tos.Exit(int(reflect.ValueOf(m).Elem().FieldByName(\"exitCode\").Int()))\n");
    } else {
        out.push_str("\tos.Exit(m.Run())\n");
    }
    out.push_str("}\n");
    out.push('\n');

    // The no-match guard (D16): which names `-test.run` is matched against.
    // Benchmarks are left out: `-test.run` does not select them, and
    // `-test.bench` is matched against them by `hephMatchesBench`.
    out.push_str("func hephMatchesAny(deps testdeps.TestDeps, pat string) bool {\n");
    out.push_str("\tfor _, t := range tests {\n");
    out.push_str("\t\tif ok, _ := deps.MatchString(pat, t.Name); ok {\n\t\t\treturn true\n\t\t}\n");
    out.push_str("\t}\n");
    if analysis.is_go1_18 {
        out.push_str("\tfor _, f := range fuzzTargets {\n");
        out.push_str(
            "\t\tif ok, _ := deps.MatchString(pat, f.Name); ok {\n\t\t\treturn true\n\t\t}\n",
        );
        out.push_str("\t}\n");
    }
    out.push_str("\tfor _, e := range examples {\n");
    out.push_str("\t\tif ok, _ := deps.MatchString(pat, e.Name); ok {\n\t\t\treturn true\n\t\t}\n");
    out.push_str("\t}\n");
    out.push_str("\treturn false\n");
    out.push_str("}\n");
    out.push_str(RUN_GUARD_GO);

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

/// The part of D16's guard that does not depend on the analysis: reading
/// `-test.run` and `-test.bench` out of `os.Args`, splitting the pattern the
/// way `testing` does, and matching `-test.bench` against the benchmarks.
///
/// It runs before `testing.MainStart`, so before the `flag` package has parsed
/// anything, and uses only the testmain's existing imports (`os`, `testing`,
/// `testdeps`: the importcfg is `TESTMAIN_IMPORTS`).
///
/// Every doubt resolves to *no check*: the guard must never fail a run `go`
/// would have accepted, so where it cannot tell how `flag` will parse the
/// arguments (a flag it does not know, given without `=`, followed by more
/// arguments that could set the filter), it lets the run through unchecked.
///
/// - The flags end at `--` or at the first argument that is not a flag, as in
///   `flag`. A known `test.*` value flag takes the next argument as its value;
///   a known bool flag does not.
/// - The last `-test.run` and the last `-test.bench` win. An empty `-test.run`
///   matches everything; an empty `-test.bench` (`testing`'s default) runs no
///   benchmark, and counts as not given.
/// - `-test.run` given, and not exactly `^$`, is checked against the tests,
///   fuzz targets and examples (`heph: -test.run "<pattern>" matched no test
///   in …`), whatever `-test.bench` says: a `test_run` with `-test.bench .`
///   passed after `--` still fails when its test is gone, and still runs
///   its test in a package with no benchmark.
/// - `-test.run` exactly `^$` selects no test on purpose: that is bench mode
///   (`bench_run`'s `-test.run ^$ -test.bench ^(?:X)$`, `go test`'s
///   `-run ^$ -bench .`), and only then is a non-empty `-test.bench` checked,
///   against the benchmarks (`heph: -test.bench "<pattern>" matched no
///   benchmark in …`). So `-test.run ^$ -test.bench .` fails in a binary with
///   no benchmark, and `-test.bench` without `-test.run ^$` is never checked.
/// - `-test.list` or `-test.fuzz` set skips the check: the list and the fuzzer
///   pick their targets themselves.
/// - Either pattern is split like `testing`'s `splitRegexp`: on `|` and `/` outside
///   brackets and parentheses. Each element gets `testing`'s space-to-`_`
///   rewrite (its quoting of non-printable runes is left out: no identifier
///   holds one, so either form matches no top-level name).
/// - Only the first element of each alternative is matched, against top-level
///   names, as `testing` matches both tests and benchmarks: `TestA/sub`
///   passes when `TestA` exists, `BenchmarkA/sub` when `BenchmarkA` does,
///   whatever their sub-tests or sub-benchmarks.
/// - An element `MatchString` refuses skips the check, so `testing` reports
///   the invalid pattern itself.
const RUN_GUARD_GO: &str = r#"
// hephCheckFilter exits 1 when -test.run is given (and not ^$) and matches no
// test in this binary, or, in bench mode (-test.run ^$), when -test.bench
// matches no benchmark, so a stale filter cannot read as a pass.
func hephCheckFilter(binary string) {
	pattern, bench, ok := hephFilterPattern(os.Args[1:])
	if !ok {
		return
	}
	alts := hephSplitPattern(pattern)
	var deps testdeps.TestDeps
	for _, alt := range alts {
		for _, elem := range alt {
			if _, err := deps.MatchString(elem, "non-empty"); err != nil {
				return
			}
		}
	}
	matches := hephMatchesAny
	if bench {
		matches = hephMatchesBench
	}
	for _, alt := range alts {
		if matches(deps, alt[0]) {
			return
		}
	}
	flag, kind := "-test.run", "test"
	if bench {
		flag, kind = "-test.bench", "benchmark"
	}
	os.Stderr.WriteString("heph: " + flag + " \"" + pattern + "\" matched no " + kind +
		" in " + binary + "; heph inspect file <file> lists its " + kind + "s\n")
	os.Exit(1)
}

// hephMatchesBench reports whether pat matches a benchmark's top-level name.
func hephMatchesBench(deps testdeps.TestDeps, pat string) bool {
	for _, b := range benchmarks {
		if ok, _ := deps.MatchString(pat, b.Name); ok {
			return true
		}
	}
	return false
}

// hephFilterPattern returns the pattern the no-match check applies to, as
// the flag package will parse it from args: -test.run when given and not ^$
// (and false), else, in bench mode (-test.run ^$), a non-empty -test.bench
// (and true); and whether the check applies at all.
func hephFilterPattern(args []string) (string, bool, bool) {
	var run, bench, list, fuzz string
flags:
	for i := 0; i < len(args); i++ {
		a := args[i]
		if len(a) < 2 || a[0] != '-' {
			break
		}
		name := a[1:]
		if name[0] == '-' {
			name = name[1:]
			if name == "" {
				break
			}
		}
		value, hasValue := "", false
		for j := 0; j < len(name); j++ {
			if name[j] == '=' {
				name, value, hasValue = name[:j], name[j+1:], true
				break
			}
		}
		if !hasValue {
			switch hephFlagKind(name) {
			case 'b':
				continue
			case 'v':
				if i+1 < len(args) {
					i++
					value = args[i]
				}
			default:
				for _, rest := range args[i+1:] {
					if hephNamesFilterFlag(rest) {
						return "", false, false
					}
				}
				break flags
			}
		}
		switch name {
		case "test.run":
			run = value
		case "test.bench":
			bench = value
		case "test.list":
			list = value
		case "test.fuzz":
			fuzz = value
		}
	}
	switch {
	case list != "" || fuzz != "":
		return "", false, false
	case run != "" && run != "^$":
		return run, false, true
	case run == "^$" && bench != "":
		return bench, true, true
	default:
		return "", false, false
	}
}

// hephFlagKind is 'b' for a testing bool flag, 'v' for a testing flag that
// takes a value, and 0 for a flag it does not know.
func hephFlagKind(name string) byte {
	switch name {
	case "test.v", "test.short", "test.failfast", "test.benchmem",
		"test.paniconexit0", "test.fullpath", "test.fuzzworker":
		return 'b'
	case "test.run", "test.bench", "test.list", "test.skip", "test.count",
		"test.cpu", "test.parallel", "test.timeout", "test.benchtime",
		"test.shuffle", "test.fuzz", "test.fuzztime", "test.fuzzminimizetime",
		"test.fuzzcachedir", "test.coverprofile", "test.gocoverdir",
		"test.cpuprofile", "test.memprofile", "test.memprofilerate",
		"test.blockprofile", "test.blockprofilerate", "test.mutexprofile",
		"test.mutexprofilefraction", "test.trace", "test.outputdir",
		"test.testlogfile":
		return 'v'
	}
	return 0
}

// hephNamesFilterFlag reports whether arg sets a flag the check reads.
func hephNamesFilterFlag(arg string) bool {
	if len(arg) < 2 || arg[0] != '-' {
		return false
	}
	name := arg[1:]
	if name[0] == '-' {
		name = name[1:]
	}
	for j := 0; j < len(name); j++ {
		if name[j] == '=' {
			name = name[:j]
			break
		}
	}
	switch name {
	case "test.run", "test.bench", "test.list", "test.fuzz":
		return true
	}
	return false
}

// hephSplitPattern splits a -test.run or -test.bench pattern into its
// alternatives, each a list of per-level elements, as testing's splitRegexp
// does.
func hephSplitPattern(s string) [][]string {
	var alts [][]string
	var alt []string
	cs, cp := 0, 0
	for i := 0; i < len(s); {
		switch s[i] {
		case '[':
			cs++
		case ']':
			if cs--; cs < 0 {
				cs = 0
			}
		case '(':
			if cs == 0 {
				cp++
			}
		case ')':
			if cs == 0 {
				cp--
			}
		case '\\':
			i++
		case '/', '|':
			if cs == 0 && cp == 0 {
				alt = append(alt, hephRewrite(s[:i]))
				if s[i] == '|' {
					alts = append(alts, alt)
					alt = nil
				}
				s = s[i+1:]
				i = 0
				continue
			}
		}
		i++
	}
	return append(alts, append(alt, hephRewrite(s)))
}

// hephRewrite turns spaces into underscores, as testing does to a pattern.
func hephRewrite(s string) string {
	b := make([]rune, 0, len(s))
	for _, r := range s {
		if hephIsSpace(r) {
			r = '_'
		}
		b = append(b, r)
	}
	return string(b)
}

// hephIsSpace is testing's isSpace.
func hephIsSpace(r rune) bool {
	if r < 0x2000 {
		switch r {
		case '\t', '\n', '\v', '\f', '\r', ' ', 0x85, 0xA0, 0x1680:
			return true
		}
		return false
	}
	if r <= 0x200a {
		return true
	}
	switch r {
	case 0x2028, 0x2029, 0x202f, 0x205f, 0x3000:
		return true
	}
	return false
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
        let dir = tempfile::tempdir().unwrap();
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
        assert!(out.contains("os.Exit(m.Run())"));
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
        assert!(!out.contains("os.Exit(m.Run())"));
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

    /// D16's guard is in every testmain, called before `testing.MainStart`, and
    /// names the binary by its import path (`_test` for the external package
    /// alone), never a heph address.
    #[test]
    fn testmain_guards_a_run_filter_that_matches_nothing() {
        let [both, with_main, xtest_only, pre_118]: [Analysis; 4] =
            golden_analyses().try_into().expect("four golden analyses");

        for (analysis, binary) in [
            (&both, "example.com/pkg"),
            (&with_main, "example.com/pkg"),
            (&xtest_only, "example.com/pkg_test"),
            (&pre_118, "example.com/pkg"),
        ] {
            let out = generate_testmain(analysis);
            let call = format!("\thephCheckFilter({binary:?})\n");
            let call_at = out.find(&call).expect("the guard is called");
            let start_at = out.find("testing.MainStart(").expect("MainStart");
            assert!(call_at < start_at, "the guard runs before MainStart");
            // The message names the flag, its pattern, the binary and where
            // to look next, for either guard.
            assert!(out.contains("flag, kind := \"-test.run\", \"test\"\n"));
            assert!(out.contains("flag, kind = \"-test.bench\", \"benchmark\"\n"));
            assert!(out.contains(
                "\"heph: \" + flag + \" \\\"\" + pattern + \"\\\" matched no \" + kind +\n\
                 \t\t\" in \" + binary + \"; heph inspect file <file> lists its \" + kind + \"s\\n\""
            ));
            assert!(out.contains("os.Exit(1)"));
            assert!(out.contains("range tests"));
            assert!(out.contains("range examples"));
        }
        // Fuzz targets are matched only where the slice exists.
        assert!(generate_testmain(&both).contains("range fuzzTargets"));
        assert!(!generate_testmain(&pre_118).contains("fuzzTargets"));
    }

    /// The body of the generated Go function `name`, up to its closing brace.
    fn go_func<'a>(out: &'a str, name: &str) -> &'a str {
        let start = out
            .find(&format!("\nfunc {name}("))
            .unwrap_or_else(|| panic!("no func {name}"));
        let body = out.get(start..).expect("a char boundary");
        let end = body.find("\n}\n").expect("the func ends");
        body.get(..end).expect("a char boundary")
    }

    /// `-test.bench` is matched against the benchmarks, and `-test.run`
    /// against everything but: each flag against the names it selects.
    #[test]
    fn testmain_guards_a_bench_filter_that_matches_nothing() {
        let analyses = golden_analyses();
        let out = generate_testmain(analyses.first().expect("a golden analysis"));
        let bench = go_func(&out, "hephMatchesBench");
        assert!(bench.contains("range benchmarks"), "{bench}");
        let run = go_func(&out, "hephMatchesAny");
        assert!(!run.contains("range benchmarks"), "{run}");
        // `-test.run` is checked unless it is exactly `^$`; only then, in
        // the `-run ^$ -bench X` the bench families run, is `-test.bench`.
        let pattern = go_func(&out, "hephFilterPattern");
        assert!(
            pattern.contains("case run != \"\" && run != \"^$\":\n\t\treturn run, false, true"),
            "{pattern}"
        );
        assert!(
            pattern.contains("case run == \"^$\" && bench != \"\":\n\t\treturn bench, true, true"),
            "{pattern}"
        );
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
