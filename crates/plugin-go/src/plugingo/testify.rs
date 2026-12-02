//! testify suites, for the IDE companions' per-method buttons.
//!
//! A suite's methods (`func (s *FooSuite) TestX()`) are not test functions:
//! `go test` runs them through a runner, `func TestFoo(t *testing.T) {
//! suite.Run(t, new(FooSuite)) }`, and only `-test.run '^TestFoo$'
//! -testify.m '^TestX$'` runs one of them. So a button on a method needs its
//! suite's runner, which this module finds by reading the test binary's files.
//!
//! The scan is lexical and conservative: a suite gets a runner only when
//! exactly one test function in the binary passes it to `suite.Run` written
//! out as `new(S)`, `&S{…}` or `S{…}`, and that function runs no other suite.
//! A suite built by a helper or held in a variable, one run by two test
//! functions, every suite of a function that runs two, a dot-imported `suite`
//! and a suite of another package get no runner, and so no button. A method
//! promoted from an embedded suite is the embedded type's, and gets a button
//! only if that type has a runner of its own.

use regex::Regex;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

/// The package whose `Run` runs a suite. A test binary that does not import
/// it (`TestImports` / `XTestImports`) is never read.
pub(crate) const SUITE_IMPORT: &str = "github.com/stretchr/testify/suite";

/// One suite and the one test function that runs it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct SuiteRunner {
    /// The suite type's name, `FooSuite`.
    pub(crate) suite: String,
    /// The test function calling `suite.Run` with it, `TestFoo`.
    pub(crate) runner: String,
}

/// Whether a test binary's imports name testify's `suite`.
pub(crate) fn imports_suite(imports: &[String]) -> bool {
    imports.iter().any(|i| i == SUITE_IMPORT)
}

/// An import of [`SUITE_IMPORT`], alone (`import s "…"`) or as a line of an
/// import block; group 1 is the name it is imported under, if any. `None`
/// only if the literal failed to compile, which every test here would show.
static IMPORT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#"(?m)^[ \t]*(?:import[ \t]+)?(?:(\w+|\.)[ \t]+)?"github\.com/stretchr/testify/suite"[ \t]*;?[ \t]*$"#,
    )
    .ok()
});

/// A test function's header up to its body's `{`: group 1 is its name. The
/// name follows `go test`'s rule (`Testing` is not a test).
static RUNNER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?m)^func[ \t]+(Test(?:[\w&&\P{Ll}]\w*)?)[ \t]*\([ \t]*\w+[ \t]+\*[ \t]*testing\.T[ \t]*\)[ \t]*\{",
    )
    .ok()
});

/// `<q>.Run(<t>, new(S))`, `&S{…}` or `S{…}`, a generic suite's type
/// arguments allowed: group 1 is the qualifier `q`, checked against the
/// file's names for the import; group 2 or 3 is `S`.
static CALL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|[^\w.])(\w+)\s*\.\s*Run\s*\(\s*\w+\s*,\s*(?:new\s*\(\s*(\w+)\s*(?:\[[^\]]*\]\s*)?\)|&?\s*(\w+)\s*(?:\[[^\]]*\]\s*)?\{)",
    )
    .ok()
});

/// The suites a test binary's runners run, gathered one file at a time
/// ([`SuiteScan::add_file`]) so no file's text outlives its scan.
#[derive(Debug, Default)]
pub(crate) struct SuiteScan {
    /// Suite → the test functions passing it to `suite.Run`.
    runs: BTreeMap<String, BTreeSet<String>>,
}

