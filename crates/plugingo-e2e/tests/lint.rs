#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use common::require_go;
use hcore::events::CacheOutcomeKind;
use plugin_go::plugingo;

// These lint with heph-govet built from this tree: they test the driver and the
// tool together. A pinned release is a different tool: it was against the
// release that `_lint-analyze` stayed green while every package importing the
// standard library failed with the shipped heph-govet ("no package vetx file for
// \"fmt\""), from the x/tools bump until the fix in #530.

/// A leaf package importing only the standard library, which heph never lints and
/// so has no facts for: unitchecker still needs a vetx file for `fmt` to type-check.
#[tokio::test]
async fn test_lint_package_importing_stdlib() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;

    let result = ws.run("//lib:_lint-analyze@v=host").await?;

    let paths = common::artifact_paths(&result);
    assert!(
        paths.iter().any(|p| p.ends_with("lint.facts")),
        "analyze must produce facts, got {paths:?}"
    );
    Ok(())
}

/// A dependent package: its dep's facts feed the analysis. A package that exports
/// no facts writes a **zero-byte** `lint.facts` (x/tools `Set.Encode` returns nil),
/// and consuming that must be a no-op, not a decode failure.
#[tokio::test]
async fn test_lint_consumes_a_deps_empty_facts() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;

    // cmd imports lib, so lib's facts are wired into cmd's analysis.
    let result = ws.run("//cmd:_lint-analyze@v=host").await?;

    let paths = common::artifact_paths(&result);
    assert!(
        paths.iter().any(|p| p.ends_with("lint.facts")),
        "analyze must produce facts, got {paths:?}"
    );
    Ok(())
}

/// `unsafe` is a pseudo-package: no archive, so `go list` never reports it as a lib
/// and it gets no `lib_*` dep group. unitchecker nonetheless resolves every import
/// through the cfg's ImportMap, so a package importing `unsafe` fails with
/// `could not import unsafe (can't resolve import "")` unless the driver maps it.
#[tokio::test]
async fn test_lint_package_importing_unsafe() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("lint_unsafe")?)?;

    let result = ws.run("//mem:_lint-analyze@v=host").await?;

    let paths = common::artifact_paths(&result);
    assert!(
        paths.iter().any(|p| p.ends_with("lint.facts")),
        "analyze must produce facts, got {paths:?}"
    );
    Ok(())
}

/// The bytes of the `lint-report.json` a result holds.
fn lint_report(result: &heph::engine::EResult) -> String {
    use heph::hartifactcontent::WalkEntryKind;
    let mut out = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            if let (true, WalkEntryKind::File { mut data, .. }) =
                (entry.path.ends_with("lint-report.json"), entry.kind)
            {
                std::io::Read::read_to_end(&mut data, &mut out).expect("read report");
            }
        }
    }
    String::from_utf8(out).expect("the report is utf8")
}

/// `addr`'s newest log, read whole, if it has one.
async fn newest_log(ws: &htestkit::Workspace, addr: &str) -> anyhow::Result<Option<String>> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let Some(log) = ws
        .engine
        .open_log(&addr, &heph::engine::LogOptions::default())
        .await?
    else {
        return Ok(None);
    };
    let mut out = String::new();
    std::io::Read::read_to_string(&mut log.reader()?, &mut out)?;
    Ok(Some(out))
}

/// golangci matches exclusion paths relative to the config file
/// (`run.relative-path-mode: cfg`), so an anchored rule names a module path.
/// heph stages the sources and the config into a sandbox; the rule must still
/// see `lib/lib.go`, not the sandbox's absolute path.
#[tokio::test]
async fn lint_exclusion_paths_are_relative_to_the_config() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    // `printf`: a `%d` verb fed a string.
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\
         \treturn fmt.Sprintf(\"hello, %d\", name)\n}\n",
    );
    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: standard\n  exclusions:\n    rules:\n\
         \x20     - path: '^lib/lib\\.go$'\n        linters: [govet]\n",
    );

    let analyze = ws.run("//lib:_lint-analyze@v=host").await?;
    let report = lint_report(&analyze);
    let json: serde_json::Value = serde_json::from_str(&report)?;
    // Report v2 is keyed by golangci linter name.
    let findings = &json["example.com/with_dep/lib"];
    assert!(
        findings.get("govet").is_none(),
        "the config-relative rule excludes govet's finding: {report}"
    );
    assert!(
        findings.get("staticcheck").is_some() && report.contains("SA5009: "),
        "the rule is scoped to govet, so staticcheck's finding stays: {report}"
    );
    // The excluded finding is a suppression record naming the rule (A17).
    let record = &json["heph:meta"]["suppressed"]["exclusion_rule"]["sample"][0];
    assert_eq!(record["linter"], "govet", "{report}");
    assert_eq!(record["by"], "linters.exclusions.rules[0]", "{report}");
    assert_eq!(record["at"], ".golangci.yml:6", "{report}");
    Ok(())
}

/// heph-govet's stdout is `lint-report.json`, an output the gate keys on — not
/// its log. Under the engine's `log_capture` the report is still the analyze's
/// output and never in its log; `lint-check` still fails on its findings; and a
/// fix moves the report, so the gate re-runs and passes rather than replaying
/// the failure.
#[tokio::test]
async fn lint_gate_keeps_its_report() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    // `printf`: a `%d` verb fed a string.
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\
         \treturn fmt.Sprintf(\"hello, %d\", name)\n}\n",
    );

    let analyze = ws.run("//lib:_lint-analyze@v=host").await?;
    let report = lint_report(&analyze);
    assert!(
        report.contains("printf"),
        "the report holds the finding: {report}"
    );
    let log = newest_log(&ws, "//lib:_lint-analyze@v=host").await?;
    assert!(
        !log.as_deref().unwrap_or_default().contains("posn"),
        "the report must never be the analyze's log: {log:?}"
    );

    let Err(err) = ws.run("//lib:lint-check").await else {
        panic!("the gate fails on the report's finding");
    };
    let msg = format!("{err:#}");
    // govet's printf and staticcheck's SA5009 share a line, and golangci's
    // `uniq-by-line` keeps the first issue of a line: govet's, as golangci reports.
    assert!(msg.contains("lint found 1 issue(s)"), "{msg}");
    assert!(
        msg.contains("lib/lib.go:6:29: printf: ") && msg.contains("(govet)"),
        "{msg}"
    );

    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\
         \treturn fmt.Sprintf(\"hello, %s\", name)\n}\n",
    );
    let fixed = lint_report(&*ws.run("//lib:_lint-analyze@v=host").await?);
    assert_ne!(fixed, report, "the fix moves the report");
    ws.run("//lib:lint-check")
        .await
        .expect("a clean report passes the gate");
    Ok(())
}

/// The bug report's reproducer (spec T10): a struct field holding a credential
/// path and a `fmt.Println`, which golangci-lint reports under `default: all`.
const T10_MAIN: &str = "package main\n\nimport \"fmt\"\n\ntype dialer struct {\n\
     \tTokenPath string\n}\n\nfunc main() {\n\td := dialer{\n\
     \t\tTokenPath: \"/var/run/secrets/token\", // gosec G101\n\t}\n\n\
     \tfmt.Println(d.TokenPath) // forbidigo\n}\n";

/// T10: under `default: all`, `lint-check` fails with gosec's G101 and
/// forbidigo, as `golangci-lint run` does on the same module.
#[tokio::test]
async fn lint_default_all_reports_gosec_and_forbidigo() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file("cmd/main.go", T10_MAIN);
    // `all`, minus contextcheck: heph-govet refuses it until its findings
    // are known to match golangci's, which analyzes every loaded package at
    // once (O18, D24). The toolchain and go.mod linters run on what the
    // provider stages (D15).
    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: all\n  disable:\n    - contextcheck\n",
    );

    let Err(err) = ws.run("//cmd:lint-check").await else {
        panic!("the gate fails on gosec's and forbidigo's findings");
    };
    let msg = format!("{err:#}");
    // What `golangci-lint run` reports on the reproducer, in heph's sort order.
    let expected = "lint found 3 issue(s):\n\
         cmd/main.go:1:1: package-comments: should have a package comment (revive)\n\
         cmd/main.go:10:7: G101: Potential hardcoded credentials (gosec)\n\
         cmd/main.go:14:2: use of `fmt.Println` forbidden by pattern \
         `^(fmt\\.Print(|f|ln)|print|println)$` (forbidigo)";
    assert!(findings_part(&msg, "cmd").ends_with(expected), "{msg}");
    Ok(())
}

