//! What each Go target carries that `list` can report without `get`. Both
//! `list` and the spec builders read labels and driver names from here.
//!
//! `list` reports a target's labels, driver and `has_codegen` so a selector
//! can decide without resolving the spec. For every Go target, resolving means
//! running its package's `_golist` first. For `format` and `lint` it reports
//! only `has_copy`: whether they write anything depends on the package's files,
//! but they never write a copy. The engine trusts a listed No, and
//! `heph validate` holds every known field to the resolved spec and def. So a
//! spec builder never spells a label or a driver inline: it takes it from
//! here, and [`facts`] answers from the same constants.

use hplugin::provider::ListedFacts;

/// Every compile: `build_lib` and the test-augmented libraries.
pub(crate) const BUILD: &[&str] = &["go-build"];
/// The ordinary test runners, `test` and `xtest`.
pub(crate) const TEST: &[&str] = &["test", "go-test"];
/// The race runners. *Not* [`TEST`] on purpose: `label(test)` selects the
/// ordinary suite only, because a race build is several times slower.
pub(crate) const TEST_RACE: &[&str] = &["test-race", "go-test-race"];
/// The entrypoint families attached to a test binary's files (`test_run`,
/// `test_file`, `test_debug`, `bench_run`, and their `x` twins). Not
/// [`TEST`]: they are uncached and run in the caller's environment, so
/// `label(test)` must not reach them.
pub(crate) const TEST_ENTRYPOINT: &[&str] = &["test-entrypoint", "go-test-entrypoint"];
/// `test_gen`, which runs the tests to rewrite the files they own. Not
/// [`TEST`]: running the tests must not rewrite what they check. Not `codegen`
/// either: a repo's `label(codegen)` keeps meaning its own generators, and must
/// not start running tests.
pub(crate) const TEST_GEN: &[&str] = &["test-gen"];
/// The attach hint of every target attached to a test binary's files: a glob
/// over the names `go list` reports, which all end in `_test.go`.
pub(crate) const TEST_FILES_HINT: &[&str] = &["*_test.go"];
/// The lint fixer owns the plain labels, plus `fix`.
pub(crate) const LINT: &[&str] = &["go-lint", "lint", "fix"];
/// The read-only lint checker.
pub(crate) const LINT_CHECK: &[&str] = &["go-lint-check", "lint-check"];
/// The format fixer owns the plain labels, plus `fix`.
pub(crate) const FORMAT: &[&str] = &["go-format", "format", "fix"];
/// The read-only format checker.
pub(crate) const FORMAT_CHECK: &[&str] = &["go-format-check", "format-check"];

/// `_golist`.
pub(crate) const DRIVER_GOLIST: &str = "go.golist";
/// A first- or third-party library compile.
pub(crate) const DRIVER_COMPILE: &str = "go.compile";
/// A binary link or a test-binary link, in-process.
pub(crate) const DRIVER_LINK: &str = "go.link";
/// The stdlib build, and a test run with a `pre_run`.
pub(crate) const DRIVER_BASH: &str = "bash";
/// A test run without a `pre_run`: the test binary as a literal argv.
pub(crate) const DRIVER_EXEC: &str = "exec";
/// `lint`.
pub(crate) const DRIVER_LINT_FIX: &str = "go.lint_fix";
/// `lint-check`.
pub(crate) const DRIVER_LINT_GATE: &str = "go.lint_gate";
/// `lint-inspect` (never listed).
pub(crate) const DRIVER_LINT_INSPECT: &str = "go.lint_inspect";
/// `format`.
pub(crate) const DRIVER_FORMAT: &str = "go.format";
/// `format-check`.
pub(crate) const DRIVER_FORMAT_CHECK: &str = "go.format_check";

pub(crate) fn owned(labels: &[&str]) -> Vec<String> {
    labels.iter().map(|l| (*l).to_string()).collect()
}

/// What `list` knows about one listed name before any `_golist` has run.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ListContext {
    /// The package is the standard library's: `build_lib` is a `bash` build,
    /// not a `go_compile`.
    pub(crate) stdlib: bool,
    /// The driver of `test`/`xtest` and their race flavours under this
    /// package's state chain, or `None` when the chain's `test` state does not
    /// parse (the entry then takes the resolve-the-spec path).
    pub(crate) test_driver: Option<&'static str>,
    /// Whether the package gets the entrypoint families. Its `test` state must
    /// parse, and no runner may apply to its tests, neither the state's nor the
    /// plugin's, because an entrypoint refuses `runner`.
    pub(crate) entrypoint_families: bool,
}