impl SuiteScan {
    /// Record the `suite.Run` calls in one of the binary's files.
    pub(crate) fn add_file(&mut self, text: &str) {
        let (Some(import_re), Some(runner_re), Some(call_re)) =
            (IMPORT_RE.as_ref(), RUNNER_RE.as_ref(), CALL_RE.as_ref())
        else {
            return;
        };
        let (no_comments, code) = blank(text);
        let names: BTreeSet<&str> = import_re
            .captures_iter(&no_comments)
            .map(|c| c.get(1).map_or("suite", |m| m.as_str()))
            .filter(|n| *n != "_" && *n != ".")
            .collect();
        if names.is_empty() {
            return;
        }
        for header in runner_re.captures_iter(&code) {
            let (Some(name), Some(whole)) = (header.get(1), header.get(0)) else {
                continue;
            };
            let body = body_after(&code, whole.end());
            for c in call_re.captures_iter(body) {
                if !c.get(1).is_some_and(|q| names.contains(q.as_str())) {
                    continue;
                }
                if let Some(suite) = c.get(2).or_else(|| c.get(3)) {
                    self.runs
                        .entry(suite.as_str().to_string())
                        .or_default()
                        .insert(name.as_str().to_string());
                }
            }
        }
    }

    /// Each suite with exactly one runner that runs no other suite, sorted by
    /// suite. A suite run by two test functions is left out (which one a
    /// button should run is a guess), and so is every suite of a runner that
    /// runs two: `-testify.m` filters the methods of all of them, so a button
    /// on one would run the other's same-named methods too.
    pub(crate) fn finish(self) -> Vec<SuiteRunner> {
        let mut suites_of: BTreeMap<&str, usize> = BTreeMap::new();
        for runner in self.runs.values().flatten() {
            *suites_of.entry(runner.as_str()).or_default() += 1;
        }
        self.runs
            .iter()
            .filter_map(|(suite, rs)| {
                let mut it = rs.iter();
                match (it.next(), it.next()) {
                    (Some(runner), None) if suites_of.get(runner.as_str()) == Some(&1) => {
                        Some(SuiteRunner {
                            suite: suite.clone(),
                            runner: runner.clone(),
                        })
                    }
                    _ => None,
                }
            })
            .collect()
    }
}

/// The suites the test binary's `paths` run, read and scanned one at a time.
/// Any file that cannot be read, is over [`hannotations::MAX_SCAN_FILE_BYTES`]
/// or is not UTF-8 (not Go source) fails the whole scan: a runner in the
/// unread file could make a suite found elsewhere ambiguous.
pub(crate) fn scan_files(paths: &[std::path::PathBuf]) -> anyhow::Result<Vec<SuiteRunner>> {
    use anyhow::Context as _;
    let mut scan = SuiteScan::default();
    for p in paths {
        match hannotations::read_file_capped(p)? {
            hannotations::FileText::Text(bytes) => {
                let text = String::from_utf8(bytes)
                    .with_context(|| format!("{} is not UTF-8", p.display()))?;
                scan.add_file(&text);
            }
            hannotations::FileText::TooLarge { size, cap } => {
                anyhow::bail!("{} is {size} bytes, over the {cap}-byte cap", p.display())
            }
        }
    }
    Ok(scan.finish())
}

/// The text from `start` (just past a function's `{`) to its matching `}`,
/// or to the end of an unterminated body. `code` has comments and literals
/// blanked, so every brace in it is Go's.
fn body_after(code: &str, start: usize) -> &str {
    let rest = code.get(start..).unwrap_or_default();
    let mut depth = 1usize;
    for (i, b) in rest.bytes().enumerate() {
        match b {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return rest.get(..i).unwrap_or(rest);
                }
            }
            _ => {}
        }
    }
    rest
}