/// `pkg`'s `lint-check` error message, or `None` when the gate passes.
async fn gate_message_whole(ws: &htestkit::Workspace, pkg: &str) -> Option<String> {
    ws.run(&format!("//{pkg}:lint-check"))
        .await
        .err()
        .map(|err| format!("{err:#}"))
}

/// `pkg`'s `lint-check` error message without its suppressed line, or `None`
/// when the gate passes. That line, `N finding(s) suppressed; run …`, ends a
/// failing gate's message when something was suppressed (A18).
async fn gate_message(ws: &htestkit::Workspace, pkg: &str) -> Option<String> {
    Some(findings_part(&gate_message_whole(ws, pkg).await?, pkg))
}

/// The line a failing gate's message ends with when `n` findings of `pkg`
/// were suppressed.
fn suppressed_line(n: u64, pkg: &str) -> String {
    let findings = if n == 1 { "finding" } else { "findings" };
    format!(
        "{n} {findings} suppressed; run `heph run //{pkg}:lint-inspect --cat-out --output text` \
         for why"
    )
}

/// `msg` without its suppressed line, when it has one.
fn findings_part(msg: &str, pkg: &str) -> String {
    let Some((head, last)) = msg.rsplit_once('\n') else {
        return msg.to_string();
    };
    let suppressed = last
        .split_once(' ')
        .and_then(|(n, _)| n.parse::<u64>().ok())
        .is_some_and(|n| n > 0 && last == suppressed_line(n, pkg));
    if suppressed {
        head.to_string()
    } else {
        msg.to_string()
    }
}

/// A `.golangci.yml` enabling exactly `linters`, with `run.tests` set.
fn only_linters(linters: &str, tests: bool) -> String {
    format!(
        "version: \"2\"\nrun:\n  tests: {tests}\nlinters:\n  default: none\n  enable: [{linters}]\n"
    )
}

/// A3: an unexported helper used only from a `_test.go` file is not `unused`,
/// because golangci-lint lints the package's test variant in place of its
/// plain one. With `run.tests: false` only the plain variant is linted, as
/// heph linted every package before A3, and the helper is `unused`.
#[tokio::test]
async fn lint_helper_used_only_by_tests_is_not_unused() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/helper.go",
        "package lib\n\nfunc helper() int { return 1 }\n",
    );
    ws.write_file(
        "lib/lib_test.go",
        "package lib\n\nimport \"testing\"\n\nfunc TestHelper(t *testing.T) {\n\
         \tif helper() != 1 {\n\t\tt.Fatal(\"helper\")\n\t}\n}\n",
    );

    ws.write_file(".golangci.yml", &only_linters("unused", true));
    let msg = gate_message(&ws, "lib").await;
    assert_eq!(msg, None, "the test variant uses the helper");

    ws.write_file(".golangci.yml", &only_linters("unused", false));
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.ends_with("lint found 1 issue(s):\nlib/helper.go:3:6: func helper is unused (unused)"),
        "without tests only the plain variant is linted: {msg}"
    );
    Ok(())
}

/// A3: a `//nolint` directive in a `_test.go` file is seen by the test
/// variant that lints that file, so nolintlint finds it used; one that
/// suppresses nothing is still reported.
#[tokio::test]
async fn lint_nolint_directive_in_a_test_file_is_used() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/fail.go",
        "package lib\n\nfunc fail() error { return nil }\n",
    );
    let test_file = |directive: &str| {
        format!(
            "package lib\n\nimport \"testing\"\n\nfunc TestFail(t *testing.T) {{\n\
             \tfail(){directive}\n\t_ = t\n}}\n"
        )
    };
    ws.write_file(".golangci.yml", &only_linters("errcheck, nolintlint", true));

    // No directive: the test file is linted, so errcheck reports the call.
    ws.write_file("lib/lib_test.go", &test_file(""));
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.contains("lib/lib_test.go:6:6: Error return value is not checked (errcheck)"),
        "{msg}"
    );

    // The directive suppresses it, and nolintlint finds it used.
    ws.write_file(
        "lib/lib_test.go",
        &test_file(" //nolint:errcheck // the test ignores it"),
    );
    let msg = gate_message(&ws, "lib").await;
    assert_eq!(msg, None, "the directive is used in the test variant");

    // A directive on a line errcheck has nothing to say about is unused.
    ws.write_file(
        "lib/lib_test.go",
        &test_file("\n\t_ = 1 //nolint:errcheck // nothing to suppress"),
    );
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.contains("directive `//nolint:errcheck // nothing to suppress` is unused for linter \"errcheck\" (nolintlint)"),
        "{msg}"
    );
    Ok(())
}

/// Every file a result holds, by file name, sorted.
fn output_files(result: &heph::engine::EResult) -> Vec<(String, Vec<u8>)> {
    use heph::hartifactcontent::WalkEntryKind;
    let mut files = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            if let WalkEntryKind::File { mut data, .. } = entry.kind {
                let mut out = Vec::new();
                std::io::Read::read_to_end(&mut data, &mut out).expect("read output");
                let name = entry.path.file_name().expect("a file name");
                files.push((name.to_string_lossy().into_owned(), out));
            }
        }
    }
    files.sort();
    files
}

/// A18: after a passing `lint-check`, `lint-inspect` reads the reports the
/// gate cached and executes nothing upstream. It has two outputs, read with
/// the generic output flags: `text` (`--cat-out --output text`, what a
/// failing gate names) and `json`, the document, which carries the same
/// text. The document names the config line that enabled each linter and
/// the `//nolint` directive that suppressed a finding, with its position. A
/// failing gate then names the suppressed count and the command.
#[tokio::test]
async fn lint_inspect_explains_a_passing_gate_from_its_cache() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/fail.go",
        "package lib\n\nfunc fail() error { return nil }\n",
    );
    ws.write_file(
        "lib/lib_test.go",
        "package lib\n\nimport \"testing\"\n\nfunc TestFail(t *testing.T) {\n\
         \tfail() //nolint:errcheck // the test ignores it\n\t_ = t\n}\n",
    );
    // `enable` is on line 6.
    ws.write_file(".golangci.yml", &only_linters("errcheck, nolintlint", true));
    assert_eq!(gate_message(&ws, "lib").await, None, "the gate passes");

    let outcomes = cache_outcomes(&ws, "//lib:lint-inspect").await?;
    let upstream_misses: Vec<_> = outcomes
        .iter()
        .filter(|(a, o)| !a.ends_with(":lint-inspect") && *o == CacheOutcomeKind::Miss)
        .collect();
    assert!(
        upstream_misses.is_empty(),
        "lint-inspect reads the gate's cached reports: {outcomes:#?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|(a, _)| a.starts_with("//lib:_lint-analyze")),
        "the reports are its inputs: {outcomes:#?}"
    );

    // `--output json` / `--output text`: each group is its one file.
    let json = output_files(&*ws.run_addr_outputs("//lib:lint-inspect", &["json"]).await?);
    let [(json_name, json)] = &json[..] else {
        panic!("one file in the json output: {json:?}")
    };
    assert_eq!(json_name, "lint-inspect.json");
    let doc: serde_json::Value = serde_json::from_slice(json)?;
    let text = output_files(&*ws.run_addr_outputs("//lib:lint-inspect", &["text"]).await?);
    let [(text_name, text_bytes)] = &text[..] else {
        panic!("one file in the text output: {text:?}")
    };
    assert_eq!(text_name, "lint-inspect.txt");
    assert_eq!(
        std::str::from_utf8(text_bytes)?,
        doc["text"].as_str().expect("a text string"),
        "the text output is the document's rendering"
    );
    // Every output (a plain `--cat-out`): both files, nothing else.
    let all: Vec<String> = output_files(&*ws.run("//lib:lint-inspect").await?)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    assert_eq!(all, ["lint-inspect.json", "lint-inspect.txt"]);
    let shown = serde_json::to_string_pretty(&doc)?;
    assert_eq!(doc["schema"], 1, "{shown}");
    assert_eq!(doc["config"], ".golangci.yml", "{shown}");
    assert_eq!(doc["default"], "none", "{shown}");
    for name in ["errcheck", "nolintlint"] {
        let linter = doc["linters"]
            .as_array()
            .and_then(|ls| ls.iter().find(|l| l["name"] == name))
            .unwrap_or_else(|| panic!("{name} is enabled: {shown}"));
        assert_eq!(linter["at"], ".golangci.yml:6", "{shown}");
    }
    let nolint = &doc["suppressed"]["nolint"];
    // The test variant of every build sees the directive: one suppression.
    assert_eq!(nolint["count"], 1, "{shown}");
    assert!(nolint.get("omitted").is_none(), "{shown}");
    let record = &nolint["sample"][0];
    assert_eq!(record["linter"], "errcheck", "{shown}");
    assert!(
        record["posn"]
            .as_str()
            .is_some_and(|p| p.starts_with("lib/lib_test.go:6:")),
        "{shown}"
    );
    assert!(
        record["by"]
            .as_str()
            .is_some_and(|b| b.starts_with("//nolint:errcheck")),
        "{shown}"
    );
    assert_eq!(record["at"], "lib/lib_test.go:6", "{shown}");

    let text = doc["text"].as_str().expect("a text string");
    for want in [
        "config: .golangci.yml (version 2)",
        "linters.enable at .golangci.yml:6",
        "suppressed: 1\n",
        "  nolint: 1\n",
        "by //nolint:errcheck",
        "at lib/lib_test.go:6",
    ] {
        assert!(text.contains(want), "{want:?} not in:\n{text}");
    }

    // An unsuppressed finding fails the gate, which counts the suppressed
    // one and names the command.
    ws.write_file(
        "lib/fail.go",
        "package lib\n\nfunc fail() error { return nil }\n\nfunc use() { fail() }\n",
    );
    let msg = gate_message_whole(&ws, "lib")
        .await
        .expect("the unchecked call fails the gate");
    assert!(
        msg.ends_with(&format!("\n{}", suppressed_line(1, "lib"))),
        "{msg}"
    );
    Ok(())
}