/// The driver a test run gets: `bash` when the chain sets a `pre_run`, so its
/// lines run as shell first, `exec` otherwise.
pub(crate) fn test_driver(has_pre_run: bool) -> &'static str {
    if has_pre_run {
        DRIVER_BASH
    } else {
        DRIVER_EXEC
    }
}

/// The facts a target `list` emits under `name` will carry, if it resolves.
/// `bare` is whether the addr has no args: the bare `build` is a `group`
/// forwarding to a host variant, every `build@<variant>` a `go.link` link.
///
/// Only `race` changes a target's labels, and `list` never emits a `race=1`
/// addr: race mode is entered through the `test_race`/`xtest_race` names. A
/// name this table does not know lists with every field unknown, which the
/// engine resolves. Every known field is checked against the resolved spec and
/// def by `go_listed_facts_equal_spec_and_def`; a name it cannot reach
/// (`download`, only listed at a third-party module root) stays unknown.
pub(crate) fn facts(name: &str, bare: bool, cx: ListContext) -> ListedFacts {
    // The attach hint and whether the name is a family: only the test
    // runners are attached to files (`target_attached`), and only the
    // entrypoints are families.
    type Target<'a> = (&'a [&'a str], Option<&'a str>, Codegen);
    type Attached = (&'static [&'static str], bool);
    const NOT_ATTACHED: Attached = (&[], false);
    /// What a target writes back into the source tree.
    enum Codegen {
        No,
        /// Files in place, and never a copy.
        InPlace,
        /// Files in place or nothing, and never a copy.
        MaybeInPlace,
    }
    let ((labels, driver, codegen), (hint, family)): (Target<'_>, Attached) = match name {
        "_golist" => ((&[], Some(DRIVER_GOLIST), Codegen::No), NOT_ATTACHED),
        "build_lib" if cx.stdlib => ((BUILD, Some(DRIVER_BASH), Codegen::No), NOT_ATTACHED),
        "build_lib" => ((BUILD, Some(DRIVER_COMPILE), Codegen::No), NOT_ATTACHED),
        "build" if bare => (
            (&[], Some(hbuiltins::plugingroup::DRIVER_NAME), Codegen::No),
            NOT_ATTACHED,
        ),
        "build" | "build_test" | "build_xtest" => {
            ((&[], Some(DRIVER_LINK), Codegen::No), NOT_ATTACHED)
        }
        "test" | "xtest" => (
            (TEST, cx.test_driver, Codegen::No),
            (TEST_FILES_HINT, false),
        ),
        // A race run carries no meta: the lenses run the ordinary binary.
        "test_race" | "xtest_race" => ((TEST_RACE, cx.test_driver, Codegen::No), NOT_ATTACHED),
        // Always `bash`: it may run two binaries, whatever the `pre_run`.
        crate::plugingo::test_gen::TEST_GEN => (
            (TEST_GEN, Some(DRIVER_BASH), Codegen::InPlace),
            NOT_ATTACHED,
        ),
        // The entrypoint families, named in one place
        // (`target_attached::family`).
        name if crate::plugingo::target_attached::family(name).is_some() => (
            (TEST_ENTRYPOINT, cx.test_driver, Codegen::No),
            (TEST_FILES_HINT, true),
        ),
        // `format` and `lint` write the package's Go files in place, and only
        // `_golist` knows which files those are: codegen stays unknown.
        "lint" => (
            (LINT, Some(DRIVER_LINT_FIX), Codegen::MaybeInPlace),
            NOT_ATTACHED,
        ),
        "lint-check" => (
            (LINT_CHECK, Some(DRIVER_LINT_GATE), Codegen::No),
            NOT_ATTACHED,
        ),
        "format" => (
            (FORMAT, Some(DRIVER_FORMAT), Codegen::MaybeInPlace),
            NOT_ATTACHED,
        ),
        "format-check" => (
            (FORMAT_CHECK, Some(DRIVER_FORMAT_CHECK), Codegen::No),
            NOT_ATTACHED,
        ),
        _ => return ListedFacts::default(),
    };
    let mut facts = ListedFacts::default()
        .with_labels(labels.iter().copied())
        .with_attach_hint(hint.iter().copied())
        .with_family(family);
    if let Some(driver) = driver {
        facts = facts.with_driver(driver);
    }
    match codegen {
        Codegen::No => facts.with_has_codegen(false),
        Codegen::InPlace => facts.with_has_codegen(true).with_has_copy(false),
        Codegen::MaybeInPlace => facts.with_has_copy(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each name's facts, pinned. The only inputs to [`facts`] are the name,
    /// whether it is bare, and the [`ListContext`]. None is the host's
    /// `goos`/`goarch`, so this table is what every host lists.
    #[test]
    fn go_listed_facts_host_independent() {
        type Row = (
            &'static str,
            bool,
            bool,
            Option<&'static str>,
            Option<&'static [&'static str]>,
            Option<&'static str>,
            Option<bool>,
            &'static [&'static str],
            bool,
        );
        let none: &'static [&'static str] = &[];
        let hint = TEST_FILES_HINT;
        #[rustfmt::skip]
        let table: &[Row] = &[
            // name, bare, stdlib, test_driver => labels, driver, has_codegen, attach_hint, family
            ("_golist", true, false, None, Some(none), Some("go.golist"), Some(false), none, false),
            ("build_lib", true, false, None, Some(BUILD), Some("go.compile"), Some(false), none, false),
            ("build_lib", true, true, None, Some(BUILD), Some("bash"), Some(false), none, false),
            ("build", true, false, None, Some(none), Some("group"), Some(false), none, false),
            ("build", false, false, None, Some(none), Some("go.link"), Some(false), none, false),
            ("build_test", true, false, None, Some(none), Some("go.link"), Some(false), none, false),
            ("build_xtest", false, false, None, Some(none), Some("go.link"), Some(false), none, false),
            ("test", true, false, Some("exec"), Some(TEST), Some("exec"), Some(false), hint, false),
            ("test", false, false, Some("bash"), Some(TEST), Some("bash"), Some(false), hint, false),
            ("test", true, false, None, Some(TEST), None, Some(false), hint, false),
            ("xtest", true, false, Some("exec"), Some(TEST), Some("exec"), Some(false), hint, false),
            ("test_race", true, false, Some("exec"), Some(TEST_RACE), Some("exec"), Some(false), none, false),
            ("xtest_race", true, false, Some("bash"), Some(TEST_RACE), Some("bash"), Some(false), none, false),
            ("test_gen", true, false, Some("exec"), Some(TEST_GEN), Some("bash"), Some(true), none, false),
            ("test_gen", false, false, None, Some(TEST_GEN), Some("bash"), Some(true), none, false),
            ("test_run", false, false, Some("exec"), Some(TEST_ENTRYPOINT), Some("exec"), Some(false), hint, true),
            ("test_file", false, false, Some("bash"), Some(TEST_ENTRYPOINT), Some("bash"), Some(false), hint, true),
            ("xtest_run", false, false, Some("bash"), Some(TEST_ENTRYPOINT), Some("bash"), Some(false), hint, true),
            ("xtest_file", false, false, Some("exec"), Some(TEST_ENTRYPOINT), Some("exec"), Some(false), hint, true),
            ("test_debug", false, false, Some("exec"), Some(TEST_ENTRYPOINT), Some("exec"), Some(false), hint, true),
            ("xtest_debug", false, false, Some("bash"), Some(TEST_ENTRYPOINT), Some("bash"), Some(false), hint, true),
            ("bench_run", false, false, Some("exec"), Some(TEST_ENTRYPOINT), Some("exec"), Some(false), hint, true),
            ("xbench_run", false, false, Some("bash"), Some(TEST_ENTRYPOINT), Some("bash"), Some(false), hint, true),
            ("lint", true, false, None, Some(LINT), Some("go.lint_fix"), None, none, false),
            ("lint-check", true, false, None, Some(LINT_CHECK), Some("go.lint_gate"), Some(false), none, false),
            ("format", true, false, None, Some(FORMAT), Some("go.format"), None, none, false),
            ("format-check", true, false, None, Some(FORMAT_CHECK), Some("go.format_check"), Some(false), none, false),
            ("download", true, false, None, None, None, None, none, false),
        ];
        for &(name, bare, stdlib, test_driver, labels, driver, has_codegen, hint, family) in table {
            let got = facts(
                name,
                bare,
                ListContext {
                    stdlib,
                    test_driver,
                    entrypoint_families: true,
                },
            );
            let mut want = ListedFacts::default();
            if let Some(labels) = labels {
                want = want
                    .with_labels(labels.iter().copied())
                    .with_attach_hint(hint.iter().copied())
                    .with_family(family);
            }
            if let Some(driver) = driver {
                want = want.with_driver(driver);
            }
            if let Some(has_codegen) = has_codegen {
                want = want.with_has_codegen(has_codegen);
            }
            if matches!(name, "lint" | "format" | "test_gen") {
                want = want.with_has_copy(false);
            }
            assert_eq!(got, want, "{name} bare={bare} stdlib={stdlib}");
        }
    }
}