/// `text` with comments blanked, and with comments and the contents of
/// string and rune literals blanked. Blanking keeps every other byte (and
/// every newline) where it was; a blanked region starts and ends at an ASCII
/// delimiter, so both stay UTF-8.
fn blank(text: &str) -> (String, String) {
    #[derive(Clone, Copy)]
    enum St {
        Code,
        Line,
        Block,
        Str(u8),
    }
    let src = text.as_bytes();
    let mut no_comments = src.to_vec();
    let mut code = src.to_vec();
    let mut st = St::Code;
    let mut i = 0;
    let space = |v: &mut Vec<u8>, i: usize| {
        if let Some(b) = v.get_mut(i)
            && *b != b'\n'
        {
            *b = b' ';
        }
    };
    // How many bytes this step consumes, and whether they are a comment's
    // (blanked in both) or a literal's contents (blanked in `code`).
    while let Some(&b) = src.get(i) {
        let next = src.get(i + 1).copied();
        let (n, comment, literal) = match st {
            St::Code => match (b, next) {
                (b'/', Some(b'/')) => {
                    st = St::Line;
                    (2, true, false)
                }
                (b'/', Some(b'*')) => {
                    st = St::Block;
                    (2, true, false)
                }
                // The opening quote is kept.
                (b'"' | b'\'' | b'`', _) => {
                    st = St::Str(b);
                    (1, false, false)
                }
                _ => (1, false, false),
            },
            St::Line if b == b'\n' => {
                st = St::Code;
                (1, false, false)
            }
            St::Line => (1, true, false),
            St::Block if (b, next) == (b'*', Some(b'/')) => {
                st = St::Code;
                (2, true, false)
            }
            St::Block => (1, true, false),
            // The closing quote is kept; an interpreted literal cannot span
            // a line, so a newline ends an unterminated one.
            St::Str(q) if b == q || (b == b'\n' && q != b'`') => {
                st = St::Code;
                (1, false, false)
            }
            // An escape and the byte it escapes stay inside the literal.
            St::Str(q) if b == b'\\' && q != b'`' => (2, false, true),
            St::Str(_) => (1, false, true),
        };
        for j in i..i + n {
            if comment {
                space(&mut no_comments, j);
            }
            if comment || literal {
                space(&mut code, j);
            }
        }
        i += n;
    }
    (
        String::from_utf8(no_comments).unwrap_or_default(),
        String::from_utf8(code).unwrap_or_default(),
    )
}