/// A3: an external test package (`package lib_test`) is linted as its own
/// package, and its findings fail the gate; `run.tests: false` drops it.
#[tokio::test]
async fn lint_reports_an_external_test_package() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("xtest")?)?;
    // `printf`: a `%d` verb fed a string.
    ws.write_file(
        "lib/lib_ext_test.go",
        "package lib_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/xtest/lib\"\n)\n\n\
         func TestDouble(t *testing.T) {\n\tt.Logf(\"%d\", \"two\")\n\t_ = lib.Double(2)\n}\n",
    );

    ws.write_file(".golangci.yml", &only_linters("govet", true));
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.contains("lint found 1 issue(s):\nlib/lib_ext_test.go:10:10: printf: ")
            && msg.ends_with("(govet)"),
        "{msg}"
    );

    ws.write_file(".golangci.yml", &only_linters("govet", false));
    assert_eq!(gate_message(&ws, "lib").await, None);
    Ok(())
}

/// An external test package type-checks against the package's test variant
/// (`lib [lib.test]`), as `go vet` and golangci-lint do: it sees what an
/// `export_test.go` exports. It also imports a package that imports `lib`,
/// whose facts and types come from its plain unit.
#[tokio::test]
async fn lint_external_test_package_sees_export_test() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("xtest")?)?;
    ws.write_file(
        "lib/triple.go",
        "package lib\n\nfunc triple(n int) int { return n * 3 }\n",
    );
    ws.write_file(
        "lib/export_test.go",
        "package lib\n\n// Triple is triple, for the external tests.\nvar Triple = triple\n",
    );
    ws.write_file(
        "libtest/libtest.go",
        "// Package libtest helps lib's tests.\npackage libtest\n\n\
         import \"example.com/xtest/lib\"\n\n// Six is six.\nfunc Six() int { return lib.Double(3) }\n",
    );
    // `printf`: a `%d` verb fed a string, so the unit is seen to analyze.
    ws.write_file(
        "lib/lib_ext_test.go",
        "package lib_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/xtest/lib\"\n\
         \t\"example.com/xtest/libtest\"\n)\n\n\
         func TestTriple(t *testing.T) {\n\tt.Logf(\"%d\", \"two\")\n\
         \tif lib.Triple(2) != libtest.Six() {\n\t\tt.Fatal(\"Triple(2) != 6\")\n\t}\n}\n",
    );
    ws.write_file(".golangci.yml", &only_linters("govet", true));

    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.contains("lint found 1 issue(s):\nlib/lib_ext_test.go:11:10: printf: ")
            && msg.ends_with("(govet)"),
        "{msg}"
    );
    Ok(())
}

/// A10: a config naming no linters runs golangci-lint's `standard` set, so
/// errcheck, ineffassign and unused report beside govet and staticcheck.
///
/// The one gate that lints every variant: the other workspaces declare `host`
/// only, so this is what covers linting std imports in a cross-compiled and a
/// pie build. A variant that fails to analyze fails the gate without findings.
#[tokio::test]
async fn lint_empty_config_runs_standard() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet_all_variants(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/std.go",
        "package lib\n\nimport \"os\"\n\nfunc helper() {}\n\n// Remove removes p.\n\
         func Remove(p string) int {\n\tos.Remove(p)\n\tn := 1\n\tn = 2\n\treturn n\n}\n",
    );
    ws.write_file(".golangci.yml", "version: \"2\"\n");

    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    for want in [
        "lib/std.go:5:6: func helper is unused (unused)",
        "lib/std.go:9:11: Error return value of `os.Remove` is not checked (errcheck)",
        "lib/std.go:10:2: ineffectual assignment to n (ineffassign)",
    ] {
        assert!(msg.contains(want), "missing {want:?}: {msg}");
    }

    let gate = heph::htaddr::parse_addr("//lib:lint-check")?;
    let def = ws
        .engine
        .clone()
        .get_def(ws.engine.new_state(), &gate)
        .await?;
    let inputs: Vec<String> = def
        .target_def
        .inputs
        .iter()
        .map(|i| i.r#ref.r#ref.format())
        .collect();
    for v in ["host", "linux_amd64", "linux_amd64_pie"] {
        let want = format!("//lib:_lint-analyze@v={v},vp=\"\"");
        assert!(inputs.contains(&want), "{want} not in {inputs:?}");
    }
    Ok(())
}

/// D13: the gate applies golangci-lint's issue caps to its message only, after
/// a deterministic sort, and says how many each cap hid. Pass/fail and the
/// issue count never depend on them.
#[tokio::test]
async fn lint_gate_caps_shorten_the_message_only() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    // Five errcheck findings with the same text.
    ws.write_file(
        "lib/rm.go",
        "package lib\n\nimport \"os\"\n\n// Remove removes p.\nfunc Remove(p string) {\n\
         \tos.Remove(p)\n\tos.Remove(p)\n\tos.Remove(p)\n\tos.Remove(p)\n\tos.Remove(p)\n}\n",
    );
    let line = |n: u32| {
        format!("\nlib/rm.go:{n}:11: Error return value of `os.Remove` is not checked (errcheck)")
    };
    let config = |issues: &str| format!("{}issues:\n{issues}", only_linters("errcheck", true));

    // golangci's defaults: max-same-issues 3, max-issues-per-linter 50.
    ws.write_file(".golangci.yml", &only_linters("errcheck", true));
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.ends_with(&format!(
            "lint found 5 issue(s):{}{}{}\n2 more hidden by max-same-issues: 3",
            line(7),
            line(8),
            line(9)
        )),
        "{msg}"
    );

    ws.write_file(
        ".golangci.yml",
        &config("  max-same-issues: 0\n  max-issues-per-linter: 2\n"),
    );
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.ends_with(&format!(
            "lint found 5 issue(s):{}{}\n3 more hidden by max-issues-per-linter: 2",
            line(7),
            line(8)
        )),
        "{msg}"
    );

    // No caps: every finding is shown, and the gate fails as it did capped.
    ws.write_file(
        ".golangci.yml",
        &config("  max-same-issues: 0\n  max-issues-per-linter: 0\n"),
    );
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    let all: String = (7..=11).map(line).collect();
    assert!(
        msg.ends_with(&format!("lint found 5 issue(s):{all}")),
        "{msg}"
    );
    Ok(())
}

/// A test that usetesting reports (`t.Chdir`, on by default) once the module's
/// Go version is 1.24 or later, or whatever it is when
/// `USETESTING_SKIP_GO_VERSION_CHECK` is set.
const A13_TEST: &str = "package lib\n\nimport (\n\t\"os\"\n\t\"testing\"\n)\n\n\
     func TestDir(t *testing.T) {\n\t_ = os.Chdir(\".\")\n\t_ = t\n}\n";

/// `with_dep` linting with usetesting, plus a printf finding, under `go`.
fn a13_workspace(go: &str, runner: Option<&str>) -> anyhow::Result<htestkit::Workspace> {
    let dir = common::fixture("with_dep")?;
    let ws = match runner {
        Some(r) => common::make_workspace_tree_govet_under_runner(dir, r)?,
        None => common::make_workspace_tree_govet(dir)?,
    };
    ws.write_file(
        "go.mod",
        &format!("module example.com/with_dep\n\ngo {go}\n"),
    );
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"fmt\"\n\nfunc Greet(name string) string {\n\
         \treturn fmt.Sprintf(\"hello, %d\", name)\n}\n",
    );
    ws.write_file("lib/lib_test.go", A13_TEST);
    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: standard\n  enable: [usetesting]\n",
    );
    Ok(ws)
}

/// The test variant's report and the gate's message.
async fn a13_findings(ws: &htestkit::Workspace) -> anyhow::Result<(String, Option<String>)> {
    let report = lint_report(&*ws.run("//lib:_lint-analyze-test@v=host").await?);
    Ok((report, gate_message(ws, "lib").await))
}

/// A13: heph-govet runs in an environment it resets, so a runner's `PATH`
/// (a `go` on it) and golangci-lint's environment knobs change no finding.
/// [`lint_usetesting_reports_at_go_1_24`] shows the knob would: usetesting's
/// `t.Chdir` check, which `USETESTING_SKIP_GO_VERSION_CHECK` turns on below
/// Go 1.24.
#[tokio::test]
async fn lint_runner_environment_changes_no_finding() -> anyhow::Result<()> {
    require_go!();
    let go_dir = which::which("go")?
        .parent()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    let runner_json = serde_json::json!({
        "version": 1,
        "fingerprint": "a13",
        "runner": "wrap",
        "config": {"env": {
            "PATH": format!("{go_dir}:/usr/bin:/bin"),
            "GOLANGCI_LINT_CACHE": "/nonexistent",
            "GL_DEBUG": "env,linters_output",
            "USETESTING_SKIP_GO_VERSION_CHECK": "1",
            "EXPTOSTD_SKIP_GO_VERSION_CHECK": "1",
            "GOFUMPT_SPLIT_LONG_LINES": "on",
        }},
    });

    let host = a13_workspace("1.21", None)?;
    let (host_report, host_msg) = a13_findings(&host).await?;
    assert!(host_report.contains("printf"), "{host_report}");
    assert!(!host_report.contains("usetesting"), "{host_report}");

    let under = a13_workspace("1.21", Some("//rt:runner"))?;
    under.write_build_file(
        "rt",
        &format!(
            "target(\n    name = \"runner\",\n    driver = \"bash\",\n\
             \x20   run = \"\"\"cat > $OUT <<'JSON'\n{runner_json}\nJSON\"\"\",\n\
             \x20   out = \"runner.json\",\n)\n"
        ),
    );
    // heph-govet runs through the runner: its target names it as an input.
    let analyze = heph::htaddr::parse_addr("//lib:_lint-analyze-test@v=host")?;
    let def = under
        .engine
        .clone()
        .get_def(under.engine.new_state(), &analyze)
        .await?;
    let runner = heph::htaddr::parse_addr("//rt:runner")?;
    assert!(
        def.target_def
            .inputs
            .iter()
            .any(|i| i.r#ref.r#ref == runner),
        "the analyze does not run through the runner"
    );
    let (under_report, under_msg) = a13_findings(&under).await?;
    assert_eq!(under_report, host_report, "the runner moved the report");
    assert_eq!(under_msg, host_msg, "the runner moved the gate");
    Ok(())
}

/// A13's control, apart from [`lint_runner_environment_changes_no_finding`]:
/// the check the knob turns on below Go 1.24 does report at Go 1.24. A test
/// of its own because every workspace compiles std, and a third workspace in
/// that test put it over CI's 10-minute limit.
#[tokio::test]
async fn lint_usetesting_reports_at_go_1_24() -> anyhow::Result<()> {
    require_go!();
    let control = a13_workspace("1.24", None)?;
    let (control_report, _) = a13_findings(&control).await?;
    assert!(
        control_report.contains("\"usetesting\""),
        "the knob's check reports at Go 1.24: {control_report}"
    );
    Ok(())
}

/// A9: musttag checks only the main module's structs, and takes the module
/// from the analysis pass. Without the module path heph writes into the
/// unitchecker cfg it falls back to `go list -m`, which the sandbox cannot run.
#[tokio::test]
async fn lint_musttag_gets_the_module_path() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/point.go",
        "package lib\n\nimport \"encoding/json\"\n\n// Point has no json tags.\n\
         type Point struct {\n\tX int\n}\n\n// Encode marshals p.\n\
         func Encode(p Point) ([]byte, error) {\n\treturn json.Marshal(p)\n}\n",
    );
    ws.write_file(".golangci.yml", &only_linters("musttag", true));

    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.ends_with(
            "lint found 1 issue(s):\nlib/point.go:12:22: the given struct should be \
             annotated with the `json` tag (musttag)"
        ),
        "{msg}"
    );
    Ok(())
}

/// A9: gci's `localmodule` section is the module heph writes into the
/// unitchecker cfg. gci would ask `go env GOMOD`, which the sandbox cannot run,
/// and without a module a `localmodule` section fails the analysis.
#[tokio::test]
async fn lint_gci_localmodule_gets_the_module_path() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "util/util.go",
        "// Package util helps.\npackage util\n\n// Name is a name.\nconst Name = \"x\"\n",
    );
    // The module's own import shares the standard library's group.
    ws.write_file(
        "lib/use.go",
        "package lib\n\nimport (\n\t\"fmt\"\n\t\"example.com/with_dep/util\"\n)\n\n\
         // Use prints util's name.\nfunc Use() { fmt.Println(util.Name) }\n",
    );
    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: none\nformatters:\n  enable: [gci]\n  \
         settings:\n    gci:\n      sections: [standard, default, localmodule]\n",
    );

    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.ends_with(
            "lint found 1 issue(s):\nlib/use.go:4:1: File is not properly formatted (gci)"
        ),
        "{msg}"
    );

    // Split into its own section, the import is what gci wants.
    ws.write_file(
        "lib/use.go",
        "package lib\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/with_dep/util\"\n)\n\n\
         // Use prints util's name.\nfunc Use() { fmt.Println(util.Name) }\n",
    );
    ws.run("//lib:lint-check").await?;
    Ok(())
}