/// The line pattern a suite's test methods match, for [`SuiteRunner::suite`]:
/// group 1 is the method's name, `{symbol}` in its button's args.
///
/// Pointer and value receivers, named or not, and a generic suite's type
/// parameters (`*S[T]`). Any method testify would run (`Test` prefix, so
/// `Testify` too); one that takes arguments matches as well, and testify
/// fails it when it runs.
pub(crate) fn method_pattern(suite: &str) -> String {
    format!(
        r"^func\s*\(\s*(?:\w+\s+)?\*?\s*{}(?:\[[^\]]*\])?\s*\)\s*(Test\w*)\s*\(",
        regex::escape(suite)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runners(files: &[&str]) -> Vec<(String, String)> {
        let mut scan = SuiteScan::default();
        for f in files {
            scan.add_file(f);
        }
        scan.finish()
            .into_iter()
            .map(|s| (s.suite, s.runner))
            .collect()
    }

    fn pair(s: &str, r: &str) -> (String, String) {
        (s.to_string(), r.to_string())
    }

    const IMPORT: &str =
        "package p\n\nimport (\n\t\"testing\"\n\n\t\"github.com/stretchr/testify/suite\"\n)\n\n";

    fn with_import(body: &str) -> String {
        format!("{IMPORT}{body}")
    }

    #[test]
    fn each_written_out_construction_names_its_suite() {
        for ctor in [
            "new(S)",
            "&S{}",
            "S{}",
            "&S{db: open()}",
            "new(S[int])",
            "&S[int]{}",
            "new( S )",
        ] {
            let f = with_import(&format!(
                "func TestR(t *testing.T) {{\n\tsuite.Run(t, {ctor})\n}}\n"
            ));
            assert_eq!(runners(&[&f]), [pair("S", "TestR")], "{ctor}");
        }
    }

    #[test]
    fn the_fixed_patterns_compile() {
        // A `None` here would make every scan find nothing, silently.
        assert!(IMPORT_RE.is_some(), "IMPORT_RE");
        assert!(RUNNER_RE.is_some(), "RUNNER_RE");
        assert!(CALL_RE.is_some(), "CALL_RE");
    }

    #[test]
    fn a_method_promoted_from_an_embedded_suite_gets_no_button_of_the_outer() {
        // `FooSuite` embeds `BaseSuite`; testify runs `TestShared` as a
        // `FooSuite` method, but its receiver is `BaseSuite`, which has no
        // runner: only `FooSuite`'s own method gets a button.
        let f = with_import(
            "type BaseSuite struct{ suite.Suite }\n\
             func (s *BaseSuite) TestShared() {}\n\
             type FooSuite struct{ BaseSuite }\n\
             func (s *FooSuite) TestOwn() {}\n\
             func TestFoo(t *testing.T) { suite.Run(t, new(FooSuite)) }\n",
        );
        assert_eq!(runners(&[&f]), [pair("FooSuite", "TestFoo")]);
        let re = hannotations::compile_pattern(&method_pattern("FooSuite")).expect("has group 1");
        let scan = hannotations::scan(f.as_bytes(), &re);
        let names: Vec<&str> = scan.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["TestOwn"]);
    }

    fn write(dir: &std::path::Path, name: &str, bytes: &[u8]) -> std::path::PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).expect("write");
        p
    }

    #[test]
    fn scan_files_reads_each_file_of_the_binary() {
        let dir = tempfile::tempdir().expect("tempdir");
        let paths = [
            write(
                dir.path(),
                "a_test.go",
                b"package p\nfunc (s *S) TestX() {}\n",
            ),
            write(
                dir.path(),
                "b_test.go",
                with_import("func TestR(t *testing.T) { suite.Run(t, new(S)) }\n").as_bytes(),
            ),
        ];
        let got = scan_files(&paths).expect("scans");
        assert_eq!(
            got,
            [SuiteRunner {
                suite: "S".to_string(),
                runner: "TestR".to_string()
            }]
        );
    }

    #[test]
    fn scan_files_fails_whole_on_a_file_it_cannot_scan() {
        let dir = tempfile::tempdir().expect("tempdir");
        let good = write(
            dir.path(),
            "good_test.go",
            with_import("func TestR(t *testing.T) { suite.Run(t, new(S)) }\n").as_bytes(),
        );
        let over_cap = dir.path().join("big_test.go");
        std::fs::File::create(&over_cap)
            .and_then(|f| f.set_len(hannotations::MAX_SCAN_FILE_BYTES + 1))
            .expect("sparse over-cap file");
        let not_utf8 = write(dir.path(), "latin1_test.go", b"package p\n// caf\xe9\n");
        let cases = [
            (
                "unreadable (gone since go list)",
                dir.path().join("gone_test.go"),
                "reading",
            ),
            ("over the cap", over_cap, "byte cap"),
            ("not UTF-8", not_utf8, "not UTF-8"),
        ];
        for (name, bad, want) in cases {
            // After the good file, so a partial result would show.
            let err = scan_files(&[good.clone(), bad]).expect_err(name);
            assert!(format!("{err:#}").contains(want), "{name}: {err:#}");
        }
    }

    /// (case, the binary's files, the (suite, runner) pairs it yields).
    type Case<'a> = (&'a str, &'a [&'a str], &'a [(&'a str, &'a str)]);

    #[test]
    fn adversarial_runner_table() {
        let cases: &[Case<'_>] = &[
            (
                "aliased suite import",
                &[
                    "package p\nimport (\n\t\"testing\"\n\tts \"github.com/stretchr/testify/suite\"\n)\nfunc TestR(t *testing.T) { ts.Run(t, new(S)) }\n",
                ],
                &[("S", "TestR")],
            ),
            (
                "aliased: the bare name is someone else's",
                &[
                    "package p\nimport ts \"github.com/stretchr/testify/suite\"\nfunc TestR(t *testing.T) { suite.Run(t, new(S)) }\n",
                ],
                &[],
            ),
            (
                "single-line import",
                &[
                    "package p\nimport \"github.com/stretchr/testify/suite\"\nfunc TestR(t *testing.T) { suite.Run(t, new(S)) }\n",
                ],
                &[("S", "TestR")],
            ),
            (
                "runner in another file of the binary",
                &[
                    "package p\nfunc (s *S) TestX() {}\n",
                    &with_import("func TestR(t *testing.T) { suite.Run(t, new(S)) }\n"),
                ],
                &[("S", "TestR")],
            ),
            (
                "two runners for one suite: ambiguous",
                &[&with_import(
                    "func TestR1(t *testing.T) { suite.Run(t, new(S)) }\nfunc TestR2(t *testing.T) { suite.Run(t, &S{}) }\n",
                )],
                &[],
            ),
            (
                "two runners for one suite, in two files: ambiguous",
                &[
                    &with_import("func TestR1(t *testing.T) { suite.Run(t, new(S)) }\n"),
                    &with_import("func TestR2(t *testing.T) { suite.Run(t, new(S)) }\n"),
                ],
                &[],
            ),
            (
                "one runner calling Run twice for a suite",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tsuite.Run(t, new(S))\n\tsuite.Run(t, &S{x: 1})\n}\n",
                )],
                &[("S", "TestR")],
            ),
            (
                "one runner running two suites: -testify.m would filter both",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tsuite.Run(t, new(A))\n\tsuite.Run(t, new(B))\n}\nfunc TestC(t *testing.T) { suite.Run(t, new(C)) }\n",
                )],
                &[("C", "TestC")],
            ),
            (
                "a runner running two suites, one also run elsewhere",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tsuite.Run(t, new(A))\n\tsuite.Run(t, new(B))\n}\nfunc TestQ(t *testing.T) { suite.Run(t, new(A)) }\n",
                )],
                &[],
            ),
            (
                "Run nested in t.Run",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tt.Run(\"s\", func(t *testing.T) {\n\t\tsuite.Run(t, new(S))\n\t})\n}\n",
                )],
                &[("S", "TestR")],
            ),
            (
                "Run in a loop",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tfor i := 0; i < 2; i++ {\n\t\tsuite.Run(t, &S{n: i})\n\t}\n}\n",
                )],
                &[("S", "TestR")],
            ),
            (
                "a helper-constructed suite",
                &[&with_import(
                    "func TestR(t *testing.T) { suite.Run(t, newS()) }\nfunc TestV(t *testing.T) {\n\ts := new(S)\n\tsuite.Run(t, s)\n}\n",
                )],
                &[],
            ),
            (
                "commented-out Run",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\t// suite.Run(t, new(S))\n\t/* suite.Run(t, new(T)) */\n}\n",
                )],
                &[],
            ),
            (
                "a Run inside a string",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tt.Log(\"suite.Run(t, new(S))\")\n\tt.Log(`suite.Run(t, new(T))`)\n}\n",
                )],
                &[],
            ),
            (
                "a commented-out import",
                &[
                    "package p\n// import \"github.com/stretchr/testify/suite\"\nfunc TestR(t *testing.T) { suite.Run(t, new(S)) }\n",
                ],
                &[],
            ),
            (
                "the *testing.T named otherwise",
                &[&with_import(
                    "func TestR(tt *testing.T) { suite.Run(tt, new(S)) }\n",
                )],
                &[("S", "TestR")],
            ),
            (
                "not a test function: lowercase after Test",
                &[&with_import(
                    "func Testify(t *testing.T) { suite.Run(t, new(S)) }\n",
                )],
                &[],
            ),
            (
                "not a test function: a helper taking *testing.T",
                &[&with_import(
                    "func runS(t *testing.T) { suite.Run(t, new(S)) }\n",
                )],
                &[],
            ),
            (
                "a suite of another package",
                &[&with_import(
                    "func TestR(t *testing.T) { suite.Run(t, new(other.S)) }\nfunc TestQ(t *testing.T) { suite.Run(t, &other.S{}) }\n",
                )],
                &[],
            ),
            (
                "a Run after the runner's body is not the runner's",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tif true {\n\t}\n}\n\nvar _ = func(t *testing.T) { suite.Run(t, new(S)) }\n",
                )],
                &[],
            ),
            (
                "a brace in a string does not end the body",
                &[&with_import(
                    "func TestR(t *testing.T) {\n\tt.Log(\"}\")\n\tsuite.Run(t, new(S))\n}\n",
                )],
                &[("S", "TestR")],
            ),
            (
                "a dot import: no qualifier to find",
                &[
                    "package p\nimport . \"github.com/stretchr/testify/suite\"\nfunc TestR(t *testing.T) { Run(t, new(S)) }\n",
                ],
                &[],
            ),
            (
                "assert, not suite",
                &[
                    "package p\nimport \"github.com/stretchr/testify/assert\"\nfunc TestR(t *testing.T) { suite.Run(t, new(S)) }\n",
                ],
                &[],
            ),
            (
                "two suites, sorted by suite",
                &[&with_import(
                    "func TestZ(t *testing.T) { suite.Run(t, new(B)) }\nfunc TestA(t *testing.T) { suite.Run(t, new(A)) }\n",
                )],
                &[("A", "TestA"), ("B", "TestZ")],
            ),
            (
                "non-ASCII names",
                &[&with_import(
                    "func TestÉtat(t *testing.T) { suite.Run(t, new(Été)) }\n",
                )],
                &[("Été", "TestÉtat")],
            ),
            ("empty file", &[""], &[]),
        ];
        for (name, files, want) in cases {
            let want: Vec<_> = want.iter().map(|(s, r)| pair(s, r)).collect();
            assert_eq!(runners(files), want, "{name}");
        }
    }

    #[test]
    fn imports_suite_needs_the_suite_package() {
        let s = |v: &[&str]| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();
        assert!(imports_suite(&s(&["testing", SUITE_IMPORT])));
        assert!(!imports_suite(&s(&[
            "testing",
            "github.com/stretchr/testify/assert",
            "github.com/stretchr/testify/require",
        ])));
        assert!(!imports_suite(&s(&["github.com/stretchr/testify/suite/x"])));
    }

    #[test]
    fn method_pattern_table() {
        let re = Regex::new(&method_pattern("S")).expect("pattern compiles");
        let cases: &[(&str, Option<&str>)] = &[
            ("func (s *S) TestX() {", Some("TestX")),
            ("func (s S) TestX() {", Some("TestX")),
            ("func (*S) TestX() {", Some("TestX")),
            ("func (S) TestX() {", Some("TestX")),
            ("func (s *S[T]) TestX() {", Some("TestX")),
            ("func (s *S[K, V]) TestX() {", Some("TestX")),
            // testify runs every `Test`-prefixed method, `Testify` included.
            ("func (s *S) Testify() {", Some("Testify")),
            // Matched; testify fails a test method that takes arguments.
            ("func (s *S) TestArgs(n int) {", Some("TestArgs")),
            ("func (s *SBase) TestX() {", None),
            ("func (s *XS) TestX() {", None),
            ("func (s *S) SetupTest() {", None),
            ("func (s *S) helper() {", None),
            ("func TestX(t *testing.T) {", None),
            ("// func (s *S) TestX() {", None),
            ("\tfunc (s *S) TestX() {", None),
        ];
        for (line, want) in cases {
            let got = re.captures(line).and_then(|c| c.get(1)).map(|m| m.as_str());
            assert_eq!(got, *want, "{line}");
        }
    }

    #[test]
    fn method_pattern_passes_the_scanners_compile() {
        let re = hannotations::compile_pattern(&method_pattern("Été")).expect("has group 1");
        let scan = hannotations::scan(b"func (s *\xC3\x89t\xC3\xA9) TestA() {}\n", &re);
        let names: Vec<&str> = scan.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["TestA"]);
    }

    #[test]
    fn blank_keeps_offsets_and_newlines() {
        let src = "a // c\n\"s{\" /* x\ny */ `r\n}` 'é' b";
        let (nc, code) = blank(src);
        assert_eq!(nc.len(), src.len());
        assert_eq!(code.len(), src.len());
        assert_eq!(nc.matches('\n').count(), src.matches('\n').count());
        assert_eq!(code.matches('\n').count(), src.matches('\n').count());
        assert!(!nc.contains("// c") && !nc.contains('x') && nc.contains("\"s{\""));
        assert!(!code.contains('{') && !code.contains('}') && !code.contains('é'));
        assert!(code.starts_with("a ") && code.ends_with(" b"));
    }
}