/// A9: each declared variant lints with its own GOOS, so a `//go:build darwin`
/// file is linted in the darwin variant and not in the linux one, whatever the
/// host is.
#[tokio::test]
async fn lint_build_constrained_file_is_linted_in_its_variant_only() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_build_file(
        "lib",
        r#"
provider_state(
    provider = "go",
    variants = {
        "lnx": {"goos": "linux", "goarch": "amd64"},
        "drw": {"goos": "darwin", "goarch": "arm64"},
    },
)
"#,
    );
    // No imports anywhere in `lib`: each variant then has no standard package
    // to compile or take facts from. Two cross variants of `fmt`'s closure,
    // each a cold `_lint-facts` per package, took this row past CI's 600s.
    ws.write_file(
        "lib/lib.go",
        "package lib\n\n// Greet greets name.\nfunc Greet(name string) string { return \"hello, \" + name }\n",
    );
    // `assign`: a self-assignment.
    ws.write_file(
        "lib/only_darwin.go",
        "//go:build darwin\n\npackage lib\n\n\
         // DarwinGreet greets on darwin.\n\
         func DarwinGreet(name string) string { name = name; return name }\n",
    );
    ws.write_file(".golangci.yml", &only_linters("govet", true));

    let linux = lint_report(&*ws.run("//lib:_lint-analyze@v=lnx").await?);
    assert!(!linux.contains("only_darwin.go"), "{linux}");
    let darwin = lint_report(&*ws.run("//lib:_lint-analyze@v=drw").await?);
    assert!(darwin.contains("\"lib/only_darwin.go:6:40\""), "{darwin}");

    // The gate unions every variant's report: one finding, whichever variants
    // (the host's among them) compile the file.
    let msg = gate_message(&ws, "lib").await.unwrap_or_default();
    assert!(
        msg.contains("lint found 1 issue(s):\nlib/only_darwin.go:6:40: assign: "),
        "{msg}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Facts everywhere (D12): every package a linted unit imports, std and
// third-party included, contributes its facts through a `_lint-facts` target;
// the whole standard library through one, `@heph/go/std:_lint-facts`.
// ---------------------------------------------------------------------------

/// Builds `addr` in one request; every target's cache outcome in that request,
/// by address.
async fn cache_outcomes(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<Vec<(String, CacheOutcomeKind)>> {
    use heph::engine::event::BuildEventKind;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let parsed = heph::htaddr::parse_addr(addr)?;
    let result = std::sync::Arc::clone(&ws.engine)
        .result_addr(
            std::sync::Arc::clone(&rs),
            &parsed,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    drop(result?);
    let bg = rs.bg_pending();
    drop(rs);
    // Sandbox cleanup: ~10ms alone, but up to 40s when `cargo test` runs this
    // file's rows as threads of one process, each removing cold sandboxes.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    while bg.load(std::sync::atomic::Ordering::Acquire) > 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "background work never drained"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let mut out = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BuildEventKind::CacheOutcome { addr, outcome, .. } = ev.kind {
            out.push((addr, outcome));
        }
    }
    Ok(out)
}

/// The `_lint-facts` entries of `outcomes`, sorted by address.
fn lint_facts_outcomes(outcomes: &[(String, CacheOutcomeKind)]) -> Vec<(String, CacheOutcomeKind)> {
    let mut facts: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.contains(":_lint-facts"))
        .cloned()
        .collect();
    facts.sort_by(|a, b| a.0.cmp(&b.0));
    facts
}

/// D12: SA1019 on a deprecated standard function needs `io/ioutil`'s
/// `deprecated` facts, which only the std facts target
/// (`@heph/go/std:_lint-facts`) provides: with the
/// types-only stub the finding is silently missing. golangci reports it
/// (`go 1.21` is past the deprecation in 1.16).
#[tokio::test]
async fn lint_reports_a_deprecated_std_function_through_std_facts() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport (\n\t\"io\"\n\t\"io/ioutil\"\n)\n\n\
         func Read(r io.Reader) ([]byte, error) {\n\treturn ioutil.ReadAll(r)\n}\n",
    );

    let report = lint_report(&*ws.run("//lib:_lint-analyze@v=host").await?);
    assert!(
        report.contains("SA1019: ") && report.contains("ioutil.ReadAll"),
        "staticcheck reports the deprecated std function: {report}"
    );
    Ok(())
}

/// The `with_dep` module (`cmd` imports `lib`), requiring github.com/pkg/errors.
fn workspace_with_pkg_errors() -> anyhow::Result<htestkit::Workspace> {
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "go.mod",
        "module example.com/with_dep\n\ngo 1.21\n\nrequire github.com/pkg/errors v0.9.1\n",
    );
    ws.write_file(
        "go.sum",
        "github.com/pkg/errors v0.9.1 h1:FEBLx1zS214owpjy7qsBeixbURkuhQAwrK5UwLGTwt4=\n\
         github.com/pkg/errors v0.9.1/go.mod h1:bwawxfHBFNV+L2hUp1rHADufV3IMtnDRdf1r5NINEl0=\n",
    );
    Ok(ws)
}

/// Linting a package compiles none of its first- or third-party imports: an
/// import's facts file has its types. Only the standard library's archives are
/// built.
#[tokio::test]
async fn lint_compiles_only_the_standard_library() -> anyhow::Result<()> {
    require_go!();
    let ws = workspace_with_pkg_errors()?;
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"github.com/pkg/errors\"\n\n\
         func Greet(name string) string {\n\treturn errors.New(name).Error()\n}\n",
    );

    let outcomes = cache_outcomes(&ws, "//cmd:_lint-analyze@v=host").await?;
    let ran = |what: &str| outcomes.iter().any(|(a, _)| a.contains(what));
    assert!(
        ran("//lib:_lint-analyze@") && ran("github.com/pkg/errors") && ran(":_lint-facts@"),
        "both imports are analyzed: {outcomes:#?}"
    );
    let compiled: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.contains(":build_") && !a.starts_with("//@heph/go/std/"))
        .collect();
    assert!(compiled.is_empty(), "compiled for a lint: {compiled:#?}");
    Ok(())
}

/// D12: a printf wrapper in a third-party module. `errors.Errorf` forwards its
/// format to `fmt.Sprintf`, which `printf` records as a fact on the module's
/// `_lint-facts`; the caller's `%d` fed a string is then a finding, as in
/// golangci-lint.
#[tokio::test]
async fn lint_reports_a_third_party_printf_wrapper_through_its_facts() -> anyhow::Result<()> {
    require_go!();
    let ws = workspace_with_pkg_errors()?;
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"github.com/pkg/errors\"\n\n\
         func Fail() error {\n\treturn errors.Errorf(\"%d\", \"x\")\n}\n",
    );

    let report = lint_report(&*ws.run("//lib:_lint-analyze@v=host").await?);
    assert!(
        report.contains("\"govet\"") && report.contains("errors.Errorf format %d has arg"),
        "printf knows `errors.Errorf` from the module's facts: {report}"
    );
    Ok(())
}

/// A15: no `_lint-facts` key holds the config. A warm second run runs nothing;
/// after a `.golangci.yml` edit the analyses re-run and every `_lint-facts`
/// is still a cache hit.
#[tokio::test]
async fn lint_facts_are_cache_hits_across_a_config_edit() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    let target = "//cmd:_lint-analyze@v=host";

    let cold = cache_outcomes(&ws, target).await?;
    let cold_facts = lint_facts_outcomes(&cold);
    assert!(
        cold_facts
            .iter()
            .any(|(a, _)| a.starts_with("//@heph/go/std:_lint-facts@")),
        "cmd imports fmt, whose facts come from the std facts target: {cold:#?}"
    );

    let warm = cache_outcomes(&ws, target).await?;
    assert!(
        warm.iter().all(|(_, o)| *o == CacheOutcomeKind::LocalHit),
        "a warm second run runs nothing: {warm:#?}"
    );

    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: standard\n  enable: [misspell]\n",
    );
    let edited = cache_outcomes(&ws, target).await?;
    let want = heph::htaddr::parse_addr(target)?.format();
    assert!(
        edited
            .iter()
            .any(|(a, o)| *a == want && *o == CacheOutcomeKind::Miss),
        "the config edit re-runs the analysis: {edited:#?}"
    );
    let facts = lint_facts_outcomes(&edited);
    assert_eq!(
        facts.iter().map(|(a, _)| a).collect::<Vec<_>>(),
        cold_facts.iter().map(|(a, _)| a).collect::<Vec<_>>(),
        "the same `_lint-facts` feed the analysis"
    );
    assert!(
        facts.iter().all(|(_, o)| *o == CacheOutcomeKind::LocalHit),
        "the config is not a `_lint-facts` input: {facts:#?}"
    );
    Ok(())
}

/// Facts are an input of every importer's key, so the same package must give
/// the same `lint.facts` bytes wherever its sandbox is: two workspaces, each
/// cold, agree on every std, third-party and first-party facts file. Neither
/// the sandbox path, the GOROOT nor any map's iteration order may reach them.
#[tokio::test]
async fn lint_facts_bytes_do_not_depend_on_the_sandbox() -> anyhow::Result<()> {
    require_go!();
    let workspace = || -> anyhow::Result<htestkit::Workspace> {
        let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
        ws.write_file(
            "go.mod",
            "module example.com/with_dep\n\ngo 1.21\n\nrequire github.com/pkg/errors v0.9.1\n",
        );
        ws.write_file(
            "go.sum",
            "github.com/pkg/errors v0.9.1 h1:FEBLx1zS214owpjy7qsBeixbURkuhQAwrK5UwLGTwt4=\n\
             github.com/pkg/errors v0.9.1/go.mod h1:bwawxfHBFNV+L2hUp1rHADufV3IMtnDRdf1r5NINEl0=\n",
        );
        ws.write_file(
            "lib/lib.go",
            "package lib\n\nimport (\n\t\"fmt\"\n\n\t\"github.com/pkg/errors\"\n)\n\n\
             func Greet(name string) string {\n\treturn fmt.Sprintf(\"hello, %s\", name)\n}\n\n\
             func Fail() error {\n\treturn errors.New(\"x\")\n}\n",
        );
        Ok(ws)
    };
    let (a, b) = (workspace()?, workspace()?);
    let target = "//cmd:_lint-analyze@v=host";
    let facts = lint_facts_outcomes(&cache_outcomes(&a, target).await?);
    cache_outcomes(&b, target).await?;
    assert!(
        facts
            .iter()
            .any(|(f, _)| f.contains("github.com/pkg/errors")),
        "the third-party module has a `_lint-facts`: {facts:#?}"
    );
    assert!(
        facts
            .iter()
            .any(|(f, _)| f.starts_with("//@heph/go/std:_lint-facts@")),
        "the std facts target is compared too: {facts:#?}"
    );

    // The host GOROOT is the same in both workspaces, so equality alone would
    // not catch it: it must be absent.
    let goroot = std::process::Command::new("go")
        .args(["env", "GOROOT"])
        .output()?
        .stdout;
    let goroot = String::from_utf8(goroot)?.trim().to_string();
    let home = a.engine.home.to_string_lossy().into_owned();
    let mut differ = Vec::new();
    let mut absolute = Vec::new();
    for addr in facts
        .iter()
        .map(|(f, _)| f.as_str())
        .chain(["//lib:_lint-analyze@v=host"])
    {
        let in_a = facts_bytes(&*a.run(addr).await?);
        let in_b = facts_bytes(&*b.run(addr).await?);
        assert!(!in_a.is_empty(), "{addr} holds no facts file");
        if in_a != in_b {
            differ.push(addr);
        }
        let contains = |needle: &str| {
            in_a.iter()
                .any(|(_, bytes)| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
        };
        if contains(&goroot) || contains(&home) {
            absolute.push(addr);
        }
    }
    assert!(
        differ.is_empty(),
        "facts differ between sandboxes: {differ:#?}"
    );
    assert!(
        absolute.is_empty(),
        "facts name {goroot} or {home}: {absolute:#?}"
    );
    Ok(())
}

/// Every facts file a result holds (a unit's `lint.facts`, the std facts
/// target's `std-facts/<import path>.facts`), with its bytes, by path.
fn facts_bytes(result: &heph::engine::EResult) -> Vec<(String, Vec<u8>)> {
    use heph::hartifactcontent::WalkEntryKind;
    let mut out = Vec::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk().expect("walk artifacts") {
            let entry = entry.expect("artifact entry");
            let path = entry.path.to_string_lossy().into_owned();
            if let (true, WalkEntryKind::File { mut data, .. }) =
                (path.ends_with(".facts"), entry.kind)
            {
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut data, &mut bytes).expect("read facts");
                out.push((path, bytes));
            }
        }
    }
    out.sort();
    out
}

/// The std facts target lists std with the staged toolchain's `go list` and
/// reads `<goroot>/src/<import_path>/<file>`: under the pinned SDK that GOROOT
/// is the staged toolchain tool, so its `src/` must be staged with it
/// (`support_files`). It builds no std archive.
#[tokio::test]
async fn lint_facts_of_std_read_the_pinned_sdks_sources() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_hermetic_tree_govet(common::fixture("with_dep")?)?;

    let outcomes = cache_outcomes(&ws, "//@heph/go/std:_lint-facts@v=host,vp=\"\"").await?;
    let archives: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.contains(":build_lib") || a.contains(":install"))
        .collect();
    assert!(archives.is_empty(), "no std archive: {archives:#?}");
    let result = ws.run("//@heph/go/std:_lint-facts@v=host,vp=\"\"").await?;
    let paths = common::artifact_paths(&result);
    for ip in ["unicode/utf8", "fmt", "net/http"] {
        let want = std::path::Path::new("@heph/go/std/std-facts").join(format!("{ip}.facts"));
        assert!(
            paths.iter().any(|p| p.ends_with(&want)),
            "{ip}'s facts come from the SDK's sources, got {} paths, e.g. {:?}",
            paths.len(),
            paths.first()
        );
    }
    Ok(())
}

/// One std facts target per variant: an importer of `net/http` (about 180 std
/// packages deep) gets exactly one `@heph/go/std:_lint-facts`, no per-package
/// std `_lint-facts`, and no std `build_lib` beyond its own direct import. The
/// per-package wiring built ~560 more targets for this.
#[tokio::test]
async fn lint_creates_one_std_facts_target() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "lib/lib.go",
        "package lib\n\nimport \"net/http\"\n\n\
         // Get gets url.\n\
         func Get(url string) (*http.Response, error) { return http.Get(url) }\n",
    );

    let outcomes = cache_outcomes(&ws, "//lib:_lint-analyze@v=host").await?;
    let std_facts: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.starts_with("//@heph/go/std:_lint-facts@"))
        .collect();
    assert_eq!(std_facts.len(), 1, "one std facts target: {std_facts:#?}");
    let per_package: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.starts_with("//@heph/go/std/") && a.contains(":_lint-facts"))
        .collect();
    assert!(
        per_package.is_empty(),
        "no per-package std facts: {} of them, e.g. {:?}",
        per_package.len(),
        per_package.first()
    );
    let std_libs: Vec<_> = outcomes
        .iter()
        .filter(|(a, _)| a.starts_with("//@heph/go/std/") && a.contains(":build_lib"))
        .map(|(a, _)| a.as_str())
        .collect();
    assert!(
        std_libs
            .iter()
            .all(|a| a.starts_with("//@heph/go/std/net/http:build_lib@")),
        "only the analyzed package's direct std import compiles: {} std build_lib, {std_libs:#?}",
        std_libs.len()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// Toolchain and named files (D15, D16, D18, A14): what the config makes an
// analyze target stage, and what heph refuses to lint.
// ---------------------------------------------------------------------------

/// The analyze target `cache_outcomes` reports for `target`.
async fn analyze_outcome(
    ws: &htestkit::Workspace,
    target: &str,
) -> anyhow::Result<CacheOutcomeKind> {
    let want = heph::htaddr::parse_addr(target)?.format();
    let outcomes = cache_outcomes(ws, target).await?;
    outcomes
        .iter()
        .find(|(a, _)| *a == want)
        .map(|(_, o)| *o)
        .ok_or_else(|| anyhow::anyhow!("no cache outcome for {want}: {outcomes:#?}"))
}

/// A ruleguard rule file (its build tag keeps it out of the package).
const RULE_FILE: &str = "//go:build ruleguard\n\npackage gorules\n\n\
     import \"github.com/quasilyte/go-ruleguard/dsl\"\n\n\
     func noPrintln(m dsl.Matcher) {\n\tm.Match(`fmt.Println($*_)`).Report(`no Println`)\n}\n";

/// `with_dep` with a local `replace` and a config naming a file of each D18
/// kind: ruleguard rules, goheader's template, and (gomodguard_v2) the
/// replaced module's go.mod. gomodguard_v2 is a D15 trigger, so the toolchain
/// and go.mod are staged too.
fn staged_files_workspace() -> anyhow::Result<htestkit::Workspace> {
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file(
        "go.mod",
        "module example.com/with_dep\n\ngo 1.21\n\nreplace example.com/x => ./x\n",
    );
    ws.write_file("x/go.mod", "module example.com/x\n\ngo 1.21\n");
    ws.write_file("rules/rules.go", RULE_FILE);
    ws.write_file("header.txt", "Copyright Acme");
    ws.write_file(
        ".golangci.yml",
        "version: \"2\"\nlinters:\n  default: none\n  enable: [gocritic, goheader, gomodguard_v2]\n\
         \x20 settings:\n    gocritic:\n      enabled-checks: [ruleguard]\n      settings:\n\
         \x20       ruleguard:\n          rules: rules/*.go\n    goheader:\n      template-path: header.txt\n",
    );
    Ok(ws)
}

/// D15, D18: each file the config makes the analysis read is a hashed input:
/// editing go.mod, a ruleguard rule file, goheader's template or a replaced
/// module's go.mod re-runs it. A warm run before each edit runs nothing.
#[tokio::test]
async fn lint_each_staged_file_kind_moves_the_analyze_key() -> anyhow::Result<()> {
    require_go!();
    let ws = staged_files_workspace()?;
    let target = "//cmd:_lint-analyze@v=host";

    let report = lint_report(&*ws.run(target).await?);
    assert!(
        report.contains("ruleguard: no Println") && report.contains("goheader"),
        "the rule file and the template reach heph-govet: {report}"
    );
    let rules = RULE_FILE.replace("no Println", "no fmt.Println");
    for (file, edited) in [
        (
            "go.mod",
            "module example.com/with_dep\n\ngo 1.21\n\nreplace example.com/x => ./x\n\n// edited\n",
        ),
        ("rules/rules.go", rules.as_str()),
        ("header.txt", "Copyright Acme Corp"),
        ("x/go.mod", "module example.com/x\n\ngo 1.21\n\n// edited\n"),
    ] {
        assert_eq!(
            analyze_outcome(&ws, target).await?,
            CacheOutcomeKind::LocalHit,
            "warm before editing {file}"
        );
        ws.write_file(file, edited);
        assert_eq!(
            analyze_outcome(&ws, target).await?,
            CacheOutcomeKind::Miss,
            "editing {file} re-runs the analysis"
        );
    }
    Ok(())
}

/// D15: a config that enables no toolchain linter stages neither the
/// toolchain nor go.mod, so a go.mod edit that changes nothing else keeps the
/// analysis cached; once a trigger linter is enabled, the same edit re-runs it.
#[tokio::test]
async fn lint_config_without_a_trigger_linter_keeps_its_key() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    let target = "//cmd:_lint-analyze@v=host";
    let go_mod = |n: u32| format!("module example.com/with_dep\n\ngo 1.21\n\n// edit {n}\n");

    analyze_outcome(&ws, target).await?;
    ws.write_file("go.mod", &go_mod(1));
    assert_eq!(
        analyze_outcome(&ws, target).await?,
        CacheOutcomeKind::LocalHit,
        "`default: standard` reads no go.mod"
    );

    ws.write_file(".golangci.yml", &only_linters("gomoddirectives", true));
    analyze_outcome(&ws, target).await?;
    ws.write_file("go.mod", &go_mod(2));
    assert_eq!(
        analyze_outcome(&ws, target).await?,
        CacheOutcomeKind::Miss,
        "gomoddirectives reads go.mod"
    );
    Ok(())
}

/// D15 (the provider's trigger match): each linter that reads the toolchain or
/// go.mod, and `default: fast`, runs. heph-govet refuses (exit 2) a trigger
/// linter the provider did not stage the toolchain for, so a run that
/// succeeds is a match. `default: all` is T10.
#[tokio::test]
async fn lint_provider_stages_the_toolchain_for_each_trigger() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    let mut configs: Vec<String> = [
        "depguard",
        "gocritic",
        "gomoddirectives",
        "gomodguard",
        "gomodguard_v2",
        "revive",
    ]
    .iter()
    .map(|l| only_linters(l, true))
    .collect();
    configs.push("version: \"2\"\nlinters:\n  default: fast\n".to_string());
    for config in configs {
        ws.write_file(".golangci.yml", &config);
        if let Err(err) = ws.run("//cmd:_lint-analyze@v=host").await {
            panic!("{config}: {err:#}");
        }
    }
    Ok(())
}

/// D16, D18, A14 end to end. A config-named file outside the workspace is
/// refused by the provider, before anything runs; a goheader year token and a
/// rule bundle import by heph-govet, failing the analysis with the reason.
#[tokio::test]
async fn lint_refusals_end_to_end() -> anyhow::Result<()> {
    require_go!();
    let ws = staged_files_workspace()?;
    let target = "//cmd:_lint-analyze@v=host";
    let refusal = |config: String| {
        let ws = &ws;
        async move {
            ws.write_file(".golangci.yml", &config);
            match ws.run(target).await {
                Ok(_) => panic!("{config}: the analysis must be refused"),
                Err(err) => format!("{err:#}"),
            }
        }
    };
    let gocritic = |rules: &str| {
        format!(
            "version: \"2\"\nlinters:\n  default: none\n  enable: [gocritic]\n  settings:\n\
             \x20   gocritic:\n      enabled-checks: [ruleguard]\n      settings:\n\
             \x20       ruleguard:\n          rules: '{rules}'\n"
        )
    };

    // D18: by `..`, and by an absolute path.
    let msg = refusal(gocritic("../outside/*.go")).await;
    assert!(msg.contains("is outside the workspace"), "{msg}");
    let msg = refusal(gocritic("/etc/*.go")).await;
    assert!(msg.contains("is an absolute path"), "{msg}");

    // D16: a year go-header fills in from the clock.
    let msg = refusal(
        "version: \"2\"\nlinters:\n  default: none\n  enable: [goheader]\n  settings:\n\
         \x20   goheader:\n      template: 'Copyright {{ YEAR }} Acme'\n"
            .to_string(),
    )
    .await;
    assert!(
        msg.contains("uses `{{ YEAR }}` without defining it"),
        "{msg}"
    );

    // A14: a rule bundle, which ruleguard would load from the module cache.
    let bundle = RULE_FILE.replace(
        "import \"github.com/quasilyte/go-ruleguard/dsl\"",
        "import (\n\t\"github.com/quasilyte/go-ruleguard/dsl\"\n\tbundle \"github.com/quasilyte/ruleguard-rules-test\"\n)",
    ) + "\nfunc init() { dsl.ImportRules(\"\", bundle.Bundle) }\n";
    ws.write_file("rules/rules.go", &bundle);
    let msg = refusal(gocritic("rules/*.go")).await;
    assert!(
        msg.contains("rule bundles are not supported") && msg.contains("ruleguard-rules-test"),
        "{msg}"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// `format` reads its sources through an fs glob (`format_sources_pattern`).
// These run the tree's heph-govet: no download, and the driver and the tool
// they test are the ones that ship together.
// ---------------------------------------------------------------------------

/// Not gofmt-clean: `format` rewrites it.
const UNFORMATTED: &str = "package lib\n\nfunc  Two( )  int {return 2}\n";
/// Not gofmt-clean either, so a `format` that staged it would rewrite it.
const GENERATED: &str = "package lib\n\nconst  Gen   =  1\n";

/// `with_dep`, plus an unformatted source in `lib` and, in that same package,
/// a `copy` generator writing `lib/gen.go` back into the tree.
fn format_workspace() -> anyhow::Result<htestkit::Workspace> {
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_file("lib/two.go", UNFORMATTED);
    ws.write_build_file(
        "lib",
        &format!(
            r#"
target(
    name = "gen",
    driver = "bash",
    run = "printf '{}' > $OUT",
    out = "gen.go",
    codegen = "copy",
)
"#,
            GENERATED.replace('\n', "\\\\n")
        ),
    );
    Ok(ws)
}

/// The paths a result's artifacts hold, as sorted strings.
fn paths_of(result: &heph::engine::EResult) -> Vec<String> {
    let mut v: Vec<String> = common::artifact_paths(result)
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    v.sort();
    v
}

fn read(ws: &htestkit::Workspace, rel: &str) -> anyhow::Result<String> {
    use anyhow::Context as _;
    std::fs::read_to_string(ws.dir.path().join(rel)).with_context(|| format!("read {rel}"))
}

/// `format`'s `""` group is one fs glob over `<pkg>/*.go`, and the target
/// formats what that glob staged and writes it back in place.
#[tokio::test]
async fn go_format_stages_sources_through_fs_glob() -> anyhow::Result<()> {
    require_go!();
    let ws = format_workspace()?;

    let spec = ws.get_spec("//lib:format").await?;
    let Some(heph::htvalue::Value::Map(deps)) = spec.config.get("deps") else {
        panic!("deps not a map: {:?}", spec.config.get("deps"));
    };
    let glob = heph::pluginfs::glob_addr(&plugingo::format_sources_pattern("lib"), &[]).format();
    assert_eq!(
        format!("{:?}", deps.get("")),
        format!("Some(List([String({glob:?})]))"),
        "the sources are one fs glob, not one `file` per source"
    );

    let result = ws.run("//lib:format").await?;
    assert_eq!(paths_of(&result), vec!["lib/lib.go", "lib/two.go"]);
    let two = read(&ws, "lib/two.go")?;
    assert!(two.contains("func Two() int"), "rewritten in place: {two}");
    Ok(())
}

/// The sources glob reaches the driver as one input per matched file, all sharing
/// one origin whose list names every file. Reading that list once per *input*
/// handed heph-govet each file once per `.go` file in the package, so with
/// `lib.go` and `two.go` staged, `two.go` was reported twice. Read once per
/// origin, it is reported once.
#[tokio::test]
async fn go_format_check_reports_each_unformatted_file_once() -> anyhow::Result<()> {
    require_go!();
    let ws = format_workspace()?;

    let Err(err) = ws.run("//lib:format-check").await else {
        panic!("format-check passed, but lib/two.go is not gofmt-clean");
    };
    let msg = format!("{err:#}");
    assert!(msg.contains("1 file(s) need formatting"), "{msg}");
    assert_eq!(msg.matches("two.go").count(), 1, "{msg}");
    Ok(())
}

/// A `.go` file a `copy` generator wrote into the package is not a source: the
/// fs glob does not stage it, so `format` neither collects nor rewrites it.
#[tokio::test]
async fn go_format_skips_generated_go_files() -> anyhow::Result<()> {
    require_go!();
    let ws = format_workspace()?;
    ws.run("//lib:gen").await?;
    assert_eq!(read(&ws, "lib/gen.go")?, GENERATED);

    let result = ws.run("//lib:format").await?;
    assert_eq!(
        paths_of(&result),
        vec!["lib/lib.go", "lib/two.go"],
        "the generated file must not be staged or collected"
    );
    assert_eq!(
        read(&ws, "lib/gen.go")?,
        GENERATED,
        "generated file rewritten"
    );
    assert!(read(&ws, "lib/two.go")?.contains("func Two() int"));
    Ok(())
}

/// A package whose only `.go` files are generated has a `format` target (the
/// existence check excludes nothing), and it stages nothing and writes nothing.
#[tokio::test]
async fn go_format_of_only_generated_files_runs_nothing() -> anyhow::Result<()> {
    require_go!();
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    ws.write_build_file(
        "genonly",
        r#"
target(
    name = "gen",
    driver = "bash",
    run = "printf 'package  genonly' > $OUT",
    out = "gen.go",
    codegen = "copy",
)
"#,
    );
    ws.run("//genonly:gen").await?;

    let result = ws.run("//genonly:format").await?;
    assert!(paths_of(&result).is_empty(), "{:?}", paths_of(&result));
    assert_eq!(read(&ws, "genonly/gen.go")?, "package  genonly");
    Ok(())
}

/// The `CacheOutcome`s `addr` reported on one fresh request.
async fn outcomes(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<Vec<hcore::events::CacheOutcomeKind>> {
    use heph::engine::event::BuildEventKind;
    let parsed = heph::htaddr::parse_addr(addr)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    ws.engine
        .clone()
        .result_addr(
            rs,
            &parsed,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await?;
    let mut v = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let BuildEventKind::CacheOutcome {
            addr: a, outcome, ..
        } = &ev.kind
            && a == addr
        {
            v.push(*outcome);
        }
    }
    Ok(v)
}

/// The `in_place` output is the very glob the sources are staged through, so
/// the engine pairs them: the output is that glob, and after a run that
/// rewrote a file the fixpoint is stored, so the next run is a hit.
#[tokio::test]
async fn go_format_fixpoint_pairs_glob_input_with_glob_output() -> anyhow::Result<()> {
    require_go!();
    let ws = format_workspace()?;
    let addr = heph::htaddr::parse_addr("//lib:format")?;
    let def = ws
        .engine
        .clone()
        .get_def(ws.engine.new_state(), &addr)
        .await?;
    let glob = heph::pluginfs::glob_addr(&plugingo::format_sources_pattern("lib"), &[]);
    assert!(
        def.target_def.inputs.iter().any(|i| i.r#ref.r#ref == glob),
        "the glob is an input"
    );
    let outs: Vec<String> = def
        .target_def
        .outputs
        .iter()
        .flat_map(|o| o.paths.iter())
        .map(|p| format!("{:?}", p.content))
        .collect();
    assert_eq!(outs, vec![format!("Glob({:?})", "lib/*.go")]);

    assert_eq!(
        outcomes(&ws, "//lib:format").await?,
        vec![hcore::events::CacheOutcomeKind::Miss]
    );
    assert!(read(&ws, "lib/two.go")?.contains("func Two() int"));
    assert_eq!(
        outcomes(&ws, "//lib:format").await?,
        vec![hcore::events::CacheOutcomeKind::LocalHit],
        "the post-write-back tree must hit the stored fixpoint"
    );
    Ok(())
}

/// `<pkg>`'s glob metacharacters are escaped: the fs glob `format` stages its
/// sources through, built for a directory named with `[ ] { } < >`, survives
/// the addr round trip and the fs walker and stages that directory's `.go`
/// files only. Through the fs target rather than `//<pkg>:format`, because the
/// Go provider serves no target for such a directory (no Go import path can
/// hold those characters). `\` has no wax 0.7 spelling; see
/// `format_sources_pattern_escapes_the_package`.
#[tokio::test]
async fn go_format_escapes_glob_metachars_in_pkg() -> anyhow::Result<()> {
    let ws = common::make_workspace_tree_govet(common::fixture("with_dep")?)?;
    let pkg = "odd/we[i]rd{x}<y>";
    ws.write_file(&format!("{pkg}/a.go"), "package odd\n");
    ws.write_file(&format!("{pkg}/notes.txt"), "not go\n");
    // Siblings the unescaped `[i]` class or `{x}` alternative would reach.
    ws.write_file("odd/weirdx<y>/a.go", "package odd\n");
    ws.write_file("odd/we[i]rdx<y>/a.go", "package odd\n");

    let glob = heph::pluginfs::glob_addr(&plugingo::format_sources_pattern(pkg), &[]);
    let roundtrip = heph::htaddr::parse_addr(&glob.format())?;
    assert_eq!(roundtrip, glob, "the addr must survive format/parse");
    let result = ws.run_addr(roundtrip).await?;
    assert_eq!(paths_of(&result), vec![format!("{pkg}/a.go")]);
    Ok(())
}

/// Valid code that asserts an interface with an unexported method to its
/// concrete type lints clean, though a package between the two defines a type
/// on that interface. x/tools v0.50.0 writes `expr`'s types with `isType`
/// belonging to `expr`, and `app` then failed with "impossible type assertion"
/// (tools/heph-govet/internal/iexport).
#[tokio::test]
async fn lint_accepts_an_assertion_past_a_type_defined_on_the_interface() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir()?;
    let ws = common::make_workspace_tree_govet(dir)?;
    ws.write_file("go.mod", "module example.com/min\n\ngo 1.24\n");
    ws.write_file(".golangci.yaml", "version: \"2\"\n");
    ws.write_file(
        "types/types.go",
        "// Package types declares a sealed interface.\npackage types\n\n\
         // Type is implemented in this package only.\ntype Type interface{ isType() }\n\n\
         // Struct is a Type.\ntype Struct struct{}\n\nfunc (*Struct) isType() {}\n\n\
         // New returns a Struct.\nfunc New() Type { return &Struct{} }\n",
    );
    ws.write_file(
        "expr/expr.go",
        "// Package expr defines a type on types.Type.\npackage expr\n\n\
         import \"example.com/min/types\"\n\n\
         // Null shares types.Type's interface.\ntype Null types.Type\n\n\
         // Use takes the original.\nfunc Use(types.Type) {}\n",
    );
    ws.write_file(
        "app/app.go",
        "// Package app asserts a types.Type to its concrete type.\npackage app\n\n\
         import (\n\t\"example.com/min/expr\"\n\t\"example.com/min/types\"\n)\n\n\
         // Get returns the concrete struct.\nfunc Get() *types.Struct {\n\
         \tt := types.New()\n\texpr.Use(t)\n\treturn t.(*types.Struct)\n}\n",
    );

    ws.run("//app:lint-check").await?;
    Ok(())
}
